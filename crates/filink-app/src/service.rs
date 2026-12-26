//! Bridge between the synchronous Rune UI and the async [`filink_core::Core`].
//!
//! A single Tokio runtime owns the core. UI handlers never block: they send a
//! [`Command`] on a channel and the worker answers with [`Response`]s on the
//! reverse channel, which the UI drains in `AppSpec::poll`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use filink_core::{
    Cancel, Config, Core, CoreError, CoreEvent, ServerStatus, SharedFolder, ThemePreference,
};
use filink_discovery::DiscoveredDevice;
use filink_protocol::{BrowseResponse, DEFAULT_PAGE_SIZE};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::Semaphore;

/// How many UI commands may be queued before back-pressure kicks in.
const COMMAND_QUEUE: usize = 256;

/// How many transfers may run at the same time. Extra transfers wait in the
/// queue (the UI shows them as "в очереди") until a slot frees up.
const MAX_PARALLEL_TRANSFERS: usize = 3;

/// A single transfer may not run longer than this; when it does, it is
/// cancelled (which cleans up partial files) and reported as failed.
const TRANSFER_TIME_LIMIT: Duration = Duration::from_secs(30 * 60);

pub enum Command {
    Start,
    Stop,
    /// `request_id` lets the UI ignore a stale listing that arrives after a
    /// newer navigation to another folder/device.
    BrowseLocal { request_id: u64, path: String },
    BrowsePeer { request_id: u64, fingerprint: String, path: String },
    /// Start a download. `id` is chosen by the UI so it can match progress
    /// events and cancel the transfer before the first event arrives.
    Download { id: String, fingerprint: String, remote_path: String, dest_dir: String },
    Upload { id: String, fingerprint: String, local_path: String, remote_dir: String },
    /// Cancel a queued or running transfer by its `id`.
    Cancel { id: String },
    SetAlias { alias: String },
    /// Replace the shared folders and their access modes (settings dialog).
    SetShares { shares: Vec<SharedFolder> },
    /// Single-folder compatibility wrapper.
    #[allow(dead_code)]
    SetShare { root: PathBuf, allow_writes: bool },
    /// Save the local UI theme and interface scale (does not touch the network).
    SetUiPrefs { theme: ThemePreference, ui_scale: f32 },
    /// Save whether closing the window hides to the tray or quits the app.
    SetCloseToTray { close_to_tray: bool },
    /// Remember the last directory shown in the host's local panel.
    SetLastLocalPath { path: String },
    Rescan,

    // Filesystem mutations. `fingerprint: None` means the local shared
    // folder; `Some(fp)` performs the operation on that peer.
    Rename { fingerprint: Option<String>, from: String, to: String },
    Delete { fingerprint: Option<String>, path: String },
}

/// Final state of a transfer task. Progress and completion also arrive as
/// [`CoreEvent`]s while the task runs; this covers the cases where no core
/// event is emitted (cancelled while still queued, or a transfer that timed
/// out before it could start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferOutcome {
    Done(String),
    Failed(String),
    Cancelled,
}

pub enum Response {
    Snapshot(Box<Snapshot>),
    Server(Result<ServerStatus, String>),
    Local { request_id: u64, result: Result<BrowseResponse, String> },
    Remote { request_id: u64, result: Result<BrowseResponse, String> },
    Transfer { id: String, outcome: TransferOutcome },
    Config(Result<Config, String>),
    /// Outcome of a [`Command::Rename`] / [`Command::Delete`]; the UI reloads
    /// the panes on success.
    Op(Result<(), String>),
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub status: Option<ServerStatus>,
    pub devices: Vec<DiscoveredDevice>,
}

pub struct Service {
    commands: UnboundedSender<Command>,
    responses: UnboundedReceiver<Response>,
    events: UnboundedReceiver<CoreEvent>,
}

impl Service {
    /// Start the Tokio worker. The core is created lazily inside it so the UI
    /// thread never touches the filesystem or sockets.
    pub fn start(config_dir: PathBuf) -> Self {
        let (cmd_tx, mut cmd_rx) = unbounded_channel::<Command>();
        let (resp_tx, resp_rx) = unbounded_channel::<Response>();
        let (evt_tx, evt_rx) = unbounded_channel::<CoreEvent>();

        std::thread::Builder::new()
            .name("filink-net".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = resp_tx.send(Response::Server(Err(format!(
                            "не удалось запустить сетевой поток: {err}"
                        ))));
                        return;
                    }
                };

                runtime.block_on(async move {
                    let core = match Core::new(config_dir) {
                        Ok(core) => Arc::new(core),
                        Err(err) => {
                            let _ = resp_tx.send(Response::Server(Err(format!(
                                "не удалось создать ядро: {err}"
                            ))));
                            return;
                        }
                    };

                    // Forward core events to the UI. The receiver end lives on
                    // the UI thread in `Service::events`.
                    {
                        let core = core.clone();
                        tokio::spawn(async move {
                            let mut events = core.subscribe();
                            loop {
                                match events.recv().await {
                                    Ok(event) => {
                                        if evt_tx.send(event).is_err() {
                                            break;
                                        }
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                        continue
                                    }
                                    Err(_) => break,
                                }
                            }
                        });
                    }

                    // Send the saved UI preferences first so the window paints
                    // the right theme/scale before the server finishes starting.
                    let _ = resp_tx.send(Response::Config(Ok(core.config())));

                    let start_result = core.start().await;
                    if let Err(err) = &start_result {
                        tracing::warn!(%err, "network core failed to start");
                    }
                    let _ = resp_tx.send(Response::Server(match start_result {
                        Ok(()) => Ok(core.status().await),
                        Err(err) => Err(format!("не удалось запустить сеть: {err}")),
                    }));
                    // Expose the worker's own device table so the UI can recover
                    // if a discovery event was missed.
                    let snapshot = Snapshot {
                        status: Some(core.status().await),
                        devices: core.devices().await,
                    };
                    let _ = resp_tx.send(Response::Snapshot(Box::new(snapshot)));

                    // Transfers run as their own tasks so browsing and other
                    // commands never wait behind a long copy.
                    let queue = Arc::new(TransferQueue {
                        cancels: Arc::new(Mutex::new(HashMap::new())),
                        slots: Arc::new(Semaphore::new(MAX_PARALLEL_TRANSFERS)),
                        responses: resp_tx.clone(),
                    });

                    while let Some(cmd) = cmd_rx.recv().await {
                        if handle(&core, &queue, cmd, &resp_tx).await.is_err() {
                            // The UI is gone; stop serving it.
                            break;
                        }
                    }
                    // Stop transfers that are still queued or running.
                    let pending: Vec<Cancel> =
                        queue.cancels.lock().unwrap().values().cloned().collect();
                    for cancel in pending {
                        cancel.cancel();
                    }
                    core.stop().await;
                });
            })
            .expect("spawn network thread");

        Service {
            commands: cmd_tx,
            responses: resp_rx,
            events: evt_rx,
        }
    }

    pub fn send(&self, command: Command) {
        // The worker drains promptly; an unbounded channel cannot fail unless
        // the worker thread panicked, in which case the UI just stops updating.
        let _ = self.commands.send(command);
    }

    pub fn try_recv(&mut self) -> Option<Response> {
        self.responses.try_recv().ok()
    }

    pub fn try_event(&mut self) -> Option<CoreEvent> {
        self.events.try_recv().ok()
    }

    /// Number of queued commands is bounded by the UI itself; this exists to
    /// keep the constant visible to future throttling code.
    #[allow(dead_code)]
    pub const QUEUE: usize = COMMAND_QUEUE;
}

/// Owns the cancel flags of all transfers and the pool of running slots.
struct TransferQueue {
    cancels: Arc<Mutex<HashMap<String, Cancel>>>,
    slots: Arc<Semaphore>,
    responses: UnboundedSender<Response>,
}

enum TransferJob {
    Download { fingerprint: String, remote_path: String, dest_dir: String },
    Upload { fingerprint: String, local_path: String, remote_dir: String },
}

impl TransferQueue {
    fn spawn(&self, core: Arc<Core>, id: String, job: TransferJob) {
        let cancel = Cancel::new();
        self.cancels.lock().unwrap().insert(id.clone(), cancel.clone());
        let slots = self.slots.clone();
        let responses = self.responses.clone();
        let cancels = self.cancels.clone();
        tokio::spawn(async move {
            let outcome = run_transfer(core, &id, &job, cancel, slots).await;
            cancels.lock().unwrap().remove(&id);
            let _ = responses.send(Response::Transfer { id, outcome });
        });
    }

    fn cancel(&self, id: &str) {
        if let Some(cancel) = self.cancels.lock().unwrap().get(id) {
            cancel.cancel();
        }
    }
}

/// Wait for a free slot, run the transfer and map its result to an outcome.
/// Cancellation is cooperative: the core stops at the next chunk boundary and
/// removes partial files; a transfer cancelled while queued never starts.
async fn run_transfer(
    core: Arc<Core>,
    id: &str,
    job: &TransferJob,
    cancel: Cancel,
    slots: Arc<Semaphore>,
) -> TransferOutcome {
    let permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => return TransferOutcome::Cancelled,
        permit = slots.acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => return TransferOutcome::Failed("очередь передач остановлена".into()),
        },
    };
    if cancel.is_cancelled() {
        return TransferOutcome::Cancelled;
    }

    let work = async {
        match job {
            TransferJob::Download { fingerprint, remote_path, dest_dir } => {
                core.download_with(
                    id.to_string(),
                    fingerprint,
                    remote_path,
                    dest_dir,
                    Some(cancel.clone()),
                )
                .await
            }
            TransferJob::Upload { fingerprint, local_path, remote_dir } => {
                core.upload_with(
                    id.to_string(),
                    fingerprint,
                    local_path,
                    remote_dir,
                    Some(cancel.clone()),
                )
                .await
            }
        }
    };
    tokio::pin!(work);
    let limit = tokio::time::sleep(TRANSFER_TIME_LIMIT);
    tokio::pin!(limit);
    let result = tokio::select! {
        result = &mut work => result,
        _ = &mut limit => {
            // Ask the core to stop (it cleans up partial files), then let it
            // finish unwinding instead of dropping the future mid-write.
            cancel.cancel();
            work.await
        }
    };
    drop(permit);
    match result {
        Ok(path) => TransferOutcome::Done(path),
        Err(err) if err.is_cancelled() => TransferOutcome::Cancelled,
        Err(err) => TransferOutcome::Failed(err.to_string()),
    }
}

async fn handle(
    core: &Arc<Core>,
    queue: &Arc<TransferQueue>,
    cmd: Command,
    resp: &UnboundedSender<Response>,
) -> Result<(), ()> {
    match cmd {
        Command::Start => send(
            resp,
            Response::Server(match core.start().await {
                Ok(()) => Ok(core.status().await),
                Err(err) => Err(err.to_string()),
            }),
        ),
        Command::Stop => {
            core.stop().await;
            send(resp, Response::Server(Ok(core.status().await)))
        }
        // Browsing and mutations run as their own tasks so a slow or
        // unresponsive peer can never block Cancel, local browsing or other
        // commands in the worker loop.
        Command::BrowseLocal { request_id, path } => {
            let core = core.clone();
            let resp = resp.clone();
            tokio::spawn(async move {
                let result = map_browse(core.browse_local(&path, 0, DEFAULT_PAGE_SIZE).await);
                let _ = resp.send(Response::Local { request_id, result });
            });
            Ok(())
        }
        Command::BrowsePeer { request_id, fingerprint, path } => {
            let core = core.clone();
            let resp = resp.clone();
            tokio::spawn(async move {
                let result = map_browse(
                    core.browse_peer(&fingerprint, &path, 0, DEFAULT_PAGE_SIZE).await,
                );
                let _ = resp.send(Response::Remote { request_id, result });
            });
            Ok(())
        }
        Command::Download { id, fingerprint, remote_path, dest_dir } => {
            queue.spawn(
                core.clone(),
                id,
                TransferJob::Download { fingerprint, remote_path, dest_dir },
            );
            Ok(())
        }
        Command::Upload { id, fingerprint, local_path, remote_dir } => {
            queue.spawn(
                core.clone(),
                id,
                TransferJob::Upload { fingerprint, local_path, remote_dir },
            );
            Ok(())
        }
        Command::Cancel { id } => {
            queue.cancel(&id);
            Ok(())
        }
        Command::SetAlias { alias } => {
            let result = core.set_alias(alias).await;
            send(
                resp,
                Response::Config(match result {
                    Ok(()) => Ok(core.config()),
                    Err(err) => Err(err.to_string()),
                }),
            )
        }
        Command::SetShares { shares } => {
            let result = core.set_shares(shares).await;
            send(
                resp,
                Response::Config(match result {
                    Ok(()) => Ok(core.config()),
                    Err(err) => Err(err.to_string()),
                }),
            )
        }
        Command::SetShare { root, allow_writes } => {
            let result = core.set_share(root, allow_writes).await;
            send(
                resp,
                Response::Config(match result {
                    Ok(()) => Ok(core.config()),
                    Err(err) => Err(err.to_string()),
                }),
            )
        }
        Command::SetUiPrefs { theme, ui_scale } => {
            let result = core.set_ui_preferences(theme, ui_scale);
            send(
                resp,
                Response::Config(match result {
                    Ok(()) => Ok(core.config()),
                    Err(err) => Err(err.to_string()),
                }),
            )
        }
        Command::SetCloseToTray { close_to_tray } => {
            let result = core.set_close_to_tray(close_to_tray);
            send(
                resp,
                Response::Config(match result {
                    Ok(()) => Ok(core.config()),
                    Err(err) => Err(err.to_string()),
                }),
            )
        }
        Command::SetLastLocalPath { path } => {
            if let Err(err) = core.set_last_local_path(&path) {
                tracing::warn!(%err, "failed to save last local directory");
            }
            Ok(())
        }
        Command::Rescan => {
            let snapshot = Snapshot {
                status: Some(core.status().await),
                devices: core.devices().await,
            };
            send(resp, Response::Snapshot(Box::new(snapshot)))
        }
        Command::Rename { fingerprint, from, to } => {
            let core = core.clone();
            let resp = resp.clone();
            tokio::spawn(async move {
                let result = match fingerprint {
                    Some(fp) => core.rename_peer(&fp, &from, &to).await,
                    None => core.rename_local(&from, &to).await,
                };
                let _ = resp.send(Response::Op(result.map_err(|err| err.to_string())));
            });
            Ok(())
        }
        Command::Delete { fingerprint, path } => {
            let core = core.clone();
            let resp = resp.clone();
            tokio::spawn(async move {
                let result = match fingerprint {
                    Some(fp) => core.delete_peer(&fp, &path).await,
                    None => core.delete_local(&path).await,
                };
                let _ = resp.send(Response::Op(result.map_err(|err| err.to_string())));
            });
            Ok(())
        }
    }
}

fn send(resp: &UnboundedSender<Response>, value: Response) -> Result<(), ()> {
    resp.send(value).map_err(|_| ())
}

fn map_browse(result: Result<BrowseResponse, CoreError>) -> Result<BrowseResponse, String> {
    result.map_err(|err| err.to_string())
}

/// Public helpers re-exported for the UI layer.
pub use filink_protocol::EntryKind;

/// Human readable size, matching the old Svelte UI.
pub fn format_size(bytes: u64, kind: EntryKind) -> String {
    if kind == EntryKind::Directory {
        return "—".to_string();
    }
    if bytes < 1024 {
        return format!("{bytes} Б");
    }
    let units = ["КБ", "МБ", "ГБ", "ТБ"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", units[unit])
    } else {
        format!("{:.0} {}", value, units[unit])
    }
}

/// Short "5 мин назад" style timestamp for a listing row.
pub fn format_age(modified: Option<u64>, now_ms: u64) -> String {
    let Some(ms) = modified else {
        return String::new();
    };
    if ms == 0 || now_ms < ms {
        return String::new();
    }
    let secs = (now_ms - ms) / 1000;
    let text = if secs < 60 {
        "только что".to_string()
    } else if secs < 3600 {
        format!("{} мин", secs / 60)
    } else if secs < 86_400 {
        format!("{} ч", secs / 3600)
    } else if secs < 86_400 * 30 {
        format!("{} д", secs / 86_400)
    } else {
        format!("{} мес", secs / (86_400 * 30))
    };
    text
}

pub fn now_ms() -> u64 {
    filink_discovery::now_ms()
}

/// Directory used for `filink.json`, `identity.json`, logs and transfer parts.
///
/// By default it is `~/.filink` (`%USERPROFILE%\.filink` on Windows).
/// `FILINK_CONFIG_DIR` overrides it — handy for running a second instance on
/// the same PC (its own identity and shared folders) to test discovery and
/// transfers against yourself.
pub fn default_config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FILINK_CONFIG_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    #[cfg(target_os = "android")]
    {
        if let Some(files) = rune::android::files_dir() {
            return files.join("config").join("dev.filink.app");
        }
        if let Some(dirs) = rune::dirs::AppDirs::new("dev.filink.app") {
            return dirs.config().to_path_buf();
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".filink");
    }
    directories::BaseDirs::new()
        .map(|dirs| dirs.home_dir().join(".filink"))
        .unwrap_or_else(|| PathBuf::from(".filink"))
}

#[allow(dead_code)]
pub fn device_summary(device: &DiscoveredDevice) -> String {
    let address = device
        .addresses
        .first()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "?".to_string());
    format!("{address}:{}", device.info.port)
}
