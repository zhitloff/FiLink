#![forbid(unsafe_code)]

//! FiLink — LAN file commander.
//!
//! All UI lives here as plain Rust view functions over one owned `State`
//! struct; the network core runs on a Tokio worker (see `service.rs`) and
//! talks to the UI through channels drained in `AppSpec::poll`.

mod service;

use filink_core::{
    CoreEvent, Direction, ServerStatus, ShareAccess, SharedFolder, ThemePreference,
    clamp_ui_scale,
};
use filink_discovery::DiscoveredDevice;
use filink_protocol::{EntryKind, FileEntry};
use std::time::Duration;

use rune::tok::{Theme, radius, type_};
use rune::{
    App, AppHandle, AppSpec, Chrome, CloseResponse, Color, ColorScheme, Cursor, Cx, El,
    FileDialogOptions,
    Key, KeyEvent, LineCap, LoginItemError, LoginItemOptions, LoginItemStatus, ScrollSpec, Shape,
    TextEdit, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec, Tx, WakeKey, canvas, col, el, row,
    spacer, text, text_input,
};
use rune_kit::{ScrollBar, ScrollBarStyle};

use service::{Command, Response, Service, TransferOutcome, format_age, format_size, now_ms};

/// Theme palette plus the semantic accent/status colours used by the views.
/// Derefs to Rune's [`Theme`] so every `t.bg` / `t.card` / ... token keeps
/// working while accent and status colours can differ per appearance.
#[derive(Clone, Copy)]
struct AppTheme {
    base: Theme,
    accent: Color,
    /// Background of a selected file/folder row. The light theme needs a
    /// stronger tint than the dark one to stay clearly visible on white.
    selection: Color,
    danger: Color,
    ok: Color,
}

impl std::ops::Deref for AppTheme {
    type Target = Theme;

    fn deref(&self) -> &Theme {
        &self.base
    }
}

/// Balanced "slate" themes: the dark one is a soft blue-grey charcoal instead
/// of near-black, and the light one uses muted paper tones instead of pure
/// white. Both share the same accent and semantic colours.
fn app_theme(dark: bool) -> AppTheme {
    if dark {
        return AppTheme {
            base: Theme {
                bg: Color::srgb_u8(0x23, 0x28, 0x30),
                card: Color::srgb_u8(0x2c, 0x32, 0x3c),
                card_border: Color::srgb_u8(0x41, 0x49, 0x58),
                text: Color::srgb_u8(0xe6, 0xea, 0xf0),
                text_secondary: Color::srgb_u8(0xa3, 0xad, 0xbb),
                separator: Color::srgb_u8(0x3a, 0x41, 0x4e),
                control_track: Color::srgb_u8(0x41, 0x49, 0x58),
                control_off: Color::srgb_u8(0x4a, 0x52, 0x62),
                indicator: Color::srgb_u8(0x5b, 0x9b, 0xff),
                knob: Color::srgb_u8(0xf4, 0xf6, 0xfa),
                hover: Color::srgba_u8(0xff, 0xff, 0xff, 0x12),
                press: Color::srgba_u8(0xff, 0xff, 0xff, 0x22),
                shadow: Color::srgba_u8(0x00, 0x00, 0x00, 0xa0),
                shadow_soft: Color::srgba_u8(0x00, 0x00, 0x00, 0x60),
                edge: Color::srgba_u8(0x00, 0x00, 0x00, 0x70),
                knob_shadow: Color::srgba_u8(0x00, 0x00, 0x00, 0x60),
            },
            accent: Color::srgb_u8(0x5b, 0x9b, 0xff),
            selection: Color::srgba_u8(0x5b, 0x9b, 0xff, 0x40),
            danger: Color::srgb_u8(0xf0, 0x7a, 0x7a),
            ok: Color::srgb_u8(0x8f, 0xd1, 0x9a),
        };
    }
    AppTheme {
        base: Theme {
            bg: Color::srgb_u8(0xe1, 0xe5, 0xec),
            card: Color::srgb_u8(0xee, 0xf1, 0xf5),
            card_border: Color::srgb_u8(0xc5, 0xcd, 0xd9),
            text: Color::srgb_u8(0x20, 0x26, 0x30),
            text_secondary: Color::srgb_u8(0x56, 0x62, 0x73),
            separator: Color::srgb_u8(0xcd, 0xd4, 0xdf),
            control_track: Color::srgb_u8(0xc9, 0xd0, 0xdc),
            control_off: Color::srgb_u8(0xbc, 0xc5, 0xd3),
            indicator: Color::srgb_u8(0x2f, 0x6f, 0xe0),
            knob: Color::srgb_u8(0xff, 0xff, 0xff),
            hover: Color::srgba_u8(0x20, 0x26, 0x30, 0x10),
            press: Color::srgba_u8(0x20, 0x26, 0x30, 0x1f),
            shadow: Color::srgba_u8(0x1e, 0x26, 0x34, 0x30),
            shadow_soft: Color::srgba_u8(0x1e, 0x26, 0x34, 0x16),
            edge: Color::srgba_u8(0x1e, 0x26, 0x34, 0x38),
            knob_shadow: Color::srgba_u8(0x1e, 0x26, 0x34, 0x48),
        },
        accent: Color::srgb_u8(0x2f, 0x6f, 0xe0),
        selection: Color::srgba_u8(0x2f, 0x6f, 0xe0, 0x48),
        danger: Color::srgb_u8(0xc9, 0x47, 0x43),
        ok: Color::srgb_u8(0x2f, 0x9e, 0x63),
    }
}

/// Desktop for two panes; below this the layout stacks into a single column
/// with tabs (planned mobile/portrait mode).
const WIDE_BREAKPOINT: f32 = 760.0;

/// Key for the periodic poll timer.
const POLL_WAKE: WakeKey = WakeKey::new(1);

/// Preset interface scales offered in the settings dialog (1.0 = 100 %).
const SCALE_CHOICES: &[(&str, f32)] = &[
    ("settings-scale-80", 0.8),
    ("settings-scale-90", 0.9),
    ("settings-scale-100", 1.0),
    ("settings-scale-110", 1.1),
    ("settings-scale-125", 1.25),
    ("settings-scale-150", 1.5),
];

/// Flag stored in the system login item: the autostarted instance starts in
/// the tray without showing the main window.
const HIDDEN_FLAG: &str = "--hidden";

/// Identity used for the per-user login item (`HKCU\...\Run` on Windows and
/// the XDG autostart file on Linux).
const AUTOSTART_APP_ID: &str = "FiLink";

/// Tray menu item ids.
const TRAY_SHOW_ID: &str = "show";
const TRAY_QUIT_ID: &str = "quit";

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
    /// Smoothed copy speed in bytes per second, measured between progress
    /// events. Zero until there are two progress samples.
    speed_bps: f64,
    /// Time of the last progress sample (or queue time before the first one).
    sample_ms: u64,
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
    /// Primary (and most recently clicked) selected entry.
    selected: Option<String>,
    /// Additional entries selected with Ctrl+click.
    multi_selected: std::collections::BTreeSet<String>,
    /// Whether the `[..]` parent row is the keyboard/pointer selection.
    parent_selected: bool,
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

    fn is_selected(&self, path: &str) -> bool {
        self.selected.as_deref() == Some(path) || self.multi_selected.contains(path)
    }

    fn selected_entries(&self, show_hidden: bool) -> Vec<&FileEntry> {
        self.visible_entries(show_hidden)
            .filter(|e| self.is_selected(&e.path))
            .collect()
    }

    /// Plain click replaces the selection with a single entry.
    fn select_only(&mut self, path: &str) {
        self.selected = Some(path.to_string());
        self.multi_selected.clear();
        self.parent_selected = false;
    }

    /// Ctrl+click toggles an entry in the multi-selection.
    fn toggle_selected(&mut self, path: &str) {
        self.parent_selected = false;
        if self.is_selected(path) {
            if self.selected.as_deref() == Some(path) {
                self.selected = self.multi_selected.iter().next().cloned();
                if let Some(next) = self.selected.clone() {
                    self.multi_selected.remove(&next);
                }
            } else {
                self.multi_selected.remove(path);
            }
        } else if self.selected.is_none() {
            self.selected = Some(path.to_string());
        } else {
            self.multi_selected.insert(path.to_string());
        }
    }

    fn clear_selection(&mut self) {
        self.selected = None;
        self.multi_selected.clear();
        self.parent_selected = false;
    }

    /// Put the selection/focus on the top row of the listing: the `[..]`
    /// parent row when there is one, otherwise the first visible entry.
    fn select_top(&mut self, show_hidden: bool) {
        self.multi_selected.clear();
        if self.parent.is_some() {
            self.selected = None;
            self.parent_selected = true;
        } else {
            let first = self
                .visible_entries(show_hidden)
                .next()
                .map(|entry| entry.path.clone());
            self.parent_selected = false;
            self.selected = first;
        }
    }

    /// Move the single selection with ArrowUp/ArrowDown through the visible
    /// entries and the optional `[..]` parent row.
    fn step_selection(&mut self, show_hidden: bool, step: i32) {
        let paths: Vec<String> = self
            .visible_entries(show_hidden)
            .map(|e| e.path.clone())
            .collect();
        let has_parent = self.parent.is_some();
        let parent_offset = usize::from(has_parent);
        let len = paths.len() + parent_offset;
        if len == 0 {
            return;
        }
        let current = if self.parent_selected && has_parent {
            Some(0)
        } else {
            let anchor = self.selected.as_ref().or_else(|| self.multi_selected.iter().next());
            anchor
                .and_then(|sel| paths.iter().position(|p| p == sel))
                .map(|index| index + parent_offset)
        };
        let next = match current {
            Some(index) => (index as i32 + step).clamp(0, len as i32 - 1) as usize,
            None if step >= 0 => 0,
            None => len - 1,
        };
        self.multi_selected.clear();
        if has_parent && next == 0 {
            self.selected = None;
            self.parent_selected = true;
        } else {
            self.parent_selected = false;
            self.selected = Some(paths[next - parent_offset].clone());
        }
    }

    /// Drop selected paths that are no longer present (or became hidden).
    fn prune_selection(&mut self, show_hidden: bool) {
        let invalid: Vec<String> = self
            .selected
            .iter()
            .chain(self.multi_selected.iter())
            .filter(|path| {
                !self.entries.iter().any(|e| {
                    &e.path == *path && (show_hidden || !e.hidden)
                })
            })
            .cloned()
            .collect();
        if invalid.is_empty() {
            return;
        }
        let invalid: std::collections::BTreeSet<&String> = invalid.iter().collect();
        if self.selected.as_ref().is_some_and(|p| invalid.contains(p)) {
            self.selected = None;
        }
        self.multi_selected.retain(|p| !invalid.contains(p));
        if self.selected.is_none()
            && let Some(next) = self.multi_selected.iter().next().cloned()
        {
            self.multi_selected.remove(&next);
            self.selected = Some(next);
        }
        if self.selected.is_none() && self.multi_selected.is_empty() && self.parent.is_none() {
            self.parent_selected = false;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptKind {
    Rename,
    /// Android has no path-based folder picker, so the path is typed in-app.
    AddShare,
}

/// A rename or add-share dialog in progress.
struct Prompt {
    kind: PromptKind,
    side: OpSide,
    /// The entry being renamed (empty for [`PromptKind::AddShare`]).
    path: String,
}

/// A pending delete confirmation.
struct DeleteConfirm {
    side: OpSide,
    entries: Vec<FileEntry>,
}

struct State {
    ready: bool,
    status: Option<ServerStatus>,
    /// Currently configured shared directories (mirrors config / status so
    /// settings edits are visible immediately even before the worker replies).
    shares: Vec<SharedFolder>,
    /// Whether the first saved configuration response already restored the
    /// last local directory (later config updates must not jump the pane).
    config_loaded: bool,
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
    /// Whether the separate shared-directories dialog is open.
    shares_open: bool,
    alias_edit: TextEdit,

    /// Saved appearance preference (system / light / dark).
    theme: ThemePreference,
    /// Saved interface scale factor (1.0 = 100 %).
    ui_scale: f32,
    /// Last theme sent to the native window chrome, so it is updated only
    /// when the preference (or the loaded config) changes.
    native_scheme: Option<ThemePreference>,

    /// Whether FiLink is registered to start together with the system.
    autostart: bool,
    /// True while the login-item status query/update runs in the background.
    autostart_busy: bool,
    /// Set as soon as the user toggles autostart, so a slow initial status
    /// query cannot overwrite the newer state.
    autostart_user_touched: bool,

    /// Tray icon handle; dropping it removes the icon, so it lives with the state.
    _tray: Option<Tray>,
    /// Whether a system tray icon is available in this session.
    tray_available: bool,
    /// Saved preference: the close button hides the window to the tray instead
    /// of quitting. Off by default, so closing the window exits FiLink.
    close_to_tray: bool,

    prompt: Option<Prompt>,
    prompt_edit: TextEdit,
    confirm_delete: Option<DeleteConfirm>,

    /// Pane whose top row should take keyboard focus after a directory change
    /// (so focus stays in the list once the opened folder row disappears).
    focus_list: Option<Panel>,

    /// Set by headless demo scenes: `setup` then skips the network worker.
    demo: bool,
    /// Latest browse request id sent to the worker. Responses carry the same
    /// id so a late listing from an older folder/device can be ignored.
    local_pending_request: Option<u64>,
    remote_pending_request: Option<u64>,
    request_seq: u64,

    service: Option<Service>,
    handle: Option<AppHandle<State>>,
}

impl State {
    fn new() -> Self {
        State {
            ready: false,
            status: None,
            shares: Vec::new(),
            config_loaded: false,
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
            shares_open: false,
            alias_edit: TextEdit::default(),
            theme: ThemePreference::System,
            ui_scale: filink_core::DEFAULT_UI_SCALE,
            native_scheme: None,
            autostart: false,
            autostart_busy: false,
            autostart_user_touched: false,
            _tray: None,
            tray_available: false,
            close_to_tray: false,
            prompt: None,
            prompt_edit: TextEdit::default(),
            confirm_delete: None,
            focus_list: None,
            demo: false,
            local_pending_request: None,
            remote_pending_request: None,
            request_seq: 0,
            service: None,
            handle: None,
        }
    }

    fn send(&self, command: Command) {
        if let Some(service) = &self.service {
            service.send(command);
        }
    }

    fn next_request_id(&mut self) -> u64 {
        self.request_seq += 1;
        self.request_seq
    }

    fn browse_local_request(&mut self, path: &str) {
        let request_id = self.next_request_id();
        self.local_pending_request = Some(request_id);
        self.send(Command::BrowseLocal {
            request_id,
            path: path.to_string(),
        });
    }

    fn browse_remote_request(&mut self, fingerprint: &str, path: &str) {
        let request_id = self.next_request_id();
        self.remote_pending_request = Some(request_id);
        self.send(Command::BrowsePeer {
            request_id,
            fingerprint: fingerprint.to_string(),
            path: path.to_string(),
        });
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
        let path = self.local.path.clone();
        self.browse_local_request(&path);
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
        let fingerprint = fingerprint.to_string();
        self.selected_device = Some(fingerprint.clone());
        self.remote = Pane { path: "/".into(), loading: true, ..Pane::default() };
        self.browse_remote_request(&fingerprint, "/");
        self.mobile_tab = MobileTab::Remote;
        self.active_side = OpSide::Remote;
    }

    fn leave_device(&mut self) {
        self.selected_device = None;
        self.remote_pending_request = None;
        self.remote = Pane { path: "/".into(), ..Pane::default() };
    }

    /// Flip the "show hidden" toggle and drop selections that just became
    /// invisible so file operations cannot target an unseen entry.
    fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.local.prune_selection(self.show_hidden);
        self.remote.prune_selection(self.show_hidden);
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
        self.browse_local_request(path);
    }

    /// Open a shared physical directory in the local panel by converting it to
    /// the virtual path layout the host panel uses (`/C/...` on Windows).
    fn open_share_in_local(&mut self, path: &std::path::Path) {
        match filink_vfs::SystemVfs::virtual_path(path) {
            Ok(virtual_path) => {
                self.mobile_tab = MobileTab::Local;
                self.navigate_local(&virtual_path);
            }
            Err(err) => self.toast(format!("Не удалось открыть каталог: {err}"), true),
        }
    }

    fn remote_up(&mut self) {
        let Some(parent) = self.remote.parent.clone() else { return };
        self.navigate_remote(&parent);
    }

    fn load_remote(&mut self, path: &str) {
        let Some(fp) = self.selected_device.clone() else { return };
        self.remote.loading = true;
        self.browse_remote_request(&fp, path);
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

    /// Single click only selects a row; double click (or Enter) opens a
    /// directory / selects a file.
    fn select_entry(&mut self, which: Panel, path: &str) {
        match which {
            Panel::Local => {
                self.active_side = OpSide::Local;
                self.local.select_only(path);
            }
            Panel::Remote => {
                self.active_side = OpSide::Remote;
                self.remote.select_only(path);
            }
        }
    }

    /// Ctrl+click keeps the current selection and toggles one more row.
    fn toggle_entry(&mut self, which: Panel, path: &str) {
        match which {
            Panel::Local => {
                self.active_side = OpSide::Local;
                self.local.toggle_selected(path);
            }
            Panel::Remote => {
                self.active_side = OpSide::Remote;
                self.remote.toggle_selected(path);
            }
        }
    }

    /// Select the `[..]` parent row in one pane.
    fn select_parent(&mut self, which: Panel) {
        match which {
            Panel::Local => {
                self.active_side = OpSide::Local;
                self.local.clear_selection();
                self.local.parent_selected = true;
            }
            Panel::Remote => {
                self.active_side = OpSide::Remote;
                self.remote.clear_selection();
                self.remote.parent_selected = true;
            }
        }
    }

    /// Element key of the top row in a pane's list, for restoring keyboard
    /// focus after the listing changes.
    fn top_row_key(&self, which: Panel) -> Option<String> {
        let pane = match which {
            Panel::Local => &self.local,
            Panel::Remote => &self.remote,
        };
        if pane.parent.is_some() {
            return Some(
                match which {
                    Panel::Local => "l-parent",
                    Panel::Remote => "r-parent",
                }
                .to_string(),
            );
        }
        let prefix = match which {
            Panel::Local => "l",
            Panel::Remote => "r",
        };
        pane.visible_entries(self.show_hidden)
            .next()
            .map(|entry| format!("{prefix}-{}", entry.path))
    }

    /// ArrowUp/ArrowDown navigation in the active pane.
    fn move_selection(&mut self, step: i32) {
        match self.active_side {
            OpSide::Local => self.local.step_selection(self.show_hidden, step),
            OpSide::Remote => {
                if self.selected_device.is_some() {
                    self.remote.step_selection(self.show_hidden, step);
                }
            }
        }
    }

    /// Enter in the active pane: open the selected directory, or go to the
    /// parent through the selected `[..]` row.
    fn activate_selection(&mut self) {
        match self.active_side {
            OpSide::Local => {
                if self.local.parent_selected {
                    self.local_up();
                } else if let Some(path) = self.local.selected.clone()
                    && let Some(entry) = self.local.entries.iter().find(|e| e.path == path)
                    && entry.kind == EntryKind::Directory
                {
                    let dir = entry.path.clone();
                    self.navigate_local(&dir);
                }
            }
            OpSide::Remote => {
                if self.selected_device.is_none() {
                    return;
                }
                if self.remote.parent_selected {
                    self.remote_up();
                } else if let Some(path) = self.remote.selected.clone()
                    && let Some(entry) = self.remote.entries.iter().find(|e| e.path == path)
                    && entry.kind == EntryKind::Directory
                {
                    let dir = entry.path.clone();
                    self.navigate_remote(&dir);
                }
            }
        }
    }

    fn open_entry(&mut self, which: Panel, path: &str) {
        let entry = match which {
            Panel::Local => self.local.entries.iter().find(|e| e.path == path).cloned(),
            Panel::Remote => self.remote.entries.iter().find(|e| e.path == path).cloned(),
        };
        if let Some(entry) = entry {
            match which {
                Panel::Local => self.activate_local(&entry),
                Panel::Remote => self.activate_remote(&entry),
            }
        }
    }

    fn activate_local(&mut self, entry: &FileEntry) {
        self.active_side = OpSide::Local;
        if entry.kind == EntryKind::Directory {
            self.navigate_local(&entry.path);
        } else {
            self.local.select_only(&entry.path);
        }
    }

    fn activate_remote(&mut self, entry: &FileEntry) {
        self.active_side = OpSide::Remote;
        if entry.kind == EntryKind::Directory {
            self.navigate_remote(&entry.path);
        } else {
            self.remote.select_only(&entry.path);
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
                speed_bps: 0.0,
                sample_ms: now_ms(),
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
        let entries: Vec<FileEntry> = self
            .remote
            .selected_entries(self.show_hidden)
            .into_iter()
            .cloned()
            .collect();
        if entries.is_empty() {
            return;
        }
        let dest_dir = self.local.path.clone();
        for entry in entries {
            let retry = Retry::Download {
                fingerprint: fp.clone(),
                remote_path: entry.path.clone(),
                dest_dir: dest_dir.clone(),
            };
            let id = self.queue_transfer(Direction::Download, &entry.path, Some(retry));
            self.send(Command::Download {
                id,
                fingerprint: fp.clone(),
                remote_path: entry.path,
                dest_dir: dest_dir.clone(),
            });
        }
    }

    /// Total Commander style F5: copy the selection from the active pane to
    /// the other one (local -> device or device -> local).
    fn copy_active(&mut self) {
        match self.active_side {
            OpSide::Local => self.upload_selected(),
            OpSide::Remote => self.download_selected(),
        }
    }

    fn upload_selected(&mut self) {
        let Some(fp) = self.selected_device.clone() else {
            self.toast("Сначала выберите устройство", true);
            return;
        };
        let entries: Vec<FileEntry> = self
            .local
            .selected_entries(self.show_hidden)
            .into_iter()
            .cloned()
            .collect();
        if entries.is_empty() {
            self.toast("Выберите файл или папку в локальной панели", true);
            return;
        }
        let remote_dir = self.remote.path.clone();
        for entry in entries {
            let retry = Retry::Upload {
                fingerprint: fp.clone(),
                local_path: entry.path.clone(),
                remote_dir: remote_dir.clone(),
            };
            let id = self.queue_transfer(Direction::Upload, &entry.path, Some(retry));
            self.send(Command::Upload {
                id,
                fingerprint: fp.clone(),
                local_path: entry.path,
                remote_dir: remote_dir.clone(),
            });
        }
    }

    /// Ask the worker to cancel a queued or running transfer.
    fn cancel_transfer(&mut self, id: &str) {
        self.send(Command::Cancel { id: id.to_string() });
    }

    /// Start a failed or cancelled transfer again as a fresh queue entry.
    /// The core picks up the staging part left by the previous attempt, so a
    /// file continues from the bytes it already has.
    #[allow(dead_code)]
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

    // ----- filesystem mutations (rename, delete) ----------------------------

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

    /// Open the rename dialog for the single selected entry.
    fn open_rename(&mut self, side: OpSide) {
        let entries = self.side_pane(side).selected_entries(self.show_hidden);
        let [entry] = entries.as_slice() else {
            return;
        };
        let entry = (*entry).clone();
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

    /// Open the in-app path prompt for adding a shared directory. Used on
    /// Android, where Rune's path-based native folder picker is unavailable.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn open_add_share_prompt(&mut self) {
        let current = self.local.path.trim().trim_end_matches('/').to_string();
        let already_shared = self
            .shares
            .iter()
            .any(|share| share.path.to_string_lossy().trim_end_matches('/') == current);
        let initial = if current.starts_with('/') && current != "/" && !already_shared {
            current
        } else if std::path::Path::new("/storage/emulated/0/Download").is_dir() {
            "/storage/emulated/0/Download".to_string()
        } else if std::path::Path::new("/storage/emulated/0").is_dir() {
            "/storage/emulated/0".to_string()
        } else {
            self.shares
                .first()
                .and_then(|share| share.path.to_str())
                .filter(|path| path.starts_with('/'))
                .map(str::to_string)
                .unwrap_or_else(|| "/storage/emulated/0".to_string())
        };
        self.prompt_edit.replace_text(initial);
        self.prompt = Some(Prompt {
            kind: PromptKind::AddShare,
            side: OpSide::Local,
            path: String::new(),
        });
    }

    /// Validate the name/path and send the command for the open dialog.
    fn submit_prompt(&mut self) {
        let Some(prompt) = self.prompt.take() else { return };
        match prompt.kind {
            PromptKind::Rename => self.submit_rename_prompt(prompt),
            PromptKind::AddShare => self.submit_add_share_prompt(prompt),
        }
    }

    fn submit_rename_prompt(&mut self, prompt: Prompt) {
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

    fn submit_add_share_prompt(&mut self, prompt: Prompt) {
        let raw = self.prompt_edit.text.trim().to_string();
        if raw.is_empty() || !raw.starts_with('/') {
            self.toast("Укажите полный путь, например /storage/emulated/0/Download", true);
            self.prompt = Some(prompt);
            return;
        }
        let trimmed = raw.trim_end_matches('/');
        if trimmed.is_empty() {
            self.toast("Выберите каталог, а не корень", true);
            self.prompt = Some(prompt);
            return;
        }
        let path = std::path::PathBuf::from(trimmed);
        let is_dir = std::fs::metadata(&path).is_ok_and(|meta| meta.is_dir());
        if !is_dir {
            self.toast("Каталог не найден или недоступен", true);
            self.prompt = Some(prompt);
            return;
        }
        if std::fs::read_dir(&path).is_err() {
            self.toast("Нет доступа к каталогу — разрешите FiLink доступ к файлам", true);
            self.prompt = Some(prompt);
            return;
        }
        let canonical = path.canonicalize().unwrap_or(path);
        if self.shares.iter().any(|share| share.path == canonical) {
            self.toast("Этот каталог уже открыт", true);
            return;
        }
        let mut shares = self.shares.clone();
        shares.push(SharedFolder::new(canonical, ShareAccess::ReadWrite));
        apply_shares(self, shares);
        self.toast("Каталог добавлен (чтение и запись)", false);
    }

    /// Ask for confirmation before deleting the selected entries.
    fn ask_delete(&mut self, side: OpSide) {
        let entries: Vec<FileEntry> = self
            .side_pane(side)
            .selected_entries(self.show_hidden)
            .into_iter()
            .cloned()
            .collect();
        if entries.is_empty() {
            return;
        }
        if side == OpSide::Remote && self.selected_device.is_none() {
            return;
        }
        self.confirm_delete = Some(DeleteConfirm { side, entries });
    }

    fn confirm_delete_now(&mut self) {
        let Some(confirm) = self.confirm_delete.take() else { return };
        let fingerprint = self.side_fingerprint(confirm.side);
        if confirm.side == OpSide::Remote && fingerprint.is_none() {
            return;
        }
        for entry in confirm.entries {
            self.send(Command::Delete {
                fingerprint: fingerprint.clone(),
                path: entry.path,
            });
        }
    }

    /// Re-read both panes after a mutation; the listings are cheap to fetch.
    fn reload_panes(&mut self) {
        let local_path = self.local.path.clone();
        self.local.loading = true;
        self.browse_local_request(&local_path);
        if let Some(fp) = self.selected_device.clone() {
            let remote_path = self.remote.path.clone();
            self.remote.loading = true;
            self.browse_remote_request(&fp, &remote_path);
        }
    }

    /// Update a transfer's progress and derive its copy speed from the time
    /// and bytes elapsed since the previous progress sample.
    fn apply_transfer_progress(
        &mut self,
        id: String,
        direction: Direction,
        path: String,
        done: u64,
        total: u64,
        now: u64,
    ) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            let elapsed_ms = now.saturating_sub(t.sample_ms);
            let delta_bytes = done.saturating_sub(t.done);
            if elapsed_ms > 0 && delta_bytes > 0 {
                let instant = delta_bytes as f64 * 1000.0 / elapsed_ms as f64;
                t.speed_bps = if t.speed_bps > 0.0 {
                    t.speed_bps * 0.6 + instant * 0.4
                } else {
                    instant
                };
            }
            t.sample_ms = now;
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
                    speed_bps: 0.0,
                    sample_ms: now,
                },
            );
            self.transfers.truncate(20);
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
                        self.browse_remote_request(&fp, "/");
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
                self.apply_transfer_progress(id, direction, path, done, total, now_ms());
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
                    speed_bps: 0.0,
                    sample_ms: now_ms(),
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
                    let remote_path = self.remote.path.clone();
                    self.remote.loading = true;
                    self.browse_remote_request(&fp, &remote_path);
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
                    speed_bps: 0.0,
                    sample_ms: now_ms(),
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
                    speed_bps: 0.0,
                    sample_ms: now_ms(),
                },
            );
            self.transfers.truncate(20);
        }
    }

    fn handle_response(&mut self, response: Response) {
        match response {
            Response::Snapshot(snapshot) => {
                if let Some(status) = snapshot.status {
                    self.shares = status.shares.clone();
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
                            self.browse_remote_request(&fp, "/");
                        }
                    }
                }
            }
            Response::Server(Ok(status)) => {
                self.shares = status.shares.clone();
                self.status = Some(status);
            }
            Response::Server(Err(err)) => self.toast(err, true),
            Response::Local { request_id, result } => {
                if request_id != 0 && self.local_pending_request != Some(request_id) {
                    tracing::debug!(request_id, "ignoring stale local listing");
                } else {
                    if request_id != 0 {
                        self.local_pending_request = None;
                    }
                    match result {
                        Ok(page) => {
                            let changed_dir = self.local.path != page.path;
                            let opened = page.path.clone();
                            self.local.path = page.path;
                            self.local.parent = page.parent;
                            self.local.total = page.total;
                            self.local.entries = page.entries;
                            if changed_dir {
                                self.local.select_top(self.show_hidden);
                                self.focus_list = Some(Panel::Local);
                                // Remember the host's last opened directory in filink.json.
                                self.send(Command::SetLastLocalPath { path: opened });
                            } else {
                                self.local.prune_selection(self.show_hidden);
                            }
                            self.local.loading = false;
                        }
                        Err(err) => {
                            self.local.loading = false;
                            self.toast(format!("Не удалось прочитать каталог: {err}"), true);
                        }
                    }
                }
            }
            Response::Remote { request_id, result } => {
                if request_id != 0 && self.remote_pending_request != Some(request_id) {
                    tracing::debug!(request_id, "ignoring stale remote listing");
                } else {
                    if request_id != 0 {
                        self.remote_pending_request = None;
                    }
                    match result {
                        Ok(page) => {
                            let changed_dir = self.remote.path != page.path;
                            self.remote.path = page.path;
                            self.remote.parent = page.parent;
                            self.remote.total = page.total;
                            self.remote.entries = page.entries;
                            if changed_dir {
                                self.remote.select_top(self.show_hidden);
                                self.focus_list = Some(Panel::Remote);
                            } else {
                                self.remote.clear_selection();
                            }
                            self.remote.loading = false;
                        }
                        Err(err) => {
                            self.remote.loading = false;
                            self.toast(format!("Устройство не ответило: {err}"), true);
                        }
                    }
                }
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
                let first_config = !self.config_loaded;
                self.config_loaded = true;
                if let Some(status) = &mut self.status {
                    status.alias = config.alias;
                    status.shares = config.shares.clone();
                }
                self.shares = config.shares;
                self.theme = config.theme;
                self.ui_scale = clamp_ui_scale(config.ui_scale);
                self.close_to_tray = config.close_to_tray;
                self.send(Command::Rescan);
                if first_config {
                    // Reopen the local directory remembered in filink.json.
                    let path = if config.last_local_path.trim().is_empty() {
                        "/".to_string()
                    } else {
                        config.last_local_path
                    };
                    self.local = Pane {
                        path: path.clone(),
                        loading: true,
                        ..Pane::default()
                    };
                    self.browse_local_request(&path);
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
    // Windows drive paths typed by the user (`C:\Users\Paul`) map to the local
    // panel's virtual drive layout (`/C/Users/Paul`).
    let normalized = {
        let bytes = normalized.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = (bytes[0] as char).to_ascii_uppercase();
            let rest = normalized[2..].trim_start_matches('/');
            if rest.is_empty() {
                format!("/{drive}")
            } else {
                format!("/{drive}/{rest}")
            }
        } else {
            normalized
        }
    };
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
        return "Устройство запретило изменение: каталог открыт только для чтения".to_string();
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
    // Start with the root; the first saved config response reopens the last
    // directory remembered in filink.json.
    state.load_local("/");
    // The login-item registry/autostart file is read off the UI thread.
    if let Some(handle) = state.handle.clone() {
        std::thread::spawn(move || {
            let status = rune::login_item::status_with(&autostart_options());
            handle.update(move |s, _| {
                if !s.autostart_busy && !s.autostart_user_touched {
                    s.autostart = status.is_enabled();
                }
            });
        });
    }
}

/// The window close button (X, Alt+F4) either hides the window to the tray
/// (when the preference is on and a tray icon exists) or fully quits FiLink.
/// The tray menu's "Выход" always performs a real quit.
fn on_close_request(state: &mut State, _tx: &mut Tx) -> CloseResponse {
    if should_hide_to_tray(state) {
        if let Some(handle) = &state.handle {
            handle.hide();
        }
        return CloseResponse::Defer;
    }
    if let Some(handle) = &state.handle {
        // With `keep_running` a plain Close would only hide the window, so
        // explicitly request the full quit.
        handle.quit();
        return CloseResponse::Defer;
    }
    CloseResponse::Close
}

fn should_hide_to_tray(state: &State) -> bool {
    state.close_to_tray && state.tray_available && !rune::quitting()
}

fn poll(state: &mut State, _now: f64, tx: &mut Tx) -> bool {
    let mut changed = state.pump();
    if let Some(which) = state.focus_list.take() {
        if let Some(key) = state.top_row_key(which) {
            tx.focus(key, false);
        }
        changed = true;
    }
    if !state.ready {
        state.ready = true;
        changed = true;
    }
    // Keep native window chrome (titlebar/dialogs on some platforms) in sync
    // with the chosen theme, including a preference loaded from config.json.
    if state.native_scheme != Some(state.theme) {
        tx.set_color_scheme(native_color_scheme(state.theme));
        state.native_scheme = Some(state.theme);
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

/// Up/Down move the selection in the active pane, Enter opens the selected
/// directory (or goes up through `[..]`). Runs before focused rows consume
/// keys, and ignores text fields/dialogs.
fn navigation_key(state: &mut State, ev: &KeyEvent, tx: &Tx) -> bool {
    if state.prompt.is_some()
        || state.confirm_delete.is_some()
        || state.settings_open
        || state.shares_open
        || state.path_edit.is_some()
        || tx.text_focused()
    {
        return false;
    }
    let focused = tx.focused();
    let in_list = focused.is_none()
        || focused.is_some_and(|key| {
            key.starts_with("l-")
                || key.starts_with("r-")
                || key == "l-parent"
                || key == "r-parent"
        });
    if !in_list {
        return false;
    }
    if ev.mods.ctrl || ev.mods.alt || ev.mods.cmd || ev.mods.logo || ev.mods.shift {
        return false;
    }
    match ev.key {
        Key::Up => {
            state.move_selection(-1);
            true
        }
        Key::Down => {
            state.move_selection(1);
            true
        }
        Key::Enter => {
            if !tx.key_repeat() {
                state.activate_selection();
            }
            true
        }
        _ => false,
    }
}

fn on_key(state: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if navigation_key(state, ev, tx) {
        return true;
    }
    let modal = state.prompt.is_some()
        || state.confirm_delete.is_some()
        || state.settings_open
        || state.shares_open;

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
        if plain && ev.key == Key::Function(5) {
            state.copy_active();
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
        Key::Escape if state.shares_open => {
            state.shares_open = false;
            true
        }
        Key::Escape if state.path_edit.is_some() => {
            state.path_edit = None;
            tx.blur();
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

fn view(s: &State, cx: &mut Cx<State>) -> El {
    // Interface scale is applied as page zoom: layout is computed in a window
    // 1/k as many points across, everything is painted k times larger.
    cx.zoom(clamp_ui_scale(s.ui_scale));
    let dark = s.theme.is_dark(cx.system_dark());
    let t = app_theme(dark);
    // Text fields and unstyled icons read the default foreground colour; without
    // this they draw white (unreadable in the light theme).
    cx.foreground(t.text);
    let (width, height) = cx.window_size();
    let [safe_top, right, bottom, left] = cx.safe_area();
    let top = safe_top.max(cx.full_screen_top_inset());
    let wide = width >= WIDE_BREAKPOINT;

    let body: El = if wide {
        wide_body(s, cx, t, dark)
    } else {
        narrow_body(s, cx, t, dark)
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
        .on_key_preview(|s: &mut State, ev: &KeyEvent, tx: &mut Tx| {
            navigation_key(s, ev, tx)
        })
        .child(topbar(s, cx, t, wide))
        .child(shares_strip(s, t))
        .child(body);

    if let Some(confirm) = &s.confirm_delete {
        root = root.child(delete_modal(confirm, t));
    }
    if s.settings_open {
        root = root.child(settings_modal(s, t, height));
    }
    if s.shares_open {
        root = root.child(shares_modal(s, t, height));
    }
    if let Some(prompt) = &s.prompt {
        root = root.child(prompt_modal(prompt, s, t));
    }
    root
}

/// Short description for the local pane header: the host always browses the
/// whole PC, while the share count hints at what peers can see.
fn shares_summary(shares: &[SharedFolder]) -> String {
    match shares {
        [] => "весь компьютер".to_string(),
        [only] => format!("весь компьютер · открыт {}", only.path.display()),
        many => format!("весь компьютер · открыто {} каталогов", many.len()),
    }
}

/// Last path component for a compact share chip (full path stays in the
/// tooltip and in the share access dialog).
fn share_display_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

/// Main-page strip with the configured shared directories. Clicking a chip
/// opens that directory in the local panel.
fn shares_strip(s: &State, t: AppTheme) -> El {
    let mut strip = row()
        .key("shares-strip")
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            text("Доступные каталоги")
                .font(type_::SECTION)
                .color(t.text_secondary),
        );

    if s.shares.is_empty() {
        strip = strip.child(
            text("каталоги ещё не открыты")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }

    for (index, share) in s.shares.iter().enumerate() {
        let path = share.path.clone();
        let full = share.path.display().to_string();
        let name = share_display_name(&share.path);
        let writable = share.access.is_writable();
        let mode = if writable { "чтение и запись" } else { "чтение" };
        let chip = row()
            .key(format!("share-link-{index}"))
            .role("button")
            .label(format!("Открыть каталог {full} в локальной панели"))
            .help(format!("{full} · {mode}"))
            .focusable(true)
            .focus_on_press()
            .press_on_return()
            .cursor(Cursor::Pointer)
            .h(30.0)
            .px(10.0)
            .gap(6.0)
            .center_y()
            .radius(radius::MD)
            .fill(t.bg)
            .border(1.0, t.card_border)
            .hover_fill(t.hover)
            .press_fill(t.press)
            .on_press(move |s: &mut State| s.open_share_in_local(&path))
            .child(icon_folder(t.accent))
            .child(
                text(name)
                    .font(type_::LABEL)
                    .color(t.text)
                    .truncate()
                    .max_w(180.0),
            )
            .child(
                text(mode)
                    .font(type_::MONO_CAPTION)
                    .color(t.text_secondary),
            );
        strip = strip.child(chip);
    }
    strip
}

// ----- top bar -------------------------------------------------------------

fn topbar(s: &State, cx: &mut Cx<State>, t: AppTheme, wide: bool) -> El {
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
        .fill(if running { t.ok } else { t.text_secondary.alpha(0.5) });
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

    let shares_button = icon_button(
        "shares",
        icon_folder(t.text_secondary),
        "Доступ к каталогам",
        t,
        |s: &mut State, _| toggle_shares_modal(s),
    );
    let gear = icon_button("settings", icon_settings(t.text_secondary), "Настройки", t, |s: &mut State, _| {
        if s.settings_open {
            s.settings_open = false;
        } else {
            open_settings(s);
        }
    });

    let left = row()
        .key("brand")
        .gap(8.0)
        .center_y()
        .child(brand_logo())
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
        right = right.child(shares_button).child(gear);
    }

    // On macOS the window uses a full-size content view, so the traffic
    // lights sit over the top-left of the view: keep the brand clear of them.
    let titlebar_inset = cx.titlebar_inset();
    let pad_left = if titlebar_inset > 0.0 {
        titlebar_inset + 10.0
    } else {
        14.0
    };
    let mut bar = row()
        .key("topbar")
        .w_full()
        .h(48.0)
        .pl(pad_left)
        .pr(14.0)
        .gap(10.0)
        .center_y()
        .justify_between()
        .fill(t.bg)
        .window_drag()
        .child(left)
        .child(right);

    if !wide {
        // Keep both dialog buttons reachable on narrow screens next to the toggle.
        bar = bar
            .child(spacer().shrink())
            .child(icon_button(
                "shares",
                icon_folder(t.text_secondary),
                "Доступ к каталогам",
                t,
                |s: &mut State, _| toggle_shares_modal(s),
            ))
            .child(icon_button(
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
    bar.border(1.0, t.separator)
}

// ----- wide (desktop) layout: devices + two panes + transfers -------------

fn wide_body(s: &State, cx: &mut Cx<State>, t: AppTheme, dark: bool) -> El {
    // Total Commander style: the two panes touch each other with no gap or
    // column between them; the copy action lives in the bottom bar.
    let panes = row()
        .key("panes")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(pane_view(s, Panel::Local, t, true))
        .child(pane_view(s, Panel::Remote, t, true));

    let mut body = col()
        .key("wide-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pb(10.0)
        .gap(10.0)
        .child(devices_strip(s, cx, t, dark))
        .child(panes)
        .child(transfers_view(s, t, true))
        .child(copy_bar(s, t));
    if let Some(toast) = &s.toast {
        // Overlay the toast at the bottom-right, above the transfer strip.
        body = body.child(toast_view(toast, t));
    }
    body
}

/// One compact row of discovered devices; the selected one is highlighted.
fn devices_strip(s: &State, _cx: &mut Cx<State>, t: AppTheme, dark: bool) -> El {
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
            let fill = if selected { t.accent.alpha(if dark { 0.22 } else { 0.14 }) } else { t.card };
            let border = if selected { t.accent.alpha(0.6) } else { t.card_border };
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Panel {
    Local,
    Remote,
}

fn pane_view(s: &State, which: Panel, t: AppTheme, wide: bool) -> El {
    let (pane, title, subtitle): (&Pane, String, String) = match which {
        Panel::Local => (
            &s.local,
            "Локально".to_string(),
            shares_summary(&s.shares),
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

    let header = row()
        .w_full()
        .h(42.0)
        .px(12.0)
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
        );

    let pathbar = path_bar(s, which, side, pane, t);

    let body = pane_list(s, which, pane, t);

    // Joined desktop panes keep rounded outer corners and share a straight
    // border in the middle, like Total Commander's two file lists.
    let corners = if wide {
        match which {
            Panel::Local => [radius::LG, 0.0, 0.0, radius::LG],
            Panel::Remote => [0.0, radius::LG, radius::LG, 0.0],
        }
    } else {
        [radius::LG; 4]
    };

    let mut card = col()
        .key(if which == Panel::Local { "local-pane" } else { "remote-pane" })
        .role("region")
        .label(title)
        .grow(1.0)
        .shrink()
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .corners(corners)
        .fill(t.card)
        .border(
            1.0,
            if s.active_side == side {
                t.accent.alpha(0.45)
            } else {
                t.card_border
            },
        )
        .clip_corners(corners)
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
fn path_bar(s: &State, which: Panel, side: OpSide, pane: &Pane, t: AppTheme) -> El {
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
            .border(1.0, t.accent.alpha(0.6))
            .focus_border(t.accent)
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
                        .color(if is_current { t.accent } else { t.text })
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

fn pane_list(s: &State, which: Panel, pane: &Pane, t: AppTheme) -> El {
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
        // Total Commander style "[..]" row at the top: double click (or
        // Enter) goes to the parent folder, even when the current folder is
        // empty.
        if pane.parent.is_some() {
            let up = move |s: &mut State| match which {
                Panel::Local => s.local_up(),
                Panel::Remote => s.remote_up(),
            };
            list = list.child(
                parent_row(which, pane.parent_selected, t)
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.select_parent(which);
                        if tx.press_clicks() == 0 {
                            up(s);
                        }
                    })
                    .on_double_press(up),
            );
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
            let selected = pane.is_selected(&entry.path);
            let select_path = entry.path.clone();
            let open_path = entry.path.clone();
            let toggle_path = entry.path.clone();
            let row_el = file_row(entry, selected, now, t, which)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.select_entry(which, &select_path);
                    // Keyboard activation (Enter) opens immediately; pointer
                    // presses only select and wait for on_double_press.
                    if tx.press_clicks() == 0 {
                        s.open_entry(which, &select_path);
                    }
                })
                .on_double_press(move |s: &mut State| s.open_entry(which, &open_path))
                .on_press_with(rune::Mods::CTRL, move |s: &mut State| {
                    s.toggle_entry(which, &toggle_path);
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
            .scroll_bar_styled(list_scrollbar_style(t))
    };

    // Footer: object count on the left, file operations on the right. The
    // remote pane cannot mutate anything until a device is chosen.
    let can_mutate = which == Panel::Local || s.selected_device.is_some();
    let selected_count = pane.selected_entries(s.show_hidden).len();
    let has_selection = selected_count > 0;
    let object_count = if s.show_hidden {
        pane.total
    } else {
        visible_count as u64
    };
    let rename = compact_button(
        if which == Panel::Local { "local-rename" } else { "remote-rename" },
        "Переименовать",
        false,
        can_mutate && selected_count == 1,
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

/// Always-visible vertical scroll bar inside the file lists: a narrow rounded
/// thumb over the list's right padding, so rows keep their full width. Unlike
/// the overlay presets, the track is draggable and click-pages the list.
fn list_scrollbar_style(t: AppTheme) -> ScrollBarStyle {
    ScrollBarStyle::neutral(true)
        .always_visible()
        .thumb(t.text_secondary.alpha(0.55))
        .thumb_hover(t.accent.alpha(0.85))
        .thumb_press(t.accent)
        .width(6.0)
        .hover_width(8.0)
        .track_inset(4.0)
        .min_thumb(32.0)
}

/// A small borderless text button for secondary pane actions.
fn compact_button(
    key: &'static str,
    label: &'static str,
    danger: bool,
    enabled: bool,
    t: AppTheme,
) -> El {
    let ink = if !enabled {
        t.text_secondary.alpha(0.5)
    } else if danger {
        t.danger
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
fn parent_row(which: Panel, selected: bool, t: AppTheme) -> El {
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
        .fill(if selected { t.selection } else { Color::TRANSPARENT })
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

fn file_row(entry: &FileEntry, selected: bool, now_ms: u64, t: AppTheme, which: Panel) -> El {
    let kind_icon = match entry.kind {
        EntryKind::Directory => icon_folder(if selected { t.accent } else { t.text_secondary }),
        EntryKind::Symlink => icon_link(t.text_secondary),
        EntryKind::File => icon_file(t.text_secondary),
    };
    let fill = if selected { t.selection } else { Color::TRANSPARENT };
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

/// Bottom bar with the Total Commander style Copy (F5) action: the selection
/// from the active pane is copied into the other one.
fn copy_bar(s: &State, t: AppTheme) -> El {
    let has_device = s.selected_device().is_some();
    // Files and folders both copy: a folder goes recursively.
    let has_selection = match s.active_side {
        OpSide::Local => !s.local.selected_entries(s.show_hidden).is_empty(),
        OpSide::Remote => !s.remote.selected_entries(s.show_hidden).is_empty(),
    };
    let enabled = has_device && has_selection;

    let copy = copy_button(enabled, t, |s: &mut State| s.copy_active());

    row()
        .key("copy-bar")
        .w_full()
        .h(40.0)
        .justify_center()
        .center_y()
        .child(copy)
}

fn copy_button(enabled: bool, t: AppTheme, action: fn(&mut State)) -> El {
    let label = "Copy (F5)";
    let base = el()
        .key("copy")
        .role("button")
        .label(label)
        .help("Копировать выбранное в другую панель (F5)")
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .h(32.0)
        .px(18.0)
        .center()
        .radius(radius::MD)
        .fill(if enabled { t.accent } else { t.control_off })
        .hover_fill(if enabled { t.accent.brightness(1.08) } else { t.control_off })
        .press_fill(if enabled { t.accent.brightness(0.92) } else { t.control_off })
        .child(
            text(label)
                .font(type_::LABEL)
                .color(if enabled { Color::WHITE } else { t.text_secondary }),
        );
    if enabled {
        base.on_press(action)
    } else {
        base.disabled(true).opacity(0.6)
    }
}

/// Human-readable copy speed, e.g. `8.4 МБ/с`.
fn format_speed(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec < 1.0 {
        return String::new();
    }
    format!(
        "{}/с",
        format_size(bytes_per_sec.round() as u64, EntryKind::File)
    )
}

/// Current (active and queued) transfers only: finished ones disappear as
/// soon as they settle instead of leaving a history strip behind.
fn transfers_view(s: &State, t: AppTheme, wide: bool) -> El {
    let live: Vec<&Transfer> = s
        .transfers
        .iter()
        .filter(|tr| tr.status.is_live())
        .collect();
    if live.is_empty() {
        return col().key("transfers-empty");
    }

    let mut bar = row()
        .key("transfers")
        .w_full()
        .min_h(34.0)
        .px(12.0)
        .py(5.0)
        .gap(10.0)
        .center_y()
        .flex_wrap()
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(text("Передачи").font(type_::SECTION).color(t.text_secondary));

    let limit = if wide { 4 } else { 2 };
    for tr in live.into_iter().take(limit) {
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
                let speed = format_speed(tr.speed_bps);
                let status = match (pct.is_empty(), speed.is_empty()) {
                    (false, false) => format!("{pct} · {speed}"),
                    (false, true) => pct,
                    (true, false) => speed,
                    (true, true) => String::new(),
                };
                (t.accent, status)
            }
            _ => continue,
        };
        let bar_width = if tr.total > 0 {
            (tr.done as f32 / tr.total as f32).clamp(0.0, 1.0) * 80.0
        } else {
            0.0
        };
        let track = el()
            .w(80.0)
            .h(4.0)
            .radius(2.0)
            .fill(t.control_off)
            .child(el().w(bar_width).h(4.0).radius(2.0).fill(status_color));

        // "×" cancels a queued or running transfer.
        let id = tr.id.clone();
        let item = row()
            .key(format!("transfer-{}", tr.id))
            .gap(6.0)
            .center_y()
            .shrink()
            .child(text(arrow).font(type_::LABEL).color(t.text_secondary))
            .child(
                text(name.clone())
                    .key(format!("transfer-name-{}", tr.id))
                    .font(type_::LABEL)
                    .color(t.text)
                    .truncate(),
            )
            .child(track)
            .child(text(status_text).font(type_::MONO_CAPTION).color(status_color))
            .child(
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
        bar = bar.child(item);
    }
    bar
}

// ----- narrow (portrait / phone) layout ------------------------------------

fn narrow_body(s: &State, cx: &mut Cx<State>, t: AppTheme, dark: bool) -> El {
    let devices = devices_strip(s, cx, t, dark);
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
        }));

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
        .child(copy_bar(s, t))
}

fn tab_button(
    key: &'static str,
    label: &'static str,
    active: bool,
    t: AppTheme,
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
        .fill(if active { t.accent.alpha(0.18) } else { Color::TRANSPARENT })
        .border(1.0, if active { t.accent.alpha(0.6) } else { Color::TRANSPARENT })
        .child(text(label).font(type_::LABEL).color(if active { t.text } else { t.text_secondary }))
        .on_press(action)
}

// ----- settings modal ------------------------------------------------------

fn settings_modal(s: &State, t: AppTheme, view_height: f32) -> El {
    let alias_field = text_input(&s.alias_edit, type_::BODY)
        .key("settings-alias")
        .label("Имя устройства")
        .single_line()
        .w_full()
        .h(36.0)
        .padding(10.0)
        .radius(radius::SM)
        .fill(t.bg)
        .border(1.0, t.card_border)
        .focus_border(t.accent)
        .on_edit(|s: &mut State| &mut s.alias_edit)
        .on_submit(|s: &mut State, _| save_alias(s));

    let mut theme_row = row().w_full().gap(6.0).flex_wrap();
    for (theme, key, label) in [
        (ThemePreference::System, "settings-theme-system", "Системная"),
        (ThemePreference::Light, "settings-theme-light", "Светлая"),
        (ThemePreference::Dark, "settings-theme-dark", "Тёмная"),
    ] {
        let selected = s.theme == theme;
        theme_row = theme_row.child(choice_chip(key, label, selected, t, move |s, tx| {
            choose_theme(s, tx, theme)
        }));
    }

    let mut scale_row = row().w_full().gap(6.0).flex_wrap();
    for &(key, scale) in SCALE_CHOICES {
        let selected = (s.ui_scale - scale).abs() < 0.001;
        let label = format!("{}%", (scale * 100.0).round() as u32);
        scale_row = scale_row.child(choice_chip(key, label, selected, t, move |s, _| {
            choose_scale(s, scale)
        }));
    }

    let mut close_row = row().w_full().gap(6.0).flex_wrap();
    for (close_to_tray, key, label) in [
        (false, "settings-close-quit", "Выгружать приложение"),
        (true, "settings-close-tray", "Оставить в трее"),
    ] {
        let selected = s.close_to_tray == close_to_tray;
        close_row = close_row.child(choice_chip(key, label, selected, t, move |s, _| {
            choose_close_to_tray(s, close_to_tray)
        }));
    }

    let content = col()
        .w_full()
        .gap(12.0)
        .child(text("Имя устройства").font(type_::LABEL).color(t.text_secondary))
        .child(alias_field)
        .child(
            row()
                .w_full()
                .justify_end()
                .child(button("settings-save-alias", "Сохранить имя", true, t).on_press(save_alias)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(text("Интерфейс").font(type_::LABEL).color(t.text_secondary))
        .child(text("Тема").font(type_::LABEL).color(t.text_secondary))
        .child(theme_row)
        .child(text("Масштаб интерфейса").font(type_::LABEL).color(t.text_secondary))
        .child(scale_row)
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(text("Система").font(type_::LABEL).color(t.text_secondary))
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .gap(12.0)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text("Запускать вместе с системой")
                                .font(type_::BODY)
                                .color(t.text),
                        )
                        .child(
                            text("При входе в систему FiLink запустится свёрнутым в трей.")
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                )
                .child(toggle_switch(
                    "settings-autostart",
                    "Запускать вместе с системой",
                    s.autostart,
                    t,
                    toggle_autostart,
                )),
        )
        .child(text("При закрытии окна").font(type_::LABEL).color(t.text_secondary))
        .child(close_row)
        .child(
            text(if s.close_to_tray {
                "Окно скрывается в трей, FiLink продолжает обмен файлами; полный выход — через меню значка в трее."
            } else {
                "Закрытие окна полностью завершает FiLink."
            })
            .font(type_::LABEL)
            .color(t.text_secondary),
        );

    // The content scrolls inside a bounded body so the dialog still fits on
    // small screens and at 150 % interface scale.
    let dialog_margin = 24.0;
    let max_dialog_h = (view_height - dialog_margin).max(200.0);
    let body_max_h = (max_dialog_h - 40.0 - 17.0 - 30.0 - 24.0).max(120.0);

    let dialog = col()
        .key("settings-dialog")
        .role("dialog")
        .label("Настройки")
        .w(440.0)
        .max_w_full()
        .max_h(max_dialog_h)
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
        .child(
            col()
                .key("settings-body")
                .w_full()
                .min_h(0.0)
                .max_h(body_max_h)
                .scroll(ScrollSpec::default())
                .child(content),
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

// ----- shared directories modal -------------------------------------------

fn shares_modal(s: &State, t: AppTheme, view_height: f32) -> El {
    let mut shares_list = col().key("shares-list").w_full().gap(6.0);
    if s.shares.is_empty() {
        shares_list = shares_list.child(
            text("Каталоги ещё не добавлены")
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    for (index, share) in s.shares.iter().enumerate() {
        shares_list = shares_list.child(share_row(index, share, t));
    }

    let dialog_margin = 24.0;
    let max_dialog_h = (view_height - dialog_margin).max(200.0);
    let body_max_h = (max_dialog_h - 150.0).max(120.0);

    let dialog = col()
        .key("shares-dialog")
        .role("dialog")
        .label("Доступ к каталогам")
        .w(480.0)
        .max_w_full()
        .max_h(max_dialog_h)
        .padding(20.0)
        .gap(12.0)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .shadow(12.0, 28.0, t.shadow)
        .modal_tx(true, |s: &mut State, _| s.shares_open = false)
        .on_escape(|s: &mut State, _| s.shares_open = false)
        .child(
            text("Доступ к каталогам")
                .role("heading")
                .level(2)
                .font(type_::TITLE)
                .color(t.text),
        )
        .child(
            text("Другие устройства видят только эти каталоги. Нажмите на каталог на главной странице, чтобы открыть его в локальной панели.")
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        )
        .child(
            col()
                .key("shares-body")
                .w_full()
                .min_h(0.0)
                .max_h(body_max_h)
                .scroll(ScrollSpec::default())
                .child(shares_list),
        )
        .child(
            row()
                .w_full()
                .justify_between()
                .gap(8.0)
                .child(
                    button("shares-pick-folder", "Добавить каталог…", false, t)
                        .on_press(pick_add_share_folder),
                )
                .child(
                    button("shares-close", "Закрыть", false, t)
                        .on_press(|s: &mut State| s.shares_open = false),
                ),
        );

    el().key("shares-backdrop")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .fill(Color { r: 0.0, g: 0.0, b: 0.0, a: 0.45 })
        .child(dialog)
}

/// One shared directory in the shared-directories dialog: its path, access
/// mode switch and a remove button.
fn share_row(index: usize, share: &SharedFolder, t: AppTheme) -> El {
    let writable = share.access.is_writable();
    let mode_label = if writable { "Чтение и запись" } else { "Чтение" };
    let access_chip = el()
        .key(format!("share-{index}-access"))
        .role("button")
        .label(format!("{}: {mode_label}", share.path.display()))
        .checked(writable)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .h(26.0)
        .px(9.0)
        .center()
        .radius(radius::MD)
        .fill(if writable { t.accent.alpha(0.18) } else { Color::TRANSPARENT })
        .border(1.0, if writable { t.accent.alpha(0.6) } else { t.card_border })
        .hover_fill(t.hover)
        .press_fill(t.press)
        .on_press(move |s: &mut State| toggle_share_access(s, index))
        .child(
            text(mode_label)
                .font(type_::LABEL)
                .color(if writable { t.text } else { t.text_secondary }),
        );

    let remove = el()
        .key(format!("share-{index}-remove"))
        .role("button")
        .label(format!("Убрать {}", share.path.display()))
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .h(26.0)
        .px(9.0)
        .center()
        .radius(radius::MD)
        .hover_fill(t.hover)
        .press_fill(t.press)
        .on_press(move |s: &mut State| remove_share(s, index))
        .child(
            text("Убрать")
                .font(type_::LABEL)
                .color(t.danger),
        );

    row()
        .key(format!("share-{index}"))
        .w_full()
        .gap(6.0)
        .padding(6.0)
        .center_y()
        .radius(radius::MD)
        .fill(t.bg)
        .border(1.0, t.card_border)
        .child(
            text(share.path.display().to_string())
                .font(type_::MONO_CAPTION)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(access_chip)
        .child(remove)
}

/// Small toggle-style chip used for theme and interface scale choices.
fn choice_chip(
    key: &'static str,
    label: impl Into<String>,
    selected: bool,
    t: AppTheme,
    action: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let label = label.into();
    el()
        .key(key)
        .role("button")
        .label(label.clone())
        .checked(selected)
        .focusable(true)
        .press_on_return()
        .cursor(Cursor::Pointer)
        .h(28.0)
        .px(10.0)
        .center()
        .radius(radius::MD)
        .fill(if selected { t.accent.alpha(0.18) } else { Color::TRANSPARENT })
        .border(1.0, if selected { t.accent.alpha(0.6) } else { t.card_border })
        .hover_fill(t.hover)
        .press_fill(t.press)
        .on_press(action)
        .child(
            text(label)
                .font(type_::LABEL)
                .color(if selected { t.text } else { t.text_secondary }),
        )
}

/// Pill switch in the style of the Rune "hello" example.
fn toggle_switch(
    key: &'static str,
    label: &'static str,
    on: bool,
    t: AppTheme,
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
        .fill(if on { t.accent } else { t.control_off })
        .on_press(action)
        .child(knob)
}

// ----- rename prompt --------------------------------------------------------

fn prompt_modal(prompt: &Prompt, s: &State, t: AppTheme) -> El {
    let add_share = prompt.kind == PromptKind::AddShare;
    let title = if add_share { "Добавить каталог" } else { "Переименовать" };
    let ok_label = if add_share { "Добавить" } else { "Переименовать" };
    let input_label = if add_share { "Путь к каталогу" } else { "Имя" };
    let where_text = if add_share {
        "Введите полный путь к каталогу, например /storage/emulated/0/Download".to_string()
    } else {
        prompt.path.clone()
    };
    let where_el = if add_share {
        text(where_text)
            .font(type_::LABEL)
            .color(t.text_secondary)
            .wrap()
    } else {
        text(where_text)
            .font(type_::MONO_CAPTION)
            .color(t.text_secondary)
            .truncate()
    };
    let input = text_input(&s.prompt_edit, type_::BODY)
        .key("prompt-input")
        .label(input_label)
        .single_line()
        .autofocus()
        .w_full()
        .h(36.0)
        .padding(10.0)
        .radius(radius::SM)
        .fill(t.bg)
        .border(1.0, t.card_border)
        .focus_border(t.accent)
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
        .child(where_el)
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

fn delete_modal(confirm: &DeleteConfirm, t: AppTheme) -> El {
    let many = confirm.entries.len() != 1;
    let target = if many {
        format!("Выбрано объектов: {}", confirm.entries.len())
    } else {
        format!("«{}»", confirm.entries[0].name)
    };
    let detail = if many {
        "Файлы и пустые папки будут удалены без корзины.".to_string()
    } else if confirm.entries[0].kind == EntryKind::Directory {
        "Папка будет удалена, если она пуста.".to_string()
    } else {
        "Файл будет удалён без корзины.".to_string()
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
        .fill(t.danger)
        .hover_fill(t.danger.brightness(1.08))
        .press_fill(t.danger.brightness(0.92))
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
            text(target)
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

fn native_color_scheme(theme: ThemePreference) -> ColorScheme {
    match theme {
        ThemePreference::System => ColorScheme::System,
        ThemePreference::Light => ColorScheme::Light,
        ThemePreference::Dark => ColorScheme::Dark,
    }
}

/// Switch the UI theme immediately and persist the preference.
fn choose_theme(s: &mut State, tx: &mut Tx, theme: ThemePreference) {
    if s.theme == theme {
        return;
    }
    s.theme = theme;
    s.native_scheme = Some(theme);
    tx.set_color_scheme(native_color_scheme(theme));
    s.send(Command::SetUiPrefs { theme, ui_scale: s.ui_scale });
}

/// Switch the interface scale immediately and persist the preference.
fn choose_scale(s: &mut State, scale: f32) {
    let scale = clamp_ui_scale(scale);
    if (s.ui_scale - scale).abs() < 0.001 {
        return;
    }
    s.ui_scale = scale;
    s.send(Command::SetUiPrefs { theme: s.theme, ui_scale: scale });
}

/// Choose whether closing the window quits the app or hides it to the tray.
fn choose_close_to_tray(s: &mut State, close_to_tray: bool) {
    if s.close_to_tray == close_to_tray {
        return;
    }
    s.close_to_tray = close_to_tray;
    s.send(Command::SetCloseToTray { close_to_tray });
}

/// Login item options: launch FiLink with `--hidden`, so system startup only
/// places the icon in the tray.
fn autostart_options() -> LoginItemOptions {
    LoginItemOptions::new()
        .app_id(AUTOSTART_APP_ID)
        .display_name(AUTOSTART_APP_ID)
        .arg(HIDDEN_FLAG)
}

/// Toggle "Запускать вместе с системой". The registry/login-item call runs on
/// a background thread; its result is applied back on the UI thread.
fn toggle_autostart(s: &mut State) {
    if s.autostart_busy {
        return;
    }
    let enable = !s.autostart;
    s.autostart_user_touched = true;
    if let Some(handle) = s.handle.clone() {
        s.autostart_busy = true;
        std::thread::spawn(move || {
            let result = rune::login_item::set_enabled_with(enable, &autostart_options());
            handle.update(move |s, _| apply_autostart_result(s, enable, result));
        });
    } else {
        // Headless scenes and UI tests have no AppHandle and must not touch
        // the host registry or autostart directory.
        let status = if enable {
            LoginItemStatus::Enabled
        } else {
            LoginItemStatus::Disabled
        };
        apply_autostart_result(s, enable, Ok(status));
    }
}

fn apply_autostart_result(
    s: &mut State,
    requested: bool,
    result: Result<LoginItemStatus, LoginItemError>,
) {
    s.autostart_busy = false;
    match result {
        Ok(status) => {
            s.autostart = status.is_enabled();
            if status == LoginItemStatus::RequiresApproval {
                s.toast(
                    "Автозапуск отключён в параметрах автозагрузки Windows — включите FiLink там",
                    true,
                );
            } else if requested == s.autostart {
                s.toast(
                    if s.autostart {
                        "Автозапуск включён"
                    } else {
                        "Автозапуск выключен"
                    },
                    false,
                );
            } else if requested {
                s.toast("Не удалось включить автозапуск", true);
            }
        }
        Err(err) => s.toast(format!("Не удалось изменить автозапуск: {err}"), true),
    }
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

/// Apply a new share list optimistically and hand it to the core.
fn apply_shares(s: &mut State, shares: Vec<SharedFolder>) {
    s.shares = shares.clone();
    if let Some(status) = &mut s.status {
        status.shares = shares.clone();
    }
    s.send(Command::SetShares { shares });
}

/// Native folder picker for adding a shared directory; the answer arrives on
/// a later frame and reconfigures the core through `SetShares`.
///
/// Android has no path-based folder dialog in Rune (SAF only returns document
/// handles), so there we ask for the directory path in an in-app prompt.
fn pick_add_share_folder(s: &mut State, tx: &mut Tx) {
    #[cfg(target_os = "android")]
    {
        let _ = tx;
        s.open_add_share_prompt();
    }
    #[cfg(not(target_os = "android"))]
    {
        let start = s
            .shares
            .first()
            .map(|share| share.path.clone());
        let options = FileDialogOptions {
            title: "Добавить каталог".into(),
            directory: start,
            confirm_label: Some("Открыть".into()),
            ..Default::default()
        };
        tx.open_folder(options, |s: &mut State, result, _tx| match result {
            Ok(Some(path)) => add_share(s, path),
            Ok(None) => {}
            Err(err) => s.toast(format!("Не удалось открыть выбор папки: {err}"), true),
        });
    }
}

fn add_share(s: &mut State, path: std::path::PathBuf) {
    if s.shares.iter().any(|share| share.path == path) {
        s.toast("Этот каталог уже открыт", true);
        return;
    }
    let mut shares = s.shares.clone();
    shares.push(SharedFolder::new(path, ShareAccess::ReadWrite));
    apply_shares(s, shares);
    s.toast("Каталог добавлен (чтение и запись)", false);
}

fn toggle_share_access(s: &mut State, index: usize) {
    let Some(share) = s.shares.get(index).cloned() else {
        return;
    };
    let access = if share.access.is_writable() {
        ShareAccess::ReadOnly
    } else {
        ShareAccess::ReadWrite
    };
    let mut shares = s.shares.clone();
    shares[index].access = access;
    apply_shares(s, shares);
    s.toast(
        if access.is_writable() {
            "Каталог доступен для чтения и записи"
        } else {
            "Каталог доступен только для чтения"
        },
        false,
    );
}

fn remove_share(s: &mut State, index: usize) {
    if s.shares.len() <= 1 {
        s.toast("Должен остаться хотя бы один открытый каталог", true);
        return;
    }
    if index >= s.shares.len() {
        return;
    }
    let mut shares = s.shares.clone();
    shares.remove(index);
    apply_shares(s, shares);
    s.toast("Каталог закрыт для других устройств", false);
}

/// Open the settings dialog, seeding the alias field with the current name.
fn open_settings(s: &mut State) {
    let alias = s
        .status
        .as_ref()
        .map(|st| st.alias.clone())
        .unwrap_or_default();
    s.alias_edit.replace_text(alias);
    s.shares_open = false;
    s.settings_open = true;
}

/// Toggle the separate shared-directories dialog (closes settings if needed).
fn toggle_shares_modal(s: &mut State) {
    if s.shares_open {
        s.shares_open = false;
    } else {
        s.settings_open = false;
        s.shares_open = true;
    }
}

// ----- toast ---------------------------------------------------------------

/// Toast pinned to the bottom-right of the current container, out of flow.
fn toast_view(toast: &Toast, t: AppTheme) -> El {
    let accent = if toast.error { t.danger } else { t.accent };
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
                .color(if toast.error { t.danger } else { t.text })
                .wrap(),
        )
}

// ----- primitives ----------------------------------------------------------

fn button(key: &'static str, label: &'static str, primary: bool, t: AppTheme) -> El {
    let fill = if primary { t.accent } else { t.control_off };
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
        .hover_fill(if primary { t.accent.brightness(1.08) } else { t.hover })
        .press_fill(if primary { t.accent.brightness(0.92) } else { t.press })
        .child(text(label).font(type_::LABEL).color(ink))
}

fn icon_button(
    key: &'static str,
    icon: El,
    label: &'static str,
    t: AppTheme,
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
    t: AppTheme,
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

/// Application logo shown in the top bar: a blue rounded tile with two
/// opposing horizontal transfer arrows, matching the desktop app icon.
fn brand_logo() -> El {
    let top_arrow = "M6.5 7.6 H12.9 V5.6 L18.5 8.7 L12.9 11.8 V9.8 H6.5 Z";
    let bottom_arrow = "M17.5 14.2 H11.1 V12.2 L5.5 15.3 L11.1 18.4 V16.4 H17.5 Z";
    let arrows = Shape::new()
        .view_box(24.0, 24.0)
        .fill_svg(top_arrow, Color::WHITE)
        .fill_svg(bottom_arrow, Color::srgb_u8(0xe6, 0xf3, 0xfc));
    el()
        .key("brand-logo")
        .size(24.0, 24.0)
        .radius(7.0)
        .linear_gradient(
            std::f32::consts::PI,
            [
                (0.0, Color::srgb_u8(0x58, 0xb2, 0xf2)),
                (1.0, Color::srgb_u8(0x27, 0x78, 0xc6)),
            ],
        )
        .border(1.0, Color::srgba_u8(0xff, 0xff, 0xff, 0x38))
        .center()
        .child(canvas(arrows).size(24.0, 24.0))
}

fn stroke_icon(d: &str, size: f32, color: Color) -> El {
    let shape = Shape::new()
        .view_box(16.0, 16.0)
        .stroke_svg(d, 1.5, LineCap::Round, color);
    canvas(shape).size(size, size)
}

/// Classic cogwheel for the settings button (24 px Lucide-style outline,
/// scaled to the 16 px toolbar slot).
fn icon_settings(color: Color) -> El {
    let shape = Shape::new()
        .view_box(24.0, 24.0)
        .stroke_svg(
            "M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2zM15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0z",
            1.8,
            LineCap::Round,
            color,
        );
    canvas(shape).size(16.0, 16.0)
}

fn icon_arrow_up(color: Color) -> El {
    stroke_icon("M8 13V3M4 7l4-4 4 4", 16.0, color)
}

fn icon_edit(color: Color) -> El {
    stroke_icon("M3 13l.8-3.2L10.6 3l2.4 2.4-6.8 6.8L3 13zM9.4 4.2l2.4 2.4", 14.0, color)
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
    s.shares = vec![
        SharedFolder::new(
            std::path::PathBuf::from("C:\\Users\\Paul\\Documents"),
            ShareAccess::ReadWrite,
        ),
        SharedFolder::new(
            std::path::PathBuf::from("C:\\Users\\Paul\\Pictures"),
            ShareAccess::ReadOnly,
        ),
    ];
    s.status = Some(ServerStatus {
        running: true,
        port: 53317,
        shares: s.shares.clone(),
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
            speed_bps: 8_400_000.0,
            sample_ms: 0,
        },
        Transfer {
            id: "t2".into(),
            direction: Direction::Upload,
            path: "/Фото".into(),
            done: 0,
            total: 0,
            status: TransferStatus::Queued,
            retry: None,
            speed_bps: 0.0,
            sample_ms: 0,
        },
        Transfer {
            id: "t3".into(),
            direction: Direction::Upload,
            path: "/отчёт.pdf".into(),
            done: 2_400_000,
            total: 2_400_000,
            status: TransferStatus::Done,
            retry: None,
            speed_bps: 0.0,
            sample_ms: 0,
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
            speed_bps: 0.0,
            sample_ms: 0,
        },
    ];
}

fn scene_settings(s: &mut State) {
    seed_demo(s);
    open_settings(s);
}

fn scene_shares(s: &mut State) {
    seed_demo(s);
    s.shares_open = true;
}

fn scene_delete(s: &mut State) {
    seed_demo(s);
    s.confirm_delete = Some(DeleteConfirm {
        side: OpSide::Remote,
        entries: vec![s.remote.entries[1].clone()],
    });
}

fn scene_light(s: &mut State) {
    seed_demo(s);
    s.theme = ThemePreference::Light;
}

fn scene_dark(s: &mut State) {
    seed_demo(s);
    s.theme = ThemePreference::Dark;
}

fn scene_settings_light(s: &mut State) {
    seed_demo(s);
    s.theme = ThemePreference::Light;
    open_settings(s);
}

fn scene_settings_scale(s: &mut State) {
    seed_demo(s);
    s.theme = ThemePreference::Dark;
    s.ui_scale = 1.5;
    open_settings(s);
}

/// Scene table for `--scene <name>` (headless screenshots).
const SCENES: &[(&str, fn(&mut State))] = &[
    ("demo", seed_demo),
    ("settings", scene_settings),
    ("shares", scene_shares),
    ("delete", scene_delete),
    ("light", scene_light),
    ("dark", scene_dark),
    ("settings-light", scene_settings_light),
    ("settings-scale", scene_settings_scale),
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

// ---------------------------------------------------------------------------
// System tray
// ---------------------------------------------------------------------------

fn tray_menu() -> Vec<TrayItem> {
    vec![
        TrayItem::Action {
            id: TRAY_SHOW_ID.into(),
            label: "Открыть FiLink".into(),
            enabled: true,
        },
        TrayItem::Separator,
        TrayItem::Action {
            id: TRAY_QUIT_ID.into(),
            label: "Выход".into(),
            enabled: true,
        },
    ]
}

/// 32x32 RGBA tray icon: blue rounded square with two white exchange arrows.
fn tray_icon() -> TrayIcon {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            if !rounded_rect_contains(px, py, 1.0, 1.0, 31.0, 31.0, 6.5) {
                continue;
            }
            let xi = x as i32;
            let yi = y as i32;
            // Right-pointing arrow on top.
            let right_bar = (7..=20).contains(&xi) && (yi - 11).abs() <= 2;
            let right_head =
                (20..=26).contains(&xi) && (yi - 11).abs() <= (26 - xi);
            // Left-pointing arrow below.
            let left_head = (6..=12).contains(&xi) && (yi - 21).abs() <= (xi - 6);
            let left_bar = (12..=25).contains(&xi) && (yi - 21).abs() <= 2;
            let color = if right_bar || right_head || left_bar || left_head {
                [255, 255, 255, 255]
            } else {
                [0, 122, 204, 255] // #007acc
            };
            let idx = ((y * SIZE + x) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    }
    TrayIcon::rgba(SIZE, SIZE, rgba)
}

fn rounded_rect_contains(
    px: f32,
    py: f32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
) -> bool {
    let cx = px.clamp(x0 + radius, x1 - radius);
    let cy = py.clamp(y0 + radius, y1 - radius);
    let dx = px - cx;
    let dy = py - cy;
    dx * dx + dy * dy <= radius * radius
}

/// Create the tray icon. Left click (or the menu item) opens the window, the
/// menu's "Выход" performs the real quit. Returns `None` if no tray backend is
/// available so the app keeps its normal close-quits behaviour.
fn spawn_tray(handle: AppHandle<State>) -> Option<Tray> {
    let spec = TraySpec::new("FiLink", "FiLink", tray_icon())
        .tooltip("FiLink — обмен файлами по локальной сети")
        .menu(tray_menu());
    match Tray::new(spec, move |event| match event {
        TrayEvent::Activate { .. } => handle.open(),
        TrayEvent::Menu(id) => {
            if id == TRAY_SHOW_ID {
                handle.open();
            } else if id == TRAY_QUIT_ID {
                handle.quit();
            }
        }
        _ => {}
    }) {
        Ok(tray) => Some(tray),
        Err(err) => {
            tracing::warn!(%err, "failed to create tray icon");
            None
        }
    }
}

fn has_cli_flag(flag: &str) -> bool {
    std::env::args().skip(1).any(|arg| arg == flag)
}

/// Rune's screenshot/inspection runs use headless tooling flags; skip creating
/// a tray icon (and keep the normal window) for them.
fn is_headless_cli() -> bool {
    const FLAGS: &[&str] = &[
        "--snap",
        "--scene",
        "--tree",
        "--script",
        "--html",
        "--list-scenes",
        "--window-script",
        "--video",
        "--frames",
        "--plan",
        "--playground",
        "--inspect-socket",
        "--stage",
        "--desktop",
    ];
    std::env::args().skip(1).any(|arg| {
        matches!(arg.as_str(), "--help" | "-h")
            || FLAGS.iter().any(|flag| {
                arg.strip_prefix(flag)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
            })
    })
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

pub fn start() {
    init_logging();

    let hidden_start = has_cli_flag(HIDDEN_FLAG);
    let headless = is_headless_cli();

    // The macOS window keeps its full-size content view (Rune's default), but
    // only the header's explicit .window_drag() regions move the window so
    // controls in the top bar stay clickable under the traffic lights band.
    let app = App::new(spec()).chrome(Chrome {
        drag_regions: true,
        ..Chrome::DEFAULT
    });
    let handle = app.handle();
    let tray = if headless {
        None
    } else {
        spawn_tray(handle.clone())
    };
    let has_tray = tray.is_some();
    let init_handle = handle.clone();
    // Keep the handle on the state: background work (folder picker, autostart
    // registry updates, long jobs) can wake the UI through `AppHandle::update`.
    let app = app
        .init(move || {
            let mut state = State::new();
            state.handle = Some(init_handle.clone());
            // The saved preference arrives with the first config response; the
            // default is to fully quit when the window is closed.
            state.close_to_tray = false;
            state.tray_available = has_tray;
            state._tray = tray;
            state
        })
        .on_close_request(on_close_request);
    // With a tray icon the app outlives its window; `--hidden` (written to the
    // system login item) starts without opening the main window at all.
    let app = if has_tray { app.keep_running() } else { app };
    let app = if hidden_start && has_tray {
        app.windowless()
    } else {
        app
    };
    app.run();
}

rune::android_main!(start);

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn macos_traffic_lights_do_not_overlap_topbar_content() {
        let mut rt = Runtime::new(State::new(), view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.set_titlebar_inset(67.0);
        rt.frame(0.0);
        let brand = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("brand"))
            .expect("brand block missing");
        assert!(
            brand.rect[0] >= 77.0,
            "topbar content must clear the traffic lights: {:?}",
            brand.rect
        );

        // In full screen the controls are gone; the revealed menu bar instead
        // pushes the whole view down.
        rt.set_full_screen_top_inset(38.0);
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let topbar = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("topbar"))
            .expect("topbar missing");
        assert!(
            topbar.rect[1] >= 38.0,
            "topbar under full-screen chrome: {:?}",
            topbar.rect
        );
    }

    #[test]
    fn renders_without_a_device_list() {
        let mut rt = Runtime::new(State::new(), view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("topbar").is_some());
        assert!(rt.find("brand-logo").is_some());
        assert!(rt.find("local-pane").is_some());
        assert!(rt.find("remote-pane").is_some());
    }

    #[test]
    fn file_panels_show_and_drag_scroll_bars_when_listings_overflow() {
        let mut state = State::new();
        seed_demo(&mut state);
        let now = now_ms();
        let many: Vec<FileEntry> = (0..60)
            .map(|i| FileEntry {
                name: format!("file-{i:02}.txt"),
                path: format!("/file-{i:02}.txt"),
                kind: EntryKind::File,
                size: 1024 + i,
                modified: Some(now.saturating_sub(i * 60_000)),
                hidden: false,
                readonly: false,
            })
            .collect();
        state.local.total = many.len() as u64;
        state.local.entries = many.clone();
        state.local.selected = None;
        state.remote.total = many.len() as u64;
        state.remote.entries = many;
        state.remote.selected = None;

        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }

        let elements = rt.elements();
        for pane_key in ["local-pane", "remote-pane"] {
            let pane = elements
                .iter()
                .find(|e| e.key.as_deref() == Some(pane_key))
                .unwrap_or_else(|| panic!("{pane_key} missing"));
            let bars: Vec<_> = elements
                .iter()
                .filter(|e| {
                    e.key.as_deref() == Some("scroll-bar") && e.path.contains(pane_key)
                })
                .collect();
            assert_eq!(bars.len(), 1, "{pane_key} has one vertical scroll bar");
            let bar = bars[0];
            assert!(
                bar.visible[2] > 0.0 && bar.visible[3] > 0.0,
                "{pane_key} scroll bar must be visible: {:?}",
                bar.visible
            );
            assert!(bar.rect[0] >= pane.rect[0]);
            assert!(bar.rect[0] + bar.rect[2] <= pane.rect[0] + pane.rect[2] + 0.5);
            let thumb = elements
                .iter()
                .find(|e| {
                    e.key.as_deref() == Some("thumb")
                        && e.path.contains(pane_key)
                        && e.path.contains("scroll-bar")
                })
                .unwrap_or_else(|| panic!("{pane_key} scroll thumb missing"));
            assert!(
                thumb.visible[2] >= 5.0 && thumb.visible[3] >= 32.0,
                "{pane_key} scroll thumb must be visible: {:?}",
                thumb.visible
            );
        }

        // Dragging the local pane's thumb scrolls the list.
        let thumb = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.key.as_deref() == Some("thumb")
                    && e.path.contains("local-pane")
                    && e.path.contains("scroll-bar")
            })
            .expect("local thumb");
        let row_before = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("l-/file-00.txt"))
            .expect("first local row")
            .rect[1];
        let x = thumb.rect[0] + thumb.rect[2] / 2.0;
        let y = thumb.rect[1] + thumb.rect[3] / 2.0;
        rt.pointer_move(x, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_down(x, y);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(x, y + 120.0);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(x, y + 240.0);
        rt.pointer_up(x, y + 240.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let row_after = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("l-/file-00.txt"))
            .expect("first local row after drag")
            .rect[1];
        assert!(
            row_after < row_before - 100.0,
            "dragging the thumb must scroll the list: {row_before} -> {row_after}"
        );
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
        // Selecting a folder in the active pane must arm the Copy (F5) button
        // and not be refused by the command layer (folders copy recursively).
        let mut state = State::new();
        seed_demo(&mut state);
        state.local.selected = Some("/Документы".into());
        state.remote.selected = Some("/Видео".into());
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);

        let copy_enabled = |rt: &Runtime<State>| {
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some("copy"))
                .unwrap_or_else(|| panic!("copy button missing"))
                .disabled
        };
        assert!(!copy_enabled(&rt), "local folder should arm Copy (F5)");

        rt.state.active_side = OpSide::Remote;
        rt.frame(0.0);
        assert!(!copy_enabled(&rt), "remote folder should arm Copy (F5)");

        rt.state.toast = None;
        rt.state.upload_selected();
        rt.state.download_selected();
        assert!(rt.state.toast.is_none(), "folder copy must not be refused");
    }

    #[test]
    fn copy_active_follows_the_active_pane() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.transfers.clear();

        state.active_side = OpSide::Local;
        state.copy_active();
        assert_eq!(state.transfers.len(), 1);
        assert_eq!(state.transfers[0].direction, Direction::Upload);

        state.active_side = OpSide::Remote;
        state.copy_active();
        assert_eq!(state.transfers.len(), 2);
        assert_eq!(state.transfers[0].direction, Direction::Download);
    }

    #[test]
    fn transfer_speed_is_measured_between_progress_samples() {
        let mut state = State::new();
        let id = state.queue_transfer(Direction::Upload, "/big.bin", None);
        state.transfers[0].sample_ms = 1_000;
        state.apply_transfer_progress(
            id.clone(),
            Direction::Upload,
            "/big.bin".into(),
            1_048_576,
            10_485_760,
            2_000,
        );
        assert_eq!(state.transfers[0].status, TransferStatus::Active);
        assert!((state.transfers[0].speed_bps - 1_048_576.0).abs() < 1.0);
        assert_eq!(format_speed(state.transfers[0].speed_bps), "1.0 МБ/с");

        // The next sample is smoothed: 60% of the old speed + 40% of the
        // instantaneous 2 MiB/s.
        state.apply_transfer_progress(
            id,
            Direction::Upload,
            "/big.bin".into(),
            3_145_728,
            10_485_760,
            3_000,
        );
        let expected = 1_048_576.0 * 0.6 + 2_097_152.0 * 0.4;
        assert!((state.transfers[0].speed_bps - expected).abs() < 1.0);
        assert_eq!(format_speed(state.transfers[0].speed_bps), "1.4 МБ/с");
        assert_eq!(format_speed(0.0), "");
    }

    #[test]
    fn changing_shares_keeps_the_local_pane() {
        let mut state = State::new();
        seed_demo(&mut state);
        // Simulate an already running session: only the first config response
        // restores the last local directory.
        state.config_loaded = true;
        assert!(!state.local.entries.is_empty());
        state.handle_response(Response::Config(Ok(filink_core::Config {
            alias: "Legion-PC".into(),
            shares: vec![SharedFolder::new(
                std::path::PathBuf::from("D:\\Files"),
                ShareAccess::ReadOnly,
            )],
            port: 53317,
            theme: ThemePreference::System,
            ui_scale: 1.0,
            last_local_path: "/C/Users/Paul".into(),
            close_to_tray: false,
        })));
        assert_eq!(state.shares.len(), 1);
        assert_eq!(state.shares[0].path, std::path::PathBuf::from("D:\\Files"));
        assert_eq!(state.shares[0].access, ShareAccess::ReadOnly);
        assert_eq!(state.status.as_ref().map(|st| st.shares.len()), Some(1));
        // The host panel always shows the whole PC, so changing what peers can
        // see must not reset the directory currently open.
        assert!(!state.local.entries.is_empty());
        assert_eq!(state.local.path, "/");
        assert!(!state.local.loading);
    }

    #[test]
    fn restores_last_local_directory_from_config() {
        let mut state = State::new();
        state.handle_response(Response::Config(Ok(filink_core::Config {
            last_local_path: "/C/Users/Paul/Documents".into(),
            ..filink_core::Config::default()
        })));
        assert_eq!(state.local.path, "/C/Users/Paul/Documents");
        assert!(state.local.loading, "restored directory must be browsed");
        assert!(state.config_loaded);
    }

    #[test]
    fn local_directory_change_is_remembered() {
        let mut state = State::new();
        state.config_loaded = true;
        // Simulate the worker's reply after opening a directory; the command
        // is a no-op without a worker, but the pane still adopts the path.
        state.handle_response(Response::Local {
            request_id: 0,
            result: Ok(filink_protocol::BrowseResponse {
                path: "/C/Users/Paul/Documents".into(),
                parent: Some("/C/Users/Paul".into()),
                entries: Vec::new(),
                total: 0,
                offset: 0,
                limit: filink_protocol::DEFAULT_PAGE_SIZE,
            }),
        });
        assert_eq!(state.local.path, "/C/Users/Paul/Documents");
    }

    #[test]
    fn shares_dialog_is_opened_by_its_own_button_before_settings() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (shares_x, _) = rt.find("shares").expect("shares button");
        let (settings_x, _) = rt.find("settings").expect("settings button");
        assert!(
            shares_x < settings_x,
            "shares button must sit before the settings button: {shares_x} vs {settings_x}"
        );

        // Settings now only holds device name and interface preferences.
        click(&mut rt, "settings");
        assert!(rt.state.settings_open);
        assert!(!rt.state.shares_open);
        assert!(rt.find("settings-alias").is_some());
        assert!(rt.find("shares-dialog").is_none());
        assert!(rt.find("share-0").is_none());
        assert!(rt.find("shares-pick-folder").is_none());
        click(&mut rt, "settings-close");
        assert!(!rt.state.settings_open);

        click(&mut rt, "shares");
        assert!(rt.state.shares_open);
        assert!(!rt.state.settings_open);
        assert!(rt.find("shares-dialog").is_some());
        assert!(rt.find("shares-pick-folder").is_some());
        assert!(rt.find("shares-close").is_some());
        assert!(rt.find("share-0").is_some());
        assert!(rt.find("share-1").is_some());
        click(&mut rt, "shares-close");
        assert!(!rt.state.shares_open);
    }

    #[test]
    fn shares_dialog_lists_shares_and_toggles_access_modes() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.shares_open = true;
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("share-0").is_some());
        assert!(rt.find("share-1").is_some());
        assert!(rt.find("share-0-access").is_some());
        assert!(rt.find("share-0-remove").is_some());
        // First demo share is read-write, second read-only.
        assert_eq!(rt.state.shares[0].access, ShareAccess::ReadWrite);
        assert_eq!(rt.state.shares[1].access, ShareAccess::ReadOnly);

        click(&mut rt, "share-0-access");
        assert_eq!(rt.state.shares[0].access, ShareAccess::ReadOnly);
        assert_eq!(
            rt.state.status.as_ref().unwrap().shares[0].access,
            ShareAccess::ReadOnly
        );
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("только для чтения")),
            "toast: {:?}",
            rt.state.toast
        );

        click(&mut rt, "share-1-access");
        assert_eq!(rt.state.shares[1].access, ShareAccess::ReadWrite);

        // Removing a share updates the list; the last one cannot be removed.
        click(&mut rt, "share-1-remove");
        assert_eq!(rt.state.shares.len(), 1);
        click(&mut rt, "share-0-remove");
        assert_eq!(rt.state.shares.len(), 1);
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|t| t.error && t.text.contains("хотя бы один")),
            "toast: {:?}",
            rt.state.toast
        );
    }

    #[test]
    fn main_page_lists_shares_and_opens_them_in_local_pane() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.mobile_tab = MobileTab::Remote;
        let expected = filink_vfs::SystemVfs::virtual_path(&state.shares[0].path).unwrap();
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("shares-strip").is_some());
        assert!(rt.find("share-link-0").is_some());
        assert!(rt.find("share-link-1").is_some());

        click(&mut rt, "share-link-0");
        assert_eq!(rt.state.mobile_tab, MobileTab::Local);
        assert_eq!(rt.state.active_side, OpSide::Local);
        assert!(rt.state.local.loading, "share click must browse the directory");
        assert_eq!(rt.state.local.history_back.last().unwrap(), "/");

        rt.update(|s, _| {
            s.handle_response(Response::Local {
                request_id: 0,
                result: Ok(filink_protocol::BrowseResponse {
                    path: expected.clone(),
                    parent: None,
                    entries: Vec::new(),
                    total: 0,
                    offset: 0,
                    limit: filink_protocol::DEFAULT_PAGE_SIZE,
                }),
            });
        });
        assert_eq!(rt.state.local.path, expected);
        assert!(!rt.state.local.loading);
    }

    #[test]
    fn shares_dialog_fits_on_a_small_screen_at_150_percent() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.ui_scale = 1.5;
        state.shares_open = true;
        let mut rt = Runtime::new(state, view, (430.0, 700.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("shares-dialog").is_some());
        assert!(rt.find("shares-pick-folder").is_some());
        assert!(rt.find("shares-close").is_some());
    }

    fn click(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} not found"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn settings_switch_theme_and_scale() {
        let mut state = State::new();
        seed_demo(&mut state);
        open_settings(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(false, 1.0));
        rt.frame(0.0);
        assert!(rt.find("settings-theme-system").is_some());
        assert!(rt.find("settings-theme-light").is_some());
        assert!(rt.find("settings-theme-dark").is_some());
        for (key, _) in SCALE_CHOICES {
            assert!(rt.find(key).is_some(), "scale chip {key} missing");
        }

        click(&mut rt, "settings-theme-light");
        assert_eq!(rt.state.theme, ThemePreference::Light);
        click(&mut rt, "settings-theme-dark");
        assert_eq!(rt.state.theme, ThemePreference::Dark);
        click(&mut rt, "settings-theme-system");
        assert_eq!(rt.state.theme, ThemePreference::System);

        click(&mut rt, "settings-scale-125");
        assert_eq!(rt.state.ui_scale, 1.25);
        click(&mut rt, "settings-scale-80");
        assert_eq!(rt.state.ui_scale, 0.8);
        click(&mut rt, "settings-scale-100");
        assert_eq!(rt.state.ui_scale, 1.0);
    }

    #[test]
    fn settings_toggle_autostart_launches_hidden_in_tray() {
        let options = autostart_options();
        assert_eq!(options.app_id_override(), Some(AUTOSTART_APP_ID));
        assert_eq!(options.display_name_override(), Some(AUTOSTART_APP_ID));
        assert_eq!(options.launch_args(), &[HIDDEN_FLAG.to_string()]);

        let mut state = State::new();
        seed_demo(&mut state);
        open_settings(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(false, 1.0));
        rt.frame(0.0);
        assert!(rt.find("settings-autostart").is_some());
        assert!(!rt.state.autostart);

        click(&mut rt, "settings-autostart");
        assert!(rt.state.autostart);
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|t| !t.error && t.text.contains("включён")),
            "toast: {:?}",
            rt.state.toast
        );

        click(&mut rt, "settings-autostart");
        assert!(!rt.state.autostart);
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|t| !t.error && t.text.contains("выключен")),
            "toast: {:?}",
            rt.state.toast
        );

        // Disabled by the user in Windows Startup Apps: stays unchecked and warns.
        rt.state.autostart = false;
        rt.state.toast = None;
        apply_autostart_result(&mut rt.state, true, Ok(LoginItemStatus::RequiresApproval));
        assert!(!rt.state.autostart);
        assert!(rt.state.autostart_busy == false);
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|t| t.error && t.text.contains("автозагрузки")),
            "toast: {:?}",
            rt.state.toast
        );
    }

    #[test]
    fn close_button_quits_by_default_and_hides_to_tray_when_selected() {
        let mut state = State::new();
        assert!(!should_hide_to_tray(&state));
        state.tray_available = true;
        // Default preference: closing the window fully quits the app.
        assert!(!should_hide_to_tray(&state));
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(false, 1.0));
        rt.frame(0.0);
        let mut decision = None;
        rt.update(|s, tx| decision = Some(on_close_request(s, tx)));
        assert_eq!(decision, Some(CloseResponse::Close));

        // "Keep in tray" hides the window instead of closing it.
        let mut state = State::new();
        state.tray_available = true;
        state.close_to_tray = true;
        assert!(should_hide_to_tray(&state));
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(false, 1.0));
        rt.frame(0.0);
        let mut decision = None;
        rt.update(|s, tx| decision = Some(on_close_request(s, tx)));
        assert_eq!(decision, Some(CloseResponse::Defer));

        // Without a tray icon the preference cannot hide the window.
        let mut state = State::new();
        state.close_to_tray = true;
        assert!(!should_hide_to_tray(&state));
    }

    #[test]
    fn settings_switch_close_behavior() {
        let mut state = State::new();
        seed_demo(&mut state);
        open_settings(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(false, 1.0));
        rt.frame(0.0);
        assert!(rt.find("settings-close-quit").is_some());
        assert!(rt.find("settings-close-tray").is_some());
        assert!(!rt.state.close_to_tray);

        click(&mut rt, "settings-close-tray");
        assert!(rt.state.close_to_tray);
        click(&mut rt, "settings-close-quit");
        assert!(!rt.state.close_to_tray);
    }

    #[test]
    fn tray_menu_offers_open_and_quit_and_the_icon_is_valid() {
        let menu = tray_menu();
        assert_eq!(menu.len(), 3);
        match &menu[0] {
            TrayItem::Action { id, label, enabled } => {
                assert_eq!(id, TRAY_SHOW_ID);
                assert!(!label.is_empty());
                assert!(enabled);
            }
            other => panic!("unexpected tray item: {other:?}"),
        }
        assert!(matches!(&menu[1], TrayItem::Separator));
        match &menu[2] {
            TrayItem::Action { id, label, enabled } => {
                assert_eq!(id, TRAY_QUIT_ID);
                assert!(!label.is_empty());
                assert!(enabled);
            }
            other => panic!("unexpected tray item: {other:?}"),
        }

        let icon = tray_icon();
        assert_eq!(icon.width, 32);
        assert_eq!(icon.height, 32);
        assert_eq!(icon.rgba.len(), 32 * 32 * 4);
        assert!(icon.rgba.chunks_exact(4).any(|px| px[3] == 255));
    }

    #[test]
    fn themes_use_balanced_slate_palette() {
        let dark = app_theme(true);
        assert_eq!(dark.bg, Color::srgb(0x232830));
        assert_eq!(dark.card, Color::srgb(0x2c323c));
        assert_eq!(dark.card_border, Color::srgb(0x414958));
        assert_eq!(dark.text, Color::srgb(0xe6eaf0));
        assert_eq!(dark.text_secondary, Color::srgb(0xa3adbb));
        assert_eq!(dark.accent, Color::srgb(0x5b9bff));
        assert_eq!(dark.danger, Color::srgb(0xf07a7a));
        assert_eq!(dark.ok, Color::srgb(0x8fd19a));
        // The light theme is a muted paper grey rather than pure white, with a
        // comfortably visible row selection.
        let light = app_theme(false);
        assert_eq!(light.bg, Color::srgb(0xe1e5ec));
        assert_eq!(light.card, Color::srgb(0xeef1f5));
        assert_eq!(light.accent, Color::srgb(0x2f6fe0));
        assert!(light.selection.a >= 0.28, "light selection too pale");
        assert!(light.selection.a > dark.selection.a);
    }

    #[test]
    fn ui_scale_zooms_the_whole_view() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(rt.zoom(), 1.0);
        assert_eq!(rt.viewport(), (1180.0, 760.0));

        rt.update(|s, _| s.ui_scale = 1.25);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.zoom(), 1.25);
        // Layout gets 1180 / 1.25 = 944 by 760 / 1.25 = 608 view points.
        assert_eq!(rt.viewport(), (944.0, 608.0));
    }

    #[test]
    fn config_response_applies_saved_appearance() {
        let mut state = State::new();
        state.handle_response(Response::Config(Ok(filink_core::Config {
            alias: "Legion-PC".into(),
            shares: vec![SharedFolder::new(
                std::path::PathBuf::from("D:\\Files"),
                ShareAccess::ReadWrite,
            )],
            port: 53317,
            theme: ThemePreference::Light,
            ui_scale: 1.5,
            last_local_path: "/".into(),
            close_to_tray: true,
        })));
        assert_eq!(state.theme, ThemePreference::Light);
        assert_eq!(state.ui_scale, 1.5);
        assert!(state.close_to_tray);
        // Out-of-range values from a hand-edited config are clamped.
        state.handle_response(Response::Config(Ok(filink_core::Config {
            theme: ThemePreference::Dark,
            ui_scale: 5.0,
            ..filink_core::Config::default()
        })));
        assert_eq!(state.theme, ThemePreference::Dark);
        assert_eq!(state.ui_scale, filink_core::MAX_UI_SCALE);
    }

    #[test]
    fn settings_fit_on_a_small_screen_at_150_percent() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.ui_scale = 1.5;
        open_settings(&mut state);
        let mut rt = Runtime::new(state, view, (430.0, 700.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("settings-dialog").is_some());
        assert!(rt.find("settings-close").is_some());
        assert!(rt.find("settings-scale-150").is_some());
        assert!(rt.find("settings-close-quit").is_some());
        assert!(rt.find("settings-close-tray").is_some());
    }

    #[test]
    fn folder_creation_is_not_available() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("local-mkdir").is_none());
        assert!(rt.find("remote-mkdir").is_none());

        // Enter on a selected file does not open any dialog or change folder.
        click(&mut rt, "l-/заметки.txt");
        rt.key(KeyEvent { key: Key::Enter, mods: rune::Mods::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.prompt.is_none());
        assert_eq!(rt.state.local.path, "/");
        assert_eq!(rt.state.local.selected.as_deref(), Some("/заметки.txt"));
    }

    #[test]
    fn rename_prefills_the_current_name() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        click(&mut rt, "local-rename");
        let prompt = rt.state.prompt.as_ref().expect("rename prompt");
        assert!(prompt.side == OpSide::Local);
        assert_eq!(prompt.path, "/отчёт.pdf");
        assert_eq!(rt.state.prompt_edit.text, "отчёт.pdf");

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
        rt.state.prompt_edit.replace_text("итог.pdf");
        click(&mut rt, "prompt-ok");
        assert!(rt.state.prompt.is_none());
        assert!(rt.state.toast.is_none());

        // Escape closes the dialog without doing anything.
        click(&mut rt, "local-rename");
        assert!(rt.state.prompt.is_some());
        rt.key(rune::KeyEvent { key: Key::Escape, mods: rune::Mods::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.prompt.is_none());
    }

    #[test]
    fn add_share_prompt_accepts_existing_directory_and_draws_above_shares_modal() {
        let dir = std::env::temp_dir().join(format!(
            "filink-add-share-prompt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = State::new();
        state.local.path = dir.to_string_lossy().to_string();
        state.shares_open = true;
        state.open_add_share_prompt();
        assert!(
            state
                .prompt
                .as_ref()
                .is_some_and(|p| p.kind == PromptKind::AddShare)
        );
        let mut rt = Runtime::new(state, view, (430.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("prompt-ok").is_some());
        assert!(rt.find("shares-dialog").is_some());

        rt.state.prompt_edit.replace_text("relative/dir");
        click(&mut rt, "prompt-ok");
        assert!(rt.state.prompt.is_some(), "invalid path must keep the dialog");
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|t| t.error && t.text.contains("полный путь")),
            "toast: {:?}",
            rt.state.toast
        );

        rt.state.toast = None;
        rt.state
            .prompt_edit
            .replace_text(dir.to_string_lossy().to_string());
        click(&mut rt, "prompt-ok");
        assert!(rt.state.prompt.is_none());
        assert!(rt.state.shares_open, "shares dialog stays open behind the prompt");
        let canonical = dir.canonicalize().unwrap();
        assert!(rt.state.shares.iter().any(|share| share.path == canonical));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_paths_resolve_absolute_relative_and_parent() {
        assert_eq!(resolve_typed_path("/", "/docs/Фото").unwrap(), "/docs/Фото");
        assert_eq!(resolve_typed_path("/docs", "Фото").unwrap(), "/docs/Фото");
        assert_eq!(resolve_typed_path("/docs/Фото", "..").unwrap(), "/docs");
        assert_eq!(resolve_typed_path("/docs", r"..\Фото").unwrap(), "/Фото");
        assert_eq!(resolve_typed_path("/docs", "../../..").unwrap(), "/");
        assert_eq!(resolve_typed_path("/docs", "  ./a//b/  ").unwrap(), "/docs/a/b");
        assert_eq!(
            resolve_typed_path("/", r"C:\Users\Paul").unwrap(),
            "/C/Users/Paul"
        );
        assert_eq!(resolve_typed_path("/C", "d:").unwrap(), "/D");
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

        let page = |path: &str| Response::Local {
            request_id: 0,
            result: Ok(filink_protocol::BrowseResponse {
                path: path.into(),
                parent: filink_protocol::parent_of(path),
                entries: Vec::new(),
                total: 0,
                offset: 0,
                limit: filink_protocol::DEFAULT_PAGE_SIZE,
            }),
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
        assert!(rt.state.local.history_back.is_empty());
        assert!(!rt.state.local.loading);

        click(&mut rt, "l-parent");
        assert_eq!(rt.state.local.history_back, vec!["/Документы"]);
        assert!(rt.state.local.loading);
    }

    #[test]
    fn single_click_selects_and_double_click_opens_folder() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let key = "l-/Документы";

        let (x, y) = rt.find(key).expect("folder row");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.local.selected.as_deref(), Some("/Документы"));
        assert_eq!(rt.state.local.path, "/");
        assert_eq!(rt.state.active_side, OpSide::Local);

        // The second press within the double-click interval opens the folder.
        let (x, y) = rt.find(key).expect("folder row");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.local.history_back, vec!["/"]);
        assert!(rt.state.local.loading);
    }

    #[test]
    fn ctrl_click_toggles_multiple_selection() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let ctrl_click = |rt: &mut Runtime<State>, key: &str| {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} not found"));
            rt.physical_input(rune::PhysicalInput::Modifiers(rune::Mods::CTRL));
            rt.pointer_move(x, y);
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.physical_input(rune::PhysicalInput::Modifiers(rune::Mods::NONE));
            rt.frame(0.0);
        };
        let selected_paths = |rt: &Runtime<State>| -> Vec<String> {
            rt.state
                .local
                .selected_entries(rt.state.show_hidden)
                .into_iter()
                .map(|e| e.path.clone())
                .collect()
        };

        click(&mut rt, "l-/Документы");
        assert_eq!(selected_paths(&rt), vec!["/Документы"]);

        ctrl_click(&mut rt, "l-/Фото");
        ctrl_click(&mut rt, "l-/отчёт.pdf");
        assert_eq!(
            selected_paths(&rt),
            vec!["/Документы", "/Фото", "/отчёт.pdf"]
        );

        // Ctrl+click on an already selected row removes only that row.
        ctrl_click(&mut rt, "l-/Фото");
        assert_eq!(
            selected_paths(&rt),
            vec!["/Документы", "/отчёт.pdf"]
        );

        // Copy (F5) queues every selected entry.
        rt.state.transfers.clear();
        rt.state.active_side = OpSide::Local;
        rt.state.upload_selected();
        let mut paths: Vec<String> = rt
            .state
            .transfers
            .iter()
            .map(|t| t.path.clone())
            .collect();
        paths.sort();
        assert_eq!(paths, vec!["/Документы", "/отчёт.pdf"]);
    }

    #[test]
    fn arrows_move_selection_and_enter_opens_directory() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.local.clear_selection();

        state.move_selection(1);
        assert_eq!(state.local.selected.as_deref(), Some("/Документы"));
        state.move_selection(1);
        assert_eq!(state.local.selected.as_deref(), Some("/Фото"));
        state.move_selection(-1);
        assert_eq!(state.local.selected.as_deref(), Some("/Документы"));

        state.activate_selection();
        assert_eq!(state.local.history_back, vec!["/"]);
        assert!(state.local.loading);
    }

    #[test]
    fn enter_on_parent_row_goes_up() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.local.path = "/Документы".into();
        state.local.parent = Some("/".into());
        state.local.selected = Some("/Документы".into());

        state.move_selection(-1);
        assert!(state.local.parent_selected);
        assert_eq!(state.local.selected, None);

        state.activate_selection();
        assert_eq!(state.local.history_back, vec!["/Документы"]);
        assert!(state.local.loading);
    }

    #[test]
    fn entering_a_folder_leaves_focus_on_the_parent_row() {
        let page = || Response::Local {
            request_id: 0,
            result: Ok(filink_protocol::BrowseResponse {
                path: "/Документы".into(),
                parent: Some("/".into()),
                entries: Vec::new(),
                total: 0,
                offset: 0,
                limit: filink_protocol::DEFAULT_PAGE_SIZE,
            }),
        };
        let enter_and_load = |rt: &mut Runtime<State>, response: Response| {
            rt.update(|s, tx| {
                s.handle_response(response);
                let _ = poll(s, 0.0, tx);
            });
            rt.frame(1.0 / 60.0);
        };
        let focused = |rt: &mut Runtime<State>| {
            let mut key = None;
            rt.update(|_, tx| key = tx.focused().map(str::to_string));
            key
        };

        // Enter on the selected folder.
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        click(&mut rt, "l-/Документы");
        rt.key(KeyEvent { key: Key::Enter, mods: rune::Mods::default() });
        rt.frame(0.0);
        assert!(rt.state.local.loading);
        enter_and_load(&mut rt, page());
        assert_eq!(rt.state.local.path, "/Документы");
        assert!(rt.state.local.parent_selected);
        assert_eq!(rt.state.local.selected, None);
        assert!(rt.find("l-parent").is_some());
        assert_eq!(focused(&mut rt).as_deref(), Some("l-parent"));

        // Double click with the mouse.
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        click(&mut rt, "l-/Документы");
        click(&mut rt, "l-/Документы");
        assert!(rt.state.local.loading);
        enter_and_load(&mut rt, page());
        assert_eq!(rt.state.local.path, "/Документы");
        assert!(rt.state.local.parent_selected);
        assert_eq!(rt.state.local.selected, None);
        assert_eq!(focused(&mut rt).as_deref(), Some("l-parent"));
    }

    #[test]
    fn remote_directory_change_selects_parent_row() {
        let mut state = State::new();
        seed_demo(&mut state);
        state.handle_response(Response::Remote {
            request_id: 0,
            result: Ok(filink_protocol::BrowseResponse {
                path: "/Видео".into(),
                parent: Some("/".into()),
                entries: Vec::new(),
                total: 0,
                offset: 0,
                limit: filink_protocol::DEFAULT_PAGE_SIZE,
            }),
        });
        assert_eq!(state.remote.path, "/Видео");
        assert!(state.remote.parent_selected);
        assert_eq!(state.remote.selected, None);
        assert_eq!(state.focus_list, Some(Panel::Remote));
    }

    #[test]
    fn arrows_and_enter_work_while_a_row_has_focus() {
        let mut state = State::new();
        seed_demo(&mut state);
        let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
        rt.frame(0.0);
        click(&mut rt, "l-/Документы");

        rt.key(KeyEvent { key: Key::Down, mods: rune::Mods::default() });
        rt.frame(0.0);
        assert_eq!(rt.state.local.selected.as_deref(), Some("/Фото"));

        rt.key(KeyEvent { key: Key::Enter, mods: rune::Mods::default() });
        rt.frame(0.0);
        assert_eq!(rt.state.local.history_back, vec!["/"]);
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
        assert!(state.local.selected_entries(state.show_hidden).is_empty());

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
        assert_eq!(confirm.entries[0].name, "архив.zip");
        // Cancelling keeps everything as it was.
        click(&mut rt, "delete-cancel");
        assert!(rt.state.confirm_delete.is_none());
        // Confirming closes the dialog.
        click(&mut rt, "remote-delete");
        click(&mut rt, "delete-ok");
        assert!(rt.state.confirm_delete.is_none());
    }

    #[test]
    fn only_current_transfers_are_shown_in_the_strip() {
        let render = |state: State| {
            let mut rt = Runtime::new(state, view, (1180.0, 760.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt
        };

        let mut state = State::new();
        seed_demo(&mut state);
        let rt = render(state);
        // Active (t1) and queued (t2) transfers are shown; finished/cancelled
        // history (t3, t4) is hidden.
        assert!(rt.find("transfer-t1").is_some());
        assert!(rt.find("transfer-t2").is_some());
        assert!(rt.find("cancel-t1").is_some());
        assert!(rt.find("cancel-t2").is_some());
        assert!(rt.find("transfer-t3").is_none());
        assert!(rt.find("transfer-t4").is_none());

        // As soon as a transfer finishes its progress row disappears.
        let mut state = State::new();
        seed_demo(&mut state);
        state.handle_event(CoreEvent::TransferDone {
            id: "t1".into(),
            direction: Direction::Download,
            path: "/архив.zip".into(),
        });
        let rt = render(state);
        assert!(rt.find("transfer-t1").is_none());
        assert!(rt.find("cancel-t1").is_none());
        assert!(rt.find("transfer-t2").is_some());

        // When nothing is live the whole strip disappears.
        let mut state = State::new();
        seed_demo(&mut state);
        state.handle_event(CoreEvent::TransferDone {
            id: "t1".into(),
            direction: Direction::Download,
            path: "/архив.zip".into(),
        });
        state.handle_event(CoreEvent::TransferCancelled {
            id: "t2".into(),
            direction: Direction::Upload,
            path: "/Фото".into(),
        });
        let rt = render(state);
        assert!(rt.find("transfer-t1").is_none());
        assert!(rt.find("transfer-t2").is_none());
        assert!(rt.find("transfers").is_none());
    }

    #[test]
    fn transfer_name_fits_wide_and_truncates_only_in_a_narrow_window() {
        let long_name = "filink-0.16.0-windows-x64-very-long-archive-name-final.tar.gz";
        let make_state = || {
            let mut state = State::new();
            seed_demo(&mut state);
            state.transfers.truncate(2);
            state.transfers[0].path = format!("/{long_name}");
            state.transfers[0].done = 42;
            state.transfers[0].total = 100;
            state
        };
        let render = |size: (f32, f32)| {
            let mut rt = Runtime::new(make_state(), view, size, Env::new(true, 1.0));
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
            rt
        };
        let name_info = |rt: &Runtime<State>, id: &str| {
            let key = format!("transfer-name-{id}");
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key.as_str()))
                .unwrap_or_else(|| panic!("transfer name {id} missing"))
        };

        let wide = render((1180.0, 760.0));
        let wide_name = name_info(&wide, "t1");
        assert_eq!(wide_name.text.as_deref(), Some(long_name));
        assert!(
            !wide_name.text_cut,
            "wide window must show the whole name: {wide_name:?}"
        );

        let narrow = render((430.0, 820.0));
        let narrow_name = name_info(&narrow, "t1");
        assert_eq!(narrow_name.text.as_deref(), Some(long_name));
        assert!(narrow_name.text_cut, "narrow window must ellipsize the long name");
        assert!(
            narrow_name.visible[2] >= 80.0,
            "the truncated name must stay readable: {:?}",
            narrow_name.visible
        );
        let short_name = name_info(&narrow, "t2");
        assert!(!short_name.text_cut, "a short name must fit even in a narrow window");
        let strip = narrow
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("transfers"))
            .expect("transfers strip");
        assert!(strip.rect[0] + strip.rect[2] <= 430.0 + 0.5);
    }

    #[test]
    fn transfer_status_transitions_are_deduplicated() {
        let mut state = State::new();
        let response = |entries: Vec<FileEntry>| Response::Local {
            request_id: 0,
            result: Ok(filink_protocol::BrowseResponse {
                path: "/".into(),
                parent: None,
                entries,
                total: 0,
                offset: 0,
                limit: 500,
            }),
        };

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
        let local_v = filink_vfs::SystemVfs::virtual_path(&local_share).unwrap();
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

        // Local browse through the bridge: the host panel can open any folder
        // on the PC, including the private test directory.
        state.load_local(&local_v);
        assert!(
            wait_until(
                &mut state,
                &mut |s| !s.local.loading && s.local.entries.iter().any(|e| e.name == "local.txt"),
                Duration::from_secs(10),
            ),
            "local browse should list the test folder, toast: {:?}",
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
            peer_rt.block_on(peer.stop());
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

        // Local: delete a folder through the confirm dialog.
        std::fs::create_dir(local_share.join("created-by-ui")).unwrap();
        state.load_local(&local_v);
        assert!(
            wait_until(
                &mut state,
                &mut |s| !s.local.loading
                    && s.local.entries.iter().any(|e| e.name == "created-by-ui"),
                Duration::from_secs(10),
            ),
            "local listing should include the new folder, toast: {:?}",
            state.toast
        );
        state.local.selected = Some(format!("{local_v}/created-by-ui"));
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

        // Remote: browse into /docs, rename a file, delete it.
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
        state.load_local(&local_v);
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
        state.load_local(&local_v);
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
        peer_rt.block_on(peer.stop());
        drop(state);
        let _ = std::fs::remove_dir_all(&base);
    }
}
