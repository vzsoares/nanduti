//! TUI state, keys and the daemon calls they make.

mod field;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nanduti_core::paths::Paths;
use nanduti_core::rpc::{Caller, Client};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use serde_json::{Value, json};

pub use field::{Field, attach_root, edit_dir};

use crate::clipboard;
use crate::help;
use crate::model::{self, Filter, Row, Session, Snapshot};
use crate::monitor::{self as mon, Monitor};
use crate::textbox::SharedRegisters;
use crate::view;

/// What a line of typed input is for.
#[derive(Clone, Debug)]
pub enum Purpose {
    Search,
    Rename(String),
    RenameGroup(String),
    NewGroup,
    GroupTool(String),
    Move(String),
    Quick(String),
    NewSession { group: String, directory: String },
    Fork(String),
    Setting(String),
}

impl Purpose {
    pub fn label(&self) -> &'static str {
        match self {
            Purpose::Search => "search",
            Purpose::Rename(_) | Purpose::RenameGroup(_) => "rename to",
            Purpose::NewGroup => "new group path",
            Purpose::GroupTool(_) => "group tool (empty clears)",
            Purpose::Move(_) => "move to group",
            Purpose::Quick(_) => "prompt",
            Purpose::NewSession { .. } => "new session name",
            Purpose::Fork(_) => "fork name",
            Purpose::Setting(_) => "value",
        }
    }

    /// What enter does.
    pub fn verb(&self) -> &'static str {
        match self {
            Purpose::Search => "keep",
            Purpose::Rename(_) | Purpose::RenameGroup(_) => "rename",
            Purpose::NewGroup => "create",
            Purpose::Move(_) => "move",
            Purpose::Quick(_) => "send",
            Purpose::NewSession { .. } => "go on",
            Purpose::Fork(_) => "fork",
            Purpose::GroupTool(_) | Purpose::Setting(_) => "save",
        }
    }
}

/// An action that asks `y` before it runs.
#[derive(Clone, Debug)]
pub enum Confirm {
    Kill(String),
    KillAll(String),
    Delete(String),
    DeleteGroup(String),
    Restart(String),
    ReviveAll(String),
    DeleteArchived(String),
}

pub enum Mode {
    List,
    Input(Box<Field>),
    Confirm { what: Confirm, prompt: String },
    Copy,
    Help { top: usize },
    Settings { rows: Vec<Value>, sel: usize },
    Messages { rows: Vec<Value>, sel: usize },
    Archived { rows: Vec<Session>, sel: usize, more: bool },
    Monitor,
}

/// A popup that closed before its script wrote an exit code.
pub const POPUP_CLOSED: &str = "editor closed early";

/// Work the run loop does with the terminal released.
pub enum External {
    Attach {
        target: String,
        socket: String,
    },
    /// A shell script, run in `dir`; `after` follows when it exits.
    Script {
        script: String,
        dir: PathBuf,
        after: After,
    },
    /// The open field's text in the user's editor.
    Edit {
        text: String,
    },
}

pub enum After {
    Nothing,
    Spawn {
        name: String,
        group: String,
        directory: String,
        file: PathBuf,
        /// The `#!` lines as written, to tell an edit from the defaults.
        tool: String,
        yolo: bool,
        args: String,
        env: String,
    },
    Review {
        id: String,
        repo: String,
        file: PathBuf,
        subject: String,
    },
    Switch {
        id: String,
        file: PathBuf,
    },
}

pub struct App {
    pub paths: Paths,
    client: Option<Client>,
    pub snap: Snapshot,
    pub rows: Vec<Row>,
    pub sel: usize,
    pub folded: HashSet<String>,
    pub filter: Filter,
    pub search: String,
    pub show_empty: bool,
    pub mode: Mode,
    pub flash: Option<(String, Instant)>,
    pub preview: String,
    pub preview_prompt: String,
    /// The preview pane is a full-screen app: show its top rows, not its bottom.
    pub preview_top: bool,
    preview_id: String,
    /// The selection moved: fetch its preview after the next frame.
    pub preview_due: bool,
    pub stats: Value,
    pub monitor: Monitor,
    /// Thousandths of the body width given to the preview.
    pub split: u16,
    /// A drag that started on the divider is in progress.
    drag: bool,
    /// Opens a URL in the default browser; replaced in tests.
    open: Box<dyn FnMut(&str)>,
    last_click: Option<(usize, Instant)>,
    /// Pending vim count for the next row motion; 0 when none.
    pub count: usize,
    /// First list row drawn last frame; the hit-test for clicks.
    pub list_offset: std::cell::Cell<usize>,
    /// The `mouse_mode` setting: report mouse events to the TUI.
    pub mouse: bool,
    pane_box: (u16, u16),
    /// Columns and rows the selected session's text is drawn in.
    text_box: (u16, u16),
    /// When a changed `text_box` has settled enough to resize the window to it.
    fit_at: Option<Instant>,
    pub quit: bool,
    pub pending: Option<External>,
    /// What the fields share when they take vim keys; `NANDUTI_VIM=0` turns that off.
    vim: Option<SharedRegisters>,
    /// The system clipboard; replaced in tests.
    clip: field::ReadClipboard,
    copy: Box<dyn FnMut(&str)>,
    /// The clock that times keys after the help box; replaced in tests.
    pub(crate) mono: Box<dyn Fn() -> Instant>,
    /// The key that last sent a field, and when.
    sent: Option<(KeyEvent, Instant)>,
    /// The help box's furthest scroll and shown rows, as last drawn.
    pub help_room: std::cell::Cell<(usize, usize)>,
    pub(crate) help_shut: Option<help::Shut>,
}

const SPLIT_STEP: u16 = 50;
/// Quiet time after the preview area changes size before a window follows it.
const FIT_SETTLE: Duration = Duration::from_millis(250);
const SPLIT_DEFAULT: u16 = 450;

fn split_file(paths: &Paths) -> PathBuf {
    paths.home.join("tui-split")
}

/// The saved preview width, else the default.
pub fn load_split(paths: &Paths) -> u16 {
    std::fs::read_to_string(split_file(paths))
        .ok()
        .and_then(|t| t.trim().parse::<u16>().ok())
        .map_or(SPLIT_DEFAULT, view::clamp_split)
}

fn save_split(paths: &Paths, split: u16) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.home)?;
    std::fs::write(split_file(paths), format!("{split}\n"))
}

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

impl App {
    pub fn new(paths: Paths) -> App {
        let split = load_split(&paths);
        App {
            paths,
            client: None,
            snap: Snapshot::default(),
            rows: Vec::new(),
            sel: 0,
            folded: HashSet::new(),
            filter: Filter::All,
            search: String::new(),
            show_empty: true,
            mode: Mode::List,
            flash: None,
            preview: String::new(),
            preview_prompt: String::new(),
            preview_top: false,
            preview_id: String::new(),
            preview_due: false,
            stats: Value::Null,
            monitor: Monitor::default(),
            split,
            drag: false,
            open: Box::new(open_url),
            last_click: None,
            count: 0,
            list_offset: std::cell::Cell::new(0),
            mouse: true,
            pane_box: (0, 0),
            text_box: (0, 0),
            fit_at: None,
            quit: false,
            pending: None,
            vim: std::env::var_os("NANDUTI_VIM")
                .is_none_or(|v| v != "0")
                .then(SharedRegisters::default),
            clip: Arc::new(clipboard::read),
            copy: Box::new(clipboard::copy),
            mono: Box::new(Instant::now),
            sent: None,
            help_room: std::cell::Cell::new((0, 0)),
            help_shut: None,
        }
    }

    /// A daemon call; the connection is reopened once if it dropped.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        for attempt in 0..2 {
            if self.client.is_none() {
                self.client = Some(Client::connect(&self.paths, Caller::default()).map_err(|e| e.message)?);
            }
            let Some(c) = self.client.as_mut() else { continue };
            match c.call(method, params.clone()) {
                Ok(v) => return Ok(v),
                Err(e)
                    if attempt == 0
                        && (e.message.starts_with("daemon socket") || e.message.contains("closed the connection")) =>
                {
                    self.client = None;
                }
                Err(e) => return Err(e.message),
            }
        }
        Err("cannot reach the nanduti daemon".into())
    }

    /// A call whose text, or failure in words for a person, goes to the flash line.
    fn act(&mut self, method: &str, params: Value) -> Option<Value> {
        match self.call(method, params) {
            Ok(v) => {
                let text = s(&v, "text");
                if !text.is_empty() {
                    self.say(text);
                }
                Some(v)
            }
            Err(e) => {
                self.say(for_a_person(e, &self.snap));
                None
            }
        }
    }

    pub fn say(&mut self, msg: impl Into<String>) {
        self.flash = Some((msg.into(), Instant::now()));
    }

    pub fn refresh(&mut self) {
        match self.call("tui.snapshot", json!({})) {
            Ok(v) => match serde_json::from_value(v["json"].clone()) {
                Ok(snap) => self.snap = snap,
                Err(e) => self.say(format!("unreadable snapshot from the daemon: {e}")),
            },
            Err(e) => self.say(e),
        }
        self.rebuild();
    }

    pub fn rebuild(&mut self) {
        let key = self.rows.get(self.sel).map(Row::key);
        let v = model::View {
            folded: &self.folded,
            filter: self.filter,
            search: &self.search,
            show_empty: self.show_empty,
        };
        self.rows = model::rows(&self.snap, &v);
        if let Some(k) = key
            && let Some(i) = self.rows.iter().position(|r| r.key() == k)
        {
            self.sel = i;
        }
        self.sel = self.sel.min(self.rows.len().saturating_sub(1));
    }

    /// False when the daemon did not answer and `stats` kept its old value.
    pub fn refresh_stats(&mut self) -> bool {
        match self.call("tui.stats", json!({})) {
            Ok(v) => {
                self.stats = v["json"].clone();
                true
            }
            Err(_) => false,
        }
    }

    pub fn monitor_due(&self, now: Instant) -> bool {
        self.monitor.due(matches!(self.mode, Mode::Monitor), now)
    }

    /// One monitor reading: the machine in-process, the agents from the daemon.
    pub fn sample_monitor(&mut self) {
        // Stale CPU times against a fresh clock would skew the next delta.
        let fresh = self.refresh_stats();
        let now = Instant::now();
        if self.monitor.disk_due(now) {
            let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
            self.monitor.record_disk(nanduti_core::usage::disk(&home), now);
        }
        self.monitor.record(mon::Sample {
            at: Instant::now(),
            cpu: nanduti_core::usage::cpu(),
            mem: nanduti_core::usage::memory(),
            load: nanduti_core::usage::load(),
            procs: if fresh {
                mon::procs(&self.stats)
            } else {
                Default::default()
            },
        });
    }

    pub fn selected(&self) -> Option<&Session> {
        match self.rows.get(self.sel) {
            Some(Row::Session { id, .. }) => self.snap.session(id),
            _ => None,
        }
    }

    fn selected_id(&self) -> Option<String> {
        self.selected().map(|s| s.id.clone())
    }

    /// Reload the preview when the selection changed or `force` is set.
    pub fn refresh_preview(&mut self, force: bool) {
        let id = self.selected_id().unwrap_or_default();
        if id.is_empty() {
            self.preview.clear();
            self.preview_prompt.clear();
            self.preview_id.clear();
            return;
        }
        if !force && id == self.preview_id {
            return;
        }
        // A new selection's box is only known after its next draw, and mid-drag sizes
        // are skipped: either way the settled one goes out from `fit_due`.
        if id != self.preview_id {
            self.fit_at = Some(Instant::now() + FIT_SETTLE);
        }
        self.preview_id = id.clone();
        let (cols, rows) = if self.fit_at.is_some() { (0, 0) } else { self.text_box };
        match self.call(
            "tui.preview",
            json!({ "id": id, "lines": 200, "cols": cols, "rows": rows }),
        ) {
            Ok(v) => {
                self.preview = model::strip_ansi(v["json"]["text"].as_str().unwrap_or(""));
                self.preview_prompt = s(&v["json"], "prompt");
                self.preview_top = v["json"]["top"].as_bool().unwrap_or(false);
            }
            Err(e) => {
                self.preview = e;
                self.preview_prompt.clear();
                self.preview_top = false;
            }
        }
    }

    /// A pushed daemon event.
    pub fn on_event(&mut self, ev: &Value) {
        let kind = s(ev, "event");
        let id = s(ev, "id");
        if kind == "focus" {
            self.refresh();
            if self.focus_waits(&id) {
                return;
            }
            if let Some(g) = self.snap.session(&id).map(|x| x.group.clone()) {
                let mut path = g.as_str();
                while !path.is_empty() {
                    self.folded.remove(path);
                    path = parent(path);
                }
            }
            self.search.clear();
            self.filter = Filter::All;
            self.rebuild();
            if let Some(i) = self.rows.iter().position(|r| r.key() == format!("s:{id}")) {
                self.sel = i;
                if matches!(self.mode, Mode::Help { .. }) {
                    self.help_shut = Some(help::Shut::by_itself((self.mono)()));
                }
                self.mode = Mode::List;
                if ev["enter"].as_bool().unwrap_or(false)
                    && let Some(sess) = self.snap.session(&id).cloned()
                {
                    self.attach(&sess);
                }
            }
            self.refresh_preview(true);
            return;
        }
        if kind == "settings" {
            self.load_mouse();
        }
        if kind == "status"
            && let Some(sess) = self.snap.sessions.iter_mut().find(|x| x.id == id)
        {
            sess.status = s(ev, "status");
            sess.last_status_at = now_ns();
            self.rebuild();
            if id == self.preview_id {
                self.refresh_preview(true);
            }
            return;
        }
        self.refresh();
        if id.is_empty() || id == self.preview_id {
            self.refresh_preview(true);
        }
    }

    /// A key in any mode; digits before j/k/arrows build a vim-style count.
    pub fn key(&mut self, k: KeyEvent) {
        if self.echoes_send(k) {
            return;
        }
        // A field or prompt opened since the box went takes every key.
        if !matches!(self.mode, Mode::List) {
            self.help_shut = None;
        } else if self.meant_for_help(k) {
            self.count = 0;
            return;
        }
        let rows_mode = matches!(
            self.mode,
            Mode::List | Mode::Settings { .. } | Mode::Messages { .. } | Mode::Archived { .. }
        );
        let mods = k.modifiers - KeyModifiers::SHIFT;
        if !rows_mode || !mods.is_empty() {
            self.count = 0;
            return self.key_once(k);
        }
        if let KeyCode::Char(c @ '0'..='9') = k.code
            && (c != '0' || self.count > 0)
            && !k.modifiers.contains(KeyModifiers::SHIFT)
        {
            self.count = (self.count * 10 + usize::from(u8::try_from(c).unwrap_or(b'0') - b'0')).min(MAX_COUNT);
            return;
        }
        let motion = !k.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(k.code, KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k'));
        let n = std::mem::take(&mut self.count);
        if n > 0 && k.code == KeyCode::Esc {
            return;
        }
        for _ in 0..if motion { n.max(1) } else { 1 } {
            self.key_once(k);
        }
    }

    fn key_once(&mut self, k: KeyEvent) {
        self.end_drag();
        if matches!(self.mode, Mode::Input(_)) {
            return self.field_key(k);
        }
        let mode = std::mem::replace(&mut self.mode, Mode::List);
        self.mode = match mode {
            mode @ (Mode::List | Mode::Input(_)) => {
                self.mode = mode;
                self.list_key(k);
                return;
            }
            Mode::Confirm { what, prompt } => match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.confirmed(what);
                    return;
                }
                KeyCode::Char('n') | KeyCode::Esc | KeyCode::Char('q') => Mode::List,
                _ => Mode::Confirm { what, prompt },
            },
            Mode::Copy => {
                self.copy_key(k);
                Mode::List
            }
            Mode::Help { top } => self.help_key(k, top),
            Mode::Settings { rows, sel } => {
                self.settings_key(k, rows, sel);
                return;
            }
            Mode::Messages { rows, sel } => match k.code {
                KeyCode::Down | KeyCode::Char('j') => Mode::Messages {
                    sel: (sel + 1).min(rows.len().saturating_sub(1)),
                    rows,
                },
                KeyCode::Up | KeyCode::Char('k') => Mode::Messages {
                    sel: sel.saturating_sub(1),
                    rows,
                },
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('M') => Mode::List,
                _ => Mode::Messages { rows, sel },
            },
            Mode::Archived { rows, sel, more } => self.archived_key(k, rows, sel, more),
            Mode::Monitor => match k.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('u') => Mode::List,
                _ => Mode::Monitor,
            },
        };
    }

    fn list_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        let row = self.rows.get(self.sel).cloned();
        let sel = self.selected().cloned();
        let group = model::group_of(row.as_ref(), &self.snap);
        match k.code {
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('r') if ctrl => {
                if let Some(s) = sel {
                    self.review(&s);
                }
            }
            KeyCode::Char(']') if ctrl => self.resize(),
            KeyCode::Char('5') if ctrl => self.resize(),
            KeyCode::Char('<') => self.set_split(self.split.saturating_add(SPLIT_STEP)),
            KeyCode::Char('>') => self.set_split(self.split.saturating_sub(SPLIT_STEP)),
            KeyCode::Up if shift => self.reorder(-1),
            KeyCode::Down if shift => self.reorder(1),
            KeyCode::Char('K') => self.reorder(-1),
            KeyCode::Char('J') => self.reorder(1),
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1).min(self.rows.len().saturating_sub(1)),
            KeyCode::Home => self.sel = 0,
            KeyCode::End => self.sel = self.rows.len().saturating_sub(1),
            KeyCode::PageDown => self.sel = (self.sel + 10).min(self.rows.len().saturating_sub(1)),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(10),
            KeyCode::Right | KeyCode::Char('l') => match row {
                Some(Row::Group { path, folded: true, .. }) => self.toggle_fold(&path),
                Some(Row::Group { .. }) => self.sel = (self.sel + 1).min(self.rows.len().saturating_sub(1)),
                _ => {}
            },
            KeyCode::Left | KeyCode::Char('h') => match row {
                Some(Row::Group {
                    path, folded: false, ..
                }) => self.toggle_fold(&path),
                Some(Row::Group { path, .. }) => self.jump_to_group(parent(&path)),
                Some(Row::Session { .. }) => self.jump_to_group(&group),
                None => {}
            },
            KeyCode::Enter => match row {
                Some(Row::Group { path, .. }) => self.toggle_fold(&path),
                Some(Row::Session { .. }) => {
                    if let Some(s) = sel {
                        self.attach(&s);
                    }
                }
                None => {}
            },
            KeyCode::Char('A') => {
                if let Some(s) = sel {
                    self.attach(&s);
                }
            }
            KeyCode::Char('n') => {
                let directory = self.directory_for(&group, sel.as_ref());
                self.open_field(Purpose::NewSession { group, directory }, "");
            }
            KeyCode::Char('T') => {
                let directory = self.directory_for(&group, sel.as_ref());
                if let Some(v) = self.act(
                    "terminal.create",
                    json!({ "group": group, "directory": directory, "nest": false }),
                ) {
                    let id = s(&v["json"], "id");
                    self.refresh();
                    if let Some(t) = self.snap.session(&id).cloned() {
                        self.say(format!("opened {}", t.name));
                        self.attach(&t);
                    }
                }
            }
            KeyCode::Char('g') => {
                let buf = if group.is_empty() {
                    String::new()
                } else {
                    format!("{group}/")
                };
                self.open_field(Purpose::NewGroup, &buf);
            }
            KeyCode::Char('G') => {
                if let Some(Row::Group { path, .. }) = row {
                    let cur = self
                        .snap
                        .groups
                        .iter()
                        .find(|g| g.path == path)
                        .map(|g| g.tool.clone())
                        .unwrap_or_default();
                    self.open_field(Purpose::GroupTool(path), &cur);
                }
            }
            KeyCode::Char('C') => self.say("SSH connections are not part of nanduti"),
            KeyCode::Char('f') => {
                if let Some(s) = sel {
                    if s.terminal {
                        return self.say(format!("{} is a terminal: it has no conversation to fork", s.name));
                    }
                    self.open_field(Purpose::Fork(s.id), &format!("{}-fork", s.name));
                }
            }
            KeyCode::Char(' ') => {
                if let Some(s) = sel {
                    self.open_field(Purpose::Quick(s.id), "");
                }
            }
            KeyCode::Char('y') => {
                if sel.is_some() {
                    self.mode = Mode::Copy;
                }
            }
            KeyCode::Char('.') => {
                if let Some(s) = sel {
                    self.act("tui.ack", json!({ "id": s.id }));
                }
            }
            KeyCode::Char('r') => match row {
                Some(Row::Group { path, .. }) => {
                    let leaf = path.rsplit('/').next().unwrap_or_default().to_string();
                    self.open_field(Purpose::RenameGroup(path), &leaf);
                }
                Some(Row::Session { .. }) => {
                    if let Some(s) = sel {
                        self.open_field(Purpose::Rename(s.id), &s.name);
                    }
                }
                None => {}
            },
            KeyCode::Char('m') => {
                if let Some(s) = sel {
                    if s.terminal {
                        return self.say(format!("{} is a terminal: only agent sessions move", s.name));
                    }
                    self.open_field(Purpose::Move(s.id), &s.group);
                }
            }
            KeyCode::Char('o') => {
                let dir = sel
                    .as_ref()
                    .map(|s| s.directory.clone())
                    .unwrap_or_else(|| self.directory_for(&group, None));
                self.pending = Some(External::Script {
                    script: "exec ${EDITOR:-nvim} .".into(),
                    dir: PathBuf::from(dir),
                    after: After::Nothing,
                });
            }
            KeyCode::Char('R') => {
                if let Some(s) = sel {
                    // The daemon would close the shell, then refuse to restart it.
                    if s.terminal {
                        return self.say(format!("{} is a terminal: it has no conversation to restart", s.name));
                    }
                    self.confirm(
                        Confirm::Restart(s.id.clone()),
                        format!("restart {} with a fresh conversation?", s.name),
                    );
                }
            }
            KeyCode::Char('S') => {
                if let Some(s) = sel.filter(|s| !s.terminal) {
                    let file = self.paths.home.join(format!("switch-{}.md", std::process::id()));
                    let tools = self
                        .call("tui.launch-defaults", json!({ "group": group }))
                        .ok()
                        .and_then(|v| v["json"]["tools"].as_array().cloned())
                        .map(|v| {
                            v.into_iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "configured tools unavailable".into());
                    let effort_levels = self
                        .call("tui.launch-defaults", json!({ "tool": &s.tool }))
                        .ok()
                        .and_then(|v| v["json"]["options"]["effort"].as_array().cloned())
                        .map(|v| {
                            v.into_iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "none reported".into());
                    let profiles = self
                        .call("env.list", json!({}))
                        .ok()
                        .and_then(|v| v["json"].as_array().cloned())
                        .map(|v| {
                            v.into_iter()
                                .filter_map(|x| x["name"].as_str().map(str::to_string))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "none".into());
                    let header = format!(
                        "#! tool: {}\n#! profile: {}\n#! model: {}\n\n# Available CLIs: {tools}\n# Available profiles: {profiles}\n# Effort levels for {}: {effort_levels}\n# Add #! effort: <level> and #! yolo: true|false as needed.\n# A CLI change starts a fresh conversation; add a handoff prompt below.\n",
                        s.tool, s.environment, s.model, s.tool
                    );
                    if let Err(e) = std::fs::write(&file, header) {
                        self.say(format!("write {}: {e}", file.display()));
                    } else {
                        self.pending = Some(External::Script {
                            script: format!("exec ${{EDITOR:-nvim}} {}", sh_quote(&file.to_string_lossy())),
                            dir: PathBuf::from(&s.directory),
                            after: After::Switch { id: s.id, file },
                        });
                    }
                }
            }
            KeyCode::Char('x') => {
                if let Some(s) = sel {
                    self.confirm(Confirm::Kill(s.id.clone()), format!("kill {}?", s.name));
                }
            }
            KeyCode::Char('X') => {
                let n = self.in_group(&group).filter(|s| s.running || s.sleeping).count();
                self.confirm(
                    Confirm::KillAll(group.clone()),
                    format!("kill all {n} running session(s) in {}?", label(&group)),
                );
            }
            KeyCode::Char('v') => {
                if let Some(s) = sel {
                    if s.terminal && s.running {
                        return self.say(format!("{} is already running", s.name));
                    }
                    self.act("tui.revive", json!({ "id": s.id }));
                }
            }
            KeyCode::Char('V') => {
                let n = self.in_group(&group).filter(|s| !s.running && !s.sleeping).count();
                self.confirm(
                    Confirm::ReviveAll(group.clone()),
                    format!("revive all {n} stopped session(s) in {}?", label(&group)),
                );
            }
            KeyCode::Char('a') => {
                if let Some(s) = sel
                    && self.act("tui.archive", json!({ "id": s.id })).is_some()
                {
                    self.say(format!("archived {}", s.name));
                }
            }
            KeyCode::Char('c') => {
                if let Some(s) = sel {
                    self.act("tui.cancel-end", json!({ "id": s.id }));
                }
            }
            KeyCode::Char('d') => match row {
                Some(Row::Group { path, count, .. }) => {
                    self.confirm(
                        Confirm::DeleteGroup(path.clone()),
                        format!("delete group {path}? its {count} session(s) move to the root group"),
                    );
                }
                Some(Row::Session { .. }) => {
                    if let Some(s) = sel {
                        self.confirm(Confirm::Delete(s.id.clone()), format!("delete {} for good?", s.name));
                    }
                }
                None => {}
            },
            KeyCode::Char('/') => {
                let search = self.search.clone();
                self.open_field(Purpose::Search, &search);
            }
            KeyCode::Esc => {
                if !self.search.is_empty() || self.filter != Filter::All {
                    self.search.clear();
                    self.filter = Filter::All;
                    self.rebuild();
                }
            }
            KeyCode::Char('w') => {
                self.filter = self.filter.next();
                self.say(format!("showing {}", self.filter.label()));
                self.rebuild();
            }
            KeyCode::Char('t') => self.open_archived(),
            KeyCode::Char('e') => {
                self.show_empty = !self.show_empty;
                self.rebuild();
            }
            KeyCode::Char('F') => {
                let groups: Vec<String> = self.snap.groups.iter().map(|g| g.path.clone()).collect();
                if groups.iter().all(|g| self.folded.contains(g)) {
                    self.folded.clear();
                } else {
                    self.folded = groups.into_iter().collect();
                }
                self.rebuild();
            }
            KeyCode::Char('s') => self.open_settings(),
            KeyCode::Char('M') => {
                if let Some(v) = self.act("tui.messages", json!({ "limit": 200 })) {
                    let rows = v["json"].as_array().cloned().unwrap_or_default();
                    self.mode = Mode::Messages { rows, sel: 0 };
                }
            }
            KeyCode::Char('?') => self.mode = Mode::Help { top: 0 },
            KeyCode::Char('u') => {
                self.monitor = Monitor::default();
                self.mode = Mode::Monitor;
            }
            _ => {}
        }
        self.preview_due = true;
    }

    /// Sends a field's text; false when nothing went, which the flash line explains.
    fn submit(&mut self, purpose: Purpose, text: String) -> bool {
        match purpose {
            Purpose::Search => true,
            Purpose::Rename(id) => self.act("tui.rename", json!({ "id": id, "name": text })).is_some(),
            Purpose::RenameGroup(path) => self
                .act("rename-group", json!({ "path": path, "name": text }))
                .is_some(),
            Purpose::NewGroup => self.act("create-group", json!({ "path": text })).is_some(),
            Purpose::GroupTool(path) => {
                let set = self
                    .act("tui.group-set", json!({ "name": path, "field": "tool", "value": text }))
                    .is_some();
                if set {
                    let msg = if text.is_empty() {
                        format!("cleared default tool for {path}")
                    } else {
                        format!("set default tool for {path} to {text}")
                    };
                    self.say(msg);
                    self.refresh();
                }
                set
            }
            Purpose::Move(id) => {
                let name = self.target(&Purpose::Move(id.clone()));
                let params = json!({ "session_id": id, "group": text });
                let moved = self.act("move", params).is_some();
                if moved {
                    let group = if text.is_empty() { "the root group" } else { &text };
                    self.say(format!("moved {name} to {group}"));
                }
                moved
            }
            Purpose::Quick(id) => {
                let sent = text.is_empty() || self.act("tui.type", json!({ "id": id, "text": text })).is_some();
                if !sent && self.snap.session(&id).is_none() {
                    let name = self.field().map_or_else(String::new, |f| f.target.clone());
                    self.say(format!("{name} is no longer in the list: nothing was sent"));
                }
                sent
            }
            Purpose::Fork(id) => {
                let Some(src) = self.snap.session(&id).cloned() else {
                    self.say("that session is gone");
                    return false;
                };
                let params = json!({ "name": text, "fork": id, "tool": src.tool, "group": src.group, "directory": src.directory, "worktree": false });
                let Some(v) = self.act("spawn", params) else {
                    return false;
                };
                // The daemon names a fork that was given none.
                self.say(format!("forked {} into {}", src.name, s(&v["json"], "name")));
                true
            }
            Purpose::NewSession { group, directory } => {
                if text.is_empty() {
                    self.say("a session needs a name");
                    return false;
                }
                let file = self.paths.home.join(format!("prompt-{}.md", std::process::id()));
                let (mut tool, mut args, mut env, mut yolo) = (String::new(), String::new(), String::new(), false);
                let mut tools = "claude, pi, opencode, codex, agy".to_string();
                if let Ok(v) = self.call("tui.launch-defaults", json!({ "group": group })) {
                    let j = &v["json"];
                    tool = s(j, "tool");
                    yolo = j["yolo"].as_bool().unwrap_or(false);
                    if let Some(list) = j["tools"].as_array() {
                        let names: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
                        if !names.is_empty() {
                            tools = names.join(", ");
                        }
                    }
                    let list: Vec<String> = j["args"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    let vars: std::collections::BTreeMap<String, String> = j["env"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .filter_map(|(k, x)| x.as_str().map(|x| (k.clone(), x.to_string())))
                                .collect()
                        })
                        .unwrap_or_default();
                    (args, env) = model::launch_lines(&list, &vars);
                }
                let header = prompt_header(&tools, &tool, &group, &args, &env, yolo, &self.snap.groups);
                if let Err(e) = std::fs::write(&file, header) {
                    self.say(format!("write {}: {e}", file.display()));
                    return false;
                }
                self.pending = Some(External::Script {
                    script: format!("exec ${{EDITOR:-nvim}} {}", sh_quote(&file.to_string_lossy())),
                    dir: PathBuf::from(&directory),
                    after: After::Spawn {
                        name: text,
                        group,
                        directory,
                        file,
                        tool,
                        yolo,
                        args,
                        env,
                    },
                });
                true
            }
            Purpose::Setting(key) => self
                .act("tui.settings-set", json!({ "field": key, "value": text }))
                .is_some(),
        }
    }

    fn confirm(&mut self, what: Confirm, prompt: String) {
        self.mode = Mode::Confirm { what, prompt };
    }

    fn confirmed(&mut self, what: Confirm) {
        match what {
            Confirm::Kill(id) => {
                self.act("tui.kill", json!({ "id": id }));
            }
            Confirm::Restart(id) => {
                self.act("tui.restart", json!({ "id": id }));
            }
            Confirm::Delete(id) => {
                self.act("tui.delete", json!({ "id": id }));
            }
            Confirm::DeleteArchived(id) => {
                self.act("tui.delete", json!({ "id": id }));
                self.open_archived();
            }
            Confirm::DeleteGroup(path) => {
                if let Some(v) = self.act("delete-group", json!({ "path": path })) {
                    let count = |k: &str| v["json"][k].as_array().map_or(0, Vec::len);
                    let mut text = format!("deleted group {path}");
                    if count("removed") > 1 {
                        text += &format!(" and {} under it", count("removed") - 1);
                    }
                    if count("moved") > 0 {
                        text += &format!("; {} session(s) moved to the root group", count("moved"));
                    }
                    self.say(text);
                }
            }
            Confirm::KillAll(group) => {
                let ids: Vec<String> = self
                    .in_group(&group)
                    .filter(|s| s.running || s.sleeping)
                    .map(|s| s.id.clone())
                    .collect();
                for id in &ids {
                    self.act("tui.kill", json!({ "id": id }));
                }
                self.say(format!("killed {} session(s)", ids.len()));
            }
            Confirm::ReviveAll(group) => {
                let ids: Vec<String> = self
                    .in_group(&group)
                    .filter(|s| !s.running && !s.sleeping)
                    .map(|s| s.id.clone())
                    .collect();
                for id in &ids {
                    self.act("tui.revive", json!({ "id": id }));
                }
                self.say(format!("revived {} session(s)", ids.len()));
            }
        }
    }

    fn copy_key(&mut self, k: KeyEvent) {
        let Some(sel) = self.selected().cloned() else { return };
        let (what, text) = match k.code {
            KeyCode::Char('i') => ("id", sel.id),
            KeyCode::Char('n') => ("name", sel.name.clone()),
            KeyCode::Char('d') => ("directory", sel.directory),
            KeyCode::Char('b') => ("branch", sel.branch),
            KeyCode::Char('c') => ("conversation id", sel.agent_session_id),
            KeyCode::Char('p') => ("last prompt", sel.last_prompt),
            _ => return,
        };
        if text.is_empty() {
            self.say(format!("{} has no {what}", sel.name));
            return;
        }
        (self.copy)(&text);
        self.say(format!("copied the {what}"));
    }

    fn settings_key(&mut self, k: KeyEvent, rows: Vec<Value>, sel: usize) {
        let last = rows.len().saturating_sub(1);
        let to = match k.code {
            KeyCode::Down | KeyCode::Char('j') => (sel + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => sel.saturating_sub(1),
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('s') => return,
            _ => sel,
        };
        let row = rows.get(sel).cloned();
        self.mode = Mode::Settings { rows, sel: to };
        let (KeyCode::Enter | KeyCode::Char(' '), Some(row)) = (k.code, row) else {
            return;
        };
        let (key, cur) = (s(&row, "key"), s(&row, "value"));
        let values: Vec<&str> = row["values"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if values.is_empty() || row["list"].as_bool().unwrap_or(false) {
            return self.open_setting(key, &cur);
        }
        let i = values
            .iter()
            .position(|v| *v == cur)
            .map_or(0, |i| (i + 1) % values.len());
        self.act("tui.settings-set", json!({ "field": key, "value": values[i] }));
        self.open_settings();
    }

    fn archived_key(&mut self, k: KeyEvent, mut rows: Vec<Session>, sel: usize, more: bool) -> Mode {
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => {
                let sel = (sel + 1).min(rows.len().saturating_sub(1));
                if more && sel + 1 >= rows.len() {
                    let page = self.archived_page(rows.len());
                    let more = page.len() == PAGE;
                    rows.extend(page);
                    return Mode::Archived { rows, sel, more };
                }
                Mode::Archived { rows, sel, more }
            }
            KeyCode::Up | KeyCode::Char('k') => Mode::Archived {
                rows,
                sel: sel.saturating_sub(1),
                more,
            },
            KeyCode::Char('u') => {
                if let Some(s) = rows.get(sel) {
                    let (id, name) = (s.id.clone(), s.name.clone());
                    if self.act("tui.restore", json!({ "id": id })).is_some() {
                        self.say(format!("restored {name}"));
                        rows.remove(sel);
                    }
                }
                Mode::Archived {
                    sel: sel.min(rows.len().saturating_sub(1)),
                    rows,
                    more,
                }
            }
            KeyCode::Char('d') => match rows.get(sel) {
                Some(s) => Mode::Confirm {
                    what: Confirm::DeleteArchived(s.id.clone()),
                    prompt: format!("delete {} for good?", s.name),
                },
                None => Mode::Archived { rows, sel, more },
            },
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('t') => Mode::List,
            _ => Mode::Archived { rows, sel, more },
        }
    }

    fn archived_page(&mut self, offset: usize) -> Vec<Session> {
        match self.call("tui.archived", json!({ "limit": PAGE, "offset": offset })) {
            Ok(v) => serde_json::from_value(v["json"].clone()).unwrap_or_else(|e| {
                self.say(format!("unreadable archived list from the daemon: {e}"));
                Vec::new()
            }),
            Err(e) => {
                self.say(e);
                Vec::new()
            }
        }
    }

    fn open_archived(&mut self) {
        let rows = self.archived_page(0);
        let more = rows.len() == PAGE;
        self.mode = Mode::Archived { rows, sel: 0, more };
    }

    fn open_settings(&mut self) {
        let rows = match self.call("settings.list", json!({})) {
            Ok(v) => v["json"].as_array().cloned().unwrap_or_default(),
            Err(e) => return self.say(e),
        };
        let sel = match &self.mode {
            Mode::Settings { sel, .. } => (*sel).min(rows.len().saturating_sub(1)),
            _ => 0,
        };
        self.mode = Mode::Settings { rows, sel };
    }

    fn in_group<'a>(&'a self, group: &'a str) -> impl Iterator<Item = &'a Session> {
        self.snap
            .sessions
            .iter()
            .filter(move |s| !s.archived && !s.terminal && s.group == group)
    }

    fn toggle_fold(&mut self, path: &str) {
        if !self.folded.remove(path) {
            self.folded.insert(path.to_string());
        }
        self.rebuild();
    }

    fn jump_to_group(&mut self, path: &str) {
        if let Some(i) = self
            .rows
            .iter()
            .position(|r| matches!(r, Row::Group { path: p, .. } if p == path))
        {
            self.sel = i;
        }
    }

    fn reorder(&mut self, delta: i64) {
        if let Some(s) = self.selected_id() {
            self.act("tui.reorder", json!({ "id": s, "delta": delta }));
            self.refresh();
        }
    }

    fn resize(&mut self) {
        self.set_split(match self.split {
            0..=399 => 450,
            400..=549 => 600,
            _ => 300,
        });
    }

    fn set_split(&mut self, split: u16) {
        self.split = view::clamp_split(split);
        if let Err(e) = save_split(&self.paths, self.split) {
            self.say(format!("could not save the preview width: {e}"));
        }
    }

    /// A mouse event on a frame of `area`; true when it changed what is shown.
    pub fn mouse_event(&mut self, m: MouseEvent, area: Rect) -> bool {
        if !matches!(self.mode, Mode::List) {
            self.end_drag();
            match m.kind {
                MouseEventKind::ScrollUp => self.help_wheel(false),
                MouseEventKind::ScrollDown => self.help_wheel(true),
                _ => return false,
            }
            return matches!(self.mode, Mode::Help { .. });
        }
        if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) && self.wheel_for_help() {
            return false;
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.end_drag();
                if m.modifiers.contains(KeyModifiers::ALT)
                    && let Some(url) = view::preview_url(self, area, m.column, m.row)
                {
                    self.last_click = None;
                    (self.open)(&url);
                    return false;
                }
                self.drag = view::on_divider(area, self.split, m.column, m.row);
                let hit = view::row_at(
                    area,
                    self.split,
                    self.list_offset.get(),
                    self.rows.len(),
                    m.column,
                    m.row,
                )
                .filter(|_| !self.drag);
                let Some(i) = hit else {
                    self.last_click = None;
                    return false;
                };
                let moved = i != self.sel;
                if moved {
                    self.sel = i;
                    self.preview_due = true;
                }
                match self.rows.get(i).cloned() {
                    Some(Row::Group { path, .. }) => {
                        self.last_click = None;
                        self.toggle_fold(&path);
                        true
                    }
                    Some(Row::Session { .. }) => {
                        if self.double_click(i, Instant::now()) {
                            self.key_once(KeyEvent::from(KeyCode::Enter));
                            return true;
                        }
                        moved
                    }
                    None => false,
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.drag => {
                let split = view::split_at(area, m.column);
                let moved = split != self.split;
                self.split = split;
                moved
            }
            MouseEventKind::Up(MouseButton::Left) if std::mem::take(&mut self.drag) => {
                self.set_split(view::split_at(area, m.column));
                true
            }
            MouseEventKind::ScrollUp => {
                self.sel = self.sel.saturating_sub(1);
                self.preview_due = true;
                true
            }
            MouseEventKind::ScrollDown => {
                self.sel = (self.sel + 1).min(self.rows.len().saturating_sub(1));
                self.preview_due = true;
                true
            }
            _ => false,
        }
    }

    /// Whether a click on row `i` at `now` is the second of a double-click.
    fn double_click(&mut self, i: usize, now: Instant) -> bool {
        let double = self
            .last_click
            .is_some_and(|(j, at)| j == i && now.duration_since(at) <= DOUBLE_CLICK);
        self.last_click = (!double).then_some((i, now));
        double
    }

    /// Save a drag whose release never arrived.
    fn end_drag(&mut self) {
        if std::mem::take(&mut self.drag) {
            self.set_split(self.split);
        }
    }

    /// Reread the `mouse_mode` setting.
    pub fn load_mouse(&mut self) {
        if let Ok(v) = self.call("settings.list", json!({})) {
            let on = v["json"]
                .as_array()
                .and_then(|rows| rows.iter().find(|r| r["key"] == "mouse_mode"))
                .is_none_or(|r| r["value"] != "off");
            self.mouse = on;
        }
    }

    /// Record the preview box so new panes open at the size they are shown at.
    pub fn publish_pane_size(&mut self, (w, h): (u16, u16)) {
        if w == 0 || h == 0 || self.pane_box == (w, h) {
            return;
        }
        self.pane_box = (w, h);
        self.act("tui.pane-size", json!({ "value": format!("{w}x{h}") }));
    }

    /// Record the preview text area drawn this frame; a change waits `FIT_SETTLE`.
    pub fn note_text_box(&mut self, b: (u16, u16), now: Instant) {
        if b != self.text_box {
            self.text_box = b;
            self.fit_at = Some(now + FIT_SETTLE);
        }
    }

    /// The text area settled: true once, when the preview should resend it.
    pub fn fit_due(&mut self, now: Instant) -> bool {
        if self.fit_at.is_some_and(|t| now >= t) {
            self.fit_at = None;
            return true;
        }
        false
    }

    fn directory_for(&self, group: &str, sel: Option<&Session>) -> String {
        let mut g = group;
        loop {
            if let Some(d) = self
                .snap
                .groups
                .iter()
                .find(|x| x.path == g)
                .map(|x| x.directory.clone())
                .filter(|d| !d.is_empty())
            {
                return d;
            }
            if g.is_empty() {
                break;
            }
            g = parent(g);
        }
        if let Some(s) = sel {
            return s.directory.clone();
        }
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn attach(&mut self, sess: &Session) {
        if !sess.running && !sess.sleeping && self.act("tui.revive", json!({ "id": sess.id })).is_none() {
            return;
        }
        let _ = self.call("tui.ack", json!({ "id": sess.id }));
        let Some(v) = self.act("tui.attach-target", json!({ "id": sess.id })) else {
            return;
        };
        self.pending = Some(External::Attach {
            target: s(&v["json"], "target"),
            socket: self.snap.socket.clone(),
        });
    }

    fn review(&mut self, sess: &Session) {
        let Some(v) = self.act("tui.review-info", json!({ "id": sess.id })) else {
            return;
        };
        let info = &v["json"];
        let repo = s(info, "repo");
        let range = model::scope_range(&s(info, "scope"), &s(info, "base"));
        let dir = self.paths.review_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.say(format!("create {}: {e}", dir.display()));
            return;
        }
        let file = dir.join(format!("{}.comments", sess.id));
        if !file.exists() {
            let header = format!(
                "# Review of {} in {repo}{}\n# One comment per line as `file:line: comment`; other lines are comments on the whole change.\n# Lines starting with # are dropped. Save and quit nvim to send them; leave none to send nothing.\n",
                sess.name,
                if range.is_empty() {
                    " (uncommitted changes)".to_string()
                } else {
                    format!(" ({range})")
                },
            );
            if let Err(e) = std::fs::write(&file, header) {
                self.say(format!("write {}: {e}", file.display()));
                return;
            }
        }
        let f = sh_quote(&file.to_string_lossy());
        let r = sh_quote(&range);
        let script = format!(
            "command -v nvim >/dev/null || {{ echo 'nanduti: nvim is not on PATH'; read _; exit 1; }}\n\
             if nvim --headless -c 'if exists(\":DiffviewOpen\") | qa! | else | cq! | endif' >/dev/null 2>&1; then\n\
             exec nvim {f} {no_leader} -c \"DiffviewOpen \"{r}\n\
             else\n\
             git -c difftool.prompt=false difftool -t nvimdiff {range_args}\n\
             exec nvim {f} {no_leader}\n\
             fi\n",
            range_args = if range.is_empty() { String::new() } else { r.clone() },
            // nvim takes the file for `conf`: o and Enter would start a comment with `# `.
            no_leader = "-c 'setlocal formatoptions-=o formatoptions-=r'",
        );
        let subject = if range.is_empty() {
            format!("the uncommitted changes in `{repo}`")
        } else {
            format!("`{range}` in `{repo}`")
        };
        self.pending = Some(External::Script {
            script,
            dir: PathBuf::from(&repo),
            after: After::Review {
                id: sess.id.clone(),
                repo,
                file,
                subject,
            },
        });
    }

    /// A script has ended: `ran` is false when it ended with an error, which
    /// cancels a new session or a switch.
    pub fn finished(&mut self, after: After, ran: Result<bool, String>) {
        let dropped = match &after {
            After::Spawn { file, .. } => Some(("new session", file)),
            After::Switch { file, .. } => Some(("switch", file)),
            After::Nothing | After::Review { .. } => None,
        };
        match (dropped, ran) {
            (Some((what, file)), ran @ (Ok(false) | Err(_))) => {
                // One line, whole on an 80-column screen.
                let why = match &ran {
                    Err(e) if e == POPUP_CLOSED => POPUP_CLOSED,
                    Err(_) => "editor did not open",
                    Ok(_) => "editor failed",
                };
                match self.keep_prompt(file) {
                    Some(kept) => {
                        let kept = kept.strip_prefix(&self.paths.home).unwrap_or(&kept);
                        self.say(format!("cancelled: {why}; saved as {}", kept.display()));
                    }
                    None => self.say(format!("{what} cancelled: {why}")),
                }
            }
            (_, ran) => {
                if let Err(e) = ran {
                    self.say(e);
                }
                self.after(after);
            }
        }
    }

    /// Removes a cancelled editor file, unless a prompt was saved in it: that
    /// is moved aside, and where it is now is returned.
    fn keep_prompt(&self, file: &Path) -> Option<PathBuf> {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        if model::parse_prompt_file(&text).prompt.is_empty() {
            let _ = std::fs::remove_file(file);
            return None;
        }
        let dir = edit_dir(&self.paths);
        let kept = dir.join(format!("kept-prompt-{}.md", now_ns() / 1_000_000));
        let moved = std::fs::create_dir_all(&dir).and_then(|()| std::fs::rename(file, &kept));
        Some(if moved.is_ok() { kept } else { file.to_path_buf() })
    }

    /// Runs what follows an external command once the terminal is back.
    pub fn after(&mut self, after: After) {
        match after {
            After::Nothing => {}
            After::Spawn {
                name,
                group,
                directory,
                file,
                tool,
                yolo,
                args,
                env,
            } => {
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                let _ = std::fs::remove_file(&file);
                let initial = LaunchDefaults {
                    tool: &tool,
                    yolo,
                    args: &args,
                    env: &env,
                };
                let params = match build_spawn_params(&name, &group, &directory, initial, &text) {
                    Ok(p) => p,
                    Err(e) => {
                        self.say(e);
                        return;
                    }
                };
                if let Some(v) = self.act("spawn", params) {
                    let id = s(&v["json"], "id");
                    self.refresh();
                    if let Some(i) = self.rows.iter().position(|r| r.key() == format!("s:{id}")) {
                        self.sel = i;
                    }
                    self.say(format!("started {name}"));
                }
            }
            After::Review {
                id,
                repo,
                file,
                subject,
            } => {
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                let notes = model::parse_notes(&text);
                if notes.is_empty() {
                    self.say("no review comments to send");
                    return;
                }
                let comments: Vec<Value> = notes
                    .iter()
                    .map(|n| json!({ "file": n.file, "line": n.line, "text": n.text, "excerpt": excerpt(&repo, &n.file, n.line) }))
                    .collect();
                if self
                    .act(
                        "tui.review-send",
                        json!({ "id": id, "repo": repo, "subject": subject, "comments": comments }),
                    )
                    .is_some()
                {
                    let header: String = text
                        .lines()
                        .filter(|l| l.starts_with('#'))
                        .map(|l| format!("{l}\n"))
                        .collect();
                    let _ = std::fs::write(&file, header);
                    self.say(format!("sent {} review comment(s)", notes.len()));
                } else if let Some((why, _)) = self.flash.take() {
                    self.say(format!("{why}; your comments are kept: ctrl+r opens them again"));
                }
            }
            After::Switch { id, file } => {
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                let _ = std::fs::remove_file(&file);
                let parsed = model::parse_prompt_file(&text);
                let yolo = parsed.yolo.as_deref().and_then(|v| v.parse::<bool>().ok());
                if parsed.yolo.is_some() && yolo.is_none() {
                    self.say("yolo must be true or false");
                    return;
                }
                let Some(s) = self.snap.session(&id).cloned() else {
                    return;
                };
                let tool = parsed.tool.filter(|v| v != &s.tool);
                let environment = parsed.profile.filter(|v| v != &s.environment);
                let model = parsed.model.filter(|v| v != &s.model);
                let effort = parsed.effort.filter(|v| !v.is_empty());
                let params = json!({
                    "session_id": id, "tool": tool, "environment": environment,
                    "model": model, "effort": effort, "yolo": yolo,
                    "prompt": parsed.prompt,
                });
                if self.act("switch", params).is_some() {
                    self.refresh();
                    self.say(format!("switched {}", s.name));
                }
            }
        }
    }

    /// How long the drawn screen stays current without input: the next age
    /// label rollover or flash expiry.
    pub fn stale_in(&self) -> Option<Duration> {
        let now = now_ns();
        let archived: &[Session] = match &self.mode {
            Mode::Archived { rows, .. } => rows,
            _ => &[],
        };
        let ages = self
            .snap
            .sessions
            .iter()
            .chain(archived)
            .filter_map(|s| model::age_changes_in(s.last_status_at, now))
            .map(|n| Duration::from_nanos(u64::try_from(n).unwrap_or(0)));
        let flash = self
            .flash
            .as_ref()
            .and_then(|(_, at)| FLASH_FOR.checked_sub(at.elapsed()));
        ages.chain(flash).min()
    }

    pub fn flash_text(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .filter(|(_, at)| at.elapsed() < FLASH_FOR)
            .map(|(m, _)| m.as_str())
    }
}

/// Hand `url` to the desktop opener without waiting for it.
fn open_url(url: &str) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let spawned = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut child) = spawned {
        std::thread::spawn(move || child.wait());
    }
}

const PAGE: usize = 200;
const MAX_COUNT: usize = 9999;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const FLASH_FOR: Duration = Duration::from_secs(6);

fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

fn label(group: &str) -> &str {
    if group.is_empty() { "the root group" } else { group }
}

/// A daemon refusal without the ids and commands it holds for agents.
fn for_a_person(e: String, snap: &model::Snapshot) -> String {
    if e.strip_prefix("no session ").is_some_and(|id| !id.contains(' ')) {
        return "that session is gone".into();
    }
    let mut e = e;
    for s in &snap.sessions {
        e = e.replace(&format!("session {}", s.id), &s.name);
    }
    let cut = |sep: &str| e.split_once(sep).map(|(head, _)| head);
    if let Some(group) = cut(" does not exist; call ").and_then(|h| h.strip_prefix("group ")) {
        return format!("no group {group}: g makes one");
    }
    if let Some(taken) = cut("; message it with ").and_then(|h| h.strip_prefix("a session named ")) {
        let taken = taken.rsplit_once(" (id ").map_or(taken, |(head, _)| head);
        return format!("{taken}: pick another name");
    }
    if let Some(name) = cut(" is not running; revive it") {
        return format!("{name} is not running: v in the list revives it");
    }
    if let Some(name) = cut(" is still running; revive ") {
        return format!("{name} is already running");
    }
    e
}

pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn prompt_header(
    tools: &str,
    tool: &str,
    group: &str,
    args: &str,
    env: &str,
    yolo: bool,
    groups: &[model::Group],
) -> String {
    let group_list: Vec<String> = groups
        .iter()
        .filter(|g| !g.archived)
        .map(|g| {
            if g.tool.is_empty() {
                g.path.clone()
            } else {
                format!("{} ({})", g.path, g.tool)
            }
        })
        .collect();
    let groups_line = if group_list.is_empty() {
        "(none — leave empty for root)".to_string()
    } else {
        group_list.join(", ")
    };
    format!(
        "\n\
         # Write the first prompt above, save and quit. Lines starting with # are dropped;\n\
         # an empty prompt starts the session idle.\n\
         # Changing #! tool keeps the new tool's default args/env unless you edit those lines.\n\
         #! tool: {tool}\n\
         #! group: {group}\n\
         #! model:\n\
         #! effort:\n\
         #! yolo: {yolo}\n\
         #! args: {args}\n\
         #! env: {env}\n\
         #\n\
         # Reference\n\
         #   tools:   {tools}\n\
         #   groups:  {groups_line}\n\
         #   model:   e.g. opus, sonnet, gpt-5, provider/id (not on opencode launch)\n\
         #   effort:  claude/codex: low|medium|high\n\
         #            pi: off|minimal|low|medium|high|xhigh|max\n\
         #            agy: none|low|medium|high|xhigh|max (not on opencode launch)\n\
         #   yolo:    true|false; pi has no permission prompts\n\
         #   args:    space-separated flags; leave empty to clear tool defaults\n\
         #            claude:   --dangerously-skip-permissions\n\
         #            pi:       (no permission prompts)\n\
         #            opencode: --auto\n\
         #            codex:    --dangerously-bypass-approvals-and-sandbox\n\
         #            agy:      --dangerously-skip-permissions\n\
         #   env:     KEY=value KEY2=value2\n"
    )
}

#[derive(Clone, Copy)]
struct LaunchDefaults<'a> {
    tool: &'a str,
    yolo: bool,
    args: &'a str,
    env: &'a str,
}

fn build_spawn_params(
    name: &str,
    initial_group: &str,
    directory: &str,
    initial: LaunchDefaults<'_>,
    text: &str,
) -> Result<Value, String> {
    let pf = model::parse_prompt_file(text);
    let group = pf.group.as_deref().unwrap_or(initial_group);
    let mut params = json!({ "name": name, "prompt": pf.prompt, "group": group, "directory": directory });
    // If `#! group:` changed and `#! tool:` wasn't edited, omit `tool` so the
    // daemon resolves the new group's default tool.
    match pf.tool.as_deref() {
        Some(t) if t != initial.tool => {
            if !t.is_empty() {
                params["tool"] = json!(t);
            }
        }
        _ if group == initial_group && !initial.tool.is_empty() => {
            params["tool"] = json!(initial.tool);
        }
        _ => {}
    }
    if let Some(m) = pf.model.filter(|v| !v.is_empty()) {
        params["model"] = json!(m);
    }
    if let Some(e) = pf.effort.filter(|v| !v.is_empty()) {
        params["effort"] = json!(e);
    }
    if let Some(value) = pf.yolo.as_deref() {
        let yolo = match value {
            "true" => true,
            "false" => false,
            _ => return Err("yolo must be true or false".into()),
        };
        if yolo != initial.yolo {
            params["yolo"] = json!(yolo);
        }
    }
    if let Some(a) = model::launch_args(pf.args.as_deref(), initial.args)? {
        params["args"] = json!(a);
    }
    if let Some(e) = model::launch_env(pf.env.as_deref(), initial.env)? {
        params["launch_env"] = json!(e);
    }
    Ok(params)
}

/// The commented line, for the review prompt's code excerpt.
fn excerpt(repo: &str, file: &str, line: i64) -> String {
    if file.is_empty() || line < 1 {
        return String::new();
    }
    let path = std::path::Path::new(repo).join(file);
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    usize::try_from(line - 1)
        .ok()
        .and_then(|i| text.lines().nth(i))
        .map(|l| l.trim().chars().take(160).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_samples_only_while_open() {
        let mut app = App::new(Paths {
            home: PathBuf::from("/nonexistent/nanduti-test"),
            socket_name: "nanduti-test".into(),
        });
        let now = Instant::now();
        assert!(!app.monitor_due(now));
        app.key(KeyEvent::from(KeyCode::Char('u')));
        assert!(matches!(app.mode, Mode::Monitor));
        assert!(app.monitor_due(now));
        app.key(KeyEvent::from(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::List));
        assert!(!app.monitor_due(now + Duration::from_secs(3600)));
        assert_eq!(app.monitor.samples, 0);
        assert!(app.monitor.disk.is_none());
    }

    #[test]
    fn a_resized_preview_is_sent_once_it_settles() {
        let mut app = App::new(Paths {
            home: PathBuf::from("/nonexistent/nanduti-test"),
            socket_name: "nanduti-test".into(),
        });
        let t0 = Instant::now();
        app.note_text_box((80, 20), t0);
        app.note_text_box((81, 20), t0 + FIT_SETTLE / 2);
        assert!(!app.fit_due(t0 + FIT_SETTLE), "a drag restarts the wait");
        assert!(app.fit_due(t0 + FIT_SETTLE / 2 + FIT_SETTLE));
        assert!(!app.fit_due(t0 + FIT_SETTLE * 9), "fires once");
        app.note_text_box((81, 20), t0 + FIT_SETTLE * 10);
        assert!(!app.fit_due(t0 + FIT_SETTLE * 20), "an unchanged box sends nothing");
    }

    fn temp_paths(tag: &str) -> Paths {
        let home = std::env::temp_dir().join(format!("nanduti-split-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        Paths {
            home,
            socket_name: "nanduti-test".into(),
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 200,
        height: 50,
    };

    fn group_rows(n: usize) -> Vec<Row> {
        (0..n)
            .map(|i| Row::Group {
                path: format!("g{i}"),
                depth: 0,
                count: 0,
                folded: false,
            })
            .collect()
    }

    fn session_rows(n: usize) -> Vec<Row> {
        (0..n)
            .map(|i| Row::Session {
                id: format!("s{i}"),
                depth: 0,
            })
            .collect()
    }

    #[test]
    fn clicking_a_row_selects_it_and_follows_the_scroll() {
        let mut app = App::new(temp_paths("click"));
        app.rows = session_rows(100);
        let left = MouseEventKind::Down(MouseButton::Left);
        app.preview_due = false;
        assert!(app.mouse_event(mouse(left, 5, 4), AREA), "row 3 of the body");
        assert_eq!(app.sel, 3);
        assert!(app.preview_due);
        app.last_click = None;
        assert!(!app.mouse_event(mouse(left, 5, 4), AREA), "same row: nothing changes");
        app.last_click = None;

        app.sel = 60;
        app.list_offset.set(13);
        assert!(app.mouse_event(mouse(left, 5, 1), AREA));
        assert_eq!(app.sel, 13);
        app.mouse_event(mouse(left, 5, 48), AREA);
        assert_eq!(app.sel, 60);

        app.last_click = None;
        let before = app.sel;
        app.mouse_event(mouse(left, 109, 10), AREA);
        assert_eq!(app.sel, before, "the divider drags, it does not select");
        app.mouse_event(mouse(MouseEventKind::Up(MouseButton::Left), 109, 10), AREA);
        app.mouse_event(mouse(left, 150, 10), AREA);
        assert_eq!(app.sel, before, "the preview does not select");
        app.mouse_event(mouse(left, 5, 0), AREA);
        app.mouse_event(mouse(left, 5, 49), AREA);
        assert_eq!(app.sel, before, "header and footer do not select");
        let _ = std::fs::remove_dir_all(&app.paths.home);
    }

    fn press(app: &mut App, keys: &str) {
        for c in keys.chars() {
            app.key(KeyEvent::from(KeyCode::Char(c)));
        }
    }

    #[test]
    fn clicking_a_group_toggles_its_fold() {
        let mut app = App::new(temp_paths("fold"));
        app.rows = group_rows(3);
        let left = MouseEventKind::Down(MouseButton::Left);
        assert!(app.mouse_event(mouse(left, 5, 2), AREA));
        assert!(app.folded.contains("g1"), "the click folded the group");
        app.rows = group_rows(3);
        app.mouse_event(mouse(left, 5, 2), AREA);
        assert!(!app.folded.contains("g1"), "a second click unfolds it");
        let _ = std::fs::remove_dir_all(&app.paths.home);
    }

    #[test]
    fn double_click_needs_the_same_row_in_time() {
        let mut app = App::new(temp_paths("dbl"));
        let t = Instant::now();
        assert!(!app.double_click(2, t));
        assert!(app.double_click(2, t + Duration::from_millis(300)));
        assert!(
            !app.double_click(2, t + Duration::from_millis(350)),
            "a triple is a new first click"
        );
        assert!(!app.double_click(3, t + Duration::from_millis(400)), "another row");
        assert!(!app.double_click(3, t + Duration::from_millis(900)), "too slow");
        assert!(app.double_click(3, t + Duration::from_millis(1100)));
        let _ = std::fs::remove_dir_all(&app.paths.home);
    }

    #[test]
    fn alt_click_opens_a_preview_url_and_plain_click_does_not() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let mut app = App::new(temp_paths("url"));
        let opened = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&opened);
        app.open = Box::new(move |u| sink.borrow_mut().push(u.to_string()));
        app.snap.sessions.push(Session {
            id: "s0".into(),
            name: "one".into(),
            ..Session::default()
        });
        app.rows = vec![Row::Session {
            id: "s0".into(),
            depth: 0,
        }];
        app.preview = "line one\nsee https://a.example/x. ok\n".into();
        // preview text starts after the inset column and the header block
        let body = view::preview_url(&app, AREA, 0, 0);
        assert_eq!(body, None);
        let (col, row) = (0..AREA.height)
            .flat_map(|r| (0..AREA.width).map(move |c| (c, r)))
            .find(|(c, r)| view::preview_url(&app, AREA, *c, *r).is_some())
            .expect("the url is drawn somewhere");
        let down = MouseEventKind::Down(MouseButton::Left);
        app.mouse_event(mouse(down, col, row), AREA);
        assert!(opened.borrow().is_empty(), "a plain click opens nothing");
        let alt = MouseEvent {
            modifiers: KeyModifiers::ALT,
            ..mouse(down, col, row)
        };
        assert!(!app.mouse_event(alt, AREA));
        assert_eq!(*opened.borrow(), ["https://a.example/x"]);
        app.mouse_event(
            MouseEvent {
                column: 0,
                row: 0,
                ..alt
            },
            AREA,
        );
        assert_eq!(opened.borrow().len(), 1, "alt-click off a url opens nothing");
        let _ = std::fs::remove_dir_all(&app.paths.home);
    }

    #[test]
    fn counts_repeat_row_motions_and_clamp() {
        let mut app = App::new(temp_paths("count"));
        app.rows = group_rows(30);
        press(&mut app, "5j");
        assert_eq!((app.sel, app.count), (5, 0));
        press(&mut app, "12k");
        assert_eq!(app.sel, 0, "clamped at the first row");
        press(&mut app, "10");
        assert_eq!(app.count, 10, "0 continues a count");
        app.key(KeyEvent::from(KeyCode::Down));
        assert_eq!(app.sel, 10, "arrows take counts");
        press(&mut app, "999j");
        assert_eq!(app.sel, 29, "clamped at the last row");
        press(&mut app, "0j");
        assert_eq!(app.sel, 29, "a leading 0 starts no count");
        press(&mut app, "3J");
        assert_eq!(app.count, 0, "a non-motion key drops the count");
        press(&mut app, "4");
        app.key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.count, 0);
        press(&mut app, "k");
        assert_eq!(app.sel, 28, "the dropped count does not leak into k");
        press(&mut app, "3");
        app.key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::CONTROL));
        assert_eq!(app.count, 0, "ctrl+digit is not a count");
        let _ = std::fs::remove_dir_all(&app.paths.home);
    }

    #[test]
    fn counts_apply_in_settings() {
        let mut app = App::new(temp_paths("count-set"));
        let rows = (0..8).map(|i| json!({ "key": format!("k{i}") })).collect();
        app.mode = Mode::Settings { rows, sel: 0 };
        press(&mut app, "3j");
        assert!(matches!(app.mode, Mode::Settings { sel: 3, .. }));
        press(&mut app, "20k");
        assert!(matches!(app.mode, Mode::Settings { sel: 0, .. }));
        let _ = std::fs::remove_dir_all(&app.paths.home);
    }

    #[test]
    fn dragging_the_divider_resizes_and_persists() {
        let paths = temp_paths("drag");
        let mut app = App::new(paths.clone());
        assert_eq!(app.split, SPLIT_DEFAULT);
        let left = MouseEventKind::Down(MouseButton::Left);
        app.mouse_event(mouse(left, 50, 10), AREA);
        assert!(!app.mouse_event(mouse(MouseEventKind::Drag(MouseButton::Left), 80, 10), AREA));
        assert_eq!(app.split, SPLIT_DEFAULT, "a drag off the divider does nothing");
        app.mouse_event(mouse(MouseEventKind::Up(MouseButton::Left), 80, 10), AREA);
        assert!(!split_file(&paths).exists());

        app.mouse_event(mouse(left, 109, 10), AREA);
        assert!(app.mouse_event(mouse(MouseEventKind::Drag(MouseButton::Left), 79, 10), AREA));
        assert_eq!(app.split, view::split_at(AREA, 79));
        assert!(!split_file(&paths).exists(), "saved on release, not on every motion");
        app.mouse_event(mouse(MouseEventKind::Up(MouseButton::Left), 59, 10), AREA);
        let want = view::split_at(AREA, 59);
        assert_eq!(app.split, want);
        assert_eq!(App::new(paths.clone()).split, want);

        app.mouse_event(mouse(left, 59, 10), AREA);
        app.mouse_event(mouse(MouseEventKind::Drag(MouseButton::Left), 0, 10), AREA);
        assert_eq!(app.split, view::SPLIT_MAX);
        app.key(KeyEvent::from(KeyCode::Char('?')));
        assert_eq!(
            load_split(&paths),
            view::SPLIT_MAX,
            "a lost release still saves the width"
        );
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn split_keys_step_clamp_and_persist() {
        let paths = temp_paths("keys");
        let mut app = App::new(paths.clone());
        app.key(KeyEvent::from(KeyCode::Char('<')));
        assert_eq!(app.split, SPLIT_DEFAULT + SPLIT_STEP);
        assert_eq!(load_split(&paths), SPLIT_DEFAULT + SPLIT_STEP);
        for _ in 0..30 {
            app.key(KeyEvent::from(KeyCode::Char('>')));
        }
        assert_eq!(app.split, view::SPLIT_MIN);
        assert_eq!(load_split(&paths), view::SPLIT_MIN);
        std::fs::write(split_file(&paths), "5000\n").unwrap();
        assert_eq!(load_split(&paths), view::SPLIT_MAX);
        std::fs::write(split_file(&paths), "wide\n").unwrap();
        assert_eq!(load_split(&paths), SPLIT_DEFAULT);
        let _ = std::fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn spawn_params_respects_prompt_directives() {
        let defaults = LaunchDefaults {
            tool: "claude",
            yolo: false,
            args: "--yolo",
            env: "",
        };
        let unchanged = "#! tool: claude\n#! group: work\n#! model:\n#! effort:\n#! args: --yolo\n#! env:\n";
        let p = build_spawn_params("s1", "work", "/tmp", defaults, unchanged).unwrap();
        assert_eq!(p["tool"], "claude");
        assert_eq!(p["group"], "work");
        assert!(p.get("model").is_none());
        assert!(p.get("effort").is_none());
        assert!(p.get("args").is_none());
        assert!(p.get("launch_env").is_none());

        let switched_tool =
            "hello\n#! tool: pi\n#! group: work\n#! model: opus\n#! effort: high\n#! args: --yolo\n#! env: A=1\n";
        let p = build_spawn_params("s2", "work", "/tmp", defaults, switched_tool).unwrap();
        assert_eq!(p["prompt"], "hello");
        assert_eq!(p["tool"], "pi");
        assert_eq!(p["model"], "opus");
        assert_eq!(p["effort"], "high");
        assert!(p.get("args").is_none(), "unchanged args keep new tool defaults");
        assert_eq!(p["launch_env"], json!({ "A": "1" }));

        let switched_group = "#! tool: claude\n#! group: other\n";
        let p = build_spawn_params(
            "s3",
            "work",
            "/tmp",
            LaunchDefaults { args: "", ..defaults },
            switched_group,
        )
        .unwrap();
        assert_eq!(p["group"], "other");
        assert!(
            p.get("tool").is_none(),
            "changing group without changing tool lets daemon inherit group tool"
        );

        let cleared_tool = "#! tool:\n#! group: work\n";
        let p = build_spawn_params(
            "s4",
            "work",
            "/tmp",
            LaunchDefaults { args: "", ..defaults },
            cleared_tool,
        )
        .unwrap();
        assert!(p.get("tool").is_none());
    }

    #[test]
    fn prompt_header_includes_reference_and_parses_cleanly() {
        let groups = vec![
            model::Group {
                path: "work".into(),
                tool: "pi".into(),
                ..Default::default()
            },
            model::Group {
                path: "old".into(),
                archived: true,
                ..Default::default()
            },
        ];
        let text = prompt_header("claude, pi, opencode, codex, agy", "pi", "work", "", "", false, &groups);
        assert!(text.contains("# Reference"));
        assert!(text.contains("work (pi)"));
        assert!(!text.contains("old"));
        assert!(text.contains("--dangerously-bypass-approvals-and-sandbox"));
        assert!(text.contains("opencode: --auto"));
        let pf = model::parse_prompt_file(&text);
        assert!(pf.prompt.is_empty());
        assert_eq!(pf.tool.as_deref(), Some("pi"));
        assert_eq!(pf.group.as_deref(), Some("work"));
    }

    #[test]
    fn prompt_yolo_is_a_boolean_spawn_option() {
        let text = "#! yolo: true\n";
        let p = build_spawn_params(
            "s5",
            "work",
            "/tmp",
            LaunchDefaults {
                tool: "codex",
                yolo: false,
                args: "",
                env: "",
            },
            text,
        )
        .unwrap();
        assert_eq!(p["yolo"], true);

        let off = build_spawn_params(
            "s6",
            "work",
            "/tmp",
            LaunchDefaults {
                tool: "codex",
                yolo: true,
                args: "",
                env: "",
            },
            "#! yolo: false\n",
        )
        .unwrap();
        assert_eq!(off["yolo"], false);
        assert!(
            build_spawn_params(
                "s7",
                "work",
                "/tmp",
                LaunchDefaults {
                    tool: "codex",
                    yolo: false,
                    args: "",
                    env: ""
                },
                "#! yolo: yes\n"
            )
            .is_err()
        );
    }
}
