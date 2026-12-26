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
use filink_vfs::{MountSpec, SharedVfs, SystemVfs, Vfs, VfsError};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncSeekExt;
use tokio::sync::{broadcast, Mutex};
use tokio::task::JoinHandle;
use uuid::Uuid;

const CONFIG_FILE: &str = "filink.json";
const LEGACY_CONFIG_FILE: &str = "config.json";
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
    #[error("invalid share configuration: {0}")]
    InvalidShare(String),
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

/// Appearance preference of the local UI. Stored in `config.json` but never
/// announced to peers.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    /// Whether the UI should paint its dark palette for the given OS setting.
    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            ThemePreference::System => system_dark,
            ThemePreference::Light => false,
            ThemePreference::Dark => true,
        }
    }
}

/// Smallest UI scale accepted in `config.json` / [`Core::set_ui_preferences`].
pub const MIN_UI_SCALE: f32 = 0.75;
/// Largest UI scale accepted in `config.json` / [`Core::set_ui_preferences`].
pub const MAX_UI_SCALE: f32 = 2.0;
/// UI scale used when the config has no (or an invalid) value.
pub const DEFAULT_UI_SCALE: f32 = 1.0;

/// Clamp a scale factor into the supported range; non-finite values fall back
/// to 100 %.
pub fn clamp_ui_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(MIN_UI_SCALE, MAX_UI_SCALE)
    } else {
        DEFAULT_UI_SCALE
    }
}

/// Access mode of a shared directory for other devices on the network.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ShareAccess {
    /// Peers may list and download files, but not change anything.
    ReadOnly,
    /// Peers may also upload, rename and delete files.
    #[default]
    ReadWrite,
}

impl ShareAccess {
    pub fn is_writable(self) -> bool {
        matches!(self, ShareAccess::ReadWrite)
    }
}

/// A local directory explicitly exposed to peers, with its access mode.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SharedFolder {
    pub path: PathBuf,
    pub access: ShareAccess,
}

impl SharedFolder {
    pub fn new(path: impl Into<PathBuf>, access: ShareAccess) -> Self {
        Self {
            path: path.into(),
            access,
        }
    }
}

impl Default for SharedFolder {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            access: ShareAccess::ReadWrite,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// Human readable name shown to peers.
    pub alias: String,
    /// Directories exposed to peers (and shown in the local panel), each with
    /// its own read / read-write access mode.
    pub shares: Vec<SharedFolder>,
    /// Preferred TCP/UDP port.
    pub port: u16,
    /// Light/dark/system appearance of the local UI.
    pub theme: ThemePreference,
    /// Interface scale factor (1.0 = 100 %).
    pub ui_scale: f32,
    /// Last directory opened in the host's local panel (virtual path, e.g.
    /// `/C/Users/Paul/Documents` on Windows or `/home/paul` on Unix).
    pub last_local_path: String,
    /// Keep FiLink running in the tray when the window is closed. `false`
    /// (the default) fully quits the app on window close.
    pub close_to_tray: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            alias: String::new(),
            shares: Vec::new(),
            port: DEFAULT_PORT,
            theme: ThemePreference::System,
            ui_scale: DEFAULT_UI_SCALE,
            last_local_path: "/".to_string(),
            close_to_tray: false,
        }
    }
}

/// On-disk config format, including the pre-multi-share `sharedRoot` /
/// `allowWrites` fields so existing installations migrate transparently.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawConfig {
    alias: String,
    shares: Vec<SharedFolder>,
    shared_root: PathBuf,
    allow_writes: Option<bool>,
    port: u16,
    theme: ThemePreference,
    ui_scale: f32,
    last_local_path: String,
    close_to_tray: bool,
}

impl Default for RawConfig {
    fn default() -> Self {
        let defaults = Config::default();
        Self {
            alias: defaults.alias,
            shares: defaults.shares,
            shared_root: PathBuf::new(),
            allow_writes: Some(true),
            port: defaults.port,
            theme: defaults.theme,
            ui_scale: defaults.ui_scale,
            last_local_path: defaults.last_local_path,
            close_to_tray: defaults.close_to_tray,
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
    pub shares: Vec<SharedFolder>,
    pub alias: String,
    pub fingerprint: String,
    pub version: String,
}

/// The application core. Cheap to clone through an `Arc`.
pub struct Core {
    dir: PathBuf,
    identity: Identity,
    config: RwLock<Config>,
    /// Backend for the local panel (every share is editable locally).
    local_vfs: RwLock<Arc<dyn Vfs>>,
    /// Backend served to peers (write access follows each share's mode).
    peer_vfs: RwLock<Arc<dyn Vfs>>,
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
        let mut config = match load_config(&dir) {
            Ok(Some(config)) => config,
            Ok(None) => Config::default(),
            Err(err) => {
                // Keep the unreadable file for inspection instead of silently
                // losing it when the default config is saved below.
                let config_path = dir.join(CONFIG_FILE);
                let backup_path = dir.join(format!("{CONFIG_FILE}.corrupt"));
                let backed_up = std::fs::copy(&config_path, &backup_path).is_ok();
                tracing::warn!(
                    %err,
                    backup = %backup_path.display(),
                    backed_up,
                    "config is corrupted, starting from defaults"
                );
                Config::default()
            }
        };
        if config.alias.trim().is_empty() {
            config.alias = default_alias();
        }
        config.shares.retain(|share| !share.path.as_os_str().is_empty());
        if config.shares.is_empty() {
            config.shares.push(SharedFolder::new(
                default_share_root(&dir),
                ShareAccess::ReadWrite,
            ));
        }
        config.ui_scale = clamp_ui_scale(config.ui_scale);
        #[cfg(target_os = "android")]
        if config.last_local_path == "/"
            && let Some(share) = config.shares.first()
            && let Some(path) = share.path.to_str()
            && path.starts_with('/')
        {
            config.last_local_path = path.replace('\\', "/");
        }
        save_json(&dir.join(CONFIG_FILE), &config)?;

        let (local_vfs, peer_vfs) = build_vfs(&dir, &config)?;
        let (events, _) = broadcast::channel(512);

        Ok(Self {
            dir,
            identity,
            config: RwLock::new(config),
            local_vfs: RwLock::new(local_vfs),
            peer_vfs: RwLock::new(peer_vfs),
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
        let upload = config.shares.iter().any(|share| share.access.is_writable());
        DeviceInfo {
            alias: config.alias.clone(),
            version: PROTOCOL_VERSION.to_string(),
            device_model: self.identity.device_model.clone(),
            device_type: self.identity.device_type,
            fingerprint: self.identity.fingerprint.clone(),
            port: config.port,
            protocol: "http".to_string(),
            capabilities: Capabilities {
                upload,
                ..Capabilities::default()
            },
        }
    }

    /// Start the peer server and multicast discovery.
    pub async fn start(&self) -> Result<(), CoreError> {
        let _guard = self.lifecycle.lock().await;
        self.start_locked().await
    }

    async fn start_locked(&self) -> Result<(), CoreError> {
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
        self.stop_locked().await;
    }

    async fn stop_locked(&self) {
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
            // Send the goodbye packet and let the discovery task finish.
            discovery.shutdown().await;
        }
        let server = self.server.lock().await.take();
        if let Some(server) = server {
            server.stop().await;
        }
        tracing::info!("core stopped");
        let _ = self.events.send(CoreEvent::ServerStopped);
    }

    /// Restart the network stack atomically under the lifecycle lock so two
    /// concurrent settings changes cannot interleave stop/start.
    async fn restart_if_running(&self) -> Result<(), CoreError> {
        let _guard = self.lifecycle.lock().await;
        if self.server.lock().await.is_none() {
            return Ok(());
        }
        self.stop_locked().await;
        self.start_locked().await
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
            shares: config.shares.clone(),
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
            if config.alias == alias {
                return Ok(());
            }
            let mut candidate = config.clone();
            candidate.alias = alias;
            save_json(&self.dir.join(CONFIG_FILE), &candidate)?;
            *config = candidate;
        }
        // Restart so the new alias is announced immediately.
        self.restart_if_running().await
    }

    /// Save local UI appearance preferences (theme and interface scale). This
    /// is persisted in the config file and does not restart the peer server.
    pub fn set_ui_preferences(
        &self,
        theme: ThemePreference,
        ui_scale: f32,
    ) -> Result<(), CoreError> {
        let mut config = self.config.write().unwrap();
        config.theme = theme;
        config.ui_scale = clamp_ui_scale(ui_scale);
        save_json(&self.dir.join(CONFIG_FILE), &*config)?;
        Ok(())
    }

    /// Save whether closing the window hides FiLink to the tray or quits it.
    pub fn set_close_to_tray(&self, close_to_tray: bool) -> Result<(), CoreError> {
        let mut config = self.config.write().unwrap();
        if config.close_to_tray == close_to_tray {
            return Ok(());
        }
        config.close_to_tray = close_to_tray;
        save_json(&self.dir.join(CONFIG_FILE), &*config)?;
        Ok(())
    }

    /// Remember the last directory opened in the local panel. Persisted in the
    /// config file without restarting the network server.
    pub fn set_last_local_path(&self, path: &str) -> Result<(), CoreError> {
        let normalized = normalize_virtual_path(path)?;
        let mut config = self.config.write().unwrap();
        if config.last_local_path == normalized {
            return Ok(());
        }
        config.last_local_path = normalized;
        save_json(&self.dir.join(CONFIG_FILE), &*config)?;
        Ok(())
    }

    /// Replace the list of shared directories with per-directory access modes.
    pub async fn set_shares(&self, shares: Vec<SharedFolder>) -> Result<(), CoreError> {
        let shares: Vec<SharedFolder> = shares
            .into_iter()
            .filter(|share| !share.path.as_os_str().is_empty())
            .collect();
        if shares.is_empty() {
            return Err(CoreError::InvalidShare(
                "at least one directory must be shared".into(),
            ));
        }
        // Build the new backends first: if a directory cannot be opened the
        // saved config and the running VFS must stay untouched.
        let candidate = {
            let config = self.config.read().unwrap();
            let mut candidate = config.clone();
            candidate.shares = shares;
            candidate
        };
        let (local_vfs, peer_vfs) = build_vfs(&self.dir, &candidate)?;
        {
            let mut config = self.config.write().unwrap();
            let mut updated = config.clone();
            updated.shares = candidate.shares.clone();
            save_json(&self.dir.join(CONFIG_FILE), &updated)?;
            *config = updated;
        }
        *self.local_vfs.write().unwrap() = local_vfs;
        *self.peer_vfs.write().unwrap() = peer_vfs;
        self.restart_if_running().await
    }

    /// Convenience wrapper for a single shared directory (kept for callers
    /// that only need one folder).
    pub async fn set_share(
        &self,
        root: PathBuf,
        allow_writes: bool,
    ) -> Result<(), CoreError> {
        let access = if allow_writes {
            ShareAccess::ReadWrite
        } else {
            ShareAccess::ReadOnly
        };
        self.set_shares(vec![SharedFolder::new(root, access)]).await
    }

    pub async fn browse_local(
        &self,
        path: &str,
        offset: u64,
        limit: u32,
    ) -> Result<BrowseResponse, CoreError> {
        let vfs = self.local_vfs.read().unwrap().clone();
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
    // The local panel always writes into its own shared folders; each share's
    // access mode only governs what peers may do (see `peer_vfs`).

    /// Create a local directory (its parent must exist).
    pub async fn make_dir_local(&self, path: &str) -> Result<(), CoreError> {
        let vfs = self.local_vfs.read().unwrap().clone();
        Ok(vfs.create_dir(path).await?)
    }

    /// Rename or move an entry inside the local shared folder.
    pub async fn rename_local(&self, from: &str, to: &str) -> Result<(), CoreError> {
        let vfs = self.local_vfs.read().unwrap().clone();
        Ok(vfs.rename(from, to).await?)
    }

    /// Delete a local file, or an empty directory.
    pub async fn delete_local(&self, path: &str) -> Result<(), CoreError> {
        let vfs = self.local_vfs.read().unwrap().clone();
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
        let client = self.client_for_cancellable(fingerprint, cancel).await?;
        let entry = metadata_cancellable(&client, remote_path, cancel).await?;

        let vfs = self.local_vfs.read().unwrap().clone();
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
        let client = self.client_for_cancellable(fingerprint, cancel).await?;
        let vfs = self.local_vfs.read().unwrap().clone();
        let entry = vfs.metadata(local_path).await?;
        let remote_dir = normalize_virtual_path(remote_dir)?;
        let name = remote_file_name(&entry.name);

        if entry.kind == EntryKind::Directory {
            let dest = unique_remote_path(&client, &remote_dir, &name, cancel).await?;
            client.create_dir(&dest).await?;
            upload_tree(&client, vfs.as_ref(), local_path, &dest, progress, cancel).await?;
            return Ok(dest);
        }

        // Single file: upload into a resumable staging part in the destination
        // folder on the peer, then move it into place under a unique final name.
        let part = upload_part_path(
            &self.identity.fingerprint,
            local_path,
            entry.size,
            entry.modified,
            &remote_dir,
            &name,
        );
        let have = match metadata_cancellable(&client, &part, cancel).await {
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
        let dest = unique_remote_path(&client, &remote_dir, &name, cancel).await?;
        client.rename(&part, &dest).await?;
        Ok(dest)
    }

    /// Pick a client for `fingerprint`. Multi-homed peers advertise one
    /// address per interface (Wi-Fi, Ethernet, VPN, WSL…) and discovery may
    /// have heard them from an adapter we cannot actually reach — a virtual
    /// bridge refuses same-host traffic, a VPN route is down. So every
    /// address is probed and the first peer that answers wins.
    async fn client_for(&self, fingerprint: &str) -> Result<PeerClient, CoreError> {
        self.client_for_cancellable(fingerprint, None).await
    }

    async fn client_for_cancellable(
        &self,
        fingerprint: &str,
        cancel: Option<&Cancel>,
    ) -> Result<PeerClient, CoreError> {
        let devices = self.devices().await;
        let device = devices
            .into_iter()
            .find(|device| device.info.fingerprint == fingerprint)
            .ok_or_else(|| CoreError::DeviceNotFound(fingerprint.to_string()))?;
        let mut last_error: Option<ClientError> = None;
        for address in &device.addresses {
            let client = PeerClient::new(*address, device.info.port);
            let probe = tokio::time::timeout(CLIENT_PROBE_TIMEOUT, client.info());
            let result = match cancel {
                Some(cancel) => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(ClientError::Cancelled.into()),
                    result = probe => result,
                },
                None => probe.await,
            };
            match result {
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

    /// VFS handed to the peer server: every share enforces its read-only /
    /// read-write mode, while the local panel keeps its own writable backend.
    fn server_vfs(&self) -> Arc<dyn Vfs> {
        self.peer_vfs.read().unwrap().clone()
    }
}

fn build_vfs(dir: &Path, config: &Config) -> Result<(Arc<dyn Vfs>, Arc<dyn Vfs>), CoreError> {
    // The host's own panel browses the complete local filesystem; peers only
    // get the explicitly shared directories, each with its access mode.
    let local_vfs = Arc::new(SystemVfs::new(dir.join(".filink-parts")));
    let peer_specs: Vec<MountSpec> = config
        .shares
        .iter()
        .map(|share| MountSpec::new(&share.path, share.access.is_writable()))
        .collect();
    let peer_vfs = Arc::new(SharedVfs::new(&peer_specs)?);
    Ok((local_vfs, peer_vfs))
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

fn load_config(dir: &Path) -> Result<Option<Config>, CoreError> {
    let text = match std::fs::read_to_string(dir.join(CONFIG_FILE)) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Upgrade path from older builds that stored `config.json`.
            match std::fs::read_to_string(dir.join(LEGACY_CONFIG_FILE)) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err.into()),
            }
        }
        Err(err) => return Err(err.into()),
    };
    let raw: RawConfig = serde_json::from_str(&text)?;
    let mut config = Config {
        alias: raw.alias,
        shares: raw.shares,
        port: if raw.port == 0 { DEFAULT_PORT } else { raw.port },
        theme: raw.theme,
        ui_scale: raw.ui_scale,
        last_local_path: if raw.last_local_path.trim().is_empty() {
            "/".to_string()
        } else {
            normalize_virtual_path(&raw.last_local_path).unwrap_or_else(|_| "/".to_string())
        },
        close_to_tray: raw.close_to_tray,
    };
    // Migrate the old single-folder format (`sharedRoot` + `allowWrites`).
    config.shares.retain(|share| !share.path.as_os_str().is_empty());
    if config.shares.is_empty() && !raw.shared_root.as_os_str().is_empty() {
        let access = if raw.allow_writes.unwrap_or(true) {
            ShareAccess::ReadWrite
        } else {
            ShareAccess::ReadOnly
        };
        config
            .shares
            .push(SharedFolder::new(raw.shared_root, access));
    }
    Ok(Some(config))
}

/// Write JSON atomically: a crash mid-write must never leave a truncated
/// config that the next start would mistake for "missing" and overwrite.
fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<(), CoreError> {
    let text = serde_json::to_string_pretty(value)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("filink");
    let tmp = parent.join(format!(".{stem}.{}.tmp", Uuid::new_v4().simple()));
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn default_alias() -> String {
    gethostname::gethostname()
        .to_string_lossy()
        .trim()
        .to_string()
}

fn default_share_root(config_dir: &Path) -> PathBuf {
    #[cfg(target_os = "android")]
    {
        // Android apps cannot share the whole filesystem without extra
        // permissions; keep the default share inside the app's files folder.
        let _ = config_dir;
        if let Some(files) = config_dir.parent().and_then(Path::parent) {
            return files.join("shared");
        }
    }
    #[cfg(not(target_os = "android"))]
    let _ = config_dir;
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

/// `PeerClient::metadata` that wakes up as soon as the transfer is cancelled,
/// even while the peer is slow to answer the control request.
async fn metadata_cancellable(
    client: &PeerClient,
    path: &str,
    cancel: Option<&Cancel>,
) -> Result<FileEntry, ClientError> {
    match cancel {
        Some(cancel) => tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ClientError::Cancelled),
            result = client.metadata(path) => result,
        },
        None => client.metadata(path).await,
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
/// bytes. The part lives in the destination folder itself so the final rename
/// is an atomic metadata-only operation on the same filesystem (never a
/// cross-volume copy, and never an `EXDEV` failure). Every `.filink-*` name
/// is hidden from listings by all VFS backends. The remote size and
/// modification time are part of the name, so a file that changed on the peer
/// never resumes from stale bytes.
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
    child_path(dest_dir, &format!(".filink-dl-{hash:016x}.part"))
}

/// Where an interrupted upload of a local file keeps its bytes on the peer.
/// Like downloads it stages next to the destination, inside the same shared
/// folder, so finalizing the upload is a native rename instead of SharedVfs'
/// cross-share copy. The sender's identity, local path, size and mtime make
/// the name unique to this file and this version of it.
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
    child_path(remote_dir, &format!(".filink-up-{hash:016x}.part"))
}

/// Shared progress for a whole directory transfer. Every file reports its
/// bytes relative to the cumulative tree total, so finishing the first file
/// never looks like 100 % of the folder.
struct TreeProgress {
    progress: Option<ProgressFn>,
    total: u64,
    completed: u64,
}

impl TreeProgress {
    fn new(progress: Option<ProgressFn>, total: u64) -> Self {
        Self {
            progress,
            total,
            completed: 0,
        }
    }

    /// Progress callback for the current file: `(done, total)` is the file's
    /// own scale and is lifted into `(completed + done, tree_total)`.
    fn file_callback(&self) -> Option<ProgressFn> {
        let progress = self.progress.clone()?;
        let base = self.completed;
        let total = self.total;
        Some(Arc::new(move |done: u64, _file_total: u64| {
            let aggregate = base.saturating_add(done).min(total);
            progress(aggregate, total);
        }))
    }

    /// Account for a finished (or skipped) file and emit the new cumulative
    /// value. This also covers files whose bytes were all already staged.
    fn file_finished(&mut self, size: u64) {
        self.completed = self.completed.saturating_add(size).min(self.total);
        if let Some(progress) = &self.progress {
            progress(self.completed, self.total);
        }
    }
}

/// Total size of every file under a remote directory, used to report one
/// cumulative progress bar for a folder copy.
async fn remote_tree_size(client: &PeerClient, root: &str) -> Result<u64, CoreError> {
    let mut total = 0u64;
    let mut queue = VecDeque::new();
    queue.push_back(root.to_string());
    while let Some(dir) = queue.pop_front() {
        for entry in remote_entries(client, &dir).await? {
            if entry.kind == EntryKind::Directory {
                queue.push_back(entry.path);
            } else {
                total = total.saturating_add(entry.size);
            }
        }
    }
    Ok(total)
}

/// Total size of every file under a local directory, used to report one
/// cumulative progress bar for a folder upload.
async fn local_tree_size(vfs: &dyn Vfs, root: &str) -> Result<u64, CoreError> {
    let mut total = 0u64;
    let mut queue = VecDeque::new();
    queue.push_back(root.to_string());
    while let Some(dir) = queue.pop_front() {
        for entry in local_entries(vfs, &dir).await? {
            if entry.kind == EntryKind::Directory {
                queue.push_back(entry.path);
            } else {
                total = total.saturating_add(entry.size);
            }
        }
    }
    Ok(total)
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
    let total = remote_tree_size(client, remote_dir).await?;
    let mut tree_progress = TreeProgress::new(progress, total);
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
            download_one_file(
                client,
                vfs,
                fingerprint,
                &entry,
                &local_dir,
                tree_progress.file_callback(),
                cancel,
            )
            .await?;
            tree_progress.file_finished(entry.size);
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
    let total = local_tree_size(vfs, local_dir).await?;
    let mut tree_progress = TreeProgress::new(progress, total);
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    queue.push_back((local_dir.to_string(), remote_dir.to_string()));
    while let Some((local_dir, remote_dir)) = queue.pop_front() {
        for entry in local_entries(vfs, &local_dir).await? {
            if cancel.is_some_and(Cancel::is_cancelled) {
                return Err(ClientError::Cancelled.into());
            }
            let name = remote_file_name(&entry.name);
            if entry.kind == EntryKind::Directory {
                let dest = unique_remote_path(client, &remote_dir, &name, cancel).await?;
                client.create_dir(&dest).await?;
                queue.push_back((entry.path, dest));
                continue;
            }
            let reader = vfs.open_read(&entry.path).await?;
            let dest = child_path(&remote_dir, &name);
            let file_progress = tree_progress.file_callback();
            match cancel {
                Some(cancel) => {
                    client
                        .upload_reader_cancellable(reader, entry.size, &dest, file_progress, cancel)
                        .await?;
                }
                None => {
                    client.upload_reader(reader, entry.size, &dest, file_progress).await?;
                }
            }
            tree_progress.file_finished(entry.size);
        }
    }
    Ok(())
}

/// Whether the peer has an entry at `path`. A 404 is a plain "no"; anything
/// else (unreachable peer, 403, …) is a real error and must not be mistaken for
/// a free name.
async fn remote_exists(
    client: &PeerClient,
    path: &str,
    cancel: Option<&Cancel>,
) -> Result<bool, CoreError> {
    match metadata_cancellable(client, path, cancel).await {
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
    cancel: Option<&Cancel>,
) -> Result<String, CoreError> {
    let candidate = child_path(dir, name);
    if !remote_exists(client, &candidate, cancel).await? {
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
        if !remote_exists(client, &candidate, cancel).await? {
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
    use filink_vfs::{LocalVfs, SystemVfs};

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
        let shares = core.config().shares;
        assert_eq!(shares.len(), 1);
        assert!(shares[0].path.exists());
        assert_eq!(shares[0].access, ShareAccess::ReadWrite);
        assert_eq!(core.config().theme, ThemePreference::System);
        assert_eq!(core.config().ui_scale, DEFAULT_UI_SCALE);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_preferences_are_clamped_and_persisted() {
        let dir = std::env::temp_dir().join(format!("filink-core-ui-{}", Uuid::new_v4()));
        {
            let core = Core::new(&dir).unwrap();
            core.set_ui_preferences(ThemePreference::Dark, 1.25).unwrap();
            assert_eq!(core.config().theme, ThemePreference::Dark);
            assert_eq!(core.config().ui_scale, 1.25);

            core.set_ui_preferences(ThemePreference::Light, 99.0).unwrap();
            assert_eq!(core.config().ui_scale, MAX_UI_SCALE);
            core.set_ui_preferences(ThemePreference::Light, f32::NAN).unwrap();
            assert_eq!(core.config().ui_scale, DEFAULT_UI_SCALE);
            assert!(!core.config().close_to_tray);
            core.set_close_to_tray(true).unwrap();
            assert!(core.config().close_to_tray);
        }
        let reopened = Core::new(&dir).unwrap();
        assert_eq!(reopened.config().theme, ThemePreference::Light);
        assert_eq!(reopened.config().ui_scale, DEFAULT_UI_SCALE);
        assert!(reopened.config().close_to_tray);
        reopened.set_close_to_tray(false).unwrap();
        let reopened = Core::new(&dir).unwrap();
        assert!(!reopened.config().close_to_tray);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_config_is_backed_up_before_defaults_replace_it() {
        let dir = std::env::temp_dir().join(format!("filink-core-corrupt-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let broken = "{\"alias\":\"Broken\", \"shares\": [";
        std::fs::write(dir.join(CONFIG_FILE), broken).unwrap();

        let core = Core::new(&dir).unwrap();
        assert_eq!(core.config().shares.len(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join(format!("{CONFIG_FILE}.corrupt"))).unwrap(),
            broken,
            "the unreadable config must be kept for inspection"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_set_shares_leaves_config_untouched() {
        let dir = std::env::temp_dir().join(format!("filink-core-badshare-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let core = Core::new(&dir).unwrap();
        let before = std::fs::read_to_string(dir.join(CONFIG_FILE)).unwrap();
        let shares_before = core.config().shares;

        // A regular file cannot be used as a shared directory.
        let not_a_dir = dir.join("file-not-dir");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let err = core
            .set_shares(vec![SharedFolder::new(&not_a_dir, ShareAccess::ReadWrite)])
            .await
            .expect_err("sharing a file must fail");
        assert!(matches!(err, CoreError::Io(_) | CoreError::Vfs(_)), "unexpected error: {err}");
        assert_eq!(core.config().shares, shares_before);
        assert_eq!(std::fs::read_to_string(dir.join(CONFIG_FILE)).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capabilities_reflect_writable_shares() {
        let dir = std::env::temp_dir().join(format!("filink-core-caps-{}", Uuid::new_v4()));
        let share = dir.join("share");
        std::fs::create_dir_all(&share).unwrap();
        let core = Core::new(dir.join("config")).unwrap();
        assert!(core.device_info().capabilities.upload);
        core.set_share(share.clone(), false).await.unwrap();
        assert!(!core.device_info().capabilities.upload);
        core.set_share(share, true).await.unwrap();
        assert!(core.device_info().capabilities.upload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_preference_resolves_against_the_system() {
        assert!(ThemePreference::System.is_dark(true));
        assert!(!ThemePreference::System.is_dark(false));
        assert!(ThemePreference::Dark.is_dark(false));
        assert!(!ThemePreference::Light.is_dark(true));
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
        let a_share_v = SystemVfs::virtual_path(&a_share).unwrap();
        let remote = a.stat_peer(&b_fp, "/video.bin").await.unwrap();
        let part = download_part_path(
            &b_fp,
            "/video.bin",
            &a_share_v,
            remote.size,
            remote.modified,
        );
        let part_file = a_share.join(file_name_of(&part));
        std::fs::write(&part_file, &download_payload[..123_456]).unwrap();

        // The in-progress part lives next to its destination (same filesystem,
        // so the final rename is instant) and is hidden from listings.
        let during = a.browse_local(&a_share_v, 0, 100).await.unwrap();
        assert!(during.entries.iter().all(|entry| !entry.name.starts_with(".filink-")));

        let dest = a.download(&b_fp, "/video.bin", &a_share_v).await.unwrap();
        assert_eq!(dest, format!("{a_share_v}/video.bin"));
        assert_eq!(
            std::fs::read(a_share.join("video.bin")).unwrap(),
            download_payload,
            "the tail must come from the peer via Range, the head from the part"
        );
        assert!(!part_file.exists(), "the part is moved, not copied");

        // The staging file is hidden from listings.
        let listing = a.browse_local(&a_share_v, 0, 100).await.unwrap();
        assert!(listing.entries.iter().all(|entry| !entry.name.starts_with(".filink-")));
        assert!(listing.entries.iter().any(|entry| entry.name == "video.bin"));

        // ---- upload resume ------------------------------------------------
        let local = a
            .browse_local(&a_share_v, 0, 100)
            .await
            .unwrap()
            .entries
            .into_iter()
            .find(|entry| entry.name == "photo.raw")
            .unwrap();
        let local_photo = format!("{a_share_v}/photo.raw");
        let peer_part = upload_part_path(
            &a.device_info().fingerprint,
            &local_photo,
            local.size,
            local.modified,
            "/",
            "photo.raw",
        );
        let peer_part_file = b_share.join(file_name_of(&peer_part));
        std::fs::write(&peer_part_file, &upload_payload[..77_777]).unwrap();

        let remote_dest = a.upload(&b_fp, &local_photo, "/").await.unwrap();
        assert_eq!(remote_dest, "/photo.raw");
        assert_eq!(
            std::fs::read(b_share.join("photo.raw")).unwrap(),
            upload_payload,
            "the peer must keep the seeded head and receive only the tail"
        );
        assert!(!peer_part_file.exists(), "the part is renamed into place");
        // The peer never lists hidden staging files.
        let peer_listing = a.browse_peer(&b_fp, "/", 0, 100).await.unwrap();
        assert!(peer_listing.entries.iter().all(|entry| !entry.name.starts_with(".filink-")));

        a.stop().await;
        b.stop().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    /// With several shared folders an upload stages next to its destination
    /// inside the target share, not in the first writable share. Finalizing is
    /// then a same-mount rename instead of SharedVfs copying the whole file
    /// between shares (the slow path after 0.18.0), and interrupted uploads
    /// still resume from that destination-local part.
    #[tokio::test(flavor = "multi_thread")]
    async fn multi_share_upload_stages_inside_destination_share() {
        let base = std::env::temp_dir().join(format!("filink-multi-stage-{}", Uuid::new_v4()));
        let docs = base.join("Docs");
        let videos = base.join("Videos");
        let a_share = base.join("a-share");
        for dir in [&docs, &videos, &a_share] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let payload: Vec<u8> = (0..250_000u32).map(|i| (i % 239) as u8).collect();
        std::fs::write(a_share.join("clip.bin"), &payload).unwrap();

        let a = Core::new(base.join("a")).unwrap();
        let b = Core::new(base.join("b")).unwrap();
        a.set_share(a_share.clone(), true).await.unwrap();
        b.set_shares(vec![
            SharedFolder::new(&docs, ShareAccess::ReadWrite),
            SharedFolder::new(&videos, ShareAccess::ReadWrite),
        ])
        .await
        .unwrap();
        a.set_alias("STAGE-A".into()).await.unwrap();
        b.set_alias("STAGE-B".into()).await.unwrap();

        a.start().await.unwrap();
        b.start().await.unwrap();
        let b_fp = wait_for_peer(&a, "STAGE-B").await;

        let a_share_v = SystemVfs::virtual_path(&a_share).unwrap();
        let local_photo = format!("{a_share_v}/clip.bin");
        let local = a
            .browse_local(&a_share_v, 0, 100)
            .await
            .unwrap()
            .entries
            .into_iter()
            .find(|entry| entry.name == "clip.bin")
            .unwrap();

        let part = upload_part_path(
            &a.device_info().fingerprint,
            &local_photo,
            local.size,
            local.modified,
            "/Videos",
            "clip.bin",
        );
        // The part is resolved against the destination share, so it lands
        // inside /Videos rather than in the first share or a root staging dir.
        assert!(part.starts_with("/Videos/.filink-up-"), "unexpected part path: {part}");
        let peer_part_file = videos.join(file_name_of(&part));
        std::fs::write(&peer_part_file, &payload[..50_000]).unwrap();
        // While a part is in flight it stays hidden from peer listings.
        let listing = a.browse_peer(&b_fp, "/Videos", 0, 100).await.unwrap();
        assert!(listing.entries.iter().all(|entry| !entry.name.starts_with(".filink-")));

        let remote_dest = a.upload(&b_fp, &local_photo, "/Videos").await.unwrap();
        assert_eq!(remote_dest, "/Videos/clip.bin");
        assert_eq!(std::fs::read(videos.join("clip.bin")).unwrap(), payload);
        assert!(
            !docs.join(".filink-parts").exists(),
            "upload must not touch the first share's staging area"
        );
        assert!(!videos.join(file_name_of(&part)).exists());

        a.stop().await;
        b.stop().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn migrates_legacy_single_share_config() {
        let dir = std::env::temp_dir().join(format!("filink-core-legacy-{}", Uuid::new_v4()));
        let share = dir.join("legacy-share");
        std::fs::create_dir_all(&dir).unwrap();
        let raw = serde_json::json!({
            "alias": "Legacy-PC",
            "sharedRoot": share,
            "allowWrites": false,
        });
        // Old builds kept the settings in `config.json`.
        std::fs::write(dir.join(LEGACY_CONFIG_FILE), raw.to_string()).unwrap();

        let core = Core::new(&dir).unwrap();
        let config = core.config();
        assert_eq!(config.alias, "Legacy-PC");
        assert_eq!(config.shares.len(), 1);
        assert_eq!(config.shares[0].path, share);
        assert_eq!(config.shares[0].access, ShareAccess::ReadOnly);
        // The migrated config is saved under the new name in the config dir.
        let migrated = dir.join(CONFIG_FILE);
        assert!(migrated.exists(), "filink.json should be created");
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&migrated).unwrap()).unwrap();
        assert_eq!(saved["shares"][0]["access"], "readOnly");
        assert_eq!(saved["lastLocalPath"], "/");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remembers_last_local_path_in_filink_json() {
        let dir = std::env::temp_dir().join(format!("filink-core-lastdir-{}", Uuid::new_v4()));
        {
            let core = Core::new(&dir).unwrap();
            core.set_last_local_path("/C/Users/Paul/Documents").unwrap();
            assert_eq!(core.config().last_local_path, "/C/Users/Paul/Documents");
            let saved: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(dir.join(CONFIG_FILE)).unwrap(),
            )
            .unwrap();
            assert_eq!(saved["lastLocalPath"], "/C/Users/Paul/Documents");
            assert!(saved["shares"].is_array());
        }
        let reopened = Core::new(&dir).unwrap();
        assert_eq!(reopened.config().last_local_path, "/C/Users/Paul/Documents");
        assert!(reopened.set_last_local_path("/../bad").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A peer sees only the configured top-level directories (and never an
    /// unshared sibling), with write access enforced per directory.
    #[tokio::test(flavor = "multi_thread")]
    async fn peer_sees_only_allowed_directories_with_per_share_access() {
        let base = std::env::temp_dir().join(format!("filink-multi-{}", Uuid::new_v4()));
        let docs = base.join("Docs");
        let uploads = base.join("Uploads");
        let secret = base.join("Secret");
        let b_share = base.join("b-share");
        for dir in [&docs, &uploads, &secret, &b_share] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(docs.join("read.txt"), b"read only").unwrap();
        std::fs::write(secret.join("hidden.txt"), b"top secret").unwrap();
        std::fs::write(b_share.join("from-b.txt"), b"from b").unwrap();

        let a = Core::new(base.join("a")).unwrap();
        let b = Core::new(base.join("b")).unwrap();
        a.set_shares(vec![
            SharedFolder::new(&docs, ShareAccess::ReadOnly),
            SharedFolder::new(&uploads, ShareAccess::ReadWrite),
        ])
        .await
        .unwrap();
        b.set_share(b_share.clone(), true).await.unwrap();
        a.set_alias("MULTI-A".into()).await.unwrap();
        b.set_alias("MULTI-B".into()).await.unwrap();

        // The host's own panel browses the whole PC tree, including directories
        // that are not shared with peers.
        let secret_v = SystemVfs::virtual_path(&secret).unwrap();
        let local_secret = a.browse_local(&secret_v, 0, 100).await.unwrap();
        assert!(local_secret.entries.iter().any(|e| e.name == "hidden.txt"));
        let uploads_v = SystemVfs::virtual_path(&uploads).unwrap();
        assert!(a.browse_local(&uploads_v, 0, 100).await.unwrap().entries.is_empty());

        a.start().await.unwrap();
        b.start().await.unwrap();
        let a_fp = wait_for_peer(&b, "MULTI-A").await;

        let root = b.browse_peer(&a_fp, "/", 0, 100).await.unwrap();
        let names: Vec<&str> = root.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Docs", "Uploads"]);
        let docs_entry = root.entries.iter().find(|e| e.name == "Docs").unwrap();
        assert!(docs_entry.readonly, "read-only share must be flagged");
        let uploads_entry = root.entries.iter().find(|e| e.name == "Uploads").unwrap();
        assert!(!uploads_entry.readonly);

        // The unshared sibling directory is not reachable at all.
        assert!(b.browse_peer(&a_fp, "/Secret", 0, 100).await.is_err());
        assert!(b.stat_peer(&a_fp, "/Secret/hidden.txt").await.is_err());

        // Reading from the read-only directory works.
        let b_share_v = SystemVfs::virtual_path(&b_share).unwrap();
        let listing = b.browse_peer(&a_fp, "/Docs", 0, 100).await.unwrap();
        assert!(listing.entries.iter().any(|e| e.name == "read.txt" && e.readonly));
        let dest = b.download(&a_fp, "/Docs/read.txt", &b_share_v).await.unwrap();
        assert_eq!(dest, format!("{b_share_v}/read.txt"));
        assert_eq!(std::fs::read(b_share.join("read.txt")).unwrap(), b"read only");

        // Writing into the read-only directory is refused.
        let source = format!("{b_share_v}/from-b.txt");
        let err = b
            .upload(&a_fp, &source, "/Docs")
            .await
            .expect_err("upload into a read-only share must fail");
        assert!(err.to_string().contains("403"), "expected 403, got: {err}");
        assert!(!docs.join("from-b.txt").exists());
        assert!(b.delete_peer(&a_fp, "/Docs/read.txt").await.is_err());
        assert!(docs.join("read.txt").exists());

        // The read-write directory accepts uploads and mutations (including
        // the same file moving from the staging area into its share).
        let uploaded = b.upload(&a_fp, &source, "/Uploads").await.unwrap();
        assert_eq!(uploaded, "/Uploads/from-b.txt");
        assert_eq!(std::fs::read(uploads.join("from-b.txt")).unwrap(), b"from b");
        b.rename_peer(&a_fp, "/Uploads/from-b.txt", "/Uploads/renamed.txt")
            .await
            .unwrap();
        assert!(uploads.join("renamed.txt").is_file());
        b.delete_peer(&a_fp, "/Uploads/renamed.txt").await.unwrap();
        assert!(!uploads.join("renamed.txt").exists());

        // Empty share lists are rejected rather than silently exposing nothing.
        assert!(a.set_shares(Vec::new()).await.is_err());

        a.stop().await;
        b.stop().await;
        let _ = std::fs::remove_dir_all(&base);
    }
}
