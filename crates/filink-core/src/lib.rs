//! Application core: identity, configuration, peer server, discovery and
//! transfers. The UI (Rune) is a thin shell over this crate, which keeps the
//! logic testable and reusable by mobile shells.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use filink_client::{ClientError, PeerClient, ProgressFn};
use filink_discovery::{
    DiscoveredDevice, Discovery, DiscoveryConfig, DiscoveryEvent,
};
use filink_protocol::{
    child_path, file_name_of, normalize_virtual_path, BrowseResponse, Capabilities, DeviceInfo,
    DeviceType, EntryKind, FileEntry, PathError, DEFAULT_PAGE_SIZE, DEFAULT_PORT,
    PROTOCOL_VERSION,
};
use filink_server::Server;
use filink_vfs::{LocalVfs, ReadOnlyVfs, Vfs, VfsError};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncSeekExt;
use tokio::sync::{broadcast, Mutex};
use tokio::task::JoinHandle;
use uuid::Uuid;

const CONFIG_FILE: &str = "config.json";
const IDENTITY_FILE: &str = "identity.json";
const PROGRESS_STEP_BYTES: u64 = 1 << 20;
/// How long a single candidate address gets to answer `/info` before the next
/// one is tried.
const CLIENT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("vfs error: {0}")]
    Vfs(#[from] VfsError),
    #[error("client error: {0}")]
    Client(#[from] filink_client::ClientError),
    #[error("invalid path: {0}")]
    Path(#[from] PathError),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("device not found: {0}")]
    DeviceNotFound(String),
    #[error("path is not a file")]
    NotAFile,
}

impl CoreError {
    /// Whether the operation stopped because its [`Cancel`] flag was raised.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, CoreError::Client(ClientError::Cancelled))
    }
}

/// Re-exported so callers can cancel a [`Core::download_with`] /
/// [`Core::upload_with`] transfer.
pub use filink_client::Cancel;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    Download,
    Upload,
}

/// Events pushed to the UI (and to any other shell).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum CoreEvent {
    DeviceFound {
        device: DiscoveredDevice,
    },
    DeviceLost {
        fingerprint: String,
    },
    ServerStarted {
        port: u16,
    },
    ServerStopped,
    TransferProgress {
        id: String,
        direction: Direction,
        path: String,
        done: u64,
        total: u64,
    },
    TransferDone {
        id: String,
        direction: Direction,
        path: String,
    },
    TransferFailed {
        id: String,
        direction: Direction,
        path: String,
        error: String,
    },
    /// The transfer stopped because its [`Cancel`] flag was raised. Partial
    /// files are removed, like on a failure.
    TransferCancelled {
        id: String,
        direction: Direction,
        path: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// Human readable name shown to peers.
    pub alias: String,
    /// Directory exposed to peers and used as the root of the local panel.
    pub shared_root: PathBuf,
    /// Preferred TCP/UDP port.
    pub port: u16,
    /// Whether peers may upload/rename/delete.
    pub allow_writes: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            alias: String::new(),
            shared_root: PathBuf::new(),
            port: DEFAULT_PORT,
            allow_writes: true,
        }
    }
}

/// Stable, machine-local identity. The fingerprint survives restarts so peers
/// can remember this device.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub fingerprint: String,
    pub device_model: Option<String>,
    pub device_type: DeviceType,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    pub running: bool,
    pub port: u16,
    pub root: String,
    pub writable: bool,
    pub alias: String,
    pub fingerprint: String,
    pub version: String,
}

/// The application core. Cheap to clone through an `Arc`.
pub struct Core {
    dir: PathBuf,
    identity: Identity,
    config: RwLock<Config>,
    vfs: RwLock<Arc<dyn Vfs>>,
    server: Mutex<Option<Server>>,
    discovery: Mutex<Option<Discovery>>,
    discovery_task: Mutex<Option<JoinHandle<()>>>,
    lifecycle: Mutex<()>,
    events: broadcast::Sender<CoreEvent>,
}

impl Core {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, CoreError> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;

        let identity = load_or_create_identity(&dir)?;
        let mut config = load_config(&dir).unwrap_or_default();
        if config.alias.trim().is_empty() {
            config.alias = default_alias();
        }
        if config.shared_root.as_os_str().is_empty() {
            config.shared_root = default_share_root();
        }
        save_json(&dir.join(CONFIG_FILE), &config)?;

        let vfs = build_vfs(&config)?;
        let (events, _) = broadcast::channel(512);

        Ok(Self {
            dir,
            identity,
            config: RwLock::new(config),
            vfs: RwLock::new(vfs),
            server: Mutex::new(None),
            discovery: Mutex::new(None),
            discovery_task: Mutex::new(None),
            lifecycle: Mutex::new(()),
            events,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.events.subscribe()
    }

    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn device_info(&self) -> DeviceInfo {
        let config = self.config.read().unwrap();
        DeviceInfo {
            alias: config.alias.clone(),
            version: PROTOCOL_VERSION.to_string(),
            device_model: self.identity.device_model.clone(),
            device_type: self.identity.device_type,
            fingerprint: self.identity.fingerprint.clone(),
            port: config.port,
            protocol: "http".to_string(),
            capabilities: Capabilities::default(),
        }
    }

    /// Start the peer server and multicast discovery.
    pub async fn start(&self) -> Result<(), CoreError> {
        let _guard = self.lifecycle.lock().await;
        if self.server.lock().await.is_some() {
            return Ok(());
        }

        let config = self.config();
        let vfs = self.server_vfs();
        let info = self.device_info();

        let server = Server::start(vfs, info, config.port).await?;
        let actual = server.info.clone();

        let discovery = match Discovery::start(
            actual.clone(),
            DiscoveryConfig {
                port: config.port,
                ..Default::default()
            },
        )
        .await
        {
            Ok(discovery) => discovery,
            Err(err) => {
                // Do not leave a half-started core behind.
                server.stop().await;
                return Err(err.into());
            }
        };

        let mut receiver = discovery.subscribe();
        let events = self.events.clone();
        let task = tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(DiscoveryEvent::Found(device)) => {
                        let _ = events.send(CoreEvent::DeviceFound { device });
                    }
                    Ok(DiscoveryEvent::Lost { fingerprint }) => {
                        let _ = events.send(CoreEvent::DeviceLost { fingerprint });
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        *self.discovery_task.lock().await = Some(task);
        *self.discovery.lock().await = Some(discovery);
        *self.server.lock().await = Some(server);

        tracing::info!(port = actual.port, "core started");
        let _ = self.events.send(CoreEvent::ServerStarted {
            port: actual.port,
        });
        Ok(())
    }

    pub async fn stop(&self) {
        let _guard = self.lifecycle.lock().await;
        let task = self.discovery_task.lock().await.take();
        if let Some(task) = task {
            task.abort();
        }
        let discovery = self.discovery.lock().await.take();
        if let Some(discovery) = discovery {
            // Tell the UI that every known peer is gone, otherwise the chip
            // list stays stale after the server is stopped.
            for device in discovery.snapshot() {
                let _ = self.events.send(CoreEvent::DeviceLost {
                    fingerprint: device.info.fingerprint,
                });
            }
            discovery.stop();
        }
        let server = self.server.lock().await.take();
        if let Some(server) = server {
            server.stop().await;
        }
        tracing::info!("core stopped");
        let _ = self.events.send(CoreEvent::ServerStopped);
    }

    pub async fn is_running(&self) -> bool {
        self.server.lock().await.is_some()
    }

    pub async fn status(&self) -> ServerStatus {
        let config = self.config();
        let server = self.server.lock().await;
        ServerStatus {
            running: server.is_some(),
            port: server.as_ref().map(|s| s.addr.port()).unwrap_or(config.port),
            root: config.shared_root.display().to_string(),
            writable: config.allow_writes,
            alias: config.alias.clone(),
            fingerprint: self.identity.fingerprint.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub async fn devices(&self) -> Vec<DiscoveredDevice> {
        let discovery = self.discovery.lock().await;
        match discovery.as_ref() {
            Some(discovery) => discovery.snapshot(),
            None => Vec::new(),
        }
    }

    /// Change the alias; peers pick it up on the next heartbeat.
    pub async fn set_alias(&self, alias: String) -> Result<(), CoreError> {
        {
            let mut config = self.config.write().unwrap();
            config.alias = alias;
            save_json(&self.dir.join(CONFIG_FILE), &*config)?;
        }
        // Restart so the new alias is announced immediately.
        if self.is_running().await {
            self.stop().await;
            self.start().await?;
        }
        Ok(())
    }

    /// Rebuild the exposed root (and optionally toggle writes).
    pub async fn set_share(
        &self,
        root: PathBuf,
        allow_writes: bool,
    ) -> Result<(), CoreError> {
        {
            let mut config = self.config.write().unwrap();
            config.shared_root = root;
            config.allow_writes = allow_writes;
            save_json(&self.dir.join(CONFIG_FILE), &*config)?;
        }
        let config = self.config();
        let vfs = build_vfs(&config)?;
        *self.vfs.write().unwrap() = vfs;
        if self.is_running().await {
            self.stop().await;
            self.start().await?;
        }
        Ok(())
    }

    pub async fn browse_local(
        &self,
        path: &str,
        offset: u64,
        limit: u32,
    ) -> Result<BrowseResponse, CoreError> {
        let vfs = self.vfs.read().unwrap().clone();
        Ok(vfs.browse(path, offset, limit).await?)
    }

    pub async fn browse_peer(
        &self,
        fingerprint: &str,
        path: &str,
        offset: u64,
        limit: u32,
    ) -> Result<BrowseResponse, CoreError> {
        let client = self.client_for(fingerprint).await?;
        Ok(client.browse(path, offset, limit).await?)
    }

    pub async fn stat_peer(
        &self,
        fingerprint: &str,
        path: &str,
    ) -> Result<FileEntry, CoreError> {
        let client = self.client_for(fingerprint).await?;
        Ok(client.metadata(path).await?)
    }

    // ----- filesystem mutations -------------------------------------------
    //
    // The local panel always writes into its own shared folder; the
    // `allow_writes` switch only governs what peers may do (see `server_vfs`).

    /// Create a local directory (its parent must exist).
    pub async fn make_dir_local(&self, path: &str) -> Result<(), CoreError> {
        let vfs = self.vfs.read().unwrap().clone();
        Ok(vfs.create_dir(path).await?)
    }

    /// Rename or move an entry inside the local shared folder.
    pub async fn rename_local(&self, from: &str, to: &str) -> Result<(), CoreError> {
        let vfs = self.vfs.read().unwrap().clone();
        Ok(vfs.rename(from, to).await?)
    }

    /// Delete a local file, or an empty directory.
    pub async fn delete_local(&self, path: &str) -> Result<(), CoreError> {
        let vfs = self.vfs.read().unwrap().clone();
        Ok(vfs.remove(path).await?)
    }

    /// Ask a peer to create a directory. Fails with the peer's 403 when its
    /// shared folder is read-only.
    pub async fn make_dir_peer(
        &self,
        fingerprint: &str,
        path: &str,
    ) -> Result<(), CoreError> {
        let client = self.client_for(fingerprint).await?;
        Ok(client.create_dir(path).await?)
    }

    /// Rename or move an entry on a peer.
    pub async fn rename_peer(
        &self,
        fingerprint: &str,
        from: &str,
        to: &str,
    ) -> Result<(), CoreError> {
        let client = self.client_for(fingerprint).await?;
        Ok(client.rename(from, to).await?)
    }

    /// Delete a file or an empty directory on a peer.
    pub async fn delete_peer(&self, fingerprint: &str, path: &str) -> Result<(), CoreError> {
        let client = self.client_for(fingerprint).await?;
        Ok(client.delete(path).await?)
    }

    /// Copy a remote file or directory into `dest_dir`, a virtual path of the
    /// local VFS (normally the folder the local panel is showing). Directories
    /// are copied recursively; existing names are never overwritten. Returns
    /// the virtual path the copy landed on.
    pub async fn download(
        &self,
        fingerprint: &str,
        remote_path: &str,
        dest_dir: &str,
    ) -> Result<String, CoreError> {
        self.download_with(
            Uuid::new_v4().to_string(),
            fingerprint,
            remote_path,
            dest_dir,
            None,
        )
        .await
    }

    /// [`Core::download`] with a caller-chosen transfer id (so a shell can
    /// match progress events to its own queue entries) and an optional
    /// [`Cancel`] flag. On failure or cancellation a half-written file is
    /// removed; files already copied from a folder stay.
    pub async fn download_with(
        &self,
        id: String,
        fingerprint: &str,
        remote_path: &str,
        dest_dir: &str,
        cancel: Option<Cancel>,
    ) -> Result<String, CoreError> {
        let progress = self.progress_fn(
            id.clone(),
            Direction::Download,
            remote_path.to_string(),
        );

        // Every failure, including ones before the first byte is sent, must
        // reach the UI: otherwise the only trace is a toast that disappears.
        match self
            .download_inner(fingerprint, remote_path, dest_dir, Some(progress), cancel.as_ref())
            .await
        {
            Ok(dest) => {
                let _ = self.events.send(CoreEvent::TransferDone {
                    id,
                    direction: Direction::Download,
                    path: dest.clone(),
                });
                Ok(dest)
            }
            Err(err) if err.is_cancelled() => {
                let _ = self.events.send(CoreEvent::TransferCancelled {
                    id,
                    direction: Direction::Download,
                    path: remote_path.to_string(),
                });
                Err(err)
            }
            Err(err) => {
                let _ = self.events.send(CoreEvent::TransferFailed {
                    id,
                    direction: Direction::Download,
                    path: remote_path.to_string(),
                    error: err.to_string(),
                });
                Err(err)
            }
        }
    }

    async fn download_inner(
        &self,
        fingerprint: &str,
        remote_path: &str,
        dest_dir: &str,
        progress: Option<ProgressFn>,
        cancel: Option<&Cancel>,
    ) -> Result<String, CoreError> {
        if cancel.is_some_and(Cancel::is_cancelled) {
            return Err(ClientError::Cancelled.into());
        }
        let client = self.client_for(fingerprint).await?;
        let entry = client.metadata(remote_path).await?;

        let vfs = self.vfs.read().unwrap().clone();
        let dest_dir = normalize_virtual_path(dest_dir)?;

        if entry.kind == EntryKind::Directory {
            let name = local_file_name(&entry.name);
            let dest = unique_virtual_path(vfs.as_ref(), &dest_dir, &name).await?;
            vfs.create_dir(&dest).await?;
            download_tree(&client, vfs.as_ref(), fingerprint, remote_path, &dest, progress, cancel)
                .await?;
            return Ok(dest);
        }

        download_one_file(&client, vfs.as_ref(), fingerprint, &entry, &dest_dir, progress, cancel)
            .await
    }

    /// Upload a file or directory from the local VFS into a directory on the
    /// peer. Directories are copied recursively; the top-level folder gets a
    /// unique name if one already exists on the peer.
    pub async fn upload(
        &self,
        fingerprint: &str,
        local_path: &str,
        remote_dir: &str,
    ) -> Result<String, CoreError> {
        self.upload_with(
            Uuid::new_v4().to_string(),
            fingerprint,
            local_path,
            remote_dir,
            None,
        )
        .await
    }

    /// [`Core::upload`] with a caller-chosen transfer id and an optional
    /// [`Cancel`] flag.
    pub async fn upload_with(
        &self,
        id: String,
        fingerprint: &str,
        local_path: &str,
        remote_dir: &str,
        cancel: Option<Cancel>,
    ) -> Result<String, CoreError> {
        // Until the target path is known, the local path names the transfer;
        // for an upload the file name is the same on both sides.
        let progress = self.progress_fn(id.clone(), Direction::Upload, local_path.to_string());

        match self
            .upload_inner(fingerprint, local_path, remote_dir, Some(progress), cancel.as_ref())
            .await
        {
            Ok(remote_path) => {
                let _ = self.events.send(CoreEvent::TransferDone {
                    id,
                    direction: Direction::Upload,
                    path: remote_path.clone(),
                });
                Ok(remote_path)
            }
            Err(err) if err.is_cancelled() => {
                let _ = self.events.send(CoreEvent::TransferCancelled {
                    id,
                    direction: Direction::Upload,
                    path: local_path.to_string(),
                });
                Err(err)
            }
            Err(err) => {
                let _ = self.events.send(CoreEvent::TransferFailed {
                    id,
                    direction: Direction::Upload,
                    path: local_path.to_string(),
                    error: err.to_string(),
                });
                Err(err)
            }
        }
    }

    async fn upload_inner(
        &self,
        fingerprint: &str,
        local_path: &str,
        remote_dir: &str,
        progress: Option<ProgressFn>,
        cancel: Option<&Cancel>,
    ) -> Result<String, CoreError> {
        if cancel.is_some_and(Cancel::is_cancelled) {
            return Err(ClientError::Cancelled.into());
        }
        let client = self.client_for(fingerprint).await?;
        let vfs = self.vfs.read().unwrap().clone();
        let entry = vfs.metadata(local_path).await?;
        let remote_dir = normalize_virtual_path(remote_dir)?;
        let name = remote_file_name(&entry.name);

        if entry.kind == EntryKind::Directory {
            let dest = unique_remote_path(&client, &remote_dir, &name).await?;
            client.create_dir(&dest).await?;
            upload_tree(&client, vfs.as_ref(), local_path, &dest, progress, cancel).await?;
            return Ok(dest);
        }

        // Single file: upload into a resumable staging part on the peer, then
        // move it into place under a unique final name.
        ensure_remote_parts_dir(&client).await?;
        let part = upload_part_path(
            &self.identity.fingerprint,
            local_path,
            entry.size,
            entry.modified,
            &remote_dir,
            &name,
        );
        let have = match client.metadata(&part).await {
            Ok(found) => found.size,
            Err(ClientError::Api { status, .. }) if status.as_u16() == 404 => 0,
            Err(err) => return Err(err.into()),
        };
        let complete_part = have > 0 && have == entry.size;
        if !complete_part {
            let start = if have > 0 && have < entry.size { have } else { 0 };
            let mut reader = vfs.open_read(local_path).await?;
            if start > 0 {
                reader.seek(std::io::SeekFrom::Start(start)).await?;
            }
            let cancel = cancel.cloned().unwrap_or_default();
            client
                .upload_reader_cancellable_from(reader, entry.size, &part, start, progress, &cancel)
                .await?;
        }
        let dest = unique_remote_path(&client, &remote_dir, &name).await?;
        client.rename(&part, &dest).await?;
        Ok(dest)
    }

    /// Pick a client for `fingerprint`. Multi-homed peers advertise one
    /// address per interface (Wi-Fi, Ethernet, VPN, WSL…) and discovery may
    /// have heard them from an adapter we cannot actually reach — a virtual
    /// bridge refuses same-host traffic, a VPN route is down. So every
    /// address is probed and the first peer that answers wins.
    async fn client_for(&self, fingerprint: &str) -> Result<PeerClient, CoreError> {
        let devices = self.devices().await;
        let device = devices
            .into_iter()
            .find(|device| device.info.fingerprint == fingerprint)
            .ok_or_else(|| CoreError::DeviceNotFound(fingerprint.to_string()))?;
        let mut last_error: Option<ClientError> = None;
        for address in &device.addresses {
            let client = PeerClient::new(*address, device.info.port);
            match tokio::time::timeout(CLIENT_PROBE_TIMEOUT, client.info()).await {
                Ok(Ok(_)) => return Ok(client),
                Ok(Err(err)) => last_error = Some(err),
                Err(_) => {
                    tracing::debug!(%address, port = device.info.port, "peer address timed out, trying the next one");
                }
            }
        }
        match last_error {
            Some(err) => Err(err.into()),
            None => Err(CoreError::DeviceNotFound(fingerprint.to_string())),
        }
    }

    fn progress_fn(
        &self,
        id: String,
        direction: Direction,
        path: String,
    ) -> ProgressFn {
        let events = self.events.clone();
        let last = Arc::new(AtomicU64::new(0));
        Arc::new(move |done: u64, total: u64| {
            let previous = last.load(Ordering::Relaxed);
            if done < total && done.saturating_sub(previous) < PROGRESS_STEP_BYTES {
                return;
            }
            last.store(done, Ordering::Relaxed);
            let _ = events.send(CoreEvent::TransferProgress {
                id: id.clone(),
                direction,
                path: path.clone(),
                done,
                total,
            });
        })
    }

    /// VFS handed to the peer server: read-only when writes are disabled,
    /// while the local panel keeps a writable backend.
    fn server_vfs(&self) -> Arc<dyn Vfs> {
        let vfs = self.vfs.read().unwrap().clone();
        if self.config.read().unwrap().allow_writes {
            vfs
        } else {
            Arc::new(ReadOnlyVfs::new(vfs))
        }
    }
}

fn build_vfs(config: &Config) -> Result<Arc<dyn Vfs>, CoreError> {
    // The desktop panel always writes into the shared folder; the
    // `allow_writes` switch only governs peers, via `ReadOnlyVfs` above.
    Ok(Arc::new(LocalVfs::new(&config.shared_root)?))
}

fn load_or_create_identity(dir: &Path) -> Result<Identity, CoreError> {
    let path = dir.join(IDENTITY_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(identity) = serde_json::from_str::<Identity>(&text) {
            return Ok(identity);
        }
        tracing::warn!(path = %path.display(), "identity file is corrupted, regenerating");
    }

    let identity = Identity {
        fingerprint: Uuid::new_v4().simple().to_string(),
        device_model: Some(format!(
            "{} / {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )),
        device_type: DeviceType::Desktop,
    };
    save_json(&path, &identity)?;
    Ok(identity)
}

fn load_config(dir: &Path) -> Option<Config> {
    let path = dir.join(CONFIG_FILE);
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<(), CoreError> {
    let text = serde_json::to_string_pretty(value)?;
    std::fs::write(path, text)?;
    Ok(())
}

fn default_alias() -> String {
    gethostname::gethostname()
        .to_string_lossy()
        .trim()
        .to_string()
}

fn default_share_root() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir())
}

/// A peer-supplied name reduced to something the local platform can store:
/// one segment, no separators, no characters the virtual path layer rejects.
fn local_file_name(remote_name: &str) -> String {
    let name = file_name_of(remote_name);
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == ':' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    match cleaned.as_str() {
        "" | "." | ".." => "download".to_string(),
        _ => cleaned,
    }
}

/// A local name reduced to something a peer's virtual path layer accepts.
/// Windows forbids `:` and `\` in file names, Unix does not — uploads must not
/// fail on such names when the peer is another OS.
fn remote_file_name(local_name: &str) -> String {
    let name = file_name_of(local_name);
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == ':' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    match cleaned.as_str() {
        "" | "." | ".." => "file".to_string(),
        _ => cleaned,
    }
}

/// Every entry of a remote directory, following the peer's pagination.
async fn remote_entries(client: &PeerClient, path: &str) -> Result<Vec<FileEntry>, CoreError> {
    let mut entries = Vec::new();
    let mut offset = 0u64;
    loop {
        let page = client.browse(path, offset, DEFAULT_PAGE_SIZE).await?;
        let count = page.entries.len() as u64;
        entries.extend(page.entries);
        offset += count;
        if count == 0 || offset >= page.total {
            break;
        }
    }
    Ok(entries)
}

/// Every entry of a local directory, following the backend's pagination.
async fn local_entries(vfs: &dyn Vfs, path: &str) -> Result<Vec<FileEntry>, CoreError> {
    let mut entries = Vec::new();
    let mut offset = 0u64;
    loop {
        let page = vfs.browse(path, offset, DEFAULT_PAGE_SIZE).await?;
        let count = page.entries.len() as u64;
        entries.extend(page.entries);
        offset += count;
        if count == 0 || offset >= page.total {
            break;
        }
    }
    Ok(entries)
}

/// Root-level folder inside a shared root holding resumable transfer parts.
/// `LocalVfs` hides every `.filink-*` name from listings and peers.
const PARTS_DIR: &str = "/.filink-parts";
const PARTS_PREFIX: &str = "/.filink-parts/";

/// Stable 64-bit FNV-1a over a list of strings (with a separator so
/// `["ab", "c"]` and `["a", "bc"]` differ). Used only for staging file names.
fn fnv1a64(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Where an interrupted download of `remote_path` into `dest_dir` keeps its
/// bytes. The remote size and modification time are part of the name, so a
/// file that changed on the peer never resumes from stale bytes.
fn download_part_path(
    fingerprint: &str,
    remote_path: &str,
    dest_dir: &str,
    size: u64,
    modified: Option<u64>,
) -> String {
    let size = size.to_string();
    let modified = modified.map(|m| m.to_string()).unwrap_or_default();
    let hash = fnv1a64(&["dl", fingerprint, remote_path, dest_dir, &size, &modified]);
    format!("{PARTS_PREFIX}dl-{hash:016x}.part")
}

/// Where an interrupted upload of a local file keeps its bytes on the peer.
/// The sender's identity, local path, size and mtime make the name unique to
/// this file and this version of it.
fn upload_part_path(
    own_fingerprint: &str,
    local_path: &str,
    size: u64,
    modified: Option<u64>,
    remote_dir: &str,
    name: &str,
) -> String {
    let size = size.to_string();
    let modified = modified.map(|m| m.to_string()).unwrap_or_default();
    let hash = fnv1a64(&["up", own_fingerprint, local_path, &size, &modified, remote_dir, name]);
    format!("{PARTS_PREFIX}up-{hash:016x}.part")
}

async fn ensure_local_parts_dir(vfs: &dyn Vfs) -> Result<(), CoreError> {
    match vfs.create_dir(PARTS_DIR).await {
        Ok(()) | Err(VfsError::AlreadyExists) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

async fn ensure_remote_parts_dir(client: &PeerClient) -> Result<(), CoreError> {
    match client.create_dir(PARTS_DIR).await {
        Ok(()) => Ok(()),
        // 409: the staging folder already exists on the peer.
        Err(ClientError::Api { status, .. }) if status.as_u16() == 409 => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Download one remote file into `dest_dir` through its staging part. Bytes
/// left by an earlier attempt are kept: the tail is fetched with a `Range`
/// request and appended, then the complete part is moved to its final name.
/// A peer that ignores `Range` simply makes the download start over.
async fn download_one_file(
    client: &PeerClient,
    vfs: &dyn Vfs,
    fingerprint: &str,
    entry: &FileEntry,
    dest_dir: &str,
    progress: Option<ProgressFn>,
    cancel: Option<&Cancel>,
) -> Result<String, CoreError> {
    ensure_local_parts_dir(vfs).await?;
    let part = download_part_path(fingerprint, &entry.path, dest_dir, entry.size, entry.modified);
    let have = match vfs.metadata(&part).await {
        Ok(found) => found.size,
        Err(VfsError::NotFound) => 0,
        Err(err) => return Err(err.into()),
    };
    let mut start = if have > 0 && have < entry.size { have } else { 0 };
    // A previous attempt may have received every byte but stopped before the
    // final move; `have == entry.size` skips the network entirely.
    let complete = have > 0 && have == entry.size;
    if !complete {
        loop {
            if cancel.is_some_and(Cancel::is_cancelled) {
                return Err(ClientError::Cancelled.into());
            }
            let writer = vfs.open_write(&part, start).await?;
            let cancel = cancel.cloned().unwrap_or_default();
            let result = client
                .download_to_range(&entry.path, writer, start, Some(entry.size), progress.clone(), &cancel)
                .await;
            match result {
                Ok(_) => break,
                Err(ClientError::RangeNotSupported) if start > 0 => {
                    // The peer ignored the range: truncate the part and start over.
                    start = 0;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    let name = local_file_name(&entry.name);
    let dest = unique_virtual_path(vfs, dest_dir, &name).await?;
    vfs.rename(&part, &dest).await?;
    Ok(dest)
}

/// Copy the contents of `remote_dir` into the already-created `local_dir`.
/// Never overwrites: colliding names get a ` (n)` suffix. Each file goes
/// through its own staging part, so an interrupted folder copy resumes as well.
async fn download_tree(
    client: &PeerClient,
    vfs: &dyn Vfs,
    fingerprint: &str,
    remote_dir: &str,
    local_dir: &str,
    progress: Option<ProgressFn>,
    cancel: Option<&Cancel>,
) -> Result<(), CoreError> {
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    queue.push_back((remote_dir.to_string(), local_dir.to_string()));
    while let Some((remote_dir, local_dir)) = queue.pop_front() {
        for entry in remote_entries(client, &remote_dir).await? {
            if cancel.is_some_and(Cancel::is_cancelled) {
                return Err(ClientError::Cancelled.into());
            }
            if entry.kind == EntryKind::Directory {
                let name = local_file_name(&entry.name);
                let dest = unique_virtual_path(vfs, &local_dir, &name).await?;
                vfs.create_dir(&dest).await?;
                queue.push_back((entry.path, dest));
                continue;
            }
            download_one_file(client, vfs, fingerprint, &entry, &local_dir, progress.clone(), cancel)
                .await?;
        }
    }
    Ok(())
}

/// Copy the contents of `local_dir` into the already-created `remote_dir`.
async fn upload_tree(
    client: &PeerClient,
    vfs: &dyn Vfs,
    local_dir: &str,
    remote_dir: &str,
    progress: Option<ProgressFn>,
    cancel: Option<&Cancel>,
) -> Result<(), CoreError> {
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    queue.push_back((local_dir.to_string(), remote_dir.to_string()));
    while let Some((local_dir, remote_dir)) = queue.pop_front() {
        for entry in local_entries(vfs, &local_dir).await? {
            if cancel.is_some_and(Cancel::is_cancelled) {
                return Err(ClientError::Cancelled.into());
            }
            let name = remote_file_name(&entry.name);
            if entry.kind == EntryKind::Directory {
                let dest = unique_remote_path(client, &remote_dir, &name).await?;
                client.create_dir(&dest).await?;
                queue.push_back((entry.path, dest));
                continue;
            }
            let reader = vfs.open_read(&entry.path).await?;
            let dest = child_path(&remote_dir, &name);
            match cancel {
                Some(cancel) => {
                    client
                        .upload_reader_cancellable(reader, entry.size, &dest, progress.clone(), cancel)
                        .await?;
                }
                None => {
                    client.upload_reader(reader, entry.size, &dest, progress.clone()).await?;
                }
            }
        }
    }
    Ok(())
}

/// Whether the peer has an entry at `path`. A 404 is a plain "no"; anything
/// else (unreachable peer, 403, …) is a real error and must not be mistaken for
/// a free name.
async fn remote_exists(client: &PeerClient, path: &str) -> Result<bool, CoreError> {
    match client.metadata(path).await {
        Ok(_) => Ok(true),
        Err(ClientError::Api { status, .. }) if status.as_u16() == 404 => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Peer-side twin of [`unique_virtual_path`]: never overwrite a folder or file
/// that already exists on the peer.
async fn unique_remote_path(
    client: &PeerClient,
    dir: &str,
    name: &str,
) -> Result<String, CoreError> {
    let candidate = child_path(dir, name);
    if !remote_exists(client, &candidate).await? {
        return Ok(candidate);
    }

    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (name, None),
    };
    for index in 1..10_000 {
        let file_name = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = child_path(dir, &file_name);
        if !remote_exists(client, &candidate).await? {
            return Ok(candidate);
        }
    }
    Ok(child_path(dir, &format!("{name}.{}", Uuid::new_v4())))
}

/// Never overwrite: `report.pdf` becomes `report (1).pdf`.
async fn unique_virtual_path(
    vfs: &dyn Vfs,
    dir: &str,
    name: &str,
) -> Result<String, CoreError> {
    let candidate = child_path(dir, name);
    match vfs.metadata(&candidate).await {
        Err(VfsError::NotFound) => return Ok(candidate),
        Err(err) => return Err(err.into()),
        Ok(_) => {}
    }

    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (name, None),
    };
    for index in 1..10_000 {
        let file_name = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = child_path(dir, &file_name);
        match vfs.metadata(&candidate).await {
            Err(VfsError::NotFound) => return Ok(candidate),
            Err(err) => return Err(err.into()),
            Ok(_) => continue,
        }
    }
    Ok(child_path(dir, &format!("{name}.{}", Uuid::new_v4())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unique_virtual_path_uses_counter() {
        let dir = std::env::temp_dir().join(format!("filink-core-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let vfs: Arc<dyn Vfs> = Arc::new(LocalVfs::new(&dir).unwrap());

        assert_eq!(
            unique_virtual_path(vfs.as_ref(), "/", "a.txt").await.unwrap(),
            "/a (1).txt"
        );
        assert_eq!(
            unique_virtual_path(vfs.as_ref(), "/", "b.txt").await.unwrap(),
            "/b.txt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_remote_names() {
        assert_eq!(local_file_name("report.pdf"), "report.pdf");
        assert_eq!(local_file_name("/nested/report.pdf"), "report.pdf");
        assert_eq!(local_file_name("a:b\\c.txt"), "a_b_c.txt");
        assert_eq!(local_file_name(".."), "download");
        assert_eq!(local_file_name(""), "download");
    }

    #[test]
    fn creates_core_in_temp_dir() {
        let dir = std::env::temp_dir().join(format!("filink-core-init-{}", Uuid::new_v4()));
        let core = Core::new(&dir).unwrap();
        assert!(!core.identity.fingerprint.is_empty());
        assert!(core.config().shared_root.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn wait_for_peer(core: &Core, alias: &str) -> String {
        for _ in 0..150 {
            if let Some(device) = core
                .devices()
                .await
                .into_iter()
                .find(|device| device.info.alias == alias)
            {
                return device.info.fingerprint;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("peer {alias} was not discovered");
    }

    /// Half a file already sits in the staging part (as after an interrupted
    /// transfer): a plain download/upload fetches only the tail with
    /// `Range`/`offset`, the result equals the full source byte for byte, and
    /// the part is moved into place. The staging folder is never listed.
    #[tokio::test(flavor = "multi_thread")]
    async fn interrupted_transfers_resume_from_the_staging_part() {
        let base = std::env::temp_dir().join(format!("filink-resume-{}", Uuid::new_v4()));
        let a_share = base.join("a-share");
        let b_share = base.join("b-share");
        std::fs::create_dir_all(&a_share).unwrap();
        std::fs::create_dir_all(&b_share).unwrap();

        let a = Core::new(base.join("a")).unwrap();
        let b = Core::new(base.join("b")).unwrap();
        a.set_share(a_share.clone(), true).await.unwrap();
        b.set_share(b_share.clone(), true).await.unwrap();
        a.set_alias("RESUME-A".into()).await.unwrap();
        b.set_alias("RESUME-B".into()).await.unwrap();

        let download_payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(b_share.join("video.bin"), &download_payload).unwrap();
        let upload_payload: Vec<u8> = (0..200_000u32).map(|i| (i % 241) as u8).collect();
        std::fs::write(a_share.join("photo.raw"), &upload_payload).unwrap();

        a.start().await.unwrap();
        b.start().await.unwrap();
        let b_fp = wait_for_peer(&a, "RESUME-B").await;

        // ---- download resume --------------------------------------------
        let remote = a.stat_peer(&b_fp, "/video.bin").await.unwrap();
        let part = download_part_path(&b_fp, "/video.bin", "/", remote.size, remote.modified);
        let part_file = a_share.join(".filink-parts").join(file_name_of(&part));
        std::fs::create_dir_all(part_file.parent().unwrap()).unwrap();
        std::fs::write(&part_file, &download_payload[..123_456]).unwrap();

        let dest = a.download(&b_fp, "/video.bin", "/").await.unwrap();
        assert_eq!(dest, "/video.bin");
        assert_eq!(
            std::fs::read(a_share.join("video.bin")).unwrap(),
            download_payload,
            "the tail must come from the peer via Range, the head from the part"
        );
        assert!(!part_file.exists(), "the part is moved, not copied");

        // The staging folder is hidden from listings.
        let listing = a.browse_local("/", 0, 100).await.unwrap();
        assert!(listing.entries.iter().all(|entry| entry.name != ".filink-parts"));
        assert!(listing.entries.iter().any(|entry| entry.name == "video.bin"));

        // ---- upload resume ------------------------------------------------
        let local = a
            .browse_local("/", 0, 100)
            .await
            .unwrap()
            .entries
            .into_iter()
            .find(|entry| entry.name == "photo.raw")
            .unwrap();
        let peer_part = upload_part_path(
            &a.device_info().fingerprint,
            "/photo.raw",
            local.size,
            local.modified,
            "/",
            "photo.raw",
        );
        let peer_part_file = b_share.join(".filink-parts").join(file_name_of(&peer_part));
        std::fs::create_dir_all(peer_part_file.parent().unwrap()).unwrap();
        std::fs::write(&peer_part_file, &upload_payload[..77_777]).unwrap();

        let remote_dest = a.upload(&b_fp, "/photo.raw", "/").await.unwrap();
        assert_eq!(remote_dest, "/photo.raw");
        assert_eq!(
            std::fs::read(b_share.join("photo.raw")).unwrap(),
            upload_payload,
            "the peer must keep the seeded head and receive only the tail"
        );
        assert!(!peer_part_file.exists(), "the part is renamed into place");
        // Neither side lists the staging folder.
        let peer_listing = a.browse_peer(&b_fp, "/", 0, 100).await.unwrap();
        assert!(peer_listing.entries.iter().all(|entry| entry.name != ".filink-parts"));

        a.stop().await;
        b.stop().await;
        let _ = std::fs::remove_dir_all(&base);
    }
}
