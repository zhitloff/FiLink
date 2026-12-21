//! Bridge between the synchronous Rune UI and the async [`filink_core::Core`].
//!
//! A single Tokio runtime owns the core. UI handlers never block: they send a
//! [`Command`] on a channel and the worker answers with [`Response`]s on the
//! reverse channel, which the UI drains in `AppSpec::poll`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use filink_core::{Config, Core, CoreError, CoreEvent, ServerStatus};
use filink_discovery::DiscoveredDevice;
use filink_protocol::{child_path, BrowseResponse, DEFAULT_PAGE_SIZE};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

/// How many UI commands may be queued before back-pressure kicks in.
const COMMAND_QUEUE: usize = 256;

pub enum Command {
    Start,
    Stop,
    BrowseLocal { path: String },
    BrowsePeer { fingerprint: String, path: String },
    Download { fingerprint: String, remote_path: String, dest_dir: String },
    Upload { fingerprint: String, local_path: String, remote_dir: String },
    SetAlias { alias: String },
    /// Replace the shared folder and the peer-write switch (settings dialog).
    SetShare { root: PathBuf, allow_writes: bool },
    Rescan,

    // Filesystem mutations. `fingerprint: None` means the local shared
    // folder; `Some(fp)` performs the operation on that peer.
    MakeDir { fingerprint: Option<String>, parent: String, name: String },
    Rename { fingerprint: Option<String>, from: String, to: String },
    Delete { fingerprint: Option<String>, path: String },
}

pub enum Response {
    Snapshot(Box<Snapshot>),
    Server(Result<ServerStatus, String>),
    Local(Result<BrowseResponse, String>),
    Remote(Result<BrowseResponse, String>),
    Transfer(Result<String, String>),
    Config(Result<Config, String>),
    /// Outcome of a [`Command::MakeDir`] / [`Command::Rename`] /
    /// [`Command::Delete`]; the UI reloads the panes on success.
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

                    while let Some(cmd) = cmd_rx.recv().await {
                        if handle(&core, cmd, &resp_tx).await.is_err() {
                            // The UI is gone; stop serving it.
                            break;
                        }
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

async fn handle(
    core: &Core,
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
        Command::BrowseLocal { path } => send(
            resp,
            Response::Local(map_browse(core.browse_local(&path, 0, DEFAULT_PAGE_SIZE).await)),
        ),
        Command::BrowsePeer { fingerprint, path } => send(
            resp,
            Response::Remote(map_browse(
                core.browse_peer(&fingerprint, &path, 0, DEFAULT_PAGE_SIZE).await,
            )),
        ),
        Command::Download { fingerprint, remote_path, dest_dir } => {
            let result = tokio::time::timeout(
                Duration::from_secs(600),
                core.download(&fingerprint, &remote_path, &dest_dir),
            )
            .await;
            send(resp, Response::Transfer(flatten(result, "скачивание прервано")))
        }
        Command::Upload { fingerprint, local_path, remote_dir } => {
            let result = tokio::time::timeout(
                Duration::from_secs(600),
                core.upload(&fingerprint, &local_path, &remote_dir),
            )
            .await;
            send(resp, Response::Transfer(flatten(result, "отправка прервана")))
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
        Command::Rescan => {
            let snapshot = Snapshot {
                status: Some(core.status().await),
                devices: core.devices().await,
            };
            send(resp, Response::Snapshot(Box::new(snapshot)))
        }
        Command::MakeDir { fingerprint, parent, name } => {
            let result = match fingerprint {
                Some(fp) => {
                    let path = child_path(&parent, &name);
                    core.make_dir_peer(&fp, &path).await
                }
                None => {
                    let path = child_path(&parent, &name);
                    core.make_dir_local(&path).await
                }
            };
            send(resp, Response::Op(result.map_err(|err| err.to_string())))
        }
        Command::Rename { fingerprint, from, to } => {
            let result = match fingerprint {
                Some(fp) => core.rename_peer(&fp, &from, &to).await,
                None => core.rename_local(&from, &to).await,
            };
            send(resp, Response::Op(result.map_err(|err| err.to_string())))
        }
        Command::Delete { fingerprint, path } => {
            let result = match fingerprint {
                Some(fp) => core.delete_peer(&fp, &path).await,
                None => core.delete_local(&path).await,
            };
            send(resp, Response::Op(result.map_err(|err| err.to_string())))
        }
    }
}

fn send(resp: &UnboundedSender<Response>, value: Response) -> Result<(), ()> {
    resp.send(value).map_err(|_| ())
}

fn map_browse(result: Result<BrowseResponse, CoreError>) -> Result<BrowseResponse, String> {
    result.map_err(|err| err.to_string())
}

fn flatten(
    result: Result<Result<String, CoreError>, tokio::time::error::Elapsed>,
    timeout_message: &str,
) -> Result<String, String> {
    match result {
        Ok(inner) => inner.map_err(|err| err.to_string()),
        Err(_) => Err(timeout_message.to_string()),
    }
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

/// Directory used for `config.json` / `identity.json`.
pub fn default_config_dir() -> PathBuf {
    directories::ProjectDirs::from("dev", "filink", "FiLink")
        .map(|dirs| dirs.config_dir().to_path_buf())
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
