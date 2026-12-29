//! The nanduti daemon. It owns the store and one tmux control client, learns
//! status from hook files through file events, and serves CLI, MCP and TUI
//! clients over a Unix socket. Steady state starts no child processes.

mod codex;
mod delivery;
mod mcp;
mod ops;
mod ops_more;
mod permission;
mod prompt;
mod sleep;
mod transcript;
mod upstream;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use nanduti_core::launch::{self, Files};
use nanduti_core::paths::Paths;
use nanduti_core::rpc::{Request, RpcError, RpcResult, reply_line};
use nanduti_core::store::{self, Session, SessionIntColumn, Store, now_ns};
use nanduti_core::tmux::{self, Control, Server};
use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecursiveMode, Watcher};
use serde_json::{Value, json};

pub use ops::{go_duration, parse_duration, rfc3339};
pub use upstream::import_upstream;

const HEARTBEAT_KEY: &str = "poller_heartbeat";
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);
const PRUNE_EVERY: Duration = Duration::from_secs(600);
const INBOX_RETENTION: Duration = Duration::from_secs(24 * 3600);
const PANE_POLL: Duration = Duration::from_secs(2);
/// A tool that never draws counts as at rest after this long.
const BLANK_START_LIMIT: Duration = Duration::from_secs(30);
/// Setting naming agent-manager's hooks dir, watched for adopted sessions.
pub const ADOPTED_HOOKS_KEY: &str = "nanduti_adopted_hooks_dir";

/// One row of [`Listed`]. tmux stops in the middle of a row when it is held up
/// for some 50 ms there, so only a row that ends in `end` is whole.
const PANE_ROW: &str = "#{session_name}\t#{pane_index}\t#{window_index}\t#{pane_pid}\t#{pane_current_path}\tend";
const PANE_ROW_NO_PATH: &str = "#{session_name}\t#{pane_index}\t#{window_index}\t#{pane_pid}\t\tend";
/// Readings of the pane list before a doubtful one is used for what it does say.
const PANE_READS: u32 = 3;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pane {
    pub pid: i32,
    pub path: String,
}

/// The first pane of each session in a pane list, and what is wrong with the list.
#[derive(Debug, Default, PartialEq)]
struct Listed {
    panes: HashMap<String, Pane>,
    cut_rows: usize,
    /// The control client's own session is in every true list of all panes.
    own: bool,
}

impl Listed {
    fn parse(lines: &[String]) -> Listed {
        let mut out = Listed::default();
        let mut windows: HashMap<String, i64> = HashMap::new();
        for line in lines {
            let whole = line.strip_suffix("\tend");
            out.cut_rows += usize::from(whole.is_none());
            let mut f = whole.unwrap_or(line).splitn(5, '\t');
            let name = f.next().unwrap_or_default();
            out.own |= name == tmux::CONTROL_SESSION;
            let Some(id) = name.strip_prefix(tmux::SESSION_PREFIX) else {
                continue;
            };
            // A cut row still says that its session is there.
            if !matches!(f.next(), None | Some("" | "0")) {
                continue;
            }
            let window = f.next().and_then(|w| w.parse().ok()).unwrap_or(i64::MAX);
            let pane = Pane {
                pid: f
                    .next()
                    .and_then(|p| p.parse().ok())
                    .filter(|_| whole.is_some())
                    .unwrap_or(0),
                path: f.next().unwrap_or_default().to_string(),
            };
            if windows.get(id).is_none_or(|w| window < *w) {
                windows.insert(id.to_string(), window);
                out.panes.insert(id.to_string(), pane);
            }
        }
        out
    }

    /// Why this list, the `read`th in a row, has to be read again.
    fn doubt(&self, read: u32, had: usize) -> Option<String> {
        if self.cut_rows > 0 {
            return Some(format!("{} of its rows were cut short", self.cut_rows));
        }
        // The last reading is a tmux command of its own, which no other
        // command's answer can stand in for.
        if !self.own && read < PANE_READS {
            return Some("it is not a list of all panes".into());
        }
        (self.panes.is_empty() && had > 0 && read == 1)
            .then(|| format!("it is empty, and there were {had} sessions a moment ago"))
    }
}

/// tmux took its whole time and said nothing; asking again would take it again.
fn silent(e: &RpcError) -> bool {
    e.message.contains("tmux did not answer")
}

/// What the agent record says of the agent in a session's pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentState {
    Alive,
    Exited,
    /// No record of the current launch.
    Unknown,
}

/// A line in `daemon.log`.
pub(crate) fn log(text: impl std::fmt::Display) {
    eprintln!("{} {text}", ops::rfc3339(now_ns()));
}

pub(crate) enum Kick {
    Tmux(tmux::Event),
    HookFile(PathBuf),
    Deliver(String),
}

/// Pane-rule state for tools without hooks.
#[derive(Debug, Clone, Default)]
struct Activity {
    hash: u64,
    quiet: u32,
    permission_pending: bool,
    /// The launch `blank_since` belongs to.
    launched: i64,
    blank_since: Option<Instant>,
}

pub struct Daemon {
    pub paths: Paths,
    pub exe: PathBuf,
    hooks: PathBuf,
    store: Mutex<Store>,
    reader: Mutex<Store>,
    server: Server,
    ctl: RwLock<Option<Arc<Control>>>,
    panes: Mutex<HashMap<String, Pane>>,
    /// Held from a question to tmux about panes until `panes` has the answer,
    /// so that an older answer never replaces a newer one.
    reading_panes: Mutex<()>,
    /// The launch under way or last made per session. It is saved only once it
    /// has started, and until then the last agent's files must read as old.
    launches: Mutex<HashMap<String, i64>>,
    subs: Mutex<Vec<Sender<Value>>>,
    delivering: Mutex<HashSet<String>>,
    spawn_lock: Mutex<()>,
    /// The dead-session pass found a spawn in progress; the main loop retries it.
    sessions_deferred: AtomicBool,
    activity: Mutex<HashMap<String, Activity>>,
    kick: Mutex<Option<Sender<Kick>>>,
    /// Prompt count and status file when a message was typed, per session.
    typed: Mutex<HashMap<String, (u64, delivery::StatusMark)>>,
    /// Sessions relaunched out of sleep that have not come to rest yet.
    waking: Mutex<HashSet<String>>,
    /// Claude sessions relaunched out of sleep that have taken no prompt yet.
    woken: Mutex<HashSet<String>>,
    /// The launch of each session that ended by itself, set as its mail goes
    /// back: nothing returns what is queued for that launch later.
    ended: Mutex<HashMap<String, i64>>,
    /// See [`ops::relaunch_lock`].
    relaunching: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// How often each session was asked to be killed: one that waits to be
    /// relaunched meanwhile stays dead.
    kills: Mutex<HashMap<String, u64>>,
    /// When the user last looked at or opened each session in the TUI.
    looked: Mutex<HashMap<String, Instant>>,
    /// Some Claude session is `waiting`, so its pane is polled.
    prompting: AtomicBool,
    prompts: Mutex<prompt::Prompts>,
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    started: Instant,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Daemon {
    pub fn new(paths: Paths, exe: PathBuf) -> Result<Arc<Daemon>> {
        for dir in [paths.home.clone(), paths.hooks_dir(), paths.home.join("tmp")] {
            fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let store = Store::open(&paths.db()).context("open store")?;
        let reader = Store::open_reader(&paths.db()).context("open store reader")?;
        for f in ["state.db", "state.db-wal", "state.db-shm"] {
            let _ = fs::set_permissions(paths.home.join(f), fs::Permissions::from_mode(0o600));
        }
        let server = Server {
            socket: paths.socket_name.clone(),
        };
        Ok(Arc::new(Daemon {
            hooks: paths.hooks_dir(),
            paths,
            exe,
            store: Mutex::new(store),
            reader: Mutex::new(reader),
            server,
            ctl: RwLock::new(None),
            panes: Mutex::new(HashMap::new()),
            reading_panes: Mutex::new(()),
            launches: Mutex::new(HashMap::new()),
            subs: Mutex::new(Vec::new()),
            delivering: Mutex::new(HashSet::new()),
            spawn_lock: Mutex::new(()),
            sessions_deferred: AtomicBool::new(false),
            activity: Mutex::new(HashMap::new()),
            kick: Mutex::new(None),
            typed: Mutex::new(HashMap::new()),
            waking: Mutex::new(HashSet::new()),
            woken: Mutex::new(HashSet::new()),
            ended: Mutex::new(HashMap::new()),
            relaunching: Mutex::new(HashMap::new()),
            kills: Mutex::new(HashMap::new()),
            looked: Mutex::new(HashMap::new()),
            prompting: AtomicBool::new(false),
            prompts: Mutex::default(),
            watcher: Mutex::new(None),
            started: Instant::now(),
        }))
    }

    pub fn store(&self) -> MutexGuard<'_, Store> {
        lock(&self.store)
    }

    /// For client list reads: background writers hold `store`, and one
    /// preempted under CPU load would stall every request behind it.
    pub fn reader(&self) -> MutexGuard<'_, Store> {
        lock(&self.reader)
    }

    pub fn files(&self) -> Files<'_> {
        Files {
            hooks_dir: &self.hooks,
            exe: &self.exe,
        }
    }

    pub fn socket_name(&self) -> &str {
        &self.server.socket
    }

    pub(crate) fn ctl(&self) -> RpcResult<Arc<Control>> {
        if let Some(c) = self.ctl.read().unwrap_or_else(|p| p.into_inner()).as_ref()
            && c.alive()
        {
            return Ok(Arc::clone(c));
        }
        self.reconnect().map_err(RpcError::from)
    }

    fn reconnect(&self) -> Result<Arc<Control>> {
        let mut slot = self.ctl.write().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = slot.as_ref()
            && c.alive()
        {
            return Ok(Arc::clone(c));
        }
        let (tx, rx) = mpsc::channel();
        let ctl = Arc::new(Control::connect(&self.server, tx)?);
        let kick = lock(&self.kick).clone();
        thread::spawn(move || {
            for ev in rx {
                let Some(k) = kick.as_ref() else { break };
                if k.send(Kick::Tmux(ev)).is_err() {
                    break;
                }
            }
        });
        setup_server(&ctl);
        *slot = Some(Arc::clone(&ctl));
        Ok(ctl)
    }

    pub(crate) fn tmux(&self, words: &[&str]) -> RpcResult<Vec<String>> {
        self.ctl()?.run(words).map_err(RpcError::from)
    }

    /// Refresh the pane map from tmux; returns it. A session leaves it only
    /// when tmux says by name that it is gone.
    pub(crate) fn refresh_panes(&self) -> RpcResult<HashMap<String, Pane>> {
        let _reading = lock(&self.reading_panes);
        let had = self.panes();
        let ask = ["list-panes", "-a", "-F", PANE_ROW];
        let mut read = 1;
        let listed = loop {
            let lines = if read < PANE_READS {
                self.tmux(&ask)?
            } else {
                let out = self.server.run(&ask).map_err(RpcError::from)?;
                out.lines().map(str::to_string).collect()
            };
            let listed = Listed::parse(&lines);
            let Some(why) = listed.doubt(read, had.len()) else {
                break listed;
            };
            log(format_args!("pane list {read} of {PANE_READS} is not believed: {why}"));
            if read == PANE_READS {
                break listed;
            }
            read += 1;
        };
        let mut map = listed.panes;
        let unclear: Vec<String> = had
            .keys()
            .filter(|id| !map.contains_key(*id))
            .chain(map.iter().filter(|(_, p)| p.pid == 0).map(|(id, _)| id))
            .cloned()
            .collect();
        let mut gone = Vec::new();
        let mut answers = true;
        for id in unclear {
            let asked = if answers {
                self.ask_pane(&id)
            } else {
                Err(RpcError::new("tmux did not answer about another one"))
            };
            answers = !asked.as_ref().is_err_and(silent);
            match asked {
                Ok(Some(pane)) => {
                    if !map.contains_key(&id) {
                        log(format_args!("the pane list left out {id}, whose pane is open: kept"));
                    }
                    map.insert(id, pane);
                }
                Ok(None) => {
                    map.remove(&id);
                    if had.contains_key(&id) {
                        gone.push(id);
                    }
                }
                Err(e) => {
                    log(format_args!("whether {id} has a pane is not known: {}", e.message));
                    if let Some(pane) = had.get(&id) {
                        map.insert(id, pane.clone());
                    }
                }
            }
        }
        if !gone.is_empty() {
            gone.sort();
            log(format_args!(
                "panes closed: {} ({} before, {} now)",
                gone.join(" "),
                had.len(),
                map.len()
            ));
        }
        *lock(&self.panes) = map.clone();
        Ok(map)
    }

    /// Ask tmux about one session's pane. `None` when tmux says that there is
    /// no such session; an error when it says neither.
    pub(crate) fn pane_now(&self, id: &str) -> RpcResult<Option<Pane>> {
        let _reading = lock(&self.reading_panes);
        let pane = self.ask_pane(id)?;
        let mut panes = lock(&self.panes);
        let had = match &pane {
            Some(p) => panes.insert(id.to_string(), p.clone()),
            None => panes.remove(id),
        };
        drop(panes);
        if had.is_some() != pane.is_some() {
            let now = if pane.is_some() { "is open" } else { "is gone" };
            log(format_args!("the pane of {id} {now}; the pane list had it otherwise"));
        }
        Ok(pane)
    }

    fn ask_pane(&self, id: &str) -> RpcResult<Option<Pane>> {
        let name = tmux::session_name(id);
        let absent = format!("can't find session: {name}");
        let mut why = RpcError::new(format!("tmux gives no clear answer about the pane of session {id}"));
        for read in 1..=PANE_READS {
            // Without the path at last: one that holds a newline always looks cut.
            let row = if read < PANE_READS { PANE_ROW } else { PANE_ROW_NO_PATH };
            match self.tmux(&["list-panes", "-s", "-t", &format!("={name}:"), "-F", row]) {
                Ok(lines) => {
                    let mut listed = Listed::parse(&lines);
                    if listed.cut_rows == 0
                        && let Some(pane) = listed.panes.remove(id).filter(|p| p.pid > 0)
                    {
                        return Ok(Some(pane));
                    }
                }
                Err(e) if e.message.contains(&absent) => return Ok(None),
                Err(e) if silent(&e) => return Err(e),
                Err(e) => why = e,
            }
        }
        Err(why)
    }

    pub(crate) fn panes(&self) -> HashMap<String, Pane> {
        lock(&self.panes).clone()
    }

    pub(crate) fn running(&self, id: &str) -> bool {
        lock(&self.panes).contains_key(id)
    }

    pub(crate) fn target(id: &str) -> String {
        format!("{}:^.0", tmux::session_name(id))
    }

    /// Broadcast an event to subscribers.
    pub(crate) fn emit(&self, ev: Value) {
        lock(&self.subs).retain(|s| s.send(ev.clone()).is_ok());
    }

    pub(crate) fn changed(&self, id: &str) {
        self.emit(json!({ "event": "changed", "id": id }));
    }

    pub(crate) fn kick(&self, k: Kick) {
        if let Some(tx) = lock(&self.kick).as_ref() {
            let _ = tx.send(k);
        }
    }

    /// Whether the agent process in the pane is alive. Without a record of its
    /// launch, a pane counts as one unless its shell waits for a command.
    pub(crate) fn agent_alive(&self, s: &Session) -> bool {
        match self.agent_state(s) {
            AgentState::Alive => true,
            AgentState::Exited => false,
            AgentState::Unknown => self
                .panes()
                .get(&s.id)
                .is_some_and(|p| !matches!(sleep::pane_use(p.pid), Ok(sleep::PaneUse::Free))),
        }
    }

    /// The newest launch of `s`, also one that is still under way.
    pub(crate) fn launch_of(&self, s: &Session) -> i64 {
        let known = lock(&self.launches).get(&s.id).copied().unwrap_or(0);
        known.max(s.agent_launched_at)
    }

    /// The session's own record counts from the saved launch on: the agent
    /// writes it just before its launch is saved. One that was removed while
    /// the agent ran says only that it ended. An adopted one counts only for
    /// the very launch it names, so never once nanduti has launched `s`.
    pub(crate) fn agent_state(&self, s: &Session) -> AgentState {
        let text = match fs::read_to_string(self.files().agent_file(&s.id)) {
            Ok(own) => Some(own).filter(|t| {
                let launch = record_launch(t);
                launch >= self.launch_of(s) || (launch == 0 && has_ended(t))
            }),
            Err(_) => self
                .adopted_hooks_dir()
                .and_then(|dir| fs::read_to_string(dir.join(format!("{}.agent", s.id))).ok())
                .filter(|t| record_launch(t) == self.launch_of(s)),
        };
        let Some(text) = text else { return AgentState::Unknown };
        let pid = text.split_whitespace().next().and_then(|p| p.parse().ok()).unwrap_or(0);
        if !has_ended(&text) && nanduti_core::sysstat::alive(pid) {
            AgentState::Alive
        } else {
            AgentState::Exited
        }
    }

    /// Saves the launch of an agent found alive whose start tmux did not
    /// confirm. Until then the session reads as the run before it, which may
    /// have ended itself and takes no mail.
    pub(crate) fn save_launch(&self, s: &Session) {
        let Ok(own) = fs::read_to_string(self.files().agent_file(&s.id)) else {
            return;
        };
        let launch = record_launch(&own);
        if launch > s.agent_launched_at && self.agent_state(s) == AgentState::Alive {
            let _ = self.store().set_int(&s.id, SessionIntColumn::AgentLaunchedAt, launch);
        }
    }

    /// Watch agent-manager's hooks dir, when one is set, for adopted sessions.
    pub(crate) fn watch_adopted(&self) -> notify::Result<()> {
        let Some(dir) = self.adopted_hooks_dir().filter(|d| d.is_dir()) else {
            return Ok(());
        };
        match lock(&self.watcher).as_mut() {
            Some(w) => w.watch(&dir, RecursiveMode::NonRecursive),
            None => Ok(()),
        }
    }

    pub(crate) fn adopted_hooks_dir(&self) -> Option<PathBuf> {
        self.reader()
            .setting(ADOPTED_HOOKS_KEY)
            .ok()
            .flatten()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }

    /// Set a status and tell subscribers; returns whether it changed.
    pub(crate) fn set_status(&self, id: &str, status: &str) -> bool {
        let changed = self.store().set_status(id, status).unwrap_or(false);
        if status != "starting" {
            lock(&self.waking).remove(id);
            if status != "idle" {
                lock(&self.woken).remove(id);
            }
        }
        if changed {
            self.emit(json!({ "event": "status", "id": id, "status": status }));
        }
        changed
    }

    /// The session's process is gone: it reads dead, unless it sleeps.
    fn set_gone(&self, id: &str) -> bool {
        let changed = self.store().set_gone(id).unwrap_or(false);
        if changed {
            lock(&self.waking).remove(id);
            self.emit(json!({ "event": "status", "id": id, "status": "dead" }));
        }
        changed
    }

    /// `s` ended by itself in its current launch, and its mail went back.
    pub(crate) fn mail_returned(&self, s: &Session) -> bool {
        lock(&self.ended).get(&s.id) == Some(&self.launch_of(s))
    }

    /// A relaunch that wakes `s` is under way; its pane may not be there yet.
    pub(crate) fn waking(&self, s: &Session) -> bool {
        s.status == "starting" && lock(&self.waking).contains(&s.id)
    }

    /// The session, and whether it can take a message: it has a pane, or it
    /// sleeps and will get one back. The pane is read first, because a session
    /// is marked asleep before its pane goes.
    pub(crate) fn up(&self, id: &str) -> RpcResult<(Session, bool)> {
        let running = self.running(id);
        let s = self.store().require_session(id)?;
        let up = running || s.sleeping || self.waking(&s);
        Ok((s, up))
    }

    /// A wake whose agent has already ended failed.
    pub(crate) fn reconcile_wake(&self, id: &str) {
        let Ok(Some(s)) = self.store().session(id) else { return };
        if self.waking(&s) && self.agent_exited(&s) {
            self.set_gone(id);
            self.changed(id);
        }
    }

    /// The session's own record is of the current launch and says that it ended.
    /// Without one it is not known: an adopted one can be about an older run.
    pub(crate) fn agent_exited(&self, s: &Session) -> bool {
        fs::read_to_string(self.files().agent_file(&s.id))
            .is_ok_and(|t| record_launch(&t) == self.launch_of(s) && has_ended(&t))
    }

    /// Re-derive a session's status from its pane, agent record and hook file.
    pub(crate) fn reconcile(&self, s: &Session) {
        if s.archived || s.sleeping {
            return;
        }
        if !self.running(&s.id) {
            if s.status != "dead" && matches!(self.pane_now(&s.id), Ok(None)) {
                self.set_gone(&s.id);
            }
            return;
        }
        if s.is_terminal() || s.tool == "terminal" {
            if s.status != "idle" {
                self.set_status(&s.id, "idle");
            }
            return;
        }
        // Setup runs where the agent will; its pane is no agent's output.
        match launch::setup_state(&self.files().setup_file(&s.id)) {
            Some(launch::SetupState::Running(_)) => return,
            Some(launch::SetupState::Failed) => {
                if s.status != "errored" {
                    self.set_status(&s.id, "errored");
                }
                return;
            }
            _ => {}
        }
        self.save_launch(s);
        if !self.agent_alive(s) {
            if s.status == "starting" {
                self.reconcile_wake(&s.id);
            } else if s.status != "dead" {
                self.set_gone(&s.id);
            }
            return;
        }
        let tool = launch::tool(&s.tool);
        if tool.as_ref().is_some_and(|t| t.hooks) {
            let file = self.status_file_for(s);
            if let Ok(raw) = fs::read_to_string(&file)
                && let Some(st) = launch::hook_status(&raw)
            {
                self.apply_hook_status(s, st);
            }
        }
    }

    pub(crate) fn status_file_for(&self, s: &Session) -> PathBuf {
        let own = self.files().status_file(&s.id);
        if own.exists() {
            return own;
        }
        match self.adopted_hooks_dir() {
            Some(dir) if dir.join(format!("{}.status", s.id)).exists() => dir.join(format!("{}.status", s.id)),
            _ => own,
        }
    }

    fn apply_hook_status(&self, s: &Session, raw: &str) {
        let now = now_ns();
        let status = match raw {
            "submitted" | "working" => {
                lock(&self.typed).remove(&s.id);
                let _ = self.store().confirm_submitted(&s.id);
                "working"
            }
            other => other,
        };
        let rest = launch::DELIVERABLE.contains(&status) || status == "errored";
        if rest {
            // Hook events coalesce, so the turn on a typed message can run
            // between two reads; one write can also raise repeat events.
            let typed = lock(&self.typed).remove(&s.id);
            let now_mark = delivery::status_mark(self, s);
            let still_rest = now_mark
                .as_ref()
                .and_then(|(_, raw)| launch::hook_status(raw))
                .is_some_and(|st| launch::DELIVERABLE.contains(&st) || st == "errored");
            match typed {
                Some((count, _)) if delivery::prompt_count(self, s) > count => {
                    let _ = self.store().confirm_submitted(&s.id);
                }
                Some((count, mark)) if !still_rest || now_mark == mark => {
                    lock(&self.typed).insert(s.id.clone(), (count, mark));
                }
                _ => {
                    let n = self.store().retire_submitted(&s.id, now).unwrap_or(0);
                    if n > 0 {
                        log(format_args!(
                            "{} came to rest ({raw}) without taking {n} typed message(s)",
                            s.id
                        ));
                    }
                }
            }
        }
        // Finished and seen by the user reads as idle.
        let status = if status == "finished" && s.acked {
            "idle"
        } else {
            status
        };
        self.set_status(&s.id, status);
        if status == "waiting" {
            self.prompting.store(true, Ordering::Relaxed);
        }
        if rest {
            if !s.after_turn.is_empty() && status != "waiting" {
                ops::run_after_turn(self, &s.id);
                return;
            }
            self.kick(Kick::Deliver(s.id.clone()));
        }
    }

    fn on_hook_file(&self, path: &Path) {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return;
        };
        let Some((id, ext)) = name.split_once('.') else { return };
        if ext != "status" && ext != "agent" {
            return;
        }
        let Ok(Some(s)) = self.store().session(id) else { return };
        // A sleeping agent's last hooks still run while its process ends.
        if s.archived || s.sleeping {
            return;
        }
        self.save_launch(&s);
        // Relaunching: the last agent's files change before the new pane is
        // there, and on_sessions_changed settles a pane that never comes.
        let opening = s.status == "starting" && !self.running(&s.id);
        if ext == "agent" {
            if !opening {
                self.reconcile(&s);
            }
            return;
        }
        // A hook still running in a killed agent's tree must not bring it back.
        if s.status == "dead" && !self.running(&s.id) {
            return;
        }
        match fs::read_to_string(path) {
            Ok(raw) => {
                if let Some(st) = launch::hook_status(&raw) {
                    self.apply_hook_status(&s, st);
                }
            }
            Err(_) if opening => {}
            Err(_) => self.reconcile(&s),
        }
    }

    fn on_sessions_changed(&self) {
        // A launch whose pane is not there yet would read as dead here.
        // try_lock: a spawn can hold the lock through a git fetch.
        let _spawning = match self.spawn_lock.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.sessions_deferred.store(true, Ordering::Relaxed);
                return;
            }
        };
        self.sessions_deferred.store(false, Ordering::Relaxed);
        if self.refresh_panes().is_err() {
            return;
        }
        let rows = self.store().sessions(false).unwrap_or_default();
        for s in rows {
            if self.running(&s.id) || s.status == "dead" || s.sleeping {
                continue;
            }
            // A session the pane list never had: it may have been left out.
            if matches!(self.pane_now(&s.id), Ok(None)) && self.set_gone(&s.id) {
                self.changed(&s.id);
            }
        }
        self.emit(json!({ "event": "sessions" }));
    }

    fn heartbeat(&self) {
        let _ = self.store().set_setting(HEARTBEAT_KEY, &now_ns().to_string());
        let _ = self.store().set_setting("poller_socket", &self.server.socket);
    }

    pub(crate) fn permission_pending(&self, s: &Session) -> bool {
        s.tool == "codex"
            && !s.archived
            && self.running(&s.id)
            && lock(&self.activity).get(&s.id).is_some_and(|a| a.permission_pending)
    }

    /// Pane-rule status for tools without hooks: output that moves is work,
    /// a quiet pane is the end of a turn.
    fn poll_pane_tools(&self) -> bool {
        let rows: Vec<Session> = self
            .store()
            .sessions(false)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| {
                !s.is_terminal()
                    && launch::tool(&s.tool).is_some_and(|t| !t.hooks && !t.command.is_empty())
                    && self.running(&s.id)
                    && !matches!(
                        launch::setup_state(&self.files().setup_file(&s.id)),
                        Some(launch::SetupState::Running(_) | launch::SetupState::Failed)
                    )
            })
            .collect();
        for s in &rows {
            if !self.agent_alive(s) {
                let cleared = lock(&self.activity)
                    .get_mut(&s.id)
                    .is_some_and(|a| std::mem::take(&mut a.permission_pending));
                if cleared {
                    self.changed(&s.id);
                }
                self.reconcile(s);
                continue;
            }
            let Ok(lines) = self.tmux(&["capture-pane", "-p", "-t", &Daemon::target(&s.id)]) else {
                continue;
            };
            let text = lines.join("\n");
            let hash = fnv(text.trim_end());
            let mut acts = lock(&self.activity);
            let a = acts.entry(s.id.clone()).or_default();
            let pending = s.tool == "codex" && permission::codex_prompt(&lines);
            let flipped = a.permission_pending != pending;
            a.permission_pending = pending;
            if pending {
                a.hash = hash;
                a.quiet = 0;
                drop(acts);
                if flipped {
                    self.changed(&s.id);
                }
                continue;
            }
            if flipped {
                drop(acts);
                self.changed(&s.id);
                acts = lock(&self.activity);
            }
            let a = acts.entry(s.id.clone()).or_default();
            if a.launched != s.agent_launched_at {
                a.launched = s.agent_launched_at;
                a.quiet = 0;
                a.blank_since = None;
            }
            // Nothing drawn yet: the agent is still loading, not at rest.
            if s.status == "starting"
                && text.trim().is_empty()
                && a.blank_since.get_or_insert_with(Instant::now).elapsed() < BLANK_START_LIMIT
            {
                a.hash = hash;
                a.quiet = 0;
                continue;
            }
            if a.hash != hash {
                a.hash = hash;
                a.quiet = 0;
                drop(acts);
                if !text.trim().is_empty() && s.status != "working" {
                    self.set_status(&s.id, "working");
                }
            } else {
                a.quiet += 1;
                let quiet = a.quiet;
                drop(acts);
                if quiet >= 2 && (s.status == "working" || s.status == "starting") {
                    let st = launch::tool(&s.tool).map(|t| t.default_status).unwrap_or("finished");
                    let fresh = Session {
                        status: s.status.clone(),
                        ..s.clone()
                    };
                    self.apply_hook_status(&fresh, st);
                }
            }
        }
        !rows.is_empty()
    }
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Server-wide options and keys, set once per control connection.
fn setup_server(ctl: &Control) {
    let cmds: &[&[&str]] = &[
        &["set-option", "-q", "-s", "extended-keys", "on"],
        &["set-option", "-q", "-s", "extended-keys-format", "csi-u"],
        &["set-window-option", "-g", "pane-base-index", "0"],
        &["set-option", "-g", "status-right", " ctrl+q: back to nanduti "],
        &["set-option", "-g", "status-style", "bg=colour236,fg=colour249"],
        &[
            "bind-key",
            "-n",
            "C-q",
            "if-shell",
            "-F",
            "#{m:am_*,#{session_name}}",
            "detach-client",
            "send-keys C-q",
        ],
        &["bind-key", "-T", "prefix", "d", "detach-client"],
    ];
    for c in cmds {
        let _ = ctl.run(c);
    }
}

/// Hold the single-instance lock for the daemon's lifetime.
fn single_instance(paths: &Paths) -> Result<fs::File> {
    use std::os::unix::io::AsRawFd;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.home.join("daemon.lock"))?;
    // SAFETY: flock on an owned, open descriptor.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r != 0 {
        return Err(anyhow!(
            "another nanduti daemon is already running for {}",
            paths.home.display()
        ));
    }
    let mut f = f;
    f.set_len(0)?;
    write!(f, "{}", std::process::id())?;
    Ok(f)
}

/// Run the daemon until the socket listener fails.
pub fn run(paths: Paths, exe: PathBuf) -> Result<()> {
    nanduti_core::paths::check_socket(&paths, &exe).map_err(anyhow::Error::msg)?;
    fs::create_dir_all(&paths.home)?;
    let _lock = single_instance(&paths)?;
    let d = Daemon::new(paths, exe)?;
    let (tx, rx) = mpsc::channel();
    *lock(&d.kick) = Some(tx.clone());
    d.reconnect().context("connect to tmux")?;
    // Before the first read of the hook files, so that no write falls between.
    let mut watcher = hook_watcher(tx.clone())?;
    watcher.watch(&d.paths.hooks_dir(), RecursiveMode::NonRecursive)?;
    *lock(&d.watcher) = Some(watcher);
    d.watch_adopted()?;
    d.on_sessions_changed();
    // Before the statuses: a session at rest would give up on what was submitted.
    delivery::settle_submitted(&d);
    // Bound first: a guard in the `for` head lives through the loop, and
    // reconcile locks the store again.
    let rows = d.store().sessions(false).unwrap_or_default();
    for s in rows {
        sleep::settle(&d, &s);
        d.reconcile(&s);
    }
    delivery::settle_cut_off(&d);
    delivery::finish_returns(&d);
    // Without a pane list every session looks gone.
    if d.refresh_panes().is_ok() {
        ops::finish_ends(&d);
    }
    d.heartbeat();

    let sock = d.paths.daemon_socket();
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    let accept = Arc::clone(&d);
    thread::Builder::new().name("accept".into()).spawn(move || {
        for conn in listener.incoming().flatten() {
            let d = Arc::clone(&accept);
            let _ = thread::Builder::new()
                .name("conn".into())
                .spawn(move || serve(&d, conn));
        }
    })?;
    // Messages queued while no daemon ran.
    for id in d.store().sessions_with_mail().unwrap_or_default() {
        d.kick(Kick::Deliver(id));
    }
    spawn_startup_terminals(&d);
    log(format_args!(
        "nanduti daemon ready on {} (tmux -L {})",
        sock.display(),
        d.socket_name()
    ));
    main_loop(&d, rx);
    lock(&d.watcher).take();
    Ok(())
}

/// The launch an agent record is of; 0 in agent-manager's older ones.
fn record_launch(record: &str) -> i64 {
    record
        .split_whitespace()
        .nth(1)
        .and_then(|l| l.parse().ok())
        .unwrap_or(0)
}

fn has_ended(record: &str) -> bool {
    record.lines().any(|l| l.trim() == "ended")
}

/// Kicks for each hook file written. Linux also reports a file being opened,
/// and the daemon opens each one it is told of.
fn hook_watcher(tx: Sender<Kick>) -> notify::Result<notify::RecommendedWatcher> {
    notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        if matches!(ev.kind, EventKind::Access(a) if a != AccessKind::Close(AccessMode::Write)) {
            return;
        }
        for p in ev.paths {
            let _ = tx.send(Kick::HookFile(p));
        }
    })
}

/// Off the main loop: typing a command waits for the shell to echo it.
pub(crate) fn spawn_startup_terminals(d: &Arc<Daemon>) {
    let d = Arc::clone(d);
    let _ = thread::Builder::new()
        .name("startup-terminals".into())
        .spawn(move || ops_more::open_startup_terminals(&d));
}

fn main_loop(d: &Arc<Daemon>, rx: Receiver<Kick>) {
    let mut last_beat = Instant::now();
    let mut last_prune: Option<Instant> = None;
    let mut pane_tools = true;
    loop {
        let wait = if d.sessions_deferred.load(Ordering::Relaxed) {
            Duration::from_millis(200)
        } else if pane_tools || d.prompting.load(Ordering::Relaxed) {
            PANE_POLL
        } else {
            HEARTBEAT_EVERY
        };
        match rx.recv_timeout(wait) {
            Ok(Kick::Tmux(tmux::Event::SessionsChanged | tmux::Event::WindowClosed(_))) => d.on_sessions_changed(),
            Ok(Kick::Tmux(tmux::Event::Exited)) => {
                thread::sleep(Duration::from_millis(500));
                match d.reconnect() {
                    Ok(_) => {
                        d.on_sessions_changed();
                        spawn_startup_terminals(d);
                    }
                    Err(e) => {
                        log(format_args!("tmux reconnect failed, retrying: {e:#}"));
                        d.kick(Kick::Tmux(tmux::Event::Exited));
                    }
                }
            }
            Ok(Kick::HookFile(p)) => d.on_hook_file(&p),
            Ok(Kick::Deliver(id)) => delivery::try_deliver(d, &id),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if d.sessions_deferred.load(Ordering::Relaxed) {
            d.on_sessions_changed();
        }
        if pane_tools {
            pane_tools = d.poll_pane_tools();
        }
        prompt::poll(d);
        if last_beat.elapsed() >= HEARTBEAT_EVERY {
            last_beat = Instant::now();
            d.heartbeat();
            pane_tools = d.poll_pane_tools();
            delivery::retry_held(d);
            ops::retry_after_turn(d);
            delivery::notice_silent_stops(d);
            sleep::pass(d);
        }
        if last_prune.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
            last_prune = Some(Instant::now());
            let cutoff = now_ns() - store::ns(INBOX_RETENTION);
            let _ = d.store().prune_inbox(cutoff);
        }
    }
}

/// The connecting process, from the kernel rather than the client's word.
#[cfg(target_os = "macos")]
fn peer_pid(conn: &UnixStream) -> Option<i32> {
    use std::os::unix::io::AsRawFd;
    let mut pid: libc::pid_t = 0;
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::pid_t>()).ok()?;
    // SAFETY: pid and len are valid out-params for LOCAL_PEERPID on an open socket.
    let r = unsafe {
        libc::getsockopt(
            conn.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut len,
        )
    };
    (r == 0 && pid > 0).then_some(pid)
}

#[cfg(not(target_os = "macos"))]
fn peer_pid(conn: &UnixStream) -> Option<i32> {
    use std::os::unix::io::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>()).ok()?;
    // SAFETY: cred and len are valid out-params for SO_PEERCRED on an open socket.
    let r = unsafe {
        libc::getsockopt(
            conn.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    (r == 0 && cred.pid > 0).then_some(cred.pid)
}

fn serve(d: &Arc<Daemon>, conn: UnixStream) {
    let peer = peer_pid(&conn);
    let Ok(write) = conn.try_clone() else { return };
    let mut write = write;
    let reader = BufReader::new(conn);
    for line in reader.lines() {
        let Ok(line) = line else { return };
        if line.trim().is_empty() {
            continue;
        }
        let mut req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = write.write_all(reply_line(&Err(RpcError::new(format!("bad request: {e}")))).as_bytes());
                continue;
            }
        };
        if !req.socket.is_empty() && req.socket != d.socket_name() {
            let e = RpcError::new(format!(
                "the nanduti daemon for {} drives tmux -L {}, not -L {}: fix NANDUTI_TMUX_SOCKET, or stop that daemon first",
                d.paths.home.display(),
                d.socket_name(),
                req.socket
            ));
            let _ = write.write_all(reply_line(&Err(e)).as_bytes());
            continue;
        }
        if req.method == "subscribe" {
            subscribe(d, write);
            return;
        }
        // A client that names no pid (the TUI) asks for no caller; a peer pid
        // we cannot see (another PID namespace) leaves it to the env fallback.
        if req.caller.pid.is_some() {
            req.caller.pid = peer.filter(|p| nanduti_core::sysstat::ppid(*p) > 0);
        }
        let res = dispatch(d, &req, peer.filter(|p| nanduti_core::sysstat::ppid(*p) > 0));
        if write.write_all(reply_line(&res).as_bytes()).is_err() {
            return;
        }
    }
}

fn subscribe(d: &Arc<Daemon>, mut write: UnixStream) {
    let (tx, rx) = mpsc::channel();
    lock(&d.subs).push(tx);
    if write
        .write_all(reply_line(&Ok(json!({ "subscribed": true }))).as_bytes())
        .is_err()
    {
        return;
    }
    for ev in rx {
        let mut line = ev.to_string();
        line.push('\n');
        if write.write_all(line.as_bytes()).is_err() {
            return;
        }
    }
}

pub(crate) fn subscribe_internal(d: &Daemon) -> Receiver<Value> {
    let (tx, rx) = mpsc::channel();
    lock(&d.subs).push(tx);
    rx
}

fn dispatch(d: &Arc<Daemon>, req: &Request, peer: Option<i32>) -> RpcResult {
    let ctx = ops::Ctx::new(d, req, peer)?;
    let p = &req.params;
    match req.method.as_str() {
        "ping" => Ok(json!({
            "pong": true,
            "uptime_s": d.started.elapsed().as_secs(),
            "pid": std::process::id(),
            "spawned": nanduti_core::spawned(),
        })),
        "user-terminal" => ops::user_terminal(d, peer),
        "tool" => mcp::call(d, &ctx, p),
        "instructions" => Ok(json!({ "proactive": ops::proactive(d) })),
        "upstream_import" => upstream::import_rpc(d, p),
        m => ops::cli(d, &ctx, m, p),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod watcher_tests {
    use super::*;

    #[test]
    fn reading_a_hook_file_is_not_reported() {
        let dir = tempfile::tempdir().expect("dir");
        let read = dir.path().join("read.status");
        let written = dir.path().join("written.status");
        fs::write(&read, "idle").expect("write");
        let (tx, rx) = mpsc::channel();
        let mut watcher = hook_watcher(tx).expect("watcher");
        watcher.watch(dir.path(), RecursiveMode::NonRecursive).expect("watch");
        fs::read_to_string(&read).expect("read");
        fs::write(&written, "idle").expect("write");
        // Events keep their order, so one for the read would come first.
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Kick::HookFile(p)) => assert_eq!(p, written),
            _ => panic!("the write was not reported"),
        }
    }
}

#[cfg(test)]
mod pane_list_tests {
    use super::*;

    fn listed(rows: &[&str]) -> Listed {
        Listed::parse(&rows.iter().map(|r| r.to_string()).collect::<Vec<_>>())
    }

    const OWN: &str = "_nanduti_ctl\t0\t0\t9\t/\tend";

    #[test]
    fn a_whole_list_is_believed_at_once() {
        let l = listed(&[
            OWN,
            "am_a\t0\t1\t12\t/late\tend",
            "am_a\t0\t0\t11\t/a b\tend",
            "am_a\t1\t0\t13\t/x\tend",
            "other\t0\t0\t14\t/\tend",
        ]);
        assert_eq!(l.doubt(1, 5), None);
        let first = Pane {
            pid: 11,
            path: "/a b".into(),
        };
        assert_eq!(l.panes, HashMap::from([("a".to_string(), first)]));
    }

    #[test]
    fn a_cut_row_makes_the_list_doubtful_and_still_names_its_session() {
        for cut in [
            "am_a",
            "am_a\t",
            "am_a\t0\t",
            "am_a\t0\t0\t11\t",
            "am_a\t0\t0\t11\t/tmp",
        ] {
            let l = listed(&[OWN, cut, "am_b\t0\t0\t12\t/\tend"]);
            assert!((1..=PANE_READS).all(|read| l.doubt(read, 2).is_some()), "{cut:?}");
            assert_eq!(l.panes["a"].pid, 0, "{cut:?}: its numbers may be cut too");
        }
        assert!(listed(&[OWN, ""]).doubt(1, 0).is_some());
    }

    #[test]
    fn an_empty_or_foreign_answer_is_read_again() {
        for rows in [&[][..], &["am_b\t0\t0\t12\t/\tend"]] {
            let l = listed(rows);
            assert!(l.doubt(1, 2).is_some() && l.doubt(2, 2).is_some(), "{rows:?}");
            assert_eq!(l.doubt(PANE_READS, 2), None, "{rows:?}");
        }
        assert!(listed(&["200 50"]).doubt(1, 2).is_some());
        let none = listed(&[OWN]);
        assert!(none.doubt(1, 2).is_some());
        assert_eq!((none.doubt(2, 2), none.doubt(1, 0)), (None, None));
    }
}
