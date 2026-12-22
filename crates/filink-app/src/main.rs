#![forbid(unsafe_code)]
// GUI-only on Windows, in debug builds too: no console window pops up next to
// the app. Logs go to `filink.log` in the config folder instead of stderr.
#![windows_subsystem = "windows"]

//! FiLink — LAN file commander.
//!
//! All UI lives here as plain Rust view functions over one owned `State`
//! struct; the network core runs on a Tokio worker (see `service.rs`) and
//! talks to the UI through channels drained in `AppSpec::poll`.

mod service;

use filink_core::{CoreEvent, Direction, ServerStatus};
use filink_discovery::DiscoveredDevice;
use filink_protocol::{EntryKind, FileEntry};
use std::time::Duration;

use rune::tok::{self, Theme, radius, type_};
use rune::{
    App, AppHandle, AppSpec, Color, Cursor, Cx, El, FileDialogOptions, Key, KeyEvent, LineCap,
    ScrollSpec, Shape, TextEdit, Tx, WakeKey, canvas, col, el, row, spacer, text, text_input,
};

use service::{Command, Response, Service, TransferOutcome, format_age, format_size, now_ms};

const ACCENT: Color = Color { r: 0.31, g: 0.50, b: 1.0, a: 1.0 };
const DANGER: Color = Color { r: 0.92, g: 0.35, b: 0.35, a: 1.0 };
const OK: Color = Color { r: 0.35, g: 0.80, b: 0.50, a: 1.0 };

/// Desktop for two panes; below this the layout stacks into a single column
/// with tabs (planned mobile/portrait mode).
const WIDE_BREAKPOINT: f32 = 760.0;

/// Key for the periodic poll timer.
const POLL_WAKE: WakeKey = WakeKey::new(1);

#[derive(Clone, Debug, PartialEq)]
enum TransferStatus {
    /// Waiting for a free transfer slot.
    Queued,
    Active,
    Done,
    Failed(String),
    Cancelled,
}

impl TransferStatus {
    fn is_live(&self) -> bool {
        matches!(self, TransferStatus::Queued | TransferStatus::Active)
    }
}

/// What is needed to start the same transfer again (after a failure or a
/// cancellation). Retrying resumes from the staging part left behind.
#[derive(Clone, Debug)]
enum Retry {
    Download { fingerprint: String, remote_path: String, dest_dir: String },
    Upload { fingerprint: String, local_path: String, remote_dir: String },
}

#[derive(Clone, Debug)]
struct Transfer {
    id: String,
    direction: Direction,
    path: String,
    done: u64,
    total: u64,
    status: TransferStatus,
    retry: Option<Retry>,
}

#[derive(Clone, Debug)]
struct Toast {
    text: String,
    error: bool,
    until_ms: u64,
}

/// A pane showing a directory listing.
#[derive(Clone, Debug, Default)]
struct Pane {
    path: String,
    parent: Option<String>,
    entries: Vec<FileEntry>,
    total: u64,
    loading: bool,
    selected: Option<String>,
    /// Folder history for the Back / Forward buttons (and Alt+Left/Right).
    history_back: Vec<String>,
    history_forward: Vec<String>,
}

/// The pane whose path is being typed into the path bar.
struct PathEdit {
    side: OpSide,
    edit: TextEdit,
}

impl Pane {
    /// Entries that should be shown in the list. Hidden entries are only
    /// returned when the user turned the "show hidden" toggle on.
    fn visible_entries(&self, show_hidden: bool) -> impl Iterator<Item = &FileEntry> {
        self.entries
            .iter()
            .filter(move |entry| show_hidden || !entry.hidden)
    }

    fn selected_entry(&self, show_hidden: bool) -> Option<&FileEntry> {
        let path = self.selected.as_deref()?;
        self.visible_entries(show_hidden)
            .find(|e| e.path == path)
    }

    fn select(&mut self, path: &str) {
        self.selected = if self.selected.as_deref() == Some(path) {
            None
        } else {
            Some(path.to_string())
        };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MobileTab {
    Local,
    Remote,
}

/// Which pane a file operation applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpSide {
    Local,
    Remote,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptKind {
    MkDir,
    Rename,
}

/// A naming dialog in progress: "новая папка" or "переименовать".
struct Prompt {
    kind: PromptKind,
    side: OpSide,
    /// Directory to create in (`MkDir`) or the entry being renamed (`Rename`).
    path: String,
}

/// A pending delete confirmation.
struct DeleteConfirm {
    side: OpSide,
    entry: FileEntry,
}

struct State {
    ready: bool,
    status: Option<ServerStatus>,
    devices: Vec<DiscoveredDevice>,
    selected_device: Option<String>,

    local: Pane,
    remote: Pane,
    mobile_tab: MobileTab,
    /// Whether hidden files and folders are shown in both panes. Off by default.
    show_hidden: bool,
    /// Pane that receives Backspace / Alt+Left / Alt+Right / Ctrl+L.
    active_side: OpSide,
    /// Inline path editor replacing the breadcrumbs of one pane.
    path_edit: Option<PathEdit>,

    transfers: Vec<Transfer>,
    /// Monotonic counter for transfer ids started from this UI.
    transfer_seq: u64,
    toast: Option<Toast>,

    settings_open: bool,
    alias_edit: TextEdit,

    prompt: Option<Prompt>,
    prompt_edit: TextEdit,
    confirm_delete: Option<DeleteConfirm>,

    /// Set by headless demo scenes: `setup` then skips the network worker.
    demo: bool,

    service: Option<Service>,
    handle: Option<AppHandle<State>>,
}

impl State {
    fn new() -> Self {
        State {
            ready: false,
            status: None,
            devices: Vec::new(),
            selected_device: None,
            local: Pane { path: "/".into(), ..Pane::default() },
            remote: Pane { path: "/".into(), ..Pane::default() },
            mobile_tab: MobileTab::Local,
            show_hidden: false,
            active_side: OpSide::Local,
            path_edit: None,
            transfers: Vec::new(),
            transfer_seq: 0,
            toast: None,
            settings_open: false,
            alias_edit: TextEdit::default(),
            prompt: None,
            prompt_edit: TextEdit::default(),
            confirm_delete: None,
            demo: false,
            service: None,
            handle: None,
        }
    }

    fn send(&self, command: Command) {
        if let Some(service) = &self.service {
            service.send(command);
        }
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        let text = text.into();
        if error {
            tracing::warn!(%text, "toast");
        }
        self.toast = Some(Toast {
            text,
            error,
            until_ms: now_ms() + if error { 7000 } else { 4000 },
        });
    }

    fn selected_device(&self) -> Option<&DiscoveredDevice> {
        let fp = self.selected_device.as_deref()?;
        self.devices.iter().find(|d| d.info.fingerprint == fp)
    }

    fn refresh(&mut self) {
        self.send(Command::Rescan);
        self.send(Command::BrowseLocal { path: self.local.path.clone() });
    }

    /// Drain everything the worker has sent so far. Returns whether anything
    /// was applied. Shared by `poll` and the headless tests.
    fn pump(&mut self) -> bool {
        let mut events = Vec::new();
        let mut responses = Vec::new();
        if let Some(service) = &mut self.service {
            while let Some(event) = service.try_event() {
                events.push(event);
            }
            while let Some(response) = service.try_recv() {
                responses.push(response);
            }
        }
        let changed = !events.is_empty() || !responses.is_empty();
        for event in events {
            self.handle_event(event);
        }
        for response in responses {
            self.handle_response(response);
        }
        changed
    }

    fn select_device(&mut self, fingerprint: &str) {
        if self.selected_device.as_deref() == Some(fingerprint) {
            return;
        }
        self.selected_device = Some(fingerprint.to_string());
        self.remote = Pane { path: "/".into(), loading: true, ..Pane::default() };
        self.send(Command::BrowsePeer {
            fingerprint: fingerprint.to_string(),
            path: "/".into(),
        });
        self.mobile_tab = MobileTab::Remote;
        self.active_side = OpSide::Remote;
    }

    fn leave_device(&mut self) {
        self.selected_device = None;
        self.remote = Pane { path: "/".into(), ..Pane::default() };
    }

    /// Flip the "show hidden" toggle and drop selections that just became
    /// invisible so file operations cannot target an unseen entry.
    fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        if !self.show_hidden {
            if self.local.selected_entry(true).is_some_and(|e| e.hidden) {
                self.local.selected = None;
            }
            if self.remote.selected_entry(true).is_some_and(|e| e.hidden) {
                self.remote.selected = None;
            }
        }
    }

    /// User-initiated local navigation: records the old folder in history so
    /// Back / Forward work like in a file manager.
    fn navigate_local(&mut self, path: &str) {
        self.active_side = OpSide::Local;
        if self.local.path != path {
            self.local.history_back.push(self.local.path.clone());
            if self.local.history_back.len() > 100 {
                self.local.history_back.remove(0);
            }
            self.local.history_forward.clear();
        }
        self.load_local(path);
    }

    fn navigate_remote(&mut self, path: &str) {
        if self.selected_device.is_none() {
            return;
        }
        self.active_side = OpSide::Remote;
        if self.remote.path != path {
            self.remote.history_back.push(self.remote.path.clone());
            if self.remote.history_back.len() > 100 {
                self.remote.history_back.remove(0);
            }
            self.remote.history_forward.clear();
        }
        self.load_remote(path);
    }

    fn local_up(&mut self) {
        let Some(parent) = self.local.parent.clone() else { return };
        self.navigate_local(&parent);
    }

    fn load_local(&mut self, path: &str) {
        self.local.loading = true;
        self.send(Command::BrowseLocal { path: path.to_string() });
    }

    fn remote_up(&mut self) {
        let Some(parent) = self.remote.parent.clone() else { return };
        self.navigate_remote(&parent);
    }

    fn load_remote(&mut self, path: &str) {
        let Some(fp) = self.selected_device.clone() else { return };
        self.remote.loading = true;
        self.send(Command::BrowsePeer { fingerprint: fp, path: path.to_string() });
    }

    fn local_back(&mut self) {
        let Some(prev) = self.local.history_back.pop() else { return };
        self.active_side = OpSide::Local;
        let current = self.local.path.clone();
        self.local.history_forward.push(current);
        self.load_local(&prev);
    }

    fn local_forward(&mut self) {
        let Some(next) = self.local.history_forward.pop() else { return };
        self.active_side = OpSide::Local;
        let current = self.local.path.clone();
        self.local.history_back.push(current);
        self.load_local(&next);
    }

    fn remote_back(&mut self) {
        if self.selected_device.is_none() {
            return;
        }
        let Some(prev) = self.remote.history_back.pop() else { return };
        self.active_side = OpSide::Remote;
        let current = self.remote.path.clone();
        self.remote.history_forward.push(current);
        self.load_remote(&prev);
    }

    fn remote_forward(&mut self) {
        if self.selected_device.is_none() {
            return;
        }
        let Some(next) = self.remote.history_forward.pop() else { return };
        self.active_side = OpSide::Remote;
        let current = self.remote.path.clone();
        self.remote.history_back.push(current);
        self.load_remote(&next);
    }

    fn active_back(&mut self) {
        match self.active_side {
            OpSide::Local => self.local_back(),
            OpSide::Remote => self.remote_back(),
        }
    }

    fn active_forward(&mut self) {
        match self.active_side {
            OpSide::Local => self.local_forward(),
            OpSide::Remote => self.remote_forward(),
        }
    }

    fn active_up(&mut self) {
        match self.active_side {
            OpSide::Local => self.local_up(),
            OpSide::Remote => self.remote_up(),
        }
    }

    fn start_path_edit(&mut self, side: OpSide) {
        if side == OpSide::Remote && self.selected_device.is_none() {
            return;
        }
        self.active_side = side;
        let current = self.side_pane(side).path.clone();
        let mut edit = TextEdit::default();
        edit.replace_text(current);
        self.path_edit = Some(PathEdit { side, edit });
    }

    /// Apply the typed path: absolute (`/docs`), relative (`docs`, `../docs`)
    /// and `..` are understood, with `/` and `\` both accepted.
    fn submit_path(&mut self) {
        let Some(pane_edit) = self.path_edit.take() else { return };
        let current = self.side_pane(pane_edit.side).path.clone();
        match resolve_typed_path(&current, &pane_edit.edit.text) {
            Ok(path) => match pane_edit.side {
                OpSide::Local => self.navigate_local(&path),
                OpSide::Remote => self.navigate_remote(&path),
            },
            Err(err) => self.toast(format!("Не удалось открыть папку: {err}"), true),
        }
    }

    /// Single click / tap: select; double click or Enter: open. Directories
    /// are always opened on a single activation as well, which is the tap
    /// behaviour on touch devices.
    fn activate_local(&mut self, entry: &FileEntry) {
        self.active_side = OpSide::Local;
        if entry.kind == EntryKind::Directory {
            self.navigate_local(&entry.path);
        } else {
            self.local.selected = Some(entry.path.clone());
        }
    }

    fn activate_remote(&mut self, entry: &FileEntry) {
        self.active_side = OpSide::Remote;
        if entry.kind == EntryKind::Directory {
            self.navigate_remote(&entry.path);
        } else {
            self.remote.selected = Some(entry.path.clone());
        }
    }

    /// Fresh transfer id: unique across restarts and cheap to build.
    fn next_transfer_id(&mut self) -> String {
        self.transfer_seq += 1;
        format!("t{}-{}", now_ms(), self.transfer_seq)
    }

    /// Register a new transfer as queued and return its id.
    fn queue_transfer(&mut self, direction: Direction, path: &str, retry: Option<Retry>) -> String {
        let id = self.next_transfer_id();
        self.transfers.insert(
            0,
            Transfer {
                id: id.clone(),
                direction,
                path: path.to_string(),
                done: 0,
                total: 0,
                status: TransferStatus::Queued,
                retry,
            },
        );
        self.transfers.truncate(20);
        id
    }

    fn download_selected(&mut self) {
        let Some(fp) = self.selected_device.clone() else {
            self.toast("Сначала выберите устройство", true);
            return;
        };
        let Some(entry) = self.remote.selected_entry(self.show_hidden).cloned() else {
            return;
        };
        let dest_dir = self.local.path.clone();
        let retry = Retry::Download {
            fingerprint: fp.clone(),
            remote_path: entry.path.clone(),
            dest_dir: dest_dir.clone(),
        };
        let id = self.queue_transfer(Direction::Download, &entry.path, Some(retry));
        self.send(Command::Download {
            id,
            fingerprint: fp,
            remote_path: entry.path,
            dest_dir,
        });
    }

    fn upload_selected(&mut self) {
        let Some(fp) = self.selected_device.clone() else {
            self.toast("Сначала выберите устройство", true);
            return;
        };
        let Some(entry) = self.local.selected_entry(self.show_hidden).cloned() else {
            self.toast("Выберите файл или папку в локальной панели", true);
            return;
        };
        let remote_dir = self.remote.path.clone();
        let retry = Retry::Upload {
            fingerprint: fp.clone(),
            local_path: entry.path.clone(),
            remote_dir: remote_dir.clone(),
        };
        let id = self.queue_transfer(Direction::Upload, &entry.path, Some(retry));
        self.send(Command::Upload {
            id,
            fingerprint: fp,
            local_path: entry.path,
            remote_dir,
        });
    }

    /// Ask the worker to cancel a queued or running transfer.
    fn cancel_transfer(&mut self, id: &str) {
        self.send(Command::Cancel { id: id.to_string() });
    }

    /// Start a failed or cancelled transfer again as a fresh queue entry.
    /// The core picks up the staging part left by the previous attempt, so a
    /// file continues from the bytes it already has.
    fn retry_transfer(&mut self, id: &str) {
        let Some(transfer) = self.transfers.iter().find(|t| t.id == id) else {
            return;
        };
        let Some(retry) = transfer.retry.clone() else {
            return;
        };
        match retry.clone() {
            Retry::Download { fingerprint, remote_path, dest_dir } => {
                let new_id = self.queue_transfer(Direction::Download, &remote_path, Some(retry));
                self.send(Command::Download { id: new_id, fingerprint, remote_path, dest_dir });
            }
            Retry::Upload { fingerprint, local_path, remote_dir } => {
                let new_id = self.queue_transfer(Direction::Upload, &local_path, Some(retry));
                self.send(Command::Upload { id: new_id, fingerprint, local_path, remote_dir });
            }
        }
    }

    fn toggle_server(&mut self) {
        let running = self.status.as_ref().is_some_and(|s| s.running);
        self.send(if running { Command::Stop } else { Command::Start });
    }

    // ----- filesystem mutations (new folder, rename, delete) ----------------

    /// Peer fingerprint for a remote operation, `None` for the local pane.
    fn side_fingerprint(&self, side: OpSide) -> Option<String> {
        match side {
            OpSide::Local => None,
            OpSide::Remote => self.selected_device.clone(),
        }
    }

    fn side_pane(&self, side: OpSide) -> &Pane {
        match side {
            OpSide::Local => &self.local,
            OpSide::Remote => &self.remote,
        }
    }

    /// Open the name dialog for a new folder in the pane's current directory.
    fn open_mkdir(&mut self, side: OpSide) {
        if side == OpSide::Remote && self.selected_device.is_none() {
            return;
        }
        self.prompt_edit.replace_text("");
        self.prompt = Some(Prompt {
            kind: PromptKind::MkDir,
            side,
            path: self.side_pane(side).path.clone(),
        });
    }

    /// Open the rename dialog for the selected entry.
    fn open_rename(&mut self, side: OpSide) {
        let Some(entry) = self
            .side_pane(side)
            .selected_entry(self.show_hidden)
            .cloned()
        else {
            return;
        };
        if side == OpSide::Remote && self.selected_device.is_none() {
            return;
        }
        self.prompt_edit.replace_text(entry.name.clone());
        self.prompt = Some(Prompt {
            kind: PromptKind::Rename,
            side,
            path: entry.path,
        });
    }

    /// Validate the name and send the command for the open dialog.
    fn submit_prompt(&mut self) {
        let Some(prompt) = self.prompt.take() else { return };
        let name = self.prompt_edit.text.trim().to_string();
        let bad = name.is_empty()
            || name == "."
            || name == ".."
            || name.chars().any(|c| c == '/' || c == '\\' || c == ':' || c.is_control());
        if bad {
            self.toast("Недопустимое имя", true);
            self.prompt = Some(prompt);
            return;
        }
        let fingerprint = self.side_fingerprint(prompt.side);
        match prompt.kind {
            PromptKind::MkDir => self.send(Command::MakeDir {
                fingerprint,
                parent: prompt.path,
                name,
            }),
            PromptKind::Rename => {
                let Some(parent) = filink_protocol::parent_of(&prompt.path) else {
                    return;
                };
                let to = filink_protocol::child_path(&parent, &name);
                if to == prompt.path {
                    return; // unchanged
                }
                self.send(Command::Rename {
                    fingerprint,
                    from: prompt.path,
                    to,
                });
            }
        }
    }

    /// Ask for confirmation before deleting the selected entry.
    fn ask_delete(&mut self, side: OpSide) {
        let Some(entry) = self
            .side_pane(side)
            .selected_entry(self.show_hidden)
            .cloned()
        else {
            return;
        };
        if side == OpSide::Remote && self.selected_device.is_none() {
            return;
        }
        self.confirm_delete = Some(DeleteConfirm { side, entry });
    }

    fn confirm_delete_now(&mut self) {
        let Some(confirm) = self.confirm_delete.take() else { return };
        let fingerprint = self.side_fingerprint(confirm.side);
        if confirm.side == OpSide::Remote && fingerprint.is_none() {
            return;
        }
        self.send(Command::Delete {
            fingerprint,
            path: confirm.entry.path,
        });
    }

    /// Re-read both panes after a mutation; the listings are cheap to fetch.
    fn reload_panes(&mut self) {
        let local_path = self.local.path.clone();
        self.local.loading = true;
        self.send(Command::BrowseLocal { path: local_path });
        if let Some(fp) = self.selected_device.clone() {
            let remote_path = self.remote.path.clone();
            self.remote.loading = true;
            self.send(Command::BrowsePeer { fingerprint: fp, path: remote_path });
        }
    }

    fn handle_event(&mut self, event: CoreEvent) {
        match event {
            CoreEvent::DeviceFound { device } => {
                self.devices
                    .retain(|d| d.info.fingerprint != device.info.fingerprint);
                self.devices.push(device);
                self.devices.sort_by(|a, b| {
                    a.info
                        .alias
                        .to_lowercase()
                        .cmp(&b.info.alias.to_lowercase())
                });
                if self.selected_device.is_none() {
                    self.selected_device = self.devices.first().map(|d| d.info.fingerprint.clone());
                    if let Some(fp) = self.selected_device.clone() {
                        self.remote = Pane { path: "/".into(), loading: true, ..Pane::default() };
                        self.send(Command::BrowsePeer { fingerprint: fp, path: "/".into() });
                    }
                }
            }
            CoreEvent::DeviceLost { fingerprint } => {
                self.devices.retain(|d| d.info.fingerprint != fingerprint);
                if self.selected_device.as_deref() == Some(fingerprint.as_str()) {
                    self.leave_device();
                }
            }
            CoreEvent::ServerStarted { .. } | CoreEvent::ServerStopped => {
                self.send(Command::Rescan);
            }
            CoreEvent::TransferProgress { id, direction, path, done, total } => {
                if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                    t.done = done;
                    t.total = total;
                    t.status = TransferStatus::Active;
                } else {
                    self.transfers.insert(
                        0,
                        Transfer {
                            id,
                            direction,
                            path,
                            done,
                            total,
                            status: TransferStatus::Active,
                            retry: None,
                        },
                    );
                    self.transfers.truncate(20);
                }
            }
            CoreEvent::TransferDone { id, direction, path } => {
                self.transfer_finished(&id, direction, &path);
            }
            CoreEvent::TransferFailed { id, direction, path, error } => {
                self.transfer_failed(&id, direction, &path, error);
            }
            CoreEvent::TransferCancelled { id, direction, path } => {
                self.transfer_cancelled(&id, direction, &path);
            }
        }
    }

    /// The transfer landed. Reported twice (core event + worker response), so
    /// the pane refresh and toast only run for the first report, while the
    /// transfer was still live.
    fn transfer_finished(&mut self, id: &str, direction: Direction, path: &str) {
        let was_live = self
            .transfers
            .iter()
            .find(|t| t.id == id)
            .is_none_or(|t| t.status.is_live());
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            t.status = TransferStatus::Done;
            t.done = t.total;
        } else {
            self.transfers.insert(
                0,
                Transfer {
                    id: id.to_string(),
                    direction,
                    path: path.to_string(),
                    done: 0,
                    total: 0,
                    status: TransferStatus::Done,
                    retry: None,
                },
            );
            self.transfers.truncate(20);
        }
        if !was_live {
            return;
        }
        // The file we moved has landed on the other side; refresh the
        // destination pane so it shows up.
        match direction {
            Direction::Download => {
                let local = self.local.path.clone();
                self.load_local(&local);
                self.toast(format!("Скопировано: {path}"), false);
            }
            Direction::Upload => {
                if let Some(fp) = self.selected_device.clone() {
                    self.send(Command::BrowsePeer {
                        fingerprint: fp,
                        path: self.remote.path.clone(),
                    });
                }
                self.toast(format!("Отправлено: {path}"), false);
            }
        }
    }

    fn transfer_failed(&mut self, id: &str, direction: Direction, path: &str, error: String) {
        let was_live = self
            .transfers
            .iter()
            .find(|t| t.id == id)
            .is_none_or(|t| t.status.is_live());
        if !was_live {
            return;
        }
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            t.status = TransferStatus::Failed(error.clone());
        } else {
            self.transfers.insert(
                0,
                Transfer {
                    id: id.to_string(),
                    direction,
                    path: path.to_string(),
                    done: 0,
                    total: 0,
                    status: TransferStatus::Failed(error.clone()),
                    retry: None,
                },
            );
            self.transfers.truncate(20);
        }
        self.toast(format!("{path}: {error}"), true);
    }

    fn transfer_cancelled(&mut self, id: &str, direction: Direction, path: &str) {
        let was_live = self
            .transfers
            .iter()
            .find(|t| t.id == id)
            .is_none_or(|t| t.status.is_live());
        if !was_live {
            return;
        }
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            t.status = TransferStatus::Cancelled;
        } else {
            self.transfers.insert(
                0,
                Transfer {
                    id: id.to_string(),
                    direction,
                    path: path.to_string(),
                    done: 0,
                    total: 0,
                    status: TransferStatus::Cancelled,
                    retry: None,
                },
            );
            self.transfers.truncate(20);
        }
    }

    fn handle_response(&mut self, response: Response) {
        match response {
            Response::Snapshot(snapshot) => {
                if let Some(status) = snapshot.status {
                    self.status = Some(status);
                }
                // The worker's own table is authoritative (it is fed by
                // multicast discovery); the local list mirrors it.
                self.devices = snapshot.devices;
                if self.ready && self.selected_device.is_none() {
                    self.selected_device = self.devices.first().map(|d| d.info.fingerprint.clone());
                    if self.selected_device.is_some() {
                        self.remote = Pane { path: "/".into(), loading: true, ..Pane::default() };
                        if let Some(fp) = self.selected_device.clone() {
                            self.send(Command::BrowsePeer { fingerprint: fp, path: "/".into() });
                        }
                    }
                }
            }
            Response::Server(Ok(status)) => {
                self.status = Some(status);
            }
            Response::Server(Err(err)) => self.toast(err, true),
            Response::Local(Ok(page)) => {
                self.local.path = page.path;
                self.local.parent = page.parent;
                self.local.total = page.total;
                self.local.entries = page.entries;
                if let Some(sel) = &self.local.selected
                    && !self.local.entries.iter().any(|e| &e.path == sel)
                {
                    self.local.selected = None;
                }
                self.local.loading = false;
            }
            Response::Local(Err(err)) => {
                self.local.loading = false;
                self.toast(format!("Не удалось прочитать каталог: {err}"), true);
            }
            Response::Remote(Ok(page)) => {
                self.remote.path = page.path;
                self.remote.parent = page.parent;
                self.remote.total = page.total;
                self.remote.entries = page.entries;
                self.remote.selected = None;
                self.remote.loading = false;
            }
            Response::Remote(Err(err)) => {
                self.remote.loading = false;
                self.toast(format!("Устройство не ответило: {err}"), true);
            }
            Response::Transfer { id, outcome } => {
                // Usually the core event already reported the result; these
                // helpers ignore a second report for a settled transfer. The
                // response is the only report when the task never ran (it was
                // cancelled while queued) or failed without touching the core.
                let Some((direction, path)) = self
                    .transfers
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| (t.direction, t.path.clone()))
                else {
                    tracing::debug!(%id, "transfer response for an unknown id");
                    return;
                };
                match outcome {
                    TransferOutcome::Done(dest) => {
                        self.transfer_finished(&id, direction, &dest);
                    }
                    TransferOutcome::Failed(err) => {
                        self.transfer_failed(&id, direction, &path, err);
                    }
                    TransferOutcome::Cancelled => {
                        self.transfer_cancelled(&id, direction, &path);
                    }
                }
            }
            Response::Config(Ok(config)) => {
                let new_root = config.shared_root.display().to_string();
                let root_changed = self
                    .status
                    .as_ref()
                    .is_none_or(|st| st.root != new_root);
                if let Some(status) = &mut self.status {
                    status.alias = config.alias;
                    status.root = new_root;
                    status.writable = config.allow_writes;
                }
                self.send(Command::Rescan);
                if root_changed {
                    // The local panel shows the shared folder; its old listing
                    // belongs to the previous root. Start over at "/".
                    self.local = Pane { path: "/".into(), loading: true, ..Pane::default() };
                    self.send(Command::BrowseLocal { path: "/".into() });
                }
            }
            Response::Config(Err(err)) => self.toast(err, true),
            Response::Op(Ok(())) => self.reload_panes(),
            Response::Op(Err(err)) => self.toast(friendly_error(&err), true),
        }
    }
}

/// Resolve what the user typed in the path bar into an absolute virtual path.
///
/// Absolute input (`/docs`) starts at the root, anything else is relative to
/// `current`; `..` climbs one level and `.` / empty parts are ignored. Both
/// `/` and `\` work as separators.
fn resolve_typed_path(current: &str, input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("путь не указан".to_string());
    }
    let normalized = trimmed.replace('\\', "/");
    let mut segments: Vec<String> = if normalized.starts_with('/') {
        Vec::new()
    } else {
        current
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    };
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other.to_string()),
        }
    }
    let joined = if segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segments.join("/"))
    };
    filink_protocol::normalize_virtual_path(&joined).map_err(|err| err.to_string())
}

/// Clickable path segments: `("/", "/")`, `("docs", "/docs")`, ...
fn path_segments(path: &str) -> Vec<(String, String)> {
    let mut out = vec![("/".to_string(), "/".to_string())];
    let mut prefix = String::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        prefix.push('/');
        prefix.push_str(part);
        out.push((part.to_string(), prefix.clone()));
    }
    out
}

/// Turn the worker's error strings into something a person can act on.
fn friendly_error(err: &str) -> String {
    if err.contains("403") || err.contains("forbidden") || err.contains("permission denied") {
        return "Устройство запретило изменение: включите «Разрешить запись другим» в его настройках"
            .to_string();
    }
    if err.contains("already exists") {
        return "Такое имя уже занято".to_string();
    }
    if err.contains("not found") {
        return "Объект уже не существует — список обновлён".to_string();
    }
    if err.contains("Directory not empty") || err.contains("directory not empty") {
        return "Папка не пуста — удалите её содержимое по одному файлу".to_string();
    }
    err.to_string()
}

// ---------------------------------------------------------------------------
// Rune entry points
// ---------------------------------------------------------------------------

fn init() -> State {
    State::new()
}

fn setup(state: &mut State, _waker: rune::Waker) {
    if state.demo {
        return;
    }
    let config_dir = service::default_config_dir();
    state.service = Some(Service::start(config_dir));
    // Load the shared folder right away; without this the local pane stays
    // empty until the user presses "Обновить".
    state.load_local("/");
}

fn poll(state: &mut State, _now: f64, tx: &mut Tx) -> bool {
    let mut changed = state.pump();
    if !state.ready {
        state.ready = true;
        changed = true;
    }
    if let Some(toast) = &state.toast
        && now_ms() >= toast.until_ms
    {
        state.toast = None;
        changed = true;
    }
    // While there is an active transfer, keep polling often so progress bars
    // animate smoothly; otherwise an idle window draws nothing.
    if state.transfers.iter().any(|t| t.status.is_live())
        || state.local.loading
        || state.remote.loading
    {
        tx.wake_after_key(POLL_WAKE, Duration::from_millis(100));
    } else {
        tx.wake_after_key(POLL_WAKE, Duration::from_millis(400));
    }
    if changed {
        tx.instant();
    }
    changed
}

fn on_key(state: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let modal = state.prompt.is_some() || state.confirm_delete.is_some() || state.settings_open;

    if ev.mods.cmd || ev.mods.ctrl {
        if ev.key == Key::Function(5) {
            state.refresh();
            return true;
        }
        if ev.is_command('l') && !modal {
            state.start_path_edit(state.active_side);
            return true;
        }
        return false;
    }

    // Total Commander style navigation in the active pane.
    if !modal && !tx.text_focused() {
        let plain = !ev.mods.shift && !ev.mods.alt && !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.logo;
        if ev.mods.alt && matches!(ev.key, Key::Left) {
            state.active_back();
            return true;
        }
        if ev.mods.alt && matches!(ev.key, Key::Right) {
            state.active_forward();
            return true;
        }
        if plain && ev.key == Key::Backspace {
            state.active_up();
            return true;
        }
        if matches!(ev.key, Key::BrowserBack) {
            state.active_back();
            return true;
        }
        if matches!(ev.key, Key::BrowserForward) {
            state.active_forward();
            return true;
        }
    }

    match ev.key {
        Key::Escape if state.prompt.is_some() => {
            state.prompt = None;
            true
        }
        Key::Escape if state.confirm_delete.is_some() => {
            state.confirm_delete = None;
            true
        }
        Key::Escape if state.settings_open => {
            state.settings_open = false;
            true
        }
        Key::Escape if state.path_edit.is_some() => {
            state.path_edit = None;
            tx.blur();
            true
        }
        Key::Function(5) => {
            state.refresh();
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let width = cx.window_size().0;
    let [top, right, bottom, left] = cx.safe_area();
    let wide = width >= WIDE_BREAKPOINT;

    let body: El = if wide {
        wide_body(s, cx, t)
    } else {
        narrow_body(s, cx, t)
    };

    let mut root = col()
        .key("root")
        .w_full()
        .h_full()
        .pt(top)
        .pr(right)
        .pb(bottom.max(cx.keyboard_inset()))
        .pl(left)
        .fill(t.bg)
        .child(topbar(s, cx, t, wide))
        .child(body);

    if let Some(prompt) = &s.prompt {
        root = root.child(prompt_modal(prompt, s, t));
    }
    if let Some(confirm) = &s.confirm_delete {
        root = root.child(delete_modal(confirm, t));
    }
    if s.settings_open {
        root = root.child(settings_modal(s, t));
    }
    root
}

// ----- top bar -------------------------------------------------------------

fn topbar(s: &State, cx: &mut Cx<State>, t: Theme, wide: bool) -> El {
    let running = s.status.as_ref().is_some_and(|st| st.running);
    let alias = s
        .status
        .as_ref()
        .map(|st| st.alias.clone())
        .or_else(|| s.selected_device().map(|d| d.info.alias.clone()))
        .unwrap_or_else(|| "FiLink".into());
    let port = s.status.as_ref().map(|st| st.port).unwrap_or(53317);

    let dot = el()
        .size(8.0, 8.0)
        .radius(4.0)
        .fill(if running { OK } else { t.text_secondary.alpha(0.5) });
    let status_text = text(if running {
        format!("приём · порт {port}")
    } else {
        "приём выключен".to_string()
    })
    .font(type_::LABEL)
    .color(t.text_secondary);
    let toggle = button(
        "server-toggle",
        if running { "Остановить" } else { "Запустить" },
        false,
        t,
    )
    .on_press(|s: &mut State| s.toggle_server());

    let gear = icon_button("settings", icon_settings(t.text_secondary), "Настройки", t, |s: &mut State, _| {
        if s.settings_open {
            s.settings_open = false;
        } else {
            open_settings(s);
        }
    });

    let left = row()
        .gap(8.0)
        .center_y()
        .child(
            el()
                .size(22.0, 22.0)
                .radius(6.0)
                .fill(ACCENT)
                .center()
                .child(text("F").font(type_::LABEL).color(Color::WHITE)),
        )
        .child(
            col()
                .gap(1.0)
                .shrink()
                .child(
                    text("FiLink")
                        .role("heading")
                        .level(1)
                        .font(type_::TITLE)
                        .color(t.text),
                )
                .child(
                    text(alias)
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .truncate()
                        .max_w(180.0),
                ),
        );

    let mut right = row().gap(8.0).center_y().child(dot).child(status_text).child(toggle);
    if wide {
        right = right.child(gear);
    }

    let mut bar = row()
        .key("topbar")
        .w_full()
        .h(48.0)
        .px(14.0)
        .gap(10.0)
        .center_y()
        .justify_between()
        .fill(t.bg)
        .child(left)
        .child(right);

    if !wide {
        // Keep the gear reachable on narrow screens next to the toggle.
        bar = bar.child(spacer().shrink()).child(icon_button(
            "settings",
            icon_settings(t.text_secondary),
            "Настройки",
            t,
            |s: &mut State, _| {
                if s.settings_open {
                    s.settings_open = false;
                } else {
                    open_settings(s);
                }
            },
        ));
    }
    let _ = cx;
    bar.border(1.0, t.separator)
}

// ----- wide (desktop) layout: devices + two panes + transfers -------------

fn wide_body(s: &State, cx: &mut Cx<State>, t: Theme) -> El {
    let panes = row()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .child(pane_view(s, Panel::Local, t, true))
        .child(transfer_column(s, t))
        .child(pane_view(s, Panel::Remote, t, true));

    let mut body = col()
        .key("wide-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pb(10.0)
        .gap(10.0)
        .child(devices_strip(s, cx, t))
        .child(panes)
        .child(transfers_view(s, t, true));
    if let Some(toast) = &s.toast {
        // Overlay the toast at the bottom-right, above the transfer strip.
        body = body.child(toast_view(toast, t));
    }
    body
}

/// One compact row of discovered devices; the selected one is highlighted.
fn devices_strip(s: &State, _cx: &mut Cx<State>, t: Theme) -> El {
    let mut strip = row().key("devices")
        .w_full()
        .h(40.0)
        .gap(6.0)
        .center_y()
        .child(
            text("Устройства")
                .font(type_::SECTION)
                .color(t.text_secondary),
        );

    if s.devices.is_empty() {
        strip = strip.child(
            text("пока никого не видно — убедитесь, что сеть локальная (private)")
                .font(type_::LABEL)
                .color(t.text_secondary)
                .truncate(),
        );
    } else {
        for device in &s.devices {
            let fp = device.info.fingerprint.clone();
            let selected = s.selected_device.as_deref() == Some(fp.as_str());
            let fill = if selected { ACCENT.alpha(if t.text == tok::theme(true).text { 0.22 } else { 0.14 }) } else { t.card };
            let border = if selected { ACCENT.alpha(0.6) } else { t.card_border };
            let chip = row()
                .key(format!("device-{fp}"))
                .role("button")
                .label(device.info.alias.clone())
                .focusable(true)
                .focus_on_press()
                .press_on_return()
                .cursor(Cursor::Pointer)
                .h(32.0)
                .px(12.0)
                .gap(6.0)
                .center_y()
                .radius(radius::MD)
                .fill(fill)
                .border(1.0, border)
                .hover_fill(t.hover)
                .press_fill(t.press)
                .on_press(move |s: &mut State| s.select_device(&fp))
                .child(
                    text(device.info.alias.clone())
                        .font(type_::LABEL)
                        .color(t.text)
                        .truncate()
                        .max_w(160.0),
                )
                .child(
                    text(format!(":{}", device.info.port))
                        .font(type_::MONO_CAPTION)
                        .color(t.text_secondary),
                );
            strip = strip.child(chip);
        }
    }

    strip
        .child(spacer().shrink())
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(
                    text("Скрытые")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(toggle_switch(
                    "toggle-hidden",
                    "Показывать скрытые файлы и папки",
                    s.show_hidden,
                    t,
                    |s: &mut State| s.toggle_hidden(),
                )),
        )
        .child(
            button("refresh", "Обновить", false, t)
                .on_press(|s: &mut State| s.refresh()),
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
    Local,
    Remote,
}

fn pane_view(s: &State, which: Panel, t: Theme, wide: bool) -> El {
    let (pane, title, subtitle): (&Pane, String, String) = match which {
        Panel::Local => (
            &s.local,
            "Локально".to_string(),
            s.status
                .as_ref()
                .map(|st| st.root.clone())
                .unwrap_or_else(|| "…".into()),
        ),
        Panel::Remote => {
            let title = s
                .selected_device()
                .map(|d| d.info.alias.clone())
                .unwrap_or_else(|| "Удалённое".into());
            let sub = s
                .selected_device()
                .map(|d| format!("{}:{}", d.addresses.first().map(|ip| ip.to_string()).unwrap_or_default(), d.info.port))
                .unwrap_or_else(|| "выберите устройство".into());
            (&s.remote, title, sub)
        }
    };

    let side = match which {
        Panel::Local => OpSide::Local,
        Panel::Remote => OpSide::Remote,
    };
    let can_up = pane.parent.is_some();
    let back = icon_button(
        if which == Panel::Local { "local-back" } else { "remote-back" },
        icon_arrow_left(t.text_secondary),
        "Назад (Alt+←)",
        t,
        move |s: &mut State, _| match which {
            Panel::Local => s.local_back(),
            Panel::Remote => s.remote_back(),
        },
    )
    .disabled(pane.history_back.is_empty());
    let forward = icon_button(
        if which == Panel::Local { "local-forward" } else { "remote-forward" },
        icon_arrow_right(t.text_secondary),
        "Вперёд (Alt+→)",
        t,
        move |s: &mut State, _| match which {
            Panel::Local => s.local_forward(),
            Panel::Remote => s.remote_forward(),
        },
    )
    .disabled(pane.history_forward.is_empty());
    let up = icon_button(
        if which == Panel::Local { "local-up" } else { "remote-up" },
        icon_arrow_up(t.text_secondary),
        "На уровень выше (Backspace)",
        t,
        move |s: &mut State, _| match which {
            Panel::Local => s.local_up(),
            Panel::Remote => s.remote_up(),
        },
    )
    .disabled(!can_up);

    let header = row()
        .w_full()
        .h(42.0)
        .px(12.0)
        .gap(4.0)
        .center_y()
        .child(
            col()
                .gap(1.0)
                .grow(1.0)
                .shrink()
                .child(text(title.clone()).font(type_::TITLE).color(t.text).truncate())
                .child(
                    text(subtitle)
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
        .child(back)
        .child(forward)
        .child(up);

    let pathbar = path_bar(s, which, side, pane, t);

    let body = pane_list(s, which, pane, t);

    let mut card = col()
        .key(if which == Panel::Local { "local-pane" } else { "remote-pane" })
        .role("region")
        .label(title)
        .grow(1.0)
        .shrink()
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .radius(radius::LG)
        .fill(t.card)
        .border(
            1.0,
            if s.active_side == side {
                ACCENT.alpha(0.45)
            } else {
                t.card_border
            },
        )
        .clip_rounded(radius::LG)
        .child(header)
        .child(pathbar)
        .child(body);

    if wide {
        // Equal widths regardless of content: `.grow(1.0)` already sets
        // `flex: 1 1 0` (zero basis + shrink) in Rune's layout engine.
    } else {
        card = card.w_full().h_full();
    }
    card
}

/// Breadcrumb path bar with an inline editor (click the pencil / Ctrl+L).
fn path_bar(s: &State, which: Panel, side: OpSide, pane: &Pane, t: Theme) -> El {
    let editable = which == Panel::Local || s.selected_device().is_some();
    let editing = s.path_edit.as_ref().filter(|edit| edit.side == side);

    let base = row()
        .key(format!(
            "{}-pathbar",
            if which == Panel::Local { "local" } else { "remote" }
        ))
        .w_full()
        .h(32.0)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .fill(t.card.alpha(0.6))
        .border(1.0, t.separator);

    if let Some(pane_edit) = editing {
        let input_key = if which == Panel::Local {
            "local-path-input"
        } else {
            "remote-path-input"
        };
        let input = text_input(&pane_edit.edit, type_::MONO_CAPTION)
            .key(input_key)
            .label("Путь")
            .single_line()
            .autofocus()
            .select_all_on_focus(true)
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .h(24.0)
            .px(6.0)
            .radius(radius::SM)
            .fill(t.bg)
            .border(1.0, ACCENT.alpha(0.6))
            .focus_border(ACCENT)
            .on_edit(|s: &mut State| {
                &mut s.path_edit.as_mut().expect("path editor").edit
            })
            .on_submit(|s: &mut State, tx: &mut Tx| {
                s.submit_path();
                tx.blur();
            })
            .on_escape(|s: &mut State, tx: &mut Tx| {
                if s.path_edit.is_some() {
                    s.path_edit = None;
                    tx.blur();
                }
            });
        return base.child(input);
    }

    let mut crumbs = row()
        .key("crumbs")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(1.0)
        .center_y();
    if !editable {
        crumbs = crumbs.child(
            text("—")
                .font(type_::MONO_CAPTION)
                .color(t.text_secondary),
        );
    } else {
        for (index, (label, prefix)) in path_segments(&pane.path).into_iter().enumerate() {
            if index > 0 {
                crumbs = crumbs.child(
                    text("›")
                        .font(type_::MONO_CAPTION)
                        .color(t.text_secondary),
                );
            }
            let is_current = prefix == pane.path;
            let target = prefix.clone();
            let crumb = el()
                .key(format!(
                    "{}-crumb-{index}",
                    if which == Panel::Local { "local" } else { "remote" }
                ))
                .role("button")
                .label(format!("Перейти в {prefix}"))
                .focusable(true)
                .press_on_return()
                .cursor(Cursor::Pointer)
                .h(22.0)
                .px(5.0)
                .center()
                .radius(radius::SM)
                .hover_fill(t.hover)
                .press_fill(t.press)
                .on_press(move |s: &mut State| match which {
                    Panel::Local => s.navigate_local(&target),
                    Panel::Remote => s.navigate_remote(&target),
                })
                .child(
                    text(label)
                        .font(type_::MONO_CAPTION)
                        .color(if is_current { ACCENT } else { t.text })
                        .truncate()
                        .max_w(140.0),
                );
            crumbs = crumbs.child(crumb);
        }
    }

    let bar = base.child(crumbs);
    if editable {
        let edit_key = if which == Panel::Local {
            "local-path-edit"
        } else {
            "remote-path-edit"
        };
        bar.child(mini_icon_button(
            edit_key,
            icon_edit(t.text_secondary),
            "Ввести путь (Ctrl+L)",
            t,
            move |s: &mut State, _| s.start_path_edit(side),
        ))
    } else {
        bar
    }
}

fn pane_list(s: &State, which: Panel, pane: &Pane, t: Theme) -> El {
    let side = if which == Panel::Local { OpSide::Local } else { OpSide::Remote };
    let empty = if which == Panel::Local {
        "Папка пуста"
    } else if s.selected_device.is_none() {
        "Выберите устройство в списке выше"
    } else {
        "Папка пуста"
    };
    let visible_count = pane.visible_entries(s.show_hidden).count();

    let body: El = if pane.loading && pane.entries.is_empty() {
        col()
            .key("loading")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .center()
            .child(text("Загрузка…").font(type_::BODY).color(t.text_secondary))
    } else if visible_count == 0 && pane.parent.is_none() {
        col()
            .key("empty")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .px(16.0)
            .center()
            .child(text(empty).font(type_::BODY).color(t.text_secondary))
    } else {
        let now = now_ms();
        let mut list = col().key(format!("list-{}", pane.path)).w_full().gap(1.0);
        // Total Commander style "[..]" row at the top: one click goes to
        // the parent folder, even when the current folder is empty.
        if pane.parent.is_some() {
            list = list.child(parent_row(which, t).on_press(move |s: &mut State| match which {
                Panel::Local => s.local_up(),
                Panel::Remote => s.remote_up(),
            }));
        }
        if visible_count == 0 {
            list = list.child(
                col()
                    .key("empty")
                    .w_full()
                    .py(24.0)
                    .center()
                    .child(text(empty).font(type_::BODY).color(t.text_secondary)),
            );
        }
        for entry in pane.visible_entries(s.show_hidden) {
            let selected = pane.selected.as_deref() == Some(entry.path.as_str());
            let path = entry.path.clone();
            let row_el = file_row(entry, selected, now, t, which)
                .on_press(move |s: &mut State| match which {
                    Panel::Local => {
                        s.active_side = OpSide::Local;
                        let entry = s.local.entries.iter().find(|e| e.path == path).cloned();
                        match entry {
                            Some(e) if e.kind != EntryKind::Directory => s.local.select(&e.path),
                            Some(e) => s.activate_local(&e),
                            None => {}
                        }
                    }
                    Panel::Remote => {
                        s.active_side = OpSide::Remote;
                        let entry = s.remote.entries.iter().find(|e| e.path == path).cloned();
                        match entry {
                            Some(e) if e.kind != EntryKind::Directory => s.remote.select(&e.path),
                            Some(e) => s.activate_remote(&e),
                            None => {}
                        }
                    }
                });
            list = list.child(row_el);
        }
        col()
            .key("scroller")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .child(list)
    };

    // Footer: object count on the left, file operations on the right. The
    // remote pane cannot mutate anything until a device is chosen.
    let can_mutate = which == Panel::Local || s.selected_device.is_some();
    let has_selection = pane.selected_entry(s.show_hidden).is_some();
    let object_count = if s.show_hidden {
        pane.total
    } else {
        visible_count as u64
    };
    let mkdir = compact_button(
        if which == Panel::Local { "local-mkdir" } else { "remote-mkdir" },
        "＋ Папка",
        false,
        can_mutate,
        t,
    )
    .on_press(move |s: &mut State| s.open_mkdir(side));
    let rename = compact_button(
        if which == Panel::Local { "local-rename" } else { "remote-rename" },
        "Переименовать",
        false,
        can_mutate && has_selection,
        t,
    )
    .on_press(move |s: &mut State| s.open_rename(side));
    let delete = compact_button(
        if which == Panel::Local { "local-delete" } else { "remote-delete" },
        "Удалить",
        true,
        can_mutate && has_selection,
        t,
    )
    .on_press(move |s: &mut State| s.ask_delete(side));

    let footer = row()
        .w_full()
        .h(34.0)
        .px(8.0)
        .gap(2.0)
        .center_y()
        .fill(t.card.alpha(0.6))
        .border(1.0, t.separator)
        .child(
            el().pl(4.0).child(
                text(format!("{object_count} объектов"))
                    .font(type_::LABEL)
                    .color(t.text_secondary),
            ),
        )
        .child(spacer().shrink())
        .child(mkdir)
        .child(rename)
        .child(delete);

    col()
        .key("viewport")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(body)
        .child(footer)
}

/// A small borderless text button for secondary pane actions.
fn compact_button(
    key: &'static str,
    label: &'static str,
    danger: bool,
    enabled: bool,
    t: Theme,
) -> El {
    let ink = if !enabled {
        t.text_secondary.alpha(0.5)
    } else if danger {
        DANGER
    } else {
        t.text
    };
    let base = el()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .h(24.0)
        .px(8.0)
        .center()
        .radius(radius::SM)
        .hover_fill(t.hover)
        .press_fill(t.press)
        .child(text(label).font(type_::LABEL).color(ink));
    if enabled {
        base
    } else {
        base.disabled(true).opacity(0.6)
    }
}

/// The "[..]" row at the top of a listing (parent folder, like Total Commander).
fn parent_row(which: Panel, t: Theme) -> El {
    row()
        .key(if which == Panel::Local { "l-parent" } else { "r-parent" })
        .role("button")
        .label("На уровень выше")
        .help("На уровень выше (Backspace)")
        .focusable(true)
        .focus_on_press()
        .press_on_return()
        .selectable(false)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(34.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .hover_fill(t.hover)
        .press_fill(t.press)
        .child(icon_arrow_up(t.text_secondary))
        .child(
            text("[..]")
                .font(type_::BODY)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
}

fn file_row(entry: &FileEntry, selected: bool, now_ms: u64, t: Theme, which: Panel) -> El {
    let kind_icon = match entry.kind {
        EntryKind::Directory => icon_folder(if selected { ACCENT } else { t.text_secondary }),
        EntryKind::Symlink => icon_link(t.text_secondary),
        EntryKind::File => icon_file(t.text_secondary),
    };
    let fill = if selected { ACCENT.alpha(0.16) } else { Color::TRANSPARENT };
    let name_color = if entry.hidden { t.text_secondary } else { t.text };
    let size = format_size(entry.size, entry.kind);
    let age = format_age(entry.modified, now_ms);

    row()
        .key(format!("{}-{}", if which == Panel::Local { "l" } else { "r" }, entry.path))
        .role("button")
        .label(entry.name.clone())
        .focusable(true)
        .focus_on_press()
        .press_on_return()
        .selectable(false)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(34.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .fill(fill)
        .hover_fill(t.hover)
        .press_fill(t.press)
        .child(kind_icon)
        .child(
            text(entry.name.clone())
                .font(type_::BODY)
                .color(name_color)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
        .child(
            text(size)
                .font(type_::MONO_CAPTION)
                .color(t.text_secondary)
                .w(72.0)
                .truncate(),
        )
        .child(
            text(age)
                .font(type_::MONO_CAPTION)
                .color(t.text_secondary)
                .w(76.0)
                .truncate(),
        )
}

/// The two big copy buttons between the panes (desktop), plus a hint of what
/// they would move right now.
fn transfer_column(s: &State, t: Theme) -> El {
    let has_device = s.selected_device.is_some();
    // Files and folders both copy: a folder goes recursively.
    let up_ready = has_device && s.local.selected_entry(s.show_hidden).is_some();
    let down_ready = has_device && s.remote.selected_entry(s.show_hidden).is_some();

    let up = copy_button(
        "upload",
        "→",
        "Отправить выбранное на устройство",
        up_ready,
        t,
        |s: &mut State| s.upload_selected(),
    );
    let down = copy_button(
        "download",
        "←",
        "Скачать выбранное в локальную папку",
        down_ready,
        t,
        |s: &mut State| s.download_selected(),
    );

    col()
        .key("transfer-col")
        .w(56.0)
        .h_full()
        .center()
        .gap(10.0)
        .child(up)
        .child(down)
}

fn copy_button(
    key: &'static str,
    glyph: &'static str,
    label: &'static str,
    enabled: bool,
    t: Theme,
    action: fn(&mut State),
) -> El {
    let base = el()
        .key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .size(42.0, 42.0)
        .center()
        .radius(radius::MD)
        .fill(if enabled { ACCENT } else { t.control_off })
        .hover_fill(if enabled { ACCENT.brightness(1.08) } else { t.control_off })
        .press_fill(if enabled { ACCENT.brightness(0.92) } else { t.control_off })
        .child(
            text(glyph)
                .font(type_::TITLE)
                .color(if enabled { Color::WHITE } else { t.text_secondary }),
        );
    if enabled {
        base.on_press(action)
    } else {
        base.disabled(true).opacity(0.6)
    }
}

/// Recent transfers as a compact bottom strip (desktop) or a small list.
fn transfers_view(s: &State, t: Theme, wide: bool) -> El {
    let active: Vec<&Transfer> = s
        .transfers
        .iter()
        .filter(|tr| tr.status == TransferStatus::Active)
        .collect();
    if active.is_empty() && s.transfers.is_empty() {
        return col().key("transfers-empty");
    }

    let mut bar = row()
        .key("transfers")
        .w_full()
        .min_h(34.0)
        .px(12.0)
        .gap(10.0)
        .center_y()
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(text("Передачи").font(type_::SECTION).color(t.text_secondary));

    let shown: Vec<&Transfer> = if wide {
        s.transfers.iter().take(4).collect()
    } else {
        s.transfers.iter().take(2).collect()
    };

    for tr in shown {
        let arrow = match tr.direction {
            Direction::Download => "←",
            Direction::Upload => "→",
        };
        let name = tr.path.rsplit('/').next().unwrap_or(&tr.path).to_string();
        let (status_color, status_text) = match &tr.status {
            TransferStatus::Queued => (t.text_secondary, "в очереди".to_string()),
            TransferStatus::Active => {
                let pct = if tr.total > 0 {
                    format!("{}%", tr.done * 100 / tr.total)
                } else {
                    String::new()
                };
                (ACCENT, pct)
            }
            TransferStatus::Done => (OK, "готово".into()),
            TransferStatus::Failed(_) => (DANGER, "ошибка".into()),
            TransferStatus::Cancelled => (t.text_secondary, "отменено".into()),
        };
        let bar_color = if tr.status == TransferStatus::Cancelled {
            t.text_secondary
        } else {
            status_color
        };
        let bar_width = if tr.total > 0 {
            (tr.done as f32 / tr.total as f32).clamp(0.0, 1.0) * 110.0
        } else if tr.status == TransferStatus::Done {
            110.0
        } else {
            0.0
        };
        let track = el()
            .w(110.0)
            .h(4.0)
            .radius(2.0)
            .fill(t.control_off)
            .child(el().w(bar_width).h(4.0).radius(2.0).fill(bar_color));

        let mut item = row()
            .key(format!("transfer-{}", tr.id))
            .gap(6.0)
            .center_y()
            .shrink()
            .child(text(arrow).font(type_::LABEL).color(t.text_secondary))
            .child(
                text(name.clone())
                    .font(type_::LABEL)
                    .color(t.text)
                    .truncate()
                    .max_w(160.0),
            )
            .child(track)
            .child(text(status_text).font(type_::MONO_CAPTION).color(status_color));
        if tr.status.is_live() {
            // "×" cancels a queued or running transfer.
            let id = tr.id.clone();
            item = item.child(
                el()
                    .key(format!("cancel-{}", tr.id))
                    .role("button")
                    .label(format!("Отменить передачу {name}"))
                    .help("Отменить передачу")
                    .focusable(true)
                    .press_on_return()
                    .cursor(Cursor::Pointer)
                    .size(22.0, 22.0)
                    .center()
                    .radius(radius::SM)
                    .hover_fill(t.hover)
                    .press_fill(t.press)
                    .on_press(move |s: &mut State| s.cancel_transfer(&id))
                    .child(
                        text("×")
                            .font(type_::TITLE)
                            .color(t.text_secondary),
                    ),
            );
        }
        if matches!(tr.status, TransferStatus::Failed(_) | TransferStatus::Cancelled)
            && tr.retry.is_some()
        {
            // "↻" starts the transfer again; the core resumes from the part
            // left by the previous attempt, if there is one.
            let id = tr.id.clone();
            item = item.child(
                el()
                    .key(format!("retry-{}", tr.id))
                    .role("button")
                    .label(format!("Повторить передачу {name}"))
                    .help("Повторить (докачать)")
                    .focusable(true)
                    .press_on_return()
                    .cursor(Cursor::Pointer)
                    .size(22.0, 22.0)
                    .center()
                    .radius(radius::SM)
                    .hover_fill(t.hover)
                    .press_fill(t.press)
                    .on_press(move |s: &mut State| s.retry_transfer(&id))
                    .child(icon_retry(t.text_secondary)),
            );
        }
        bar = bar.child(item);
    }
    bar
}

// ----- narrow (portrait / phone) layout ------------------------------------

fn narrow_body(s: &State, cx: &mut Cx<State>, t: Theme) -> El {
    let devices = devices_strip(s, cx, t);
    let tabs = row()
        .w_full()
        .h(40.0)
        .px(12.0)
        .gap(6.0)
        .center_y()
        .child(tab_button("tab-local", "Локально", s.mobile_tab == MobileTab::Local, t, |s: &mut State| {
            s.mobile_tab = MobileTab::Local;
            s.active_side = OpSide::Local;
        }))
        .child(tab_button("tab-remote", "Удалённое", s.mobile_tab == MobileTab::Remote, t, |s: &mut State| {
            s.mobile_tab = MobileTab::Remote;
            s.active_side = OpSide::Remote;
        }))
        .child(spacer().shrink())
        .child(copy_button(
            "narrow-copy",
            if s.mobile_tab == MobileTab::Local { "→" } else { "←" },
            "Копировать выбранное",
            s.selected_device().is_some()
                && match s.mobile_tab {
                    MobileTab::Local => s.local.selected_entry(s.show_hidden).is_some(),
                    MobileTab::Remote => s.remote.selected_entry(s.show_hidden).is_some(),
                },
            t,
            |s: &mut State| match s.mobile_tab {
                MobileTab::Local => s.upload_selected(),
                MobileTab::Remote => s.download_selected(),
            },
        ));

    let pane = match s.mobile_tab {
        MobileTab::Local => pane_view(s, Panel::Local, t, false),
        MobileTab::Remote => pane_view(s, Panel::Remote, t, false),
    };

    col()
        .key("narrow-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(10.0)
        .pb(10.0)
        .gap(8.0)
        .child(devices)
        .child(tabs)
        .child(pane)
        .child(transfers_view(s, t, false))
}

fn tab_button(
    key: &'static str,
    label: &'static str,
    active: bool,
    t: Theme,
    action: fn(&mut State),
) -> El {
    el()
        .key(key)
        .role("tab")
        .label(label)
        .checked(active)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .h(32.0)
        .px(14.0)
        .center()
        .radius(radius::MD)
        .fill(if active { ACCENT.alpha(0.18) } else { Color::TRANSPARENT })
        .border(1.0, if active { ACCENT.alpha(0.6) } else { Color::TRANSPARENT })
        .child(text(label).font(type_::LABEL).color(if active { t.text } else { t.text_secondary }))
        .on_press(action)
}

// ----- settings modal ------------------------------------------------------

fn settings_modal(s: &State, t: Theme) -> El {
    let alias_field = text_input(&s.alias_edit, type_::BODY)
        .key("settings-alias")
        .label("Имя устройства")
        .single_line()
        .w_full()
        .h(36.0)
        .px(10.0)
        .radius(radius::SM)
        .fill(t.bg)
        .border(1.0, t.card_border)
        .focus_border(ACCENT)
        .on_edit(|s: &mut State| &mut s.alias_edit)
        .on_submit(|s: &mut State, _| save_alias(s));

    let root_text = s
        .status
        .as_ref()
        .map(|st| st.root.clone())
        .unwrap_or_else(|| "…".into());
    let writable = s.status.as_ref().is_some_and(|st| st.writable);

    let dialog = col()
        .key("settings-dialog")
        .role("dialog")
        .label("Настройки")
        .w(440.0)
        .max_w_full()
        .padding(20.0)
        .gap(12.0)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(12.0, 28.0, t.shadow)
        .modal_tx(true, |s: &mut State, _| s.settings_open = false)
        .on_escape(|s: &mut State, _| s.settings_open = false)
        .child(
            text("Настройки")
                .role("heading")
                .level(2)
                .font(type_::TITLE)
                .color(t.text),
        )
        .child(text("Имя устройства").font(type_::LABEL).color(t.text_secondary))
        .child(alias_field)
        .child(
            row()
                .w_full()
                .justify_end()
                .child(button("settings-save-alias", "Сохранить имя", true, t).on_press(save_alias)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(text("Открытая папка").font(type_::LABEL).color(t.text_secondary))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .child(
                            text(root_text)
                                .font(type_::MONO_CAPTION)
                                .color(t.text)
                                .truncate(),
                        ),
                )
                .child(
                    button("settings-pick-folder", "Выбрать папку…", false, t).on_press(pick_share_folder),
                ),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .gap(2.0)
                        .child(text("Разрешить запись другим").font(type_::LABEL).color(t.text))
                        .child(
                            text("Устройства в сети смогут загружать, переименовывать и удалять файлы в открытой папке")
                                .font(type_::LABEL)
                                .color(t.text_secondary)
                                .wrap(),
                        ),
                )
                .child(toggle_switch("settings-writable", "Разрешить запись другим", writable, t, toggle_writes)),
        )
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(
                    button("settings-close", "Закрыть", false, t)
                        .on_press(|s: &mut State| s.settings_open = false),
                ),
        );

    el().key("settings-backdrop")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .fill(Color { r: 0.0, g: 0.0, b: 0.0, a: 0.45 })
        .child(dialog)
}

/// Pill switch in the style of the Rune "hello" example.
fn toggle_switch(
    key: &'static str,
    label: &'static str,
    on: bool,
    t: Theme,
    action: fn(&mut State),
) -> El {
    let knob = el()
        .size(18.0, 18.0)
        .radius(9.0)
        .fill(t.knob)
        .absolute(if on { 16.0 } else { 2.0 }, 2.0);
    el()
        .key(key)
        .role("switch")
        .label(label)
        .checked(on)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .size(36.0, 22.0)
        .radius(11.0)
        .fill(if on { ACCENT } else { t.control_off })
        .on_press(action)
        .child(knob)
}

// ----- name prompt ("новая папка" / "переименовать") ------------------------

fn prompt_modal(prompt: &Prompt, s: &State, t: Theme) -> El {
    let (title, ok_label) = match prompt.kind {
        PromptKind::MkDir => ("Новая папка", "Создать"),
        PromptKind::Rename => ("Переименовать", "Переименовать"),
    };
    let where_text = match prompt.kind {
        PromptKind::MkDir => format!("в папке {}", prompt.path),
        PromptKind::Rename => prompt.path.clone(),
    };
    let input = text_input(&s.prompt_edit, type_::BODY)
        .key("prompt-input")
        .label("Имя")
        .single_line()
        .autofocus()
        .w_full()
        .h(36.0)
        .px(10.0)
        .radius(radius::SM)
        .fill(t.bg)
        .border(1.0, t.card_border)
        .focus_border(ACCENT)
        .on_edit(|s: &mut State| &mut s.prompt_edit)
        .on_submit(|s: &mut State, _| s.submit_prompt());

    let dialog = col()
        .key("prompt-dialog")
        .role("dialog")
        .label(title)
        .w(380.0)
        .max_w_full()
        .padding(20.0)
        .gap(12.0)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(12.0, 28.0, t.shadow)
        .modal_tx(true, |s: &mut State, _| s.prompt = None)
        .on_escape(|s: &mut State, _| s.prompt = None)
        .child(
            text(title)
                .role("heading")
                .level(2)
                .font(type_::TITLE)
                .color(t.text),
        )
        .child(
            text(where_text)
                .font(type_::MONO_CAPTION)
                .color(t.text_secondary)
                .truncate(),
        )
        .child(input)
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(
                    button("prompt-cancel", "Отмена", false, t)
                        .on_press(|s: &mut State| s.prompt = None),
                )
                .child(
                    button("prompt-ok", ok_label, true, t)
                        .default_button()
                        .on_press(|s: &mut State| s.submit_prompt()),
                ),
        );

    el().key("prompt-backdrop")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .fill(Color { r: 0.0, g: 0.0, b: 0.0, a: 0.45 })
        .child(dialog)
}

// ----- delete confirmation ---------------------------------------------------

fn delete_modal(confirm: &DeleteConfirm, t: Theme) -> El {
    let is_dir = confirm.entry.kind == EntryKind::Directory;
    let detail = if is_dir {
        "Папка будет удалена, если она пуста."
    } else {
        "Файл будет удалён без корзины."
    };
    let delete_btn = el()
        .key("delete-ok")
        .role("button")
        .label("Удалить")
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .h(30.0)
        .px(12.0)
        .center()
        .radius(radius::MD)
        .fill(DANGER)
        .hover_fill(DANGER.brightness(1.08))
        .press_fill(DANGER.brightness(0.92))
        .on_press(|s: &mut State| s.confirm_delete_now())
        .child(text("Удалить").font(type_::LABEL).color(Color::WHITE));

    let dialog = col()
        .key("delete-dialog")
        .role("dialog")
        .label("Удалить?")
        .w(380.0)
        .max_w_full()
        .padding(20.0)
        .gap(12.0)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(12.0, 28.0, t.shadow)
        .modal_tx(true, |s: &mut State, _| s.confirm_delete = None)
        .on_escape(|s: &mut State, _| s.confirm_delete = None)
        .child(
            text("Удалить?")
                .role("heading")
                .level(2)
                .font(type_::TITLE)
                .color(t.text),
        )
        .child(
            text(format!("«{}»", confirm.entry.name))
                .font(type_::BODY)
                .color(t.text)
                .wrap(),
        )
        .child(text(detail).font(type_::LABEL).color(t.text_secondary).wrap())
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(
                    button("delete-cancel", "Отмена", false, t)
                        .autofocus()
                        .on_press(|s: &mut State| s.confirm_delete = None),
                )
                .child(delete_btn),
        );

    el().key("delete-backdrop")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .fill(Color { r: 0.0, g: 0.0, b: 0.0, a: 0.45 })
        .child(dialog)
}

fn save_alias(s: &mut State) {
    let alias = s.alias_edit.text.trim().to_string();
    if alias.is_empty() {
        s.toast("Имя не может быть пустым", true);
        return;
    }
    s.send(Command::SetAlias { alias });
    s.toast("Имя сохранено", false);
}

/// Native folder picker for the shared folder; the answer arrives on a later
/// frame and reconfigures the core through `SetShare`.
fn pick_share_folder(s: &mut State, tx: &mut Tx) {
    let current = s.status.as_ref().map(|st| st.root.clone());
    let options = FileDialogOptions {
        title: "Открытая папка".into(),
        directory: current.map(std::path::PathBuf::from),
        confirm_label: Some("Выбрать".into()),
        ..Default::default()
    };
    tx.open_folder(options, |s: &mut State, result, _tx| match result {
        Ok(Some(path)) => {
            let allow_writes = s.status.as_ref().is_some_and(|st| st.writable);
            s.send(Command::SetShare { root: path, allow_writes });
            s.toast("Открытая папка изменена", false);
        }
        Ok(None) => {}
        Err(err) => s.toast(format!("Не удалось открыть выбор папки: {err}"), true),
    });
}

fn toggle_writes(s: &mut State) {
    let Some(status) = &s.status else { return };
    let root = std::path::PathBuf::from(&status.root);
    let allow_writes = !status.writable;
    s.send(Command::SetShare { root, allow_writes });
    s.toast(
        if allow_writes {
            "Запись для других включена"
        } else {
            "Запись для других выключена"
        },
        false,
    );
}

/// Open the settings dialog, seeding the alias field with the current name.
fn open_settings(s: &mut State) {
    let alias = s
        .status
        .as_ref()
        .map(|st| st.alias.clone())
        .unwrap_or_default();
    s.alias_edit.replace_text(alias);
    s.settings_open = true;
}

// ----- toast ---------------------------------------------------------------

/// Toast pinned to the bottom-right of the current container, out of flow.
fn toast_view(toast: &Toast, t: Theme) -> El {
    let accent = if toast.error { DANGER } else { ACCENT };
    el()
        .key("toast")
        .pin(None, None, Some(16.0), Some(16.0))
        .max_w(420.0)
        .px(14.0)
        .py(10.0)
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, accent.alpha(0.6))
        .shadow(8.0, 20.0, t.shadow)
        .child(
            text(toast.text.clone())
                .font(type_::LABEL)
                .color(if toast.error { DANGER } else { t.text })
                .wrap(),
        )
}

// ----- primitives ----------------------------------------------------------

fn button(key: &'static str, label: &'static str, primary: bool, t: Theme) -> El {
    let fill = if primary { ACCENT } else { t.control_off };
    let ink = if primary { Color::WHITE } else { t.text };
    el()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .h(30.0)
        .px(12.0)
        .center()
        .radius(radius::MD)
        .fill(fill)
        .hover_fill(if primary { ACCENT.brightness(1.08) } else { t.hover })
        .press_fill(if primary { ACCENT.brightness(0.92) } else { t.press })
        .child(text(label).font(type_::LABEL).color(ink))
}

fn icon_button(
    key: &'static str,
    icon: El,
    label: &'static str,
    t: Theme,
    action: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    el()
        .key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .size(30.0, 30.0)
        .center()
        .radius(radius::MD)
        .hover_fill(t.hover)
        .press_fill(t.press)
        .on_press(action)
        .child(icon)
}

/// Small icon button for tight rows such as the path bar.
fn mini_icon_button(
    key: &'static str,
    icon: El,
    label: &'static str,
    t: Theme,
    action: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    el()
        .key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .size(24.0, 24.0)
        .center()
        .radius(radius::SM)
        .hover_fill(t.hover)
        .press_fill(t.press)
        .on_press(action)
        .child(icon)
}

// ----- vector icons (16 px viewBox) ----------------------------------------

fn stroke_icon(d: &str, size: f32, color: Color) -> El {
    let shape = Shape::new()
        .view_box(16.0, 16.0)
        .stroke_svg(d, 1.5, LineCap::Round, color);
    canvas(shape).size(size, size)
}

fn icon_settings(color: Color) -> El {
    stroke_icon("M8 10.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5zM8 1.5v1.8M8 12.7v1.8M1.5 8h1.8M12.7 8h1.8M3.4 3.4l1.3 1.3M11.3 11.3l1.3 1.3M12.6 3.4l-1.3 1.3M4.7 11.3l-1.3 1.3", 16.0, color)
}

fn icon_arrow_up(color: Color) -> El {
    stroke_icon("M8 13V3M4 7l4-4 4 4", 16.0, color)
}

fn icon_arrow_left(color: Color) -> El {
    stroke_icon("M10 3L5 8l5 5", 16.0, color)
}

fn icon_arrow_right(color: Color) -> El {
    stroke_icon("M6 3l5 5-5 5", 16.0, color)
}

fn icon_edit(color: Color) -> El {
    stroke_icon("M3 13l.8-3.2L10.6 3l2.4 2.4-6.8 6.8L3 13zM9.4 4.2l2.4 2.4", 14.0, color)
}

/// Circular arrow: retry / resume.
fn icon_retry(color: Color) -> El {
    stroke_icon("M13 8a5 5 0 1 1-1.46-3.54M13 3v2.5h-2.5", 14.0, color)
}

fn icon_folder(color: Color) -> El {
    let shape = Shape::new()
        .view_box(16.0, 16.0)
        .stroke_svg("M1.5 4.5h4.2l1.5 1.6h7.3v5.9a1 1 0 0 1-1 1H2.5a1 1 0 0 1-1-1z", 1.4, LineCap::Round, color);
    canvas(shape).size(16.0, 16.0)
}

fn icon_file(color: Color) -> El {
    let shape = Shape::new()
        .view_box(16.0, 16.0)
        .stroke_svg("M4 1.8h5l3 3v9.4H4zM9 1.8v3h3", 1.4, LineCap::Round, color);
    canvas(shape).size(16.0, 16.0)
}

fn icon_link(color: Color) -> El {
    let shape = Shape::new()
        .view_box(16.0, 16.0)
        .stroke_svg("M6.5 9.5l3-3M7.5 4.5l1-1a2.5 2.5 0 0 1 3.5 3.5l-1 1M8.5 11.5l-1 1a2.5 2.5 0 0 1-3.5-3.5l1-1", 1.4, LineCap::Round, color);
    canvas(shape).size(16.0, 16.0)
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Demo scenes for headless screenshots: `--scene demo --snap out.png`.
fn seed_demo(s: &mut State) {
    use filink_protocol::{Capabilities, DeviceInfo, DeviceType};
    s.demo = true;
    s.status = Some(ServerStatus {
        running: true,
        port: 53317,
        root: "C:\\Users\\Paul\\Documents".into(),
        writable: true,
        alias: "Legion-PC".into(),
        fingerprint: "ui".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    });
    let mk = |alias: &str, fp: &str, port: u16, kind: DeviceType| DiscoveredDevice {
        info: DeviceInfo {
            alias: alias.into(),
            version: "0.1".into(),
            device_model: None,
            device_type: kind,
            fingerprint: fp.into(),
            port,
            protocol: "http".into(),
            capabilities: Capabilities::default(),
        },
        addresses: vec!["192.168.1.42".parse().unwrap()],
        last_seen: 0,
    };
    s.devices = vec![
        mk("Legion-PC", "a", 53317, DeviceType::Desktop),
        mk("Pixel 8", "b", 53318, DeviceType::Mobile),
    ];
    s.selected_device = Some("a".into());
    let now = now_ms();
    let entry = |name: &str, path: &str, kind: EntryKind, size: u64, age_s: u64| FileEntry {
        name: name.into(),
        path: path.into(),
        kind,
        size,
        modified: Some(now - age_s * 1000),
        hidden: false,
        readonly: false,
    };
    s.local.path = "/".into();
    s.local.parent = None;
    s.local.total = 4;
    s.local.entries = vec![
        entry("Документы", "/Документы", EntryKind::Directory, 0, 3600),
        entry("Фото", "/Фото", EntryKind::Directory, 0, 86_400),
        entry("отчёт.pdf", "/отчёт.pdf", EntryKind::File, 2_400_000, 120),
        entry("заметки.txt", "/заметки.txt", EntryKind::File, 1_800, 43_200),
    ];
    s.local.selected = Some("/отчёт.pdf".into());
    s.remote.path = "/".into();
    s.remote.parent = None;
    s.remote.total = 3;
    s.remote.entries = vec![
        entry("Видео", "/Видео", EntryKind::Directory, 0, 7200),
        entry("архив.zip", "/архив.zip", EntryKind::File, 52_000_000, 600),
        entry("письмо.txt", "/письмо.txt", EntryKind::File, 900, 86_400),
    ];
    s.remote.selected = Some("/архив.zip".into());
    s.transfers = vec![
        Transfer {
            id: "t1".into(),
            direction: Direction::Download,
            path: "/архив.zip".into(),
            done: 23_400_000,
            total: 52_000_000,
            status: TransferStatus::Active,
            retry: None,
        },
        Transfer {
            id: "t2".into(),
            direction: Direction::Upload,
            path: "/Фото".into(),
            done: 0,
            total: 0,
            status: TransferStatus::Queued,
            retry: None,
        },
        Transfer {
            id: "t3".into(),
            direction: Direction::Upload,
            path: "/отчёт.pdf".into(),
            done: 2_400_000,
            total: 2_400_000,
            status: TransferStatus::Done,
            retry: None,
        },
        Transfer {
            id: "t4".into(),
            direction: Direction::Download,
            path: "/письмо.txt".into(),
            done: 400,
            total: 900,
            status: TransferStatus::Cancelled,
            retry: Some(Retry::Download {
                fingerprint: "a".into(),
                remote_path: "/письмо.txt".into(),
                dest_dir: "/".into(),
            }),
        },
    ];
}

fn scene_settings(s: &mut State) {
    seed_demo(s);
    open_settings(s);
}

fn scene_prompt(s: &mut State) {
    seed_demo(s);
    s.prompt_edit.replace_text("Отчёты");
    s.prompt = Some(Prompt {
        kind: PromptKind::MkDir,
        side: OpSide::Local,
        path: "/".into(),
    });
}

fn scene_delete(s: &mut State) {
    seed_demo(s);
    s.confirm_delete = Some(DeleteConfirm {
        side: OpSide::Remote,
        entry: s.remote.entries[1].clone(),
    });
}

/// Scene table for `--scene <name>` (headless screenshots).
const SCENES: &[(&str, fn(&mut State))] = &[
    ("demo", seed_demo),
    ("settings", scene_settings),
    ("prompt", scene_prompt),
    ("delete", scene_delete),
];

fn spec() -> AppSpec<State> {
    AppSpec {
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        scenes: SCENES,
        ..AppSpec::new("FiLink", (1180.0, 760.0), init, view)
    }
}

/// Route `tracing` output to `filink.log` next to `config.json`. The app is a
/// Windows-subsystem program (never has a console), so the file is where to
/// look when something goes wrong. `RUST_LOG` still controls the filter; a
/// log over 1 MiB is cleared at startup.
fn init_logging() {
    let dir = service::default_config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("filink.log");
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 1 << 20) {
        let _ = std::fs::write(&path, b"");
    }
    // The writer below opens the file lazily on the first event; touch it now
    // so the log is always there to look at.
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&path);
    let make = move || -> Box<dyn std::io::Write> {
        match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => Box::new(file),
            Err(_) => Box::new(std::io::sink()),
        }
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,filink=off,warn")),
        )
        .with_ansi(false)
        .with_writer(make)
        .try_init();
}

fn main() {
    init_logging();

    let app = App::new(spec());
    let handle = app.handle();
    // Keep the handle on the state: background work added later (folder
    // picker, long jobs) can wake the UI through `AppHandle::update`.
    app.init(move || {
        let mut state = State::new();
        state.handle = Some(handle.clone());
        state
    })
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn renders_without_a_device_list() {
        let mut rt = Runtime::new(State::new(), view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("topbar").is_some());
        assert!(rt.find("local-pane").is_some());
        assert!(rt.find("remote-pane").is_some());
    }

    #[test]
    fn narrow_layout_switches_to_tabs() {
        let mut rt = Runtime::new(State::new(), view, (420.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("tab-local").is_some());
        assert!(rt.find("tab-remote").is_some());
        let (x, y) = rt.find("tab-remote").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.mobile_tab == MobileTab::Remote);
    }

    #[test]
    fn selects_a_device_on_press() {
        let mut state = State::new();
        state.devices.push(DiscoveredDevice {
            info: filink_protocol::DeviceInfo {
                alias: "Test".into(),
                version: "0.1".into(),
                device_model: None,
                device_type: filink_protocol::DeviceType::Desktop,
                fingerprint: "fp-test".into(),
                port: 53317,
                protocol: "http".into(),
                capabilities: Default::default(),
            },
            addresses: vec!["127.0.0.1".parse().unwrap()],
            last_seen: 0,
        });
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("device-fp-test").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected_device.as_deref(), Some("fp-test"));
    }

    #[test]
    fn folders_are_copyable_too() {
        // Selecting a folder in either pane must arm the copy buttons and not
        // be refused by the command layer (folders are copied recursively).
        let mut state = State::new();
        seed_demo(&mut state);
        state.local.selected = Some("/Документы".into());
        state.remote.selected = Some("/Видео".into());
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);

        // Both buttons are real, enabled buttons (they carry a press handler).
        let elements = rt.elements();
        for key in ["upload", "download"] {
            let el = elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} button missing"));
            assert!(!el.disabled, "{key} should be enabled for a folder");
        }

        rt.state.toast = None;
        rt.state.upload_selected();
        rt.state.download_selected();
        assert!(rt.state.toast.is_none(), "folder copy must not be refused");
    }

    #[test]
    fn changing_the_share_root_resets_the_local_pane() {
        let mut state = State::new();
        seed_demo(&mut state);
        assert!(!state.local.entries.is_empty());
        state.handle_response(Response::Config(Ok(filink_core::Config {
            alias: "Legion-PC".into(),
            shared_root: std::path::PathBuf::from("D:\\Files"),
            port: 53317,
            allow_writes: false,
        })));
        assert_eq!(
            state.status.as_ref().map(|st| st.root.as_str()),
            Some("D:\\Files")
        );
        assert_eq!(state.status.as_ref().map(|st| st.writable), Some(false));
        // The old listing belonged to the previous root.
        assert!(state.local.entries.is_empty());
        assert_eq!(state.local.path, "/");
        assert!(state.local.loading);
    }

    #[test]
    fn settings_dialog_offers_folder_picker_and_write_switch() {
        let mut state = State::new();
        seed_demo(&mut state);
        open_settings(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("settings-alias").is_some());
        assert!(rt.find("settings-pick-folder").is_some());
        let (x, y) = rt.find("settings-writable").expect("write switch");
        assert!(rt.state.status.as_ref().unwrap().writable);

        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        // The switch flips the core setting through `SetShare`; until the
        // worker answers, the toast already tells the user what happened.
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("выключена")),
            "toast: {:?}",
            rt.state.toast
        );
        assert!(rt.state.status.as_ref().unwrap().writable);
    }

    fn click(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} not found"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn new_folder_prompt_validates_and_closes() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);

        click(&mut rt, "local-mkdir");
        let prompt = rt.state.prompt.as_ref().expect("prompt opened");
        assert!(prompt.kind == PromptKind::MkDir && prompt.side == OpSide::Local);
        assert_eq!(prompt.path, "/");
        rt.frame(0.0);
        assert!(rt.find("prompt-input").is_some());

        // A name with a path separator is rejected and the dialog stays open.
        rt.state.prompt_edit.replace_text("a/b");
        click(&mut rt, "prompt-ok");
        assert!(rt.state.prompt.is_some(), "invalid name must keep the dialog");
        assert!(
            rt.state.toast.as_ref().is_some_and(|t| t.error && t.text.contains("Недопустимое")),
            "toast: {:?}",
            rt.state.toast
        );

        // A good name closes the dialog (the command goes to the worker).
        rt.state.toast = None;
        rt.state.prompt_edit.replace_text("Отчёты");
        click(&mut rt, "prompt-ok");
        assert!(rt.state.prompt.is_none());
        assert!(rt.state.toast.is_none());

        // Escape closes the dialog without doing anything.
        click(&mut rt, "local-mkdir");
        assert!(rt.state.prompt.is_some());
        rt.key(rune::KeyEvent { key: Key::Escape, mods: rune::Mods::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.prompt.is_none());
    }

    #[test]
    fn rename_prefills_the_current_name() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        click(&mut rt, "local-rename");
        let prompt = rt.state.prompt.as_ref().expect("rename prompt");
        assert!(prompt.kind == PromptKind::Rename && prompt.side == OpSide::Local);
        assert_eq!(prompt.path, "/отчёт.pdf");
        assert_eq!(rt.state.prompt_edit.text, "отчёт.pdf");
        click(&mut rt, "prompt-cancel");
        assert!(rt.state.prompt.is_none());
    }

    #[test]
    fn typed_paths_resolve_absolute_relative_and_parent() {
        assert_eq!(resolve_typed_path("/", "/docs/Фото").unwrap(), "/docs/Фото");
        assert_eq!(resolve_typed_path("/docs", "Фото").unwrap(), "/docs/Фото");
        assert_eq!(resolve_typed_path("/docs/Фото", "..").unwrap(), "/docs");
        assert_eq!(resolve_typed_path("/docs", r"..\Фото").unwrap(), "/Фото");
        assert_eq!(resolve_typed_path("/docs", "../../..").unwrap(), "/");
        assert_eq!(resolve_typed_path("/docs", "  ./a//b/  ").unwrap(), "/docs/a/b");
        assert!(resolve_typed_path("/docs", "   ").is_err());
        assert!(resolve_typed_path("/docs", "bad:name").is_err());
    }

    #[test]
    fn breadcrumb_segments_cover_every_level() {
        let segments = path_segments("/Документы/Фото");
        let labels: Vec<&str> = segments.iter().map(|(label, _)| label.as_str()).collect();
        let paths: Vec<&str> = segments.iter().map(|(_, path)| path.as_str()).collect();
        assert_eq!(labels, vec!["/", "Документы", "Фото"]);
        assert_eq!(paths, vec!["/", "/Документы", "/Документы/Фото"]);
    }

    #[test]
    fn back_and_forward_walk_the_local_history() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.navigate_local("/Документы");
        assert_eq!(state.local.history_back, vec!["/"]);
        assert!(state.local.history_forward.is_empty());

        let page = |path: &str| {
            Response::Local(Ok(filink_protocol::BrowseResponse {
                path: path.into(),
                parent: filink_protocol::parent_of(path),
                entries: Vec::new(),
                total: 0,
                offset: 0,
                limit: filink_protocol::DEFAULT_PAGE_SIZE,
            }))
        };
        state.handle_response(page("/Документы"));
        assert_eq!(state.local.path, "/Документы");

        state.local_back();
        assert!(state.local.history_back.is_empty());
        assert_eq!(state.local.history_forward, vec!["/Документы"]);
        state.handle_response(page("/"));
        assert_eq!(state.local.path, "/");

        state.local_forward();
        assert_eq!(state.local.history_back, vec!["/"]);
        assert!(state.local.history_forward.is_empty());
    }

    #[test]
    fn path_bar_switches_to_an_inline_editor() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("local-path-edit").is_some());
        assert!(rt.find("local-crumb-0").is_some());

        click(&mut rt, "local-path-edit");
        assert!(rt.state.path_edit.is_some());
        rt.frame(0.0);
        assert!(rt.find("local-path-input").is_some());

        // Escape closes the editor without navigating.
        rt.key(rune::KeyEvent { key: Key::Escape, mods: rune::Mods::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.path_edit.is_none());
    }

    #[test]
    fn parent_row_goes_one_folder_up() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.local.path = "/Документы".into();
        state.local.parent = Some("/".into());
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("l-parent").is_some());
        assert!(rt.find("r-parent").is_none(), "root has no parent row");

        click(&mut rt, "l-parent");
        assert_eq!(rt.state.active_side, OpSide::Local);
        assert_eq!(rt.state.local.history_back, vec!["/Документы"]);
        assert!(rt.state.local.loading);
    }

    #[test]
    fn parent_row_shows_in_an_empty_folder() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.local.path = "/Документы".into();
        state.local.parent = Some("/".into());
        state.local.entries.clear();
        state.local.total = 0;
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("l-parent").is_some());
    }

    #[test]
    fn hidden_entries_are_filtered_by_default_and_toggle_shows_them() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut hidden_local = state.local.entries[0].clone();
        hidden_local.name = ".secret".into();
        hidden_local.path = "/.secret".into();
        hidden_local.hidden = true;
        state.local.entries.push(hidden_local);
        state.local.total = state.local.entries.len() as u64;
        let mut hidden_remote = state.remote.entries[0].clone();
        hidden_remote.name = ".config".into();
        hidden_remote.path = "/.config".into();
        hidden_remote.hidden = true;
        state.remote.entries.push(hidden_remote);
        state.remote.total = state.remote.entries.len() as u64;

        assert!(!state.show_hidden, "hidden entries are off by default");
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("l-/Документы").is_some());
        assert!(rt.find("r-/Видео").is_some());
        assert!(rt.find("l-/.secret").is_none());
        assert!(rt.find("r-/.config").is_none());
        assert!(rt.find("toggle-hidden").is_some());

        click(&mut rt, "toggle-hidden");
        assert!(rt.state.show_hidden);
        assert!(rt.find("l-/.secret").is_some());
        assert!(rt.find("r-/.config").is_some());

        click(&mut rt, "toggle-hidden");
        assert!(!rt.state.show_hidden);
        assert!(rt.find("l-/.secret").is_none());
        assert!(rt.find("r-/.config").is_none());
    }

    #[test]
    fn hiding_hidden_entries_clears_their_selection() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.show_hidden = true;
        let mut hidden = state.local.entries[0].clone();
        hidden.name = ".secret".into();
        hidden.path = "/.secret".into();
        hidden.hidden = true;
        state.local.entries.push(hidden);
        state.local.selected = Some("/.secret".into());

        state.toggle_hidden();
        assert!(!state.show_hidden);
        assert_eq!(state.local.selected, None);
        assert!(state.local.selected_entry(state.show_hidden).is_none());

        // Even a stale hidden selection cannot be renamed while hidden.
        state.local.selected = Some("/.secret".into());
        state.open_rename(OpSide::Local);
        assert!(state.prompt.is_none());
    }

    #[test]
    fn folder_with_only_hidden_entries_looks_empty_by_default() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut hidden = state.local.entries[0].clone();
        hidden.name = ".secret".into();
        hidden.path = "/.secret".into();
        hidden.hidden = true;
        state.local.entries = vec![hidden];
        state.local.total = 1;
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("l-/.secret").is_none());
        assert!(rt.find("empty").is_some());
    }

    #[test]
    fn delete_asks_for_confirmation() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        click(&mut rt, "remote-delete");
        let confirm = rt.state.confirm_delete.as_ref().expect("confirm opened");
        assert!(confirm.side == OpSide::Remote);
        assert_eq!(confirm.entry.name, "архив.zip");
        // Cancelling keeps everything as it was.
        click(&mut rt, "delete-cancel");
        assert!(rt.state.confirm_delete.is_none());
        // Confirming closes the dialog.
        click(&mut rt, "remote-delete");
        click(&mut rt, "delete-ok");
        assert!(rt.state.confirm_delete.is_none());
    }

    #[test]
    fn live_transfers_show_a_cancel_button() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        // Active (t1) and queued (t2) transfers can be cancelled; finished
        // (t3, t4) ones cannot. The cancelled demo transfer (t4) offers retry.
        assert!(rt.find("cancel-t1").is_some());
        assert!(rt.find("cancel-t2").is_some());
        assert!(rt.find("cancel-t3").is_none());
        assert!(rt.find("cancel-t4").is_none());
        assert!(rt.find("retry-t4").is_some());
        assert!(rt.find("retry-t3").is_none());
        assert!(rt.find("retry-t1").is_none());
        // Clicking retry queues a fresh attempt at the front.
        click(&mut rt, "retry-t4");
        assert_eq!(rt.state.transfers.len(), 5);
        assert_eq!(rt.state.transfers[0].status, TransferStatus::Queued);
        assert!(rt.state.transfers[0].id != "t4");
        assert_eq!(rt.state.transfers[0].path, "/письмо.txt");
    }

    #[test]
    fn transfer_status_transitions_are_deduplicated() {
        let mut state = State::new();
        let response = |entries: Vec<FileEntry>| Response::Local(Ok(filink_protocol::BrowseResponse {
            path: "/".into(),
            parent: None,
            entries,
            total: 0,
            offset: 0,
            limit: 500,
        }));

        // Event path: queued -> active (progress) -> done (event), then the
        // duplicate worker response must not refresh the pane or toast again.
        let id = state.queue_transfer(Direction::Download, "/f.bin", None);
        assert_eq!(state.transfers[0].status, TransferStatus::Queued);
        state.handle_event(CoreEvent::TransferProgress {
            id: id.clone(),
            direction: Direction::Download,
            path: "/f.bin".into(),
            done: 40,
            total: 100,
        });
        assert_eq!(state.transfers[0].status, TransferStatus::Active);
        assert_eq!(state.transfers[0].done, 40);
        state.handle_event(CoreEvent::TransferDone {
            id: id.clone(),
            direction: Direction::Download,
            path: "/f.bin".into(),
        });
        assert_eq!(state.transfers[0].status, TransferStatus::Done);
        assert!(state.local.loading, "a finished download refreshes the pane");
        state.handle_response(response(Vec::new()));
        assert!(!state.local.loading);
        state.toast = None;
        state.handle_response(Response::Transfer {
            id,
            outcome: TransferOutcome::Done("/f.bin".into()),
        });
        assert!(!state.local.loading, "duplicate Done must not refresh again");
        assert!(state.toast.is_none());

        // Response-only cancel: the task was cancelled while still queued and
        // never emitted a core event.
        let id = state.queue_transfer(Direction::Upload, "/queued.bin", None);
        state.handle_response(Response::Transfer {
            id,
            outcome: TransferOutcome::Cancelled,
        });
        assert_eq!(state.transfers[0].status, TransferStatus::Cancelled);
        assert!(state.toast.is_none(), "cancelling is not an error toast");

        // Event cancel, then a duplicate response cancel: stays cancelled.
        let id = state.queue_transfer(Direction::Download, "/slow.bin", None);
        state.handle_event(CoreEvent::TransferCancelled {
            id: id.clone(),
            direction: Direction::Download,
            path: "/slow.bin".into(),
        });
        assert_eq!(state.transfers[0].status, TransferStatus::Cancelled);
        state.handle_response(Response::Transfer {
            id,
            outcome: TransferOutcome::Cancelled,
        });
        assert_eq!(state.transfers[0].status, TransferStatus::Cancelled);

        // Response-only failure (e.g. the time limit) marks the transfer failed
        // and tells the user once.
        let id = state.queue_transfer(Direction::Download, "/stuck.bin", None);
        state.handle_response(Response::Transfer {
            id,
            outcome: TransferOutcome::Failed("время вышло".into()),
        });
        assert_eq!(
            state.transfers[0].status,
            TransferStatus::Failed("время вышло".into())
        );
        assert!(state.toast.as_ref().is_some_and(|t| t.error && t.text.contains("время вышло")));
    }

    /// Headless end-to-end check of the UI state against the real Tokio
    /// worker: the UI's core browses a local folder, then a `Core` peer is
    /// discovered and a file is downloaded from it into the UI's own share.
    ///
    /// The download uses a local peer core bound to loopback and started only
    /// after discovery (see `Core::browse` / `Core::download` in
    /// `filink-core`), so the test also exercises the UI's `Service` command
    /// pump, the event stream (`TransferProgress` / `TransferDone`), and the
    /// destination refresh. Requires the network core to start
    /// (port 53317/UDP+TCP): when the port or multicast is blocked, skip with
    /// `FILINK_E2E=0`.
    #[test]
    fn service_bridge_browses_and_downloads() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
            )
            .try_init();
        if std::env::var("FILINK_E2E").map(|v| v == "0").unwrap_or(false) {
            return;
        }
        use filink_core::Core;
        use std::time::{Duration, Instant};

        let base = std::env::temp_dir().join(format!("filink-app-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let peer_share = base.join("peer-share");
        let local_share = base.join("local-share");
        std::fs::create_dir_all(&peer_share).unwrap();
        std::fs::create_dir_all(&local_share).unwrap();
        let payload = "привет, мир";
        std::fs::write(peer_share.join("hello.txt"), payload).unwrap();
        // A nested folder on the peer for the recursive download check.
        std::fs::create_dir_all(peer_share.join("docs").join("nested")).unwrap();
        std::fs::write(peer_share.join("docs").join("readme.txt"), "read me").unwrap();
        std::fs::write(peer_share.join("docs").join("nested").join("deep.txt"), "deep").unwrap();
        std::fs::write(local_share.join("local.txt"), "local file").unwrap();
        // A big file so a transfer stays in flight long enough to observe.
        std::fs::write(peer_share.join("blob.bin"), vec![7u8; 48 * 1024 * 1024]).unwrap();

        // The peer is a second real core (the UI never drives it). It announces
        // over the same multicast group and serves its share over HTTP. Keep
        // its runtime alive for the whole test: dropping it would stop the
        // peer's discovery task and the peer would fall silent.
        let peer_rt = tokio::runtime::Runtime::new().unwrap();
        let peer = peer_rt.block_on(async {
            let peer = Core::new(base.join("peer-core")).unwrap();
            peer.set_share(peer_share.clone(), true).await.unwrap();
            peer.set_alias("FILINK-TEST-PEER".into()).await.unwrap();
            peer.start().await.unwrap();
            peer
        });

        // The UI side: State + Service + worker core in a private config dir.
        // Pre-seed `config.json` so the core boots with the private share and
        // does not need a restart (two cores on one host already share the
        // multicast port; a third socket would steal unicast replies).
        let ui_dir = base.join("ui-core");
        std::fs::create_dir_all(&ui_dir).unwrap();
        let config = serde_json::json!({
            "alias": "FILINK-TEST-UI",
            "sharedRoot": local_share,
            "port": 53317,
            "allowWrites": true,
        });
        std::fs::write(ui_dir.join("config.json"), config.to_string()).unwrap();

        let mut state = State::new();
        state.service = Some(Service::start(ui_dir));

        let wait_until = |state: &mut State, cond: &mut dyn FnMut(&mut State) -> bool, timeout: Duration| -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                state.pump();
                if cond(state) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            false
        };

        assert!(
            wait_until(&mut state, &mut |s| s.status.is_some(), Duration::from_secs(10)),
            "initial snapshot should arrive"
        );

        // Local browse through the bridge.
        state.local.loading = true;
        state.send(Command::BrowseLocal { path: "/".into() });
        assert!(
            wait_until(
                &mut state,
                &mut |s| !s.local.loading && s.local.entries.iter().any(|e| e.name == "local.txt"),
                Duration::from_secs(10),
            ),
            "local browse should list the private share, toast: {:?}",
            state.toast
        );

        // Wait for the peer to be discovered over multicast. Both cores
        // announce a startup burst; the peer's next heartbeat is 8 s away, so
        // allow for the TTL.
        let discovered = wait_until(
            &mut state,
            &mut |s| s.devices.iter().any(|d| d.info.alias == "FILINK-TEST-PEER"),
            Duration::from_secs(25),
        );
        if !discovered {
            // No multicast on this machine: the local part above still ran.
            state.send(Command::Stop);
            std::thread::sleep(Duration::from_millis(200));
            let _ = peer.stop();
            let _ = std::fs::remove_dir_all(&base);
            eprintln!(
                "skipping peer part: multicast discovery unavailable (status: {:?}, devices seen: {}, last toast: {:?})",
                state.status.as_ref().map(|s| (s.running, s.port)),
                state.devices.len(),
                state.toast.as_ref().map(|t| &t.text),
            );
            return;
        }

        let fp = state
            .devices
            .iter()
            .find(|d| d.info.alias == "FILINK-TEST-PEER")
            .unwrap()
            .info
            .fingerprint
            .clone();
        state.select_device(&fp);
        assert!(
            wait_until(
                &mut state,
                &mut |s| !s.remote.loading && s.remote.entries.len() == 3,
                Duration::from_secs(10),
            ),
            "remote browse should list the peer's folder, toast: {:?}",
            state.toast
        );
        assert!(state.remote.entries.iter().any(|e| e.name == "hello.txt"));
        assert!(state.remote.entries.iter().any(|e| e.name == "docs" && e.kind == EntryKind::Directory));
        assert!(state.remote.entries.iter().any(|e| e.name == "blob.bin"));

        // Select the file and click the "download" button, exactly as the UI does.
        state.remote.selected = Some("/hello.txt".into());
        state.download_selected();
        assert!(
            wait_until(
                &mut state,
                &mut |s| s.transfers.iter().any(|t| t.status == TransferStatus::Done),
                Duration::from_secs(20),
            ),
            "download should finish, transfers: {:?}",
            state.transfers
        );
        assert_eq!(
            std::fs::read_to_string(local_share.join("hello.txt")).unwrap(),
            payload
        );

        // Now select the folder and copy it too: it must arrive recursively.
        state.transfers.clear();
        state.remote.selected = Some("/docs".into());
        state.download_selected();
        assert!(
            wait_until(
                &mut state,
                &mut |s| s.transfers.iter().any(|t| t.status == TransferStatus::Done),
                Duration::from_secs(20),
            ),
            "folder download should finish, transfers: {:?}",
            state.transfers
        );
        assert_eq!(
            std::fs::read_to_string(local_share.join("docs").join("readme.txt")).unwrap(),
            "read me"
        );
        assert_eq!(
            std::fs::read_to_string(local_share.join("docs").join("nested").join("deep.txt")).unwrap(),
            "deep"
        );

        // ---- mutations through the same UI entry points ------------------

        // Local: new folder, then delete it through the confirm dialog.
        state.open_mkdir(OpSide::Local);
        state.prompt_edit.replace_text("created-by-ui");
        state.submit_prompt();
        assert!(
            wait_until(
                &mut state,
                &mut |s| local_share.join("created-by-ui").is_dir()
                    && s.local.entries.iter().any(|e| e.name == "created-by-ui"),
                Duration::from_secs(10),
            ),
            "local mkdir should land and refresh the pane, toast: {:?}",
            state.toast
        );
        state.local.selected = Some("/created-by-ui".into());
        state.ask_delete(OpSide::Local);
        state.confirm_delete_now();
        assert!(
            wait_until(
                &mut state,
                &mut |_| !local_share.join("created-by-ui").exists(),
                Duration::from_secs(10),
            ),
            "local delete should remove the folder, toast: {:?}",
            state.toast
        );

        // Remote: browse into /docs, rename a file, delete it, make a folder.
        state.load_remote("/docs");
        assert!(
            wait_until(
                &mut state,
                &mut |s| !s.remote.loading
                    && s.remote.entries.iter().any(|e| e.name == "readme.txt"),
                Duration::from_secs(10),
            ),
            "remote /docs should list readme.txt, toast: {:?}",
            state.toast
        );
        state.remote.selected = Some("/docs/readme.txt".into());
        state.open_rename(OpSide::Remote);
        state.prompt_edit.replace_text("guide.txt");
        state.submit_prompt();
        assert!(
            wait_until(
                &mut state,
                &mut |s| peer_share.join("docs").join("guide.txt").is_file()
                    && s.remote.entries.iter().any(|e| e.name == "guide.txt"),
                Duration::from_secs(10),
            ),
            "remote rename should land on the peer and refresh the pane, toast: {:?}",
            state.toast
        );
        state.remote.selected = Some("/docs/guide.txt".into());
        state.ask_delete(OpSide::Remote);
        state.confirm_delete_now();
        assert!(
            wait_until(
                &mut state,
                &mut |_| !peer_share.join("docs").join("guide.txt").exists(),
                Duration::from_secs(10),
            ),
            "remote delete should remove the file, toast: {:?}",
            state.toast
        );
        state.open_mkdir(OpSide::Remote);
        state.prompt_edit.replace_text("from-ui");
        state.submit_prompt();
        assert!(
            wait_until(
                &mut state,
                &mut |_| peer_share.join("docs").join("from-ui").is_dir(),
                Duration::from_secs(10),
            ),
            "remote mkdir should create the folder on the peer, toast: {:?}",
            state.toast
        );

        // ---- transfer queue: browsing is not blocked, transfers cancel ----

        state.load_remote("/");
        assert!(
            wait_until(
                &mut state,
                &mut |s| !s.remote.loading && s.remote.entries.iter().any(|e| e.name == "blob.bin"),
                Duration::from_secs(10),
            ),
            "root listing with blob.bin expected, toast: {:?}",
            state.toast
        );

        // Start the big download, then browse the local folder right away.
        state.transfers.clear();
        state.remote.selected = Some("/blob.bin".into());
        state.download_selected();
        let blob_id = state.transfers[0].id.clone();
        state.local.loading = true;
        state.send(Command::BrowseLocal { path: "/".into() });
        assert!(
            wait_until(&mut state, &mut |s| !s.local.loading, Duration::from_secs(5)),
            "local browse should answer while the transfer runs"
        );
        // A serial worker would only answer this after the whole copy finished.
        let blob = state.transfers.iter().find(|t| t.id == blob_id).unwrap();
        assert!(
            blob.status.is_live(),
            "browse answered only after the transfer finished ({}); transfers block the worker",
            if blob.status == TransferStatus::Done { "done" } else { "settled" }
        );

        // Cancel it: the transfer stops being live, no partial file remains.
        state.cancel_transfer(&blob_id);
        assert!(
            wait_until(
                &mut state,
                &mut |s| s
                    .transfers
                    .iter()
                    .any(|t| t.id == blob_id && t.status == TransferStatus::Cancelled),
                Duration::from_secs(10),
            ),
            "cancelled transfer should be reported, transfers: {:?}",
            state.transfers
        );
        // Give a late cleanup a moment, then make sure nothing half-written stays.
        assert!(
            wait_until(
                &mut state,
                &mut |_| !local_share.join("blob.bin").exists(),
                Duration::from_secs(5),
            ),
            "cancelled download left a partial blob.bin behind"
        );
        // The worker is still responsive after the cancel.
        state.local.loading = true;
        state.send(Command::BrowseLocal { path: "/".into() });
        assert!(
            wait_until(&mut state, &mut |s| !s.local.loading, Duration::from_secs(5)),
            "browse after cancel should answer"
        );

        // Retry the cancelled transfer: the worker resumes from the staging
        // part it kept and the full 48-MB file lands in the local share.
        state.retry_transfer(&blob_id);
        let retry = state.transfers[0].clone();
        assert_eq!(retry.status, TransferStatus::Queued);
        assert_ne!(retry.id, blob_id);
        assert!(
            wait_until(
                &mut state,
                &mut |s| s
                    .transfers
                    .iter()
                    .any(|t| t.id == retry.id && t.status == TransferStatus::Done),
                Duration::from_secs(30),
            ),
            "retried download should finish, transfers: {:?}",
            state.transfers
        );
        let blob = std::fs::read(local_share.join("blob.bin")).unwrap();
        assert_eq!(blob.len(), 48 * 1024 * 1024);
        assert!(blob[..4096].iter().all(|b| *b == 7));
        assert!(blob[blob.len() - 4096..].iter().all(|b| *b == 7));
        // The refreshed local listing shows the finished file and never the
        // staging folder; the old cancelled entry is kept in the strip.
        assert!(
            wait_until(
                &mut state,
                &mut |s| !s.local.loading && s.local.entries.iter().any(|e| e.name == "blob.bin"),
                Duration::from_secs(5),
            ),
            "refreshed local listing with blob.bin expected"
        );
        let listing = state.local.entries.iter().all(|e| e.name != ".filink-parts");
        assert!(listing, "staging folder must not be listed");
        assert!(state.transfers.iter().any(|t| t.id == blob_id && t.status == TransferStatus::Cancelled));

        state.send(Command::Stop);
        std::thread::sleep(Duration::from_millis(200));
        let _ = peer.stop();
        drop(state);
        let _ = std::fs::remove_dir_all(&base);
    }
}
