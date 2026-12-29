//! Session commands shared by the CLI and the MCP bridge. Every handler
//! returns `{json, text}`: the structured result and the human line.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use nanduti_core::git;
use nanduti_core::launch::{self, LaunchOptions, Plan};
use nanduti_core::rpc::{Request, RpcError, RpcResult};
use nanduti_core::store::{
    DEFAULT_INBOX_LIMITS, InboxMessage, RETURNING_MAIL, Session, SessionColumn, SessionIntColumn, Store, now_ns,
};
use nanduti_core::sysstat;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::sleep::{self, PaneUse};
use crate::{AgentState, Daemon, Kick, Pane, delivery, lock, ops_more, permission};

pub const NO_CALLER: &str = "not inside an Agent Manager session or terminal (this process does not run in a pane Agent Manager runs, and AGENT_MANAGER_SESSION_ID is unset or was inherited by a process outside one, such as a daemon)";
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_SENDER_NAME: usize = 64;
const RESTING: &[&str] = &["finished", "waiting", "idle", "errored", "dead"];
const WAIT_DEFAULT: Duration = Duration::from_secs(50);
const WAIT_MAX: Duration = Duration::from_secs(300);
pub const AGENT_TOOLS: &[&str] = &["claude", "pi", "opencode", "codex", "agy"];

/// Which surface's command names go into error text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Vocab {
    Cli,
    Mcp,
}

impl Vocab {
    pub fn term(self, key: &str) -> &'static str {
        let cli = self == Vocab::Cli;
        match key {
            "list_sessions" => pick(cli, "agent-manager sessions", "list_sessions"),
            "list_terminals" => pick(cli, "agent-manager terminal list", "list_terminals"),
            "list_groups" => pick(cli, "agent-manager groups", "list_groups"),
            "create_group" => pick(cli, "agent-manager create-group", "create_group"),
            "create_terminal" => pick(cli, "agent-manager terminal create", "create_terminal"),
            "spawn_tool" => pick(cli, "agent-manager spawn --tool", "create_session tool"),
            "revive" => pick(cli, "agent-manager revive", "revive_session"),
            "restore" => pick(cli, "agent-manager archive --restore", "archive_session archived false"),
            "send" => pick(cli, "agent-manager send", "send_session"),
            "read" => pick(cli, "agent-manager read", "read_session"),
            "archive_force" => pick(cli, "agent-manager archive --force", "archive_session force true"),
            "archive_self" => pick(cli, "agent-manager archive-self", "archive_self"),
            "kill_self" => pick(cli, "agent-manager kill-self", "kill_self"),
            _ => "",
        }
    }
}

fn pick(cli: bool, a: &'static str, b: &'static str) -> &'static str {
    if cli { a } else { b }
}

/// The request's caller, resolved once.
pub struct Ctx {
    pub caller: Option<String>,
    /// The socket peer's pid, whatever pid the request names.
    pub peer: Option<i32>,
    pub cwd: Option<String>,
    pub vocab: Vocab,
}

impl Ctx {
    pub fn new(d: &Daemon, req: &Request, peer: Option<i32>) -> RpcResult<Ctx> {
        let vocab = if req.method == "tool" { Vocab::Mcp } else { Vocab::Cli };
        Ok(Ctx {
            caller: resolve_caller(d, req),
            peer,
            cwd: req.caller.cwd.clone(),
            vocab,
        })
    }

    pub fn t(&self, key: &str) -> &'static str {
        self.vocab.term(key)
    }

    fn checked_id(&self) -> RpcResult<Option<&str>> {
        match self.caller.as_deref() {
            None | Some("") => Ok(None),
            Some(id) if id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => Ok(Some(id)),
            Some(id) => Err(RpcError::new(format!("invalid session id {}", go_quote(id)))),
        }
    }

    /// The calling session, required.
    pub fn require(&self, d: &Daemon) -> RpcResult<Session> {
        let id = self.checked_id()?.ok_or_else(|| RpcError::new(NO_CALLER))?;
        d.store()
            .session(id)?
            .ok_or_else(|| RpcError::new(format!("calling session {id} no longer exists")))
    }

    /// The calling session if there is one.
    pub fn optional(&self, d: &Daemon) -> RpcResult<Option<Session>> {
        match self.checked_id()? {
            None => Ok(None),
            Some(id) => d
                .store()
                .session(id)?
                .map(Some)
                .ok_or_else(|| RpcError::new(format!("calling session {id} no longer exists"))),
        }
    }

    /// The MCP gate: a well-formed caller id, whether or not its row exists.
    pub fn require_caller(&self, _d: &Daemon) -> RpcResult<()> {
        self.checked_id()?.map(|_| ()).ok_or_else(|| RpcError::new(NO_CALLER))
    }

    pub fn caller_id(&self) -> &str {
        self.caller.as_deref().unwrap_or("")
    }
}

/// Upstream's order: ancestry to a pane, then the conversation owner. When
/// the peer's ancestry was visible those two decide, so an inherited
/// `AGENT_MANAGER_SESSION_ID` outside a pane is not trusted; only then the
/// env and the pane named by `$TMUX_PANE`. No process is started.
fn resolve_caller(d: &Daemon, req: &Request) -> Option<String> {
    let c = &req.caller;
    let seen = c.pid.is_some_and(|p| p > 1);
    if let Some(pid) = c.pid.filter(|p| *p > 1) {
        let by_pid: HashMap<i32, String> = d.panes().into_iter().map(|(id, p)| (p.pid, id)).collect();
        for p in sysstat::ancestry(pid) {
            if let Some(id) = by_pid.get(&p) {
                return Some(id.clone());
            }
        }
    }
    if let Some(conv) = c.conversation.as_deref()
        && let Ok(Some(id)) = d.store().session_by_conversation(conv)
    {
        return Some(id);
    }
    if seen {
        return None;
    }
    if let Some(id) = c.session_id.clone() {
        return Some(id);
    }
    let (Some(tmux), Some(pane)) = (c.tmux.as_deref(), c.pane.as_deref()) else {
        return None;
    };
    let sock = tmux.split(',').next().unwrap_or("");
    let lines = d
        .tmux(&["display-message", "-p", "-t", pane, "#{socket_path}\t#{session_name}"])
        .ok()?;
    let (path, name) = lines.first()?.split_once('\t')?;
    if path != sock {
        return None;
    }
    name.strip_prefix("am_").map(str::to_string)
}

/// Go's %q for the plain strings these errors quote.
pub fn go_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn out(json: Value, text: impl Into<String>) -> RpcResult {
    Ok(json!({ "json": json, "text": text.into() }))
}

pub fn params<T: for<'de> Deserialize<'de>>(p: &Value) -> RpcResult<T> {
    let v = if p.is_null() { json!({}) } else { p.clone() };
    serde_json::from_value(v).map_err(|e| RpcError::new(format!("bad parameters: {e}")))
}

/// Random lowercase hex from the OS.
pub fn rand_hex(n: usize) -> String {
    use std::io::Read;
    let mut buf = vec![0u8; n.div_ceil(2)];
    if fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_err()
    {
        let t = now_ns().to_le_bytes();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = t[i % t.len()] ^ u8::try_from(i % 256).unwrap_or(0).wrapping_mul(31);
        }
    }
    let mut s: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    s.truncate(n);
    s
}

pub fn uuid_v4() -> String {
    let h = rand_hex(32);
    let v = u8::from_str_radix(&h[16..17], 16).unwrap_or(0);
    let variant = ["8", "9", "a", "b"][usize::from(v & 3)];
    format!(
        "{}-{}-4{}-{}{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        variant,
        &h[17..20],
        &h[20..32]
    )
}

pub fn proactive(d: &Daemon) -> bool {
    d.store().setting("coordination").ok().flatten().as_deref() == Some("proactive")
}

/// The daemon answering is the manager, so it is always awake.
pub fn manager_awake(_d: &Daemon) -> bool {
    true
}

// ---- session views ----

pub fn session_json(d: &Daemon, s: &Session, is_self: bool, panes: &HashMap<String, Pane>) -> Value {
    let pane = panes.get(&s.id);
    let mut v = json!({
        "id": s.id,
        "name": s.name,
        "tool": s.tool,
        "group": s.group,
        "directory": pane.map(|p| p.path.clone()).filter(|p| !p.is_empty()).unwrap_or_else(|| s.cwd.clone()),
        "status": s.status,
        "permission_pending": d.permission_pending(s),
        "running": pane.is_some(),
        "archived": s.archived,
    });
    let m = v.as_object_mut().expect("object literal");
    for (k, val) in [
        ("branch", &s.worktree_branch),
        ("environment", &s.environment),
        ("agent_session_id", &s.agent_session_id),
        ("spawned_by", &s.spawned_by),
    ] {
        if !val.is_empty() {
            m.insert(k.into(), json!(val));
        }
    }
    m.insert("self".into(), json!(is_self));
    v
}

/// Model, effort and, for tools with a yolo flag, the yolo in effect. CLI
/// views only: MCP list schemas are closed and their clients reject new fields.
pub fn add_launch_fields(v: &mut Value, s: &Session, defaults: Option<&BTreeMap<String, LaunchOptions>>) {
    let Some(m) = v.as_object_mut() else { return };
    for (k, val) in [("model", &s.model), ("effort", &s.effort)] {
        if !val.is_empty() {
            m.insert(k.into(), json!(val));
        }
    }
    if let Some(defaults) = defaults
        && let Some(tool) = launch::tool(&s.tool)
        && !launch::yolo_flag(&tool).is_empty()
        && let Ok(own) = own_options(s)
    {
        let enabled = own
            .yolo
            .or_else(|| defaults.get(&s.tool).and_then(|o| o.yolo))
            .unwrap_or(false);
        m.insert("yolo".into(), json!(enabled));
    }
}

pub fn view(d: &Daemon, s: &Session, is_self: bool) -> Value {
    session_json(d, s, is_self, &d.panes())
}

fn s_field<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

pub fn format_session(v: &Value) -> String {
    let group = match s_field(v, "group") {
        "" => "root",
        g => g,
    };
    let mut s = format!(
        "{} (id {}) running {} in {} at {}",
        s_field(v, "name"),
        s_field(v, "id"),
        s_field(v, "tool"),
        group,
        s_field(v, "directory")
    );
    for (k, label) in [
        ("branch", " on branch "),
        ("environment", " under environment "),
        ("agent_session_id", " on conversation "),
    ] {
        let val = s_field(v, k);
        if !val.is_empty() {
            s.push_str(label);
            s.push_str(val);
        }
    }
    let sp = s_field(v, "spawned_by");
    if !sp.is_empty() {
        s.push_str("; spawned by ");
        s.push_str(sp);
    }
    let w = s_field(v, "warning");
    if !w.is_empty() {
        s.push_str("\nwarning: ");
        s.push_str(w);
    }
    s
}

pub fn format_list(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no agent sessions".into();
    }
    rows.iter()
        .map(|v| {
            let mut l = format!(
                "- {}; status={}; running={}",
                format_session(v),
                s_field(v, "status"),
                v["running"].as_bool().unwrap_or(false)
            );
            if v["archived"].as_bool().unwrap_or(false) {
                l.push_str("; archived");
            }
            if v["self"].as_bool().unwrap_or(false) {
                l.push_str("; this session");
            }
            l
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The agent session a command targets.
pub fn agent(d: &Daemon, ctx: &Ctx, id: &str) -> RpcResult<Session> {
    let id = id.trim();
    if id.is_empty() {
        return Err(RpcError::new(format!(
            "session_id is empty; call {} to get one",
            ctx.t("list_sessions")
        )));
    }
    let s = d.store().session(id)?.ok_or_else(|| {
        RpcError::new(format!(
            "session {id} does not exist; call {} for current ids",
            ctx.t("list_sessions")
        ))
    })?;
    if s.is_terminal() {
        return Err(RpcError::new(format!(
            "session {id} is a terminal, not an agent; use the terminal tools for it"
        )));
    }
    Ok(s)
}

fn cockpit(s: &Session, command: &str) -> bool {
    let mut args = command.split_whitespace();
    s.is_terminal()
        && s.spawned_by.is_empty()
        && !s.archived
        && s.parent_id.is_empty()
        && s.group == "chief"
        && s.name == "cockpit"
        && args
            .next()
            .and_then(|bin| Path::new(bin).file_name())
            .is_some_and(|name| name == "zen-inbox")
        && args.next() == Some("watch")
        && args.next().is_none()
}

/// Only the socket peer counts: inherited session ids and conversation hints prove nothing.
pub fn user_terminal(d: &Daemon, peer: Option<i32>) -> RpcResult {
    verify_cockpit(d, peer)?;
    out(json!({"verified": true}), "verified user cockpit")
}

fn verify_cockpit(d: &Daemon, peer: Option<i32>) -> RpcResult<()> {
    let denied = || RpcError::new("not a verified user cockpit");
    let chain = sysstat::ancestry(peer.ok_or_else(denied)?);
    let watcher = *chain.get(1).ok_or_else(denied)?;
    let panes = d.panes();
    // The watcher or its parent shell holds the pane.
    let id = chain[1..chain.len().min(3)]
        .iter()
        .find_map(|pid| panes.iter().find(|(_, pane)| pane.pid == *pid).map(|(id, _)| id))
        .ok_or_else(denied)?;
    let row = d.store().require_session(id)?;
    if !ops_more::startup_terminals(&d.store())?
        .iter()
        .any(|t| t.group == row.group && t.name == row.name && t.command == "zen-inbox watch")
    {
        return Err(denied());
    }
    let out_ps = std::process::Command::new("/bin/ps")
        .args(["-ww", "-p", &watcher.to_string(), "-o", "command="])
        .output()
        .map_err(|_| denied())?;
    if !out_ps.status.success() || !cockpit(&row, &String::from_utf8_lossy(&out_ps.stdout)) {
        return Err(denied());
    }
    Ok(())
}

/// 1321.2: only the user changes YOLO, from a shell outside every managed
/// pane or from the verified cockpit. A process that leaves its pane's
/// ancestry and tty session on purpose (setsid) is not caught.
fn require_user(d: &Daemon, peer: Option<i32>) -> RpcResult<()> {
    let refused = || {
        RpcError::new(
            "only the user can change YOLO: run agent-manager switch from a plain shell outside Agent Manager, or from the zen-inbox cockpit; agent sessions cannot",
        )
    };
    let peer = peer.ok_or_else(refused)?;
    if outside_panes(d, peer) {
        return Ok(());
    }
    verify_cockpit(d, Some(peer)).map_err(|_| refused())
}

fn outside_panes(d: &Daemon, peer: i32) -> bool {
    let panes = d.panes();
    let managed = |pid: i32| pid > 1 && panes.values().any(|p| p.pid == pid);
    // SAFETY: getsid only reads the process table.
    let sid = unsafe { libc::getsid(peer) };
    !managed(sid) && !sysstat::ancestry(peer).into_iter().any(managed)
}

/// How long the shell can take to follow an agent that has just exited.
const SHELL_WAIT: Duration = Duration::from_secs(3);

/// Held across a relaunch so switch and revive never both start a pane, and
/// across an end so that neither starts one behind it.
pub(crate) fn relaunch_lock(d: &Daemon, id: &str) -> Arc<Mutex<()>> {
    Arc::clone(lock(&d.relaunching).entry(id.to_string()).or_default())
}

/// What a relaunch holds from its first look at the session to its end.
pub(crate) struct Relaunch<'a> {
    /// Keeps the main loop from reading the session as dead between panes.
    _spawning: MutexGuard<'a, ()>,
    _gate: MutexGuard<'a, ()>,
}

impl<'a> Relaunch<'a> {
    /// `gate` is the session's [`relaunch_lock`]. The spawn lock comes first:
    /// a spawn can hold it through a git fetch, and a kill, which takes only
    /// the gate, must not wait for that.
    pub(crate) fn begin(d: &'a Daemon, id: &str, gate: &'a Mutex<()>) -> RpcResult<Self> {
        let kills = || lock(&d.kills).get(id).copied();
        let before = kills();
        let held = Relaunch {
            _spawning: lock(&d.spawn_lock),
            _gate: lock(gate),
        };
        if kills() != before {
            return Err(RpcError::new(format!(
                "session {id} was killed while this waited to start it, so it was left dead"
            )));
        }
        Ok(held)
    }
}

#[test]
fn cockpit_requires_unowned_root_terminal_and_watcher() {
    let mut s = Session {
        name: "cockpit".into(),
        group: "chief".into(),
        kind: nanduti_core::store::KIND_TERMINAL.into(),
        ..Default::default()
    };
    assert!(cockpit(&s, "/home/user/bin/zen-inbox watch"));
    assert!(!cockpit(&s, "sh -c zen-inbox watch"));
    assert!(!cockpit(&s, "zen-inbox ask"));
    s.parent_id = "agent".into();
    assert!(!cockpit(&s, "zen-inbox watch"));
    s.parent_id.clear();
    s.spawned_by = "agent".into();
    assert!(!cockpit(&s, "zen-inbox watch"));
}

// ---- dispatch ----

pub fn cli(d: &Arc<Daemon>, ctx: &Ctx, method: &str, p: &Value) -> RpcResult {
    match method {
        "sessions" => sessions(d, ctx, p),
        "send" => send(d, ctx, p),
        "read" => read(d, ctx, p),
        "wait" => wait(d, ctx, p),
        "message-status" => message_status(d, ctx, p),
        "cancel-message" => cancel_message(d, ctx, p),
        "spawn" => spawn(d, ctx, p),
        "archive" => archive(d, ctx, p),
        "kill" => kill_cmd(d, ctx, p),
        "interrupt" => interrupt(d, ctx, p),
        "revive" => revive(d, ctx, p),
        "switch" => switch(d, ctx, p),
        "delete" => delete(d, ctx, p),
        "rename" => rename_self(d, ctx, p),
        "rename-session" => rename_session(d, ctx, p),
        "archive-self" => after_turn(d, ctx, p, "archive"),
        "kill-self" => after_turn(d, ctx, p, "kill"),
        "move" => move_session(d, ctx, p),
        "focus" => focus(d, ctx, p),
        "track-conversation" => track_conversation(d, p),
        "limits" => limits(),
        other => ops_more::cli(d, ctx, other, p),
    }
}

fn limits() -> RpcResult {
    out(
        json!({ "max_message_bytes": MAX_MESSAGE_BYTES, "max_sender_name_bytes": MAX_SENDER_NAME }),
        format!("message: {MAX_MESSAGE_BYTES} bytes\nsender name: {MAX_SENDER_NAME} bytes"),
    )
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ListArgs {
    all: bool,
    limit: Option<i64>,
    offset: i64,
}

fn sessions(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: ListArgs = params(p)?;
    let me = ctx.caller_id().to_string();
    let rows = {
        let st = d.reader();
        let mut rows = st.sessions(false)?;
        if a.all {
            rows.extend(st.archived_sessions(a.limit.unwrap_or(i64::MAX), a.offset)?);
        }
        rows
    };
    let panes = d.panes();
    let defaults = if ctx.vocab == Vocab::Cli {
        Some(ops_more::launch_defaults(&d.reader()).ok())
    } else {
        None
    };
    let list: Vec<Value> = rows
        .iter()
        .filter(|s| !s.is_terminal())
        .map(|s| {
            let mut v = session_json(d, s, s.id == me, &panes);
            if let Some(defaults) = &defaults {
                add_launch_fields(&mut v, s, defaults.as_ref());
                if s.sleeping {
                    v["sleeping"] = json!(true);
                }
            }
            v
        })
        .collect();
    let text = format_list(&list);
    out(Value::Array(list), text)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SendArgs {
    session_id: String,
    message: String,
    saved: String,
    from: Option<String>,
    /// An earlier message of the sender's to the same session.
    replaces: Option<i64>,
}

pub fn fingerprint(body: &str) -> String {
    use sha2::{Digest, Sha256};
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    Sha256::digest(collapsed.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn expand_saved(d: &Daemon, saved: &str, text: &str) -> RpcResult<String> {
    let text = text.trim();
    if saved.is_empty() {
        return Ok(text.to_string());
    }
    let preset = d
        .store()
        .preset(saved)
        .map_err(|e| RpcError::new(format!("reading saved prompts: {e}")))?
        .ok_or_else(|| RpcError::new(format!("saved prompt {} does not exist", go_quote(saved))))?;
    Ok(with_instructions(&preset, text))
}

pub fn with_instructions(instructions: &str, task: &str) -> String {
    match (instructions.is_empty(), task.is_empty()) {
        (true, _) => task.to_string(),
        (_, true) => instructions.to_string(),
        _ => format!("{instructions}\n\n{task}"),
    }
}

#[cfg(test)]
thread_local! {
    /// Runs once in this thread's next `send`, between its check and its insert.
    pub(crate) static BEFORE_QUEUING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

fn send(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: SendArgs = params(p)?;
    let body = expand_saved(d, &a.saved, &a.message)?;
    if body.is_empty() {
        return Err(RpcError::new("message is empty"));
    }
    if body.len() > MAX_MESSAGE_BYTES {
        return Err(RpcError::new(format!(
            "message is {} bytes, over the {MAX_MESSAGE_BYTES} byte limit; shorten it to the instruction and point the agent at a file or a task for the detail",
            body.len()
        )));
    }
    let (sender_id, sender_name) = match &a.from {
        Some(from) => {
            outside_sender(d, ctx, from)?;
            (String::new(), from.clone())
        }
        None => {
            let me = ctx.require(d)?;
            (me.id, me.name)
        }
    };
    let target = agent(d, ctx, &a.session_id)?;
    if target.id == sender_id {
        return Err(RpcError::new("a session cannot message itself"));
    }
    let replaced = match a.replaces {
        Some(old) => {
            let m = own_message(d, old, Some(&sender_id), a.from.as_deref())?;
            if m.session_id != target.id {
                return Err(RpcError::new(format!(
                    "message {old} was sent to session {}, not {}, so nothing was sent",
                    m.session_id, target.id
                )));
            }
            Some(m)
        }
        None => None,
    };
    deliverable(d, ctx, &target)?;
    let now = now_ns();
    let msg = InboxMessage {
        session_id: target.id.clone(),
        sender_id: sender_id.clone(),
        sender_name,
        fingerprint: fingerprint(&body),
        body,
        sent_at: now,
        ..Default::default()
    };
    #[cfg(test)]
    if let Some(f) = BEFORE_QUEUING.take() {
        f();
    }
    let (id, was, pos) = {
        let st = d.store();
        // An end since the check above has already returned what waited.
        let ended = match st.session(&target.id)? {
            Some(s) if !s.archived => d.mail_returned(&s).then_some("killed"),
            _ => Some("archived or deleted"),
        };
        if let Some(ended) = ended {
            return Err(RpcError::new(format!(
                "session {} was {ended} just now, so nothing was sent",
                target.id
            )));
        }
        let (id, was) = match &replaced {
            Some(old) => {
                let note = format!(
                    "This replaces message {}, sent {}, which you already have.",
                    old.id,
                    &rfc3339(old.sent_at)[11..16]
                );
                let (id, was) = st.replace_message(old.id, &msg, &note, DEFAULT_INBOX_LIMITS)?;
                (id, Some(was))
            }
            None => (st.enqueue(&msg, DEFAULT_INBOX_LIMITS)?, None),
        };
        if !sender_id.is_empty() {
            st.mark_read(&sender_id, &target.id, now)?;
        }
        (id, was, st.queued_count(&target.id)?)
    };
    d.kick(Kick::Deliver(target.id.clone()));
    d.changed(&target.id);
    let awake = manager_awake(d);
    let mut text = format!(
        "queued message {id} for session {} at position {pos}",
        a.session_id.trim()
    );
    if !awake {
        text.push_str("; Agent Manager is not running, so it waits until the user opens it");
    }
    let mut v = json!({ "message_id": id, "queue_position": pos, "manager_awake": awake });
    if let Some(was) = was {
        let old = was.id;
        text.push_str(&if was.typed() {
            format!("; message {old} was already typed in, so the new one opens by saying it replaces it")
        } else {
            format!("; it replaces message {old}, which will not be typed in")
        });
        v["replaces"] = json!(old);
        v["replaced_state"] = json!(was.status());
    }
    out(v, text)
}

/// `--from` is only for a caller with no session, under a usable name.
fn outside_sender(d: &Daemon, ctx: &Ctx, from: &str) -> RpcResult<()> {
    if let Some(me) = ctx.optional(d)? {
        return Err(RpcError::new(format!(
            "a sender name is for a caller with no session on this machine; this runs as session {}, which is the sender",
            me.id
        )));
    }
    match bad_sender_name(from) {
        Some(why) => Err(RpcError::new(why)),
        None => Ok(()),
    }
}

fn bad_sender_name(from: &str) -> Option<String> {
    if from.is_empty() {
        Some("sender name is empty".into())
    } else if from.len() > MAX_SENDER_NAME {
        Some(format!(
            "sender name is {} bytes, over the {MAX_SENDER_NAME} byte limit",
            from.len()
        ))
    } else if from.chars().any(char::is_control) {
        Some(format!("sender name {} holds a control character", go_quote(from)))
    } else {
        None
    }
}

/// An outside sender's name reaches only messages no session sent.
fn sent_by(m: &InboxMessage, me: Option<&str>, from: Option<&str>) -> bool {
    match from {
        Some(name) => m.sender_id.is_empty() && m.sender_name == name,
        None => me.is_some_and(|me| m.sender_id == me),
    }
}

#[test]
fn a_message_is_visible_to_its_sender_only() {
    let by_session = InboxMessage {
        sender_id: "a1".into(),
        sender_name: "zenha".into(),
        ..Default::default()
    };
    let outside = InboxMessage {
        sender_name: "zenha".into(),
        ..Default::default()
    };
    assert!(sent_by(&by_session, Some("a1"), None));
    assert!(!sent_by(&by_session, Some("b2"), None));
    assert!(sent_by(&outside, None, Some("zenha")));
    assert!(!sent_by(&outside, None, Some("zen-inbox")));
    assert!(!sent_by(&by_session, None, Some("zenha")));
    assert!(!sent_by(&outside, Some("a1"), None));
    assert!(!sent_by(&outside, None, None));
}

#[test]
fn sender_names_are_checked() {
    assert_eq!(bad_sender_name("zen-inbox"), None);
    assert!(bad_sender_name("").is_some());
    assert!(bad_sender_name(&"x".repeat(MAX_SENDER_NAME + 1)).is_some());
    assert!(bad_sender_name("a\nb").is_some());
}

/// Something can take a message: a pane with a live or still-launching agent.
pub(crate) fn reachable(running: bool, alive: bool, starting: bool) -> bool {
    running && (alive || starting)
}

#[test]
fn a_pane_whose_agent_exited_takes_no_mail() {
    assert!(!reachable(false, false, false));
    assert!(!reachable(false, false, true));
    assert!(!reachable(true, false, false));
    assert!(reachable(true, true, false));
    assert!(reachable(true, false, true));
}

/// How to bring back a session whose agent has exited. A revive types into
/// the pane, so it is no advice while anything runs there.
pub(crate) fn after_exit(d: &Daemon, ctx: &Ctx, id: &str) -> String {
    let pid = d.panes().get(id).map_or(0, |p| p.pid);
    match sleep::pane_use(pid) {
        Ok(PaneUse::Free | PaneUse::Launching) => format!("revive it with {}", ctx.t("revive")),
        _ => "another program may be running in its pane, so open it and look".to_string(),
    }
}

fn deliverable(d: &Daemon, ctx: &Ctx, s: &Session) -> RpcResult<()> {
    let (now, mut up) = d.up(&s.id)?;
    if !up {
        up = d
            .pane_now(&s.id)
            .map_err(|e| {
                RpcError::new(format!(
                    "nothing was sent: whether session {} is running is not known ({}); try again",
                    s.id, e.message
                ))
            })?
            .is_some();
    }
    if !up {
        return Err(RpcError::new(format!(
            "session {} is not running; revive it with {} first",
            s.id,
            ctx.t("revive")
        )));
    }
    d.save_launch(&now);
    if s.archived {
        return Err(RpcError::new(format!(
            "session {} is archived, so Agent Manager no longer polls it; restore it with {} first",
            s.id,
            ctx.t("restore")
        )));
    }
    if !now.sleeping && !reachable(true, d.agent_alive(&now), now.status == "starting") {
        return Err(RpcError::new(format!(
            "session {} is not running (its agent has exited); {} first",
            s.id,
            after_exit(d, ctx, &s.id)
        )));
    }
    if launch::tool(&s.tool).is_none() {
        return Err(RpcError::new(format!(
            "session {} gives Agent Manager no way to tell when it is ready to read a message: {} is not a CLI it supports",
            s.id,
            go_quote(&s.tool)
        )));
    }
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReadArgs {
    session_id: String,
    styled: bool,
}

pub fn screen(d: &Daemon, id: &str, styled: bool) -> RpcResult<Option<String>> {
    if !d.running(id) {
        return Ok(None);
    }
    let target = Daemon::target(id);
    let mut words = vec!["capture-pane", "-p", "-t", &target];
    if styled {
        words.insert(1, "-e");
    }
    Ok(Some(d.tmux(&words)?.join("\n")))
}

pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some('[') => {
                it.next();
                for c in it.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                it.next();
                while let Some(c) = it.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' && it.peek() == Some(&'\\') {
                        it.next();
                        break;
                    }
                }
            }
            Some(_) => {
                it.next();
            }
            None => {}
        }
    }
    out
}

fn read(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: ReadArgs = params(p)?;
    ctx.optional(d)?;
    let target = agent(d, ctx, &a.session_id)?;
    let raw = match screen(d, &target.id, a.styled)? {
        Some(s) => s,
        None => {
            let snap = d.store().snapshot(&target.id)?;
            if snap.is_empty() {
                return Err(RpcError::new(format!(
                    "session {} is not running and has no captured screen",
                    target.id
                )));
            }
            snap
        }
    };
    let text = if a.styled { raw } else { strip_ansi(&raw) };
    let text = text.trim_end_matches(['\r', '\n']).to_string();
    let v = view(d, &target, target.id == ctx.caller_id());
    let shown = if text.is_empty() {
        "session screen is empty".to_string()
    } else {
        text.clone()
    };
    out(json!({ "session": v, "output": text }), shown)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WaitArgs {
    session_id: String,
    until: Option<Vec<String>>,
    timeout: Option<String>,
    timeout_s: Option<i64>,
}

/// Go's `time.ParseDuration` for the units a person types.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s == "0" {
        return Some(Duration::ZERO);
    }
    let mut total = 0f64;
    let mut rest = s;
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let num: f64 = rest[..end].parse().ok()?;
        rest = &rest[end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let mult = match &rest[..unit_end] {
            "ns" => 1e-9,
            "us" | "µs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        total += num * mult;
        rest = &rest[unit_end..];
    }
    Duration::try_from_secs_f64(total).ok()
}

/// Go's `Duration.String()` for whole seconds.
pub fn go_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 {
        return "0s".into();
    }
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m}m{s}s")
    } else if m > 0 {
        format!("{m}m{s}s")
    } else {
        format!("{s}s")
    }
}

fn wait(d: &Arc<Daemon>, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: WaitArgs = params(p)?;
    let mut until: Vec<String> = Vec::new();
    for raw in a.until.unwrap_or_default() {
        for part in raw.split(',') {
            let s = part.trim().to_lowercase();
            if s.is_empty() {
                continue;
            }
            if !launch::STATUSES.contains(&s.as_str()) {
                return Err(RpcError::new(format!(
                    "unknown state {}; valid states are dead, errored, finished, idle, starting, waiting, working",
                    go_quote(&s)
                )));
            }
            if !until.contains(&s) {
                until.push(s);
            }
        }
    }
    if until.is_empty() {
        until = RESTING.iter().map(|s| s.to_string()).collect();
    }
    let timeout = match (a.timeout_s, a.timeout.as_deref()) {
        (Some(s), _) => {
            if !(0..=300).contains(&s) {
                return Err(RpcError::new(format!(
                    "timeout {} is outside 0 to 5m0s; wait again when this one returns",
                    go_duration(Duration::from_secs(s.unsigned_abs()))
                )));
            }
            Duration::from_secs(s.unsigned_abs())
        }
        (None, Some(t)) => {
            let dur = parse_duration(t).ok_or_else(|| {
                RpcError::new(format!(
                    "invalid value {} for flag -timeout: parse error; usage: agent-manager wait <session-id> [--until <state>] [--timeout <duration>] [--json]",
                    go_quote(t)
                ))
            })?;
            if t.trim_start().starts_with('-') || dur > WAIT_MAX {
                return Err(RpcError::new(format!(
                    "timeout {} is outside 0 to 5m0s; wait again when this one returns",
                    t.trim()
                )));
            }
            dur
        }
        (None, None) => WAIT_DEFAULT,
    };
    ctx.optional(d)?;
    let target = agent(d, ctx, &a.session_id)?;
    if target.id == ctx.caller_id() {
        return Err(RpcError::new(
            "a session cannot wait on itself; it is the one making this call",
        ));
    }
    if target.archived {
        return Err(RpcError::new(format!(
            "session {} is archived, so its status no longer advances; restore it with {} first",
            target.id,
            ctx.t("restore")
        )));
    }
    let events = crate::subscribe_internal(d);
    let start = Instant::now();
    let deadline = start + timeout;
    let me = ctx.caller_id().to_string();
    let (outcome, row) = loop {
        let (row, up) = d.up(&target.id)?;
        let state = if up { row.status.clone() } else { "dead".to_string() };
        if until.contains(&state) && !(up && awaits_delivery(d, &me, &row)) {
            break ("reached", Session { status: state, ..row });
        }
        if !up {
            break ("died", Session { status: state, ..row });
        }
        let now = Instant::now();
        if now >= deadline {
            break ("timed_out", Session { status: state, ..row });
        }
        let _ = events.recv_timeout((deadline - now).min(Duration::from_secs(2)));
    };
    let waited = go_duration(Duration::from_secs_f64(start.elapsed().as_secs_f64().round()));
    let awake = manager_awake(d);
    let v = view(d, &row, false);
    let mut text = format!("{} is {} after {waited}", format_session(&v), row.status);
    match outcome {
        "timed_out" => text = format!("timed out: {text}"),
        "died" => text = format!("the session died before reaching any awaited state: {text}"),
        _ => {}
    }
    if !awake {
        text.push_str("; Agent Manager is not running, so this status is the last one it recorded");
    }
    out(
        json!({ "session": v, "reached": outcome == "reached", "outcome": outcome, "waited": waited, "manager_awake": awake }),
        text,
    )
}

/// The caller still has a message on its way to `s`, so its rest is stale.
fn awaits_delivery(d: &Daemon, caller: &str, s: &Session) -> bool {
    if caller.is_empty() {
        return false;
    }
    d.store()
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_inbox WHERE session_id = ?1 AND sender_id = ?2 AND \
             ((delivered_at = 0) OR (delivered_at > ?3 AND dropped_at = 0 AND cancelled_at = 0)))",
            rusqlite::params![s.id, caller, s.last_status_at],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct StatusArgs {
    message_id: Value,
    from: Option<String>,
}

fn message_id(p: &Value) -> RpcResult<i64> {
    let a: StatusArgs = params(p)?;
    match &a.message_id {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .ok_or_else(|| {
        let shown = a
            .message_id
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| a.message_id.to_string());
        RpcError::new(format!(
            "message id {} is not a number; agent-manager send prints the id it queued",
            go_quote(&shown)
        ))
    })
}

fn own_message(d: &Daemon, id: i64, me: Option<&str>, from: Option<&str>) -> RpcResult<InboxMessage> {
    d.store().message(id)?.filter(|m| sent_by(m, me, from)).ok_or_else(|| {
        let who = from.map_or_else(|| "this session".to_string(), go_quote);
        RpcError::new(format!(
            "message {id} was not sent by {who}, or has aged out of the log"
        ))
    })
}

fn cancel_message(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let id = message_id(p)?;
    let caller = ctx.optional(d)?;
    // 1431.8: the desk cockpit is the user, though it runs in a terminal session.
    let user = match &caller {
        // verify_cockpit also passes a terminal an agent opened under that name.
        Some(s) => s.is_terminal() && s.created_by.is_empty() && verify_cockpit(d, ctx.peer).is_ok(),
        None => ctx.peer.is_some_and(|peer| outside_panes(d, peer)),
    };
    if caller.is_none() && !user {
        return Err(RpcError::new(format!(
            "message {id} was not sent by this session: this process was started from an Agent Manager pane, so it is not the user"
        )));
    }
    let me = caller.filter(|_| !user).map(|s| s.id);
    let find = || match &me {
        Some(me) => own_message(d, id, Some(me), None),
        // The user takes back anyone's.
        None => d
            .store()
            .message(id)?
            .ok_or_else(|| RpcError::new(format!("message {id} does not exist, or has aged out of the log"))),
    };
    let sid = find()?.session_id;
    if !d.store().cancel_message(id, me.as_deref(), now_ns())? {
        let m = find()?;
        if m.cancelled_at != 0 {
            return Err(RpcError::new(format!("message {id} is already cancelled")));
        }
        let state = if m.delivered_at == 0 {
            String::new()
        } else {
            format!(" or {}", m.status())
        };
        return Err(RpcError::new(format!(
            "message {id} is already being typed in{state}, so it cannot be cancelled"
        )));
    }
    d.changed(&sid);
    d.kick(Kick::Deliver(sid.clone()));
    out(
        json!({ "message_id": id, "session_id": sid, "taken_back": me.is_none() }),
        format!("cancelled message {id} to session {sid}; it will not be typed in"),
    )
}

/// No turn of the recipient's will be reported any more.
fn ended_since(d: &Daemon, m: &InboxMessage) -> RpcResult<bool> {
    let s = d.store().session(&m.session_id)?;
    Ok(s.is_none_or(|s| s.archived || s.status == "dead"))
}

fn message_status(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let id = message_id(p)?;
    let from = params::<StatusArgs>(p)?.from;
    let me = match &from {
        Some(from) => {
            outside_sender(d, ctx, from)?;
            None
        }
        None => Some(ctx.require(d)?.id),
    };
    let m = own_message(d, id, me.as_deref(), from.as_deref())?;
    let mut state = m.status().to_string();
    let mut reason = match state.as_str() {
        "cancelled" if delivery::bounced(&d.store(), &m)? => "it was returned to you, its sender, in a notice, because that session ended before reading it; it was never typed in".to_string(),
        "cancelled" if m.taken_back => "the user took it back before it was typed in, so that session never saw it".to_string(),
        "cancelled" => "it was withdrawn before it was typed in, so that session never saw it".to_string(),
        "unsubmitted" => "Agent Manager pasted it into the prompt and either last saw it still there unsent, saw the session come to rest without reporting a turn on it, as when a hook there turns a prompt away, or could not press Enter or finish typing it. It never types a message twice, and an Enter pressed in that session may still send it, so read that session's screen before sending it again".to_string(),
        "dropped" => "Agent Manager could not type it into the pane, and never retries a message; send it again".to_string(),
        "submitted" if ended_since(d, &m)? => "Agent Manager typed it into the prompt and pressed Enter, and that session ended, or was archived, before it reported a turn on it: it is not known whether it was read".to_string(),
        "submitted" => "Agent Manager typed it into the prompt and pressed Enter, and the session has not reported a turn on it yet. A hook there can still turn it away. It reads delivered once the session reports that turn, and unsubmitted if the session comes to rest without one".to_string(),
        _ => String::new(),
    };
    let mut position = None;
    if state == "queued" {
        let held = delivery::held_reason(d, &m.session_id, ctx);
        if !held.is_empty() {
            state = "held".into();
            reason = held;
        } else if d.store().paced(&m, now_ns(), DEFAULT_INBOX_LIMITS)? {
            let who = if from.is_some() { "sender" } else { "session" };
            reason = format!(
                "messages from this {who} were typed into session {} {} times in the last minute, so this one waits and is typed in once that rate allows",
                m.session_id, DEFAULT_INBOX_LIMITS.rate_cap
            );
        }
        position = Some(d.store().queue_position(&m)?);
    }
    if m.replaced_by != 0 {
        if !reason.is_empty() {
            reason.push_str("; ");
        }
        reason.push_str(&format!("message {} was sent to replace it", m.replaced_by));
    }
    let mut v = json!({ "message_id": m.id, "session_id": m.session_id, "body": m.body, "state": state });
    let mut text = format!("message {} to session {} is {state}", m.id, m.session_id);
    if let Some(pos) = position {
        text.push_str(&format!(" at position {pos}"));
        v["queue_position"] = json!(pos);
    }
    if state == "delivered" || state == "answered" {
        let at = rfc3339(m.delivered_at);
        text.push_str(&format!(" (delivered {at})"));
        v["delivered_at"] = json!(at);
    }
    if !reason.is_empty() {
        text.push_str(": ");
        text.push_str(&reason);
        v["reason"] = json!(reason);
    }
    out(v, text)
}

/// RFC 3339 in the local zone, seconds precision.
pub fn rfc3339(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let t: libc::time_t = secs;
    // SAFETY: tm is a zeroed out-struct; localtime_r is thread safe.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    let off = tm.tm_gmtoff;
    let sign = if off < 0 { '-' } else { '+' };
    let off = off.abs();
    let zone = if off == 0 {
        "Z".to_string()
    } else {
        format!("{sign}{:02}:{:02}", off / 3600, (off % 3600) / 60)
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{zone}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// `2006-01-02 15:04` in the local zone.
pub fn local_minute(ns: i64) -> String {
    let full = rfc3339(ns);
    format!("{} {}", &full[0..10], &full[11..16])
}

// ---- spawn ----

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct SpawnArgs {
    pub name: String,
    pub prompt: String,
    pub saved: String,
    pub tool: String,
    pub model: String,
    pub effort: String,
    pub profile: String,
    pub environment: Option<String>,
    pub group: Option<String>,
    pub directory: String,
    pub worktree: Option<bool>,
    pub resume: String,
    /// A session whose conversation the new one starts as a copy of.
    pub fork: String,
    /// Enables the selected agent CLI's unrestricted, approval-free mode.
    pub yolo: Option<bool>,
    /// Replaces the tool's default launch arguments for this session.
    pub args: Option<Vec<String>>,
    /// Replaces the tool's default launch env for this session.
    pub launch_env: Option<BTreeMap<String, String>>,
}

pub fn trim_group(g: &str) -> String {
    g.trim_matches(|c: char| c == '/' || c.is_whitespace()).to_string()
}

pub fn expand_dir(raw: &str, base: Option<&str>) -> RpcResult<PathBuf> {
    let mut p = if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(format!("{home}{}", &raw[1..]))
    } else {
        PathBuf::from(raw)
    };
    if p.is_relative() {
        let b = base
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        p = b.join(p);
    }
    let meta = fs::metadata(&p).map_err(|e| RpcError::new(format!("directory {}: {e}", p.display())))?;
    if !meta.is_dir() {
        return Err(RpcError::new(format!("{} is not a directory", p.display())));
    }
    Ok(p)
}

/// The nearest group on `path`'s chain where `f` is set.
pub fn inherit(st: &Store, group: &str, f: impl Fn(&nanduti_core::store::Group) -> String) -> RpcResult<String> {
    let mut g = group.to_string();
    while !g.is_empty() {
        if let Some(row) = st.group(&g)? {
            let v = f(&row);
            if !v.is_empty() {
                return Ok(v);
            }
        }
        g = g.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
    }
    Ok(String::new())
}

pub fn check_group(st: &Store, ctx: &Ctx, g: &str) -> RpcResult<()> {
    if g.is_empty() {
        return Ok(());
    }
    match st.group(g)? {
        None => Err(RpcError::new(format!(
            "group {} does not exist; call {} for the existing ones or {} to add it",
            go_quote(g),
            ctx.t("list_groups"),
            ctx.t("create_group")
        ))),
        Some(row) if row.archived => Err(RpcError::new(format!(
            "group {} is archived; restore it in Agent Manager first",
            go_quote(g)
        ))),
        Some(_) => Ok(()),
    }
}

pub fn check_env(st: &Store, name: &str) -> RpcResult<BTreeMap<String, String>> {
    if name.is_empty() {
        return Ok(BTreeMap::new());
    }
    if let Some(vars) = st.env_profile(name)? {
        return Ok(vars);
    }
    let names: Vec<String> = st.env_profiles()?.into_iter().map(|(n, _)| n).collect();
    if names.is_empty() {
        Err(RpcError::new(format!(
            "environment {} does not exist, and none is defined; create one with agent-manager env set",
            go_quote(name)
        )))
    } else {
        Err(RpcError::new(format!(
            "environment {} does not exist; defined are {}",
            go_quote(name),
            names.join(", ")
        )))
    }
}

pub fn pane_size(d: &Daemon) -> Option<(String, String)> {
    let v = d.store().setting("pane_size").ok().flatten()?;
    let (w, h) = v.split_once('x')?;
    let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
    (w > 0 && h > 0).then(|| (w.to_string(), h.to_string()))
}

fn spawn(d: &Arc<Daemon>, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: SpawnArgs = params(p)?;
    let caller = ctx.optional(d)?;
    let caller_agent = caller.as_ref().filter(|c| !c.is_terminal());
    let (group, explicit_group) = match &a.group {
        Some(g) => (trim_group(g), true),
        None => (caller.as_ref().map(|c| c.group.clone()).unwrap_or_default(), false),
    };
    let tool_name = if !a.tool.is_empty() {
        a.tool.clone()
    } else if let Some(c) = caller_agent {
        c.tool.clone()
    } else {
        let from_group = inherit(&d.store(), &group, |g| g.tool.clone())?;
        if !from_group.is_empty() {
            from_group
        } else {
            default_tool(d)?
        }
    };
    let tool = launch::tool(&tool_name).ok_or_else(|| {
        RpcError::new(format!(
            "tool {} is not configured; configured tools are {}",
            go_quote(&tool_name),
            AGENT_TOOLS.join(", ")
        ))
    })?;
    if tool.command.is_empty() {
        return Err(RpcError::new(format!(
            "tool {} opens a shell, not an agent; use {} for that",
            go_quote(&tool_name),
            ctx.t("create_terminal")
        )));
    }
    let own = LaunchOptions {
        yolo: a.yolo,
        args: a.args.clone(),
        env: a.launch_env.clone(),
    };
    own.check(&tool).map_err(RpcError::new)?;
    let own = if own.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&own).map_err(|e| RpcError::new(e.to_string()))?
    };
    let _spawning = lock(&d.spawn_lock);
    let (dir, env_name, env_vars, preset_prompt, want_worktree, base) = {
        let st = d.store();
        check_group(&st, ctx, &group)?;
        let dir = if !a.directory.is_empty() {
            expand_dir(&a.directory, ctx.cwd.as_deref())?
        } else {
            let from_group = if explicit_group {
                inherit(&st, &group, |g| g.path.clone())?
            } else {
                String::new()
            };
            if !from_group.is_empty() {
                expand_dir(&from_group, None)?
            } else if let Some(c) = &caller {
                let pane_cwd = d.panes().get(&c.id).map(|p| p.path.clone()).unwrap_or_default();
                let cwd = if pane_cwd.is_empty() {
                    ctx.cwd.clone().unwrap_or_else(|| c.cwd.clone())
                } else {
                    pane_cwd
                };
                PathBuf::from(cwd)
            } else {
                PathBuf::from(ctx.cwd.clone().unwrap_or_else(|| ".".into()))
            }
        };
        let env_name = match &a.environment {
            Some(e) => e.trim().to_string(),
            None => {
                let g = inherit(&st, &group, |g| g.environment.clone())?;
                if g.is_empty() {
                    caller.as_ref().map(|c| c.environment.clone()).unwrap_or_default()
                } else {
                    g
                }
            }
        };
        let env_vars = check_env(&st, &env_name)?;
        drop(st);
        let prompt = expand_saved(d, &a.saved, &a.prompt)?;
        let st = d.store();
        let want = match a.worktree {
            Some(w) => w,
            None => match inherit(&st, &group, |g| g.worktree.clone())?.as_str() {
                "on" => true,
                "off" => false,
                _ => st.setting("worktree_default")?.as_deref() == Some("on"),
            },
        };
        let base = inherit(&st, &group, |g| g.base.clone())?;
        (dir, env_name, env_vars, prompt, want, base)
    };
    let id = new_id(d)?;
    let named = !a.name.trim().is_empty();
    let name = if named {
        a.name.trim().to_string()
    } else {
        format!("{}-{}", tool.name, &id[..4])
    };
    if named && !d.store().live_named(&name, &group)?.is_empty() {
        let other = d.store().live_named(&name, &group)?.remove(0);
        return Err(RpcError::new(format!(
            "a session named {} already runs in {} (id {other}); message it with {} or pick another name",
            go_quote(&name),
            if group.is_empty() { "the root group" } else { &group },
            ctx.t("send")
        )));
    }
    let mut warning = String::new();
    let mut cwd = dir.clone();
    let (mut wt_repo, mut wt_branch) = (String::new(), String::new());
    let mut setup = String::new();
    if want_worktree {
        match git::repo_root(&dir) {
            Ok(root) => {
                let wt_config = ops_more::worktree_config(&d.store(), &root)?;
                let fetch = d.store().setting("worktree_fetch")?.as_deref() != Some("off");
                let (base, base_warning) = git::spawn_base(&root, &base, fetch);
                warning = base_warning.unwrap_or_default();
                let wt_name = if git::sanitize_name(&name).is_empty() {
                    &id
                } else {
                    &name
                };
                let (path, branch) = git::add_worktree(&root, wt_name, &base).map_err(|e| {
                    RpcError::new(format!(
                        "{} cannot host a worktree: {e:#}; pass worktree false to spawn there anyway",
                        dir.display()
                    ))
                })?;
                if let Some(c) = &wt_config {
                    for w in git::copy_ignored(&root, &path, &c.copy) {
                        if !warning.is_empty() {
                            warning.push_str("; ");
                        }
                        warning.push_str(&w);
                    }
                    setup = c.setup.clone();
                }
                cwd = path;
                wt_repo = root.to_string_lossy().into_owned();
                wt_branch = branch;
            }
            Err(e) if a.worktree == Some(true) => {
                return Err(RpcError::new(format!(
                    "{} cannot host a worktree: {e:#}; pass worktree false to spawn there anyway",
                    dir.display()
                )));
            }
            Err(_) => {
                warning = format!(
                    "{} is not inside a git repository, so this session works there without a worktree",
                    dir.display()
                )
            }
        }
    }
    let mut own = own;
    let fork_from = if a.fork.is_empty() {
        String::new()
    } else {
        let src = d.store().require_session(&a.fork)?;
        if src.agent_session_id.is_empty() {
            return Err(RpcError::new(format!(
                "session {} has no conversation to fork yet",
                src.id
            )));
        }
        if own.is_empty() && src.tool == tool.name {
            own = src.launch_options;
        }
        src.agent_session_id
    };
    let conversation = if a.resume.is_empty() {
        uuid_v4()
    } else {
        a.resume.clone()
    };
    let now = now_ns();
    let row = Session {
        id: id.clone(),
        name,
        tool: tool.name.to_string(),
        cwd: cwd.to_string_lossy().into_owned(),
        group,
        status: "starting".into(),
        created_at: now,
        agent_session_id: conversation.clone(),
        worktree_repo: wt_repo.clone(),
        worktree_branch: wt_branch,
        launch_prompt: preset_prompt.clone(),
        tmux_socket: d.socket_name().to_string(),
        model: a.model.clone(),
        effort: a.effort.clone(),
        environment: env_name,
        spawned_by: caller_agent.map(|c| c.id.clone()).unwrap_or_default(),
        launch_options: own,
        ..Default::default()
    };
    d.store().insert_session(&row)?;
    let plan = Plan {
        fork_from,
        id: id.clone(),
        tool,
        prompt: launch::compose_prompt(named, &preset_prompt),
        conversation,
        resume: !a.resume.is_empty(),
        model: a.model,
        effort: a.effort,
        launch: now,
    };
    let run = (!setup.is_empty()).then_some(setup.as_str());
    if run.is_some() && !a.resume.is_empty() {
        let _ = fs::write(d.files().resume_file(&id), "");
    }
    if let Err(e) = start_pane_with_setup(d, &row, &plan, &env_vars, false, run) {
        let _ = d.store().delete_session(&id);
        let _ = fs::remove_file(d.files().setup_file(&id));
        if !wt_repo.is_empty() {
            let _ = git::remove_worktree_if_clean(Path::new(&wt_repo), &cwd, &row.worktree_branch);
        }
        return Err(e);
    }
    {
        let st = d.store();
        st.set_int(&id, SessionIntColumn::AgentLaunchedAt, now)?;
        st.conn.execute(
            "INSERT OR IGNORE INTO conversation_owners (conversation_id, session_id) VALUES (?1, ?2)",
            rusqlite::params![row.agent_session_id, id],
        )?;
    }
    let _ = d.refresh_panes();
    let fresh = d.store().require_session(&id)?;
    let mut v = view(d, &fresh, false);
    v["running"] = json!(true);
    if !warning.is_empty() {
        v["warning"] = json!(warning);
    }
    d.emit(json!({ "event": "sessions" }));
    let text = format!("created {}", format_session(&v));
    out(v, text)
}

pub fn default_tool(d: &Daemon) -> RpcResult<String> {
    let st = d.store();
    let hidden: Vec<String> = st
        .setting("hidden_tools")?
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(t) = st
        .setting("default_tool")?
        .filter(|t| !t.is_empty() && !hidden.contains(t))
    {
        return Ok(t);
    }
    AGENT_TOOLS
        .iter()
        .find(|t| !hidden.iter().any(|h| h == *t))
        .map(|t| t.to_string())
        .ok_or_else(|| {
            RpcError::new(format!(
                "every agent CLI is turned off for new sessions in settings; name one with agent-manager spawn --tool (configured tools are {})",
                AGENT_TOOLS.join(", ")
            ))
        })
}

pub fn new_id(d: &Daemon) -> RpcResult<String> {
    for _ in 0..16 {
        let id = rand_hex(8);
        if d.store().session(&id)?.is_none() {
            return Ok(id);
        }
    }
    Err(RpcError::new("could not mint a free session id"))
}

fn own_options(s: &Session) -> RpcResult<LaunchOptions> {
    if s.launch_options.is_empty() {
        Ok(LaunchOptions::default())
    } else {
        serde_json::from_str(&s.launch_options)
            .map_err(|e| RpcError::new(format!("session {} has unreadable launch options: {e}", s.id)))
    }
}

/// The arguments and env a session's agent launches with: its own options over its tool's defaults.
pub fn session_launch_options(d: &Daemon, s: &Session) -> RpcResult<(Vec<String>, BTreeMap<String, String>, bool)> {
    let own = own_options(s)?;
    let defaults = crate::ops_more::launch_defaults(&d.store())?
        .remove(&s.tool)
        .unwrap_or_default();
    Ok(own.over(&defaults))
}

/// The pane env for a launch.
fn launch_env(
    d: &Daemon,
    s: &Session,
    plan_launch: i64,
    profile: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = profile.clone();
    // A tmux server nanduti did not start (agent-manager's, adopted) gives
    // its panes no NANDUTI_*, and the agent's MCP server and hooks need them.
    env.insert("NANDUTI_HOME".into(), d.paths.home.to_string_lossy().into_owned());
    env.insert("NANDUTI_TMUX_SOCKET".into(), d.paths.socket_name.clone());
    if let Some(dir) = std::env::var_os("TMUX_TMPDIR").filter(|v| !v.is_empty()) {
        env.insert("TMUX_TMPDIR".into(), dir.to_string_lossy().into_owned());
    }
    env.insert("AGENT_MANAGER_SESSION_ID".into(), s.id.clone());
    env.insert("AGENT_MANAGER_LAUNCH".into(), plan_launch.to_string());
    if launch::tool(&s.tool).is_some_and(|t| t.hooks) {
        env.insert(
            "AGENT_MANAGER_STATUS_FILE".into(),
            d.files().status_file(&s.id).to_string_lossy().into_owned(),
        );
    }
    env
}

/// Write the launch script and open (or reuse) the pane.
pub fn start_pane(
    d: &Daemon,
    s: &Session,
    plan: &Plan,
    profile: &BTreeMap<String, String>,
    in_existing: bool,
) -> RpcResult<()> {
    start_pane_with_setup(d, s, plan, profile, in_existing, None)
}

/// [`start_pane`] that runs `setup` in the pane first. Without one, an
/// unfinished setup's marker is dropped: the agent starts regardless.
pub fn start_pane_with_setup(
    d: &Daemon,
    s: &Session,
    plan: &Plan,
    profile: &BTreeMap<String, String>,
    in_existing: bool,
    setup: Option<&str>,
) -> RpcResult<()> {
    let files = d.files();
    let marker = files.setup_file(&s.id);
    if setup.is_some() {
        fs::write(&marker, "running\n").map_err(|e| RpcError::new(format!("cannot write setup marker: {e}")))?;
        let _ = fs::remove_file(files.status_file(&s.id));
    } else if matches!(
        launch::setup_state(&marker),
        Some(launch::SetupState::Running(_) | launch::SetupState::Failed)
    ) {
        let _ = fs::remove_file(&marker);
    }
    let mut command = launch::agent_command(&files, plan)?;
    let (args, tool_env, yolo) = if command.is_empty() {
        Default::default()
    } else {
        session_launch_options(d, s)?
    };
    for a in &args {
        command.push(' ');
        command.push_str(&launch::sh_quote(a));
    }
    if yolo {
        let flag = launch::yolo_flag(&plan.tool);
        if !flag.is_empty() {
            command.push(' ');
            command.push_str(flag);
        }
    }
    let mut profile = profile.clone();
    profile.extend(tool_env);
    let wrapped = if command.is_empty() {
        String::new()
    } else {
        let priority = d.store().setting("agent_priority")?.unwrap_or_default();
        launch::wrap_agent(&files, &s.id, plan.launch, &priority, &command)
    };
    // The last run's agent record stays: the new agent writes over it, and until
    // then its launch says that it is an old one.
    let env = launch_env(d, s, plan.launch, &profile);
    let status_file = files.status_file(&s.id);
    let run = setup.map(|command| launch::SetupRun {
        command,
        marker: &marker,
        status_file: &status_file,
    });
    let body = launch::script_with_setup(&env, run.as_ref(), &wrapped);
    let tmp = d.paths.home.join("tmp");
    if in_existing {
        let path = launch::write_script(&tmp, &format!("am-relaunch-{}-{}.sh", s.id, rand_hex(6)), &body)?;
        let line = format!("exec sh {}", launch::sh_quote(&path.to_string_lossy()));
        d.tmux(&["send-keys", "-t", &Daemon::target(&s.id), "-l", "--", &line])?;
        d.tmux(&["send-keys", "-t", &Daemon::target(&s.id), "Enter"])?;
        return Ok(());
    }
    let path = launch::write_script(&tmp, &format!("am-launch-{}.sh", s.id), &body)?;
    let name = nanduti_core::tmux::session_name(&s.id);
    let cmd = format!("exec sh {}", launch::sh_quote(&path.to_string_lossy()));
    let mut words: Vec<&str> = vec!["new-session", "-d", "-s", &name, "-c", &s.cwd];
    let size = pane_size(d);
    if let Some((w, h)) = &size {
        words.extend(["-x", w, "-y", h]);
    }
    words.push(&cmd);
    if let Err(e) = d.tmux(&words) {
        // An answer that was lost or late: the pane may have opened all the same.
        let open = d.pane_now(&s.id);
        if e.message.contains("duplicate session") {
            let _ = fs::remove_file(&path);
            crate::log(format_args!(
                "nothing was started for {}: tmux already has its session, which the pane list had lost",
                s.id
            ));
            return Err(RpcError::new(format!(
                "session {} is still running: its pane was open all along, so nothing was started",
                s.id
            )));
        }
        if !matches!(open, Ok(Some(_))) {
            // A pane that did open still has to read the script.
            if open.is_ok() {
                let _ = fs::remove_file(&path);
            }
            return Err(e);
        }
        crate::log(format_args!("{} started, though tmux said: {}", s.id, e.message));
    }
    let label = if s.group.is_empty() {
        s.name.clone()
    } else {
        format!("{} · {}", s.group, s.name)
    };
    let label: String = label
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('#', "##");
    let _ = d.tmux(&["set-option", "-t", &name, "status-left-length", "80"]);
    let _ = d.tmux(&["set-option", "-t", &name, "status-left", &format!(" {label} ")]);
    Ok(())
}

// ---- lifecycle ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct IdArgs {
    session_id: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ArchiveArgs {
    session_id: String,
    archived: Option<bool>,
    restore: bool,
    force: bool,
}

pub fn capture_snapshot(d: &Daemon, id: &str) {
    if let Ok(Some(text)) = screen(d, id, true) {
        let _ = d.store().set_field(id, SessionColumn::Snapshot, &text);
    }
}

fn archive(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: ArchiveArgs = params(p)?;
    let archived = a.archived.unwrap_or(!a.restore);
    ctx.optional(d)?;
    let target = agent(d, ctx, &a.session_id)?;
    if archived && target.id == ctx.caller_id() {
        return Err(RpcError::new(format!(
            "a session archives itself with {}, which waits for this turn to end",
            ctx.t("archive_self")
        )));
    }
    if archived && !target.archived && !a.force {
        let owed = d.store().unreported(&target.id)?;
        if let Some(u) = owed {
            return Err(RpcError::new(format!(
                "session {} was not archived: it has sent nothing to {} (session {}), which started it, since it was last given work. Read it with {}, then archive it with {} if nothing in it is still needed. {}",
                target.id,
                go_quote(&u.parent_name),
                u.parent_id,
                ctx.t("read"),
                ctx.t("archive_force"),
                delivery::quoted_last_words(d, &target)
            )));
        }
    }
    set_archived(d, &target, archived)?;
    let row = d.store().require_session(&target.id)?;
    let v = view(d, &row, false);
    let verb = if archived { "archived" } else { "restored" };
    let text = format!("{verb} {}", format_session(&v));
    out(v, text)
}

pub fn set_archived(d: &Daemon, s: &Session, archived: bool) -> RpcResult<()> {
    if archived {
        stop_setup(d, &s.id);
    }
    if archived && d.running(&s.id) {
        capture_snapshot(d, &s.id);
    }
    let st = d.store();
    let tx = st.conn.unchecked_transaction()?;
    st.set_archived(&s.id, archived)?;
    st.conn.execute(
        "UPDATE sessions SET archived = ?2 WHERE parent_id = ?1",
        rusqlite::params![s.id, i64::from(archived)],
    )?;
    if archived {
        // Cleared once the mail is returned; a start after a crash finds it.
        st.conn.execute(
            "UPDATE sessions SET after_turn = ?2 WHERE id = ?1 OR parent_id = ?1",
            [&s.id, RETURNING_MAIL],
        )?;
    }
    tx.commit()?;
    if !archived {
        let mut g = s.group.clone();
        while !g.is_empty() {
            st.set_group_archived(&g, false)?;
            g = g.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
        }
    }
    drop(st);
    d.changed(&s.id);
    if archived {
        let rows = d.store().sessions(true)?;
        for c in rows.iter().filter(|c| c.id == s.id || c.parent_id == s.id) {
            delivery::bounce_ended(d, c, "archived");
        }
    }
    if !archived {
        let row = d.store().require_session(&s.id)?;
        d.reconcile(&row);
    }
    Ok(())
}

/// Stop a setup still running for the session, with its child processes,
/// whether or not its pane is still there.
pub fn stop_setup(d: &Daemon, id: &str) {
    launch::stop_recorded_setup(&d.files().setup_file(id), d.running(id), Duration::from_secs(3));
}

/// [`kill_session`] once a relaunch under way is through.
pub fn kill_after_relaunch(d: &Daemon, s: &Session) -> RpcResult<()> {
    *lock(&d.kills).entry(s.id.clone()).or_default() += 1;
    let gate = relaunch_lock(d, &s.id);
    let _gate = lock(&gate);
    kill_session(d, s)
}

/// The caller holds the relaunch lock.
pub fn kill_session(d: &Daemon, s: &Session) -> RpcResult<()> {
    let gone = matches!(d.pane_now(&s.id), Ok(None));
    stop_setup(d, &s.id);
    if !gone {
        capture_snapshot(d, &s.id);
        let _ = d.tmux(&["kill-session", "-t", &nanduti_core::tmux::session_name(&s.id)]);
    }
    let _ = fs::remove_file(d.files().status_file(&s.id));
    lock(&d.panes).remove(&s.id);
    d.set_status(&s.id, "dead");
    d.changed(&s.id);
    Ok(())
}

fn kill_cmd(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: IdArgs = params(p)?;
    ctx.optional(d)?;
    let target = agent(d, ctx, &a.session_id)?;
    if target.id == ctx.caller_id() {
        return Err(RpcError::new(format!(
            "a session kills itself with {}, which waits for this turn to end",
            ctx.t("kill_self")
        )));
    }
    kill_after_relaunch(d, &target)?;
    let row = d.store().require_session(&target.id)?;
    let mut v = view(d, &row, false);
    v["running"] = json!(false);
    v["status"] = json!("dead");
    let text = format!("killed {}", format_session(&v));
    out(v, text)
}

fn interrupt(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: IdArgs = params(p)?;
    ctx.optional(d)?;
    let target = agent(d, ctx, &a.session_id)?;
    if target.id == ctx.caller_id() {
        return Err(RpcError::new("a session cannot interrupt itself"));
    }
    delivery::interrupt(d, &target.id)?;
    d.changed(&target.id);
    out(
        json!({ "session_id": target.id, "interrupted": true }),
        format!(
            "interrupted session {}; its prompt may hold restored text, so read it if a queued message stays held",
            target.id
        ),
    )
}

pub fn revive_session(d: &Daemon, s: &Session) -> RpcResult<()> {
    // Refused at once, not after someone else's spawn.
    if !s.archived {
        free_pane(d, s)?;
    }
    let gate = relaunch_lock(d, &s.id);
    let held = Relaunch::begin(d, &s.id, &gate)?;
    // It may have been archived while this waited.
    let now = d.store().require_session(&s.id)?;
    if now.agent_launched_at != s.agent_launched_at {
        return Err(RpcError::new(format!(
            "session {} was relaunched while this revive waited; read it again",
            s.name
        )));
    }
    revive_locked(d, &now, &held)
}

/// A session whose agent never started because its setup did not pass.
pub struct Unstarted {
    /// The repo's setup command now, if it still has one.
    pub setup: Option<String>,
    /// The original spawn resumed a conversation.
    pub resume: bool,
}

pub fn unstarted(d: &Daemon, s: &Session) -> RpcResult<Option<Unstarted>> {
    let files = d.files();
    if !matches!(
        launch::setup_state(&files.setup_file(&s.id)),
        Some(launch::SetupState::Running(_) | launch::SetupState::Failed)
    ) {
        return Ok(None);
    }
    let setup = if s.worktree_repo.is_empty() {
        None
    } else {
        ops_more::worktree_config(&d.store(), Path::new(&s.worktree_repo))?
            .map(|c| c.setup)
            .filter(|c| !c.is_empty())
    };
    Ok(Some(Unstarted {
        setup,
        resume: files.resume_file(&s.id).exists(),
    }))
}

/// The prompt a session was spawned with, as the agent command line takes it.
fn original_prompt(s: &Session) -> String {
    let named = s.name != format!("{}-{}", s.tool, &s.id[..4.min(s.id.len())]);
    launch::compose_prompt(named, &s.launch_prompt)
}

/// Files that a launch replaces before it is known to start, as they were.
struct Replaced(Vec<(PathBuf, Vec<u8>)>);

impl Replaced {
    fn by_launch(d: &Daemon, id: &str) -> Replaced {
        let f = d.files();
        let read = |p: PathBuf| fs::read(&p).ok().map(|text| (p, text));
        Replaced(
            [f.status_file(id), f.settings_file(id), f.setup_file(id)]
                .into_iter()
                .filter_map(read)
                .collect(),
        )
    }

    fn put_back(&self, d: &Daemon, id: &str) {
        let status = d.files().status_file(id);
        // The hook reader would take a dead session's last status for a new one.
        let dead = !matches!(d.store().session(id), Ok(Some(s)) if s.status != "dead");
        for (path, text) in &self.0 {
            // A hook of the agent that still runs may have written a newer status.
            if *path != status || !(dead || path.exists()) {
                let _ = fs::write(path, text);
            }
        }
    }
}

/// Mark the session starting and open its pane. What starts nothing leaves the
/// session as it was.
fn relaunch_pane(
    d: &Daemon,
    s: &Session,
    plan: &Plan,
    profile: &BTreeMap<String, String>,
    in_existing: bool,
    setup: Option<&str>,
    _held: &Relaunch,
) -> RpcResult<()> {
    let mut profile = profile.clone();
    if s.sleeping && plan.tool.name == "claude" {
        lock(&d.woken).insert(s.id.clone());
        // Past both, Claude can ask whether to resume from a summary instead.
        for limit in [
            "CLAUDE_CODE_RESUME_THRESHOLD_MINUTES",
            "CLAUDE_CODE_RESUME_TOKEN_THRESHOLD",
        ] {
            profile.entry(limit.into()).or_insert_with(|| "999999999".into());
        }
    }
    let replaced = Replaced::by_launch(d, &s.id);
    lock(&d.launches).insert(s.id.clone(), plan.launch);
    let mark = || -> RpcResult<()> {
        let st = d.store();
        st.set_status(&s.id, "starting")?;
        st.set_int(&s.id, SessionIntColumn::Acked, 0)?;
        Ok(())
    };
    if let Err(e) = mark().and_then(|()| start_pane_with_setup(d, s, plan, &profile, in_existing, setup)) {
        crate::log(format_args!("a relaunch of {} failed: {}", s.id, e.message));
        lock(&d.launches).remove(&s.id);
        if s.status != "dead" && matches!(d.pane_now(&s.id), Ok(None)) {
            d.set_status(&s.id, "dead");
        } else {
            d.store().undo_starting(s)?;
        }
        replaced.put_back(d, &s.id);
        d.changed(&s.id);
        return Err(e);
    }
    {
        let st = d.store();
        st.set_int(&s.id, SessionIntColumn::AgentLaunchedAt, plan.launch)?;
        st.set_field(&s.id, SessionColumn::TmuxSocket, d.socket_name())?;
    }
    let _ = d.refresh_panes();
    Ok(())
}

/// Refuses to relaunch into an open pane unless its shell waits for a command:
/// a relaunch types there. True when there is such a pane.
fn free_pane(d: &Daemon, s: &Session) -> RpcResult<bool> {
    let pane = d.pane_now(&s.id).map_err(|e| {
        RpcError::new(format!(
            "session {} was left as it is: whether it is running is not known ({}); try again",
            s.id, e.message
        ))
    })?;
    let Some(pane) = pane else { return Ok(false) };
    let still = || {
        Err(RpcError::new(format!(
            "session {} is still running; revive brings back an agent that exited",
            s.id
        )))
    };
    let setup = launch::setup_state(&d.files().setup_file(&s.id));
    let failed = setup == Some(launch::SetupState::Failed);
    let state = d.agent_state(s);
    if !failed && (state == AgentState::Alive || matches!(setup, Some(launch::SetupState::Running(_)))) {
        return still();
    }
    let start = Instant::now();
    loop {
        match sleep::pane_use(pane.pid)? {
            PaneUse::Free => return Ok(true),
            PaneUse::Agent | PaneUse::Behind => return still(),
            // The shell may still be on its way.
            _ if start.elapsed() < SHELL_WAIT => std::thread::sleep(Duration::from_millis(50)),
            _ if failed || state == AgentState::Exited => {
                return Err(RpcError::new(format!(
                    "session {} was left as it is: another program runs in its pane, and a revive would type into it; close that program first",
                    s.id
                )));
            }
            _ => return still(),
        }
    }
}

pub(crate) fn revive_locked(d: &Daemon, s: &Session, held: &Relaunch) -> RpcResult<()> {
    if s.archived {
        return Err(RpcError::new(format!(
            "session {} is archived; restore it before reviving",
            s.name
        )));
    }
    let tool =
        launch::tool(&s.tool).ok_or_else(|| RpcError::new(format!("tool {} is no longer configured", s.tool)))?;
    if tool.command.is_empty() {
        return Err(RpcError::new(format!(
            "{} is a shell; its pane is already open",
            s.name
        )));
    }
    if !Path::new(&s.cwd).is_dir() {
        return Err(RpcError::new(format!("working directory no longer exists: {}", s.cwd)));
    }
    let running = free_pane(d, s)?;
    let profile = check_env(&d.store(), &s.environment)?;
    let now = now_ns();
    // The agent never started if its setup did not pass: run it again.
    let unstarted = unstarted(d, s)?;
    if unstarted.is_some() {
        stop_setup(d, &s.id);
    }
    let setup = unstarted.as_ref().and_then(|u| u.setup.clone());
    let plan = Plan {
        fork_from: String::new(),
        id: s.id.clone(),
        tool,
        prompt: if unstarted.is_some() {
            original_prompt(s)
        } else {
            String::new()
        },
        conversation: s.agent_session_id.clone(),
        resume: !s.agent_session_id.is_empty() && unstarted.as_ref().is_none_or(|u| u.resume),
        model: s.model.clone(),
        effort: s.effort.clone(),
        launch: now,
    };
    let plan = if plan.conversation.is_empty() {
        Plan {
            prompt: String::new(),
            ..plan
        }
    } else {
        plan
    };
    relaunch_pane(d, s, &plan, &profile, running, setup.as_deref(), held)?;
    d.changed(&s.id);
    Ok(())
}

fn revive(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: IdArgs = params(p)?;
    ctx.optional(d)?;
    let target = agent(d, ctx, &a.session_id)?;
    if target.sleeping {
        delivery::wake(d, &target.id)?;
    } else {
        revive_session(d, &target)?;
    }
    let row = d.store().require_session(&target.id)?;
    let mut v = view(d, &row, false);
    v["running"] = json!(true);
    let text = format!("revived {}", format_session(&v));
    out(v, text)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SwitchArgs {
    expect_conversation: Option<String>,
    session_id: String,
    tool: Option<String>,
    environment: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    yolo: Option<bool>,
    prompt: String,
}

fn switch(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: SwitchArgs = params(p)?;
    let target = agent(d, ctx, &a.session_id)?;
    if a.yolo.is_some() {
        require_user(d, ctx.peer)?;
    }
    let gate = relaunch_lock(d, &target.id);
    let held = Relaunch::begin(d, &target.id, &gate)?;
    let mut row = d.store().require_session(&target.id)?;
    if row.archived {
        return Err(RpcError::new("restore the session before switching it"));
    }
    let tool_name = a.tool.as_deref().unwrap_or(&row.tool).trim().to_string();
    let tool = launch::tool(&tool_name).ok_or_else(|| {
        RpcError::new(format!(
            "tool {tool_name:?} is not configured; configured tools are {}",
            AGENT_TOOLS.join(", ")
        ))
    })?;
    if tool.command.is_empty() {
        return Err(RpcError::new(format!("tool {tool_name:?} opens a shell, not an agent")));
    }
    let environment = a.environment.as_deref().unwrap_or(&row.environment).trim();
    let profile = check_env(&d.store(), environment)?;
    if a.yolo.is_some() && launch::yolo_flag(&tool).is_empty() {
        return Err(RpcError::new(format!(
            "tool does not support yolo: {} has no yolo flag",
            tool.name
        )));
    }
    let changed_tool = tool.name != row.tool;
    let model = a.model.as_deref().unwrap_or(if changed_tool { "" } else { &row.model });
    let effort = a
        .effort
        .as_deref()
        .unwrap_or(if changed_tool { "" } else { &row.effort });
    check_model_effort(
        &tool,
        a.model.as_deref().unwrap_or(""),
        a.effort.as_deref().unwrap_or(""),
    )?;
    let mut conversation = if changed_tool {
        uuid_v4()
    } else {
        row.agent_session_id.clone()
    };
    let mut previous = None;
    if let Some(expected) = a.expect_conversation.clone() {
        if changed_tool
            || expected.trim().is_empty()
            || expected != row.agent_session_id
            || !(row.sleeping || d.running(&row.id))
        {
            return Err(RpcError::new("session no longer has the expected running conversation"));
        }
        if tool.name == "codex" && !row.sleeping {
            let pid = d
                .panes()
                .get(&row.id)
                .map(|p| p.pid)
                .ok_or_else(|| RpcError::new("missing Codex pane"))?;
            let thread = crate::codex::thread(pid, &row)?;
            let now = d.panes().get(&row.id).map(|p| p.pid);
            let owner = d.store().session_by_conversation(&thread)?;
            (conversation, previous) = crate::codex::adopt(&row.id, &expected, thread, pid, now, owner)?;
        }
    }
    let mut own = if changed_tool {
        LaunchOptions::default()
    } else {
        own_options(&row)?
    };
    own.yolo = a.yolo.or(own.yolo);
    own.check(&tool).map_err(RpcError::new)?;
    let launch_options = if own.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&own).map_err(|e| RpcError::new(e.to_string()))?
    };
    let defaults = ops_more::launch_defaults(&d.store())?;
    // A tool change drops the session's own yolo, so a tool default can turn it on.
    if a.yolo.is_none() && changed_tool {
        let yolo_on = |t: &launch::Tool, own: Option<bool>| {
            !launch::yolo_flag(t).is_empty()
                && own
                    .or_else(|| defaults.get(t.name).and_then(|o| o.yolo))
                    .unwrap_or(false)
        };
        let before = launch::tool(&row.tool).is_some_and(|t| yolo_on(&t, own_options(&row).ok().and_then(|o| o.yolo)));
        if yolo_on(&tool, own.yolo) && !before {
            require_user(d, ctx.peer)?;
        }
    }
    let unstarted = unstarted(d, &row)?;
    if a.expect_conversation.is_some() && !row.sleeping {
        delivery::when_resting(d, &row.id, || kill_session(d, &row))?;
    } else if d.pane_now(&row.id)?.is_some() {
        kill_session(d, &row)?;
    }
    {
        let st = d.store();
        st.set_field(&row.id, SessionColumn::Tool, tool.name)?;
        st.set_field(&row.id, SessionColumn::Environment, environment)?;
        st.set_field(&row.id, SessionColumn::Model, model)?;
        st.set_field(&row.id, SessionColumn::Effort, effort)?;
        st.set_field(&row.id, SessionColumn::LaunchOptions, &launch_options)?;
        if changed_tool || previous.is_some() {
            st.follow_conversation(&row.id, &conversation)?;
        }
    }
    row = d.store().require_session(&row.id)?;
    let handoff = if unstarted.is_some() && a.prompt.trim().is_empty() {
        String::new()
    } else if changed_tool {
        if a.prompt.trim().is_empty() {
            let mut context = vec![
                "The previous provider reached its token limit. Continue the same task from the current checkout."
                    .to_string(),
            ];
            if !row.launch_prompt.trim().is_empty() {
                context.push(format!("Original task: {}", row.launch_prompt.trim()));
            }
            if !row.last_prompt.trim().is_empty() && row.last_prompt.trim() != row.launch_prompt.trim() {
                context.push(format!("Latest request: {}", row.last_prompt.trim()));
            }
            context.join("\n\n")
        } else {
            a.prompt.trim().to_string()
        }
    } else {
        String::new()
    };
    let now = now_ns();
    let plan = Plan {
        fork_from: String::new(),
        id: row.id.clone(),
        tool,
        prompt: if unstarted.is_some() && handoff.is_empty() {
            original_prompt(&row)
        } else {
            launch::compose_prompt(true, &handoff)
        },
        conversation,
        resume: !changed_tool && !row.agent_session_id.is_empty() && unstarted.as_ref().is_none_or(|u| u.resume),
        model: row.model.clone(),
        effort: row.effort.clone(),
        launch: now,
    };
    let setup = unstarted.as_ref().and_then(|u| u.setup.as_deref());
    relaunch_pane(d, &row, &plan, &profile, false, setup, &held)?;
    d.changed(&row.id);
    let fresh = d.store().require_session(&row.id)?;
    let mut value = view(d, &fresh, false);
    add_launch_fields(&mut value, &fresh, ops_more::launch_defaults(&d.reader()).ok().as_ref());
    if let Some(old) = previous {
        value["previous_agent_session_id"] = json!(old);
    }
    let text = format!(
        "switched {} to {}{}",
        row.name,
        tool_name,
        if changed_tool { " with a fresh conversation" } else { "" }
    );
    out(value, text)
}

/// Refuses a requested model or effort the tool cannot launch with, before anything is killed.
fn check_model_effort(tool: &launch::Tool, model: &str, effort: &str) -> RpcResult<()> {
    if model.chars().any(char::is_control) || model.trim() != model {
        return Err(RpcError::new(format!("model {} cannot be used", go_quote(model))));
    }
    if !model.is_empty() && tool.model_flag.is_empty() {
        return Err(RpcError::new(format!("{} does not take a model", tool.name)));
    }
    let levels = ops_more::efforts(tool.name);
    if !effort.is_empty() && !levels.contains(&effort) {
        return Err(RpcError::new(if levels.is_empty() {
            format!("{} does not take an effort level", tool.name)
        } else {
            format!(
                "effort {} is not one of {}'s levels: {}",
                go_quote(effort),
                tool.name,
                levels.join(", ")
            )
        }));
    }
    Ok(())
}

#[test]
fn model_and_effort_are_checked_against_the_tool() {
    assert!(check_model_effort(&launch::CLAUDE, "opus", "high").is_ok());
    assert!(check_model_effort(&launch::CLAUDE, "", "").is_ok());
    assert!(check_model_effort(&launch::CLAUDE, "opus", "max").is_err());
    assert!(check_model_effort(&launch::CLAUDE, "op\nus", "").is_err());
    assert!(check_model_effort(&launch::CODEX, "gpt-5", "low").is_ok());
    let opencode = launch::tool("opencode").expect("opencode");
    assert!(check_model_effort(&opencode, "", "low").is_err());
}

const TEARDOWN_LIMIT: Duration = Duration::from_secs(60);

/// Remove the session's worktree when it holds no work, running the repo's
/// teardown first. Returns the notice, empty when it went quietly.
fn remove_session_worktree(d: &Daemon, s: &Session) -> String {
    let (root, path) = (Path::new(&s.worktree_repo), Path::new(&s.cwd));
    let config = match ops_more::worktree_config(&d.store(), root) {
        Ok(c) => c.unwrap_or_default(),
        Err(e) => {
            return format!(
                "worktree kept (cannot read the worktrees setting: {}): {}",
                e.message,
                path.display()
            );
        }
    };
    let profile = if config.teardown.is_empty() {
        BTreeMap::new()
    } else {
        match check_env(&d.store(), &s.environment) {
            Ok(p) => p,
            Err(e) => {
                return format!(
                    "worktree kept (teardown needs environment profile {}: {}): {}",
                    go_quote(&s.environment),
                    e.message,
                    path.display()
                );
            }
        }
    };
    let mut edited = Vec::new();
    let kept = git::remove_worktree_if_clean_with(root, path, &s.worktree_branch, |path| {
        if !config.copy.is_empty() {
            edited = git::changed_copies(root, path, &config.copy);
        }
        if config.teardown.is_empty() {
            return None;
        }
        git::run_teardown(path, &config.teardown, &profile, TEARDOWN_LIMIT)
            .err()
            .map(|why| format!("teardown failed ({why}); worktree kept: {}", path.display()))
    });
    match kept {
        Some(n) => n,
        None if edited.is_empty() => String::new(),
        None => format!(
            "copied files edited in the worktree were deleted with it: {}",
            edited.join(", ")
        ),
    }
}

/// Remove a session for good: pane, nested terminals, hook files, row, and
/// its worktree when nothing is left in it. Returns the worktree notice.
pub fn delete_session(d: &Daemon, s: &Session) -> RpcResult<String> {
    let children: Vec<Session> = d
        .store()
        .sessions(true)?
        .into_iter()
        .filter(|c| c.parent_id == s.id)
        .collect();
    for c in children.iter().chain(std::iter::once(s)) {
        // A relaunch that waits for this finds no row.
        let gate = relaunch_lock(d, &c.id);
        let _gate = lock(&gate);
        let gone = matches!(d.pane_now(&c.id), Ok(None));
        stop_setup(d, &c.id);
        if !gone {
            let _ = d.tmux(&["kill-session", "-t", &nanduti_core::tmux::session_name(&c.id)]);
        }
        for f in d.files().session_files(&c.id) {
            let _ = fs::remove_file(f);
        }
        let st = d.store();
        st.delete_session(&c.id)?;
        st.conn.execute(
            "UPDATE tasks SET state = 'pending', owner_session_id = '', updated_at = ?2 WHERE owner_session_id = ?1 AND state = 'in_progress'",
            rusqlite::params![c.id, now_ns()],
        )?;
        drop(st);
        lock(&d.panes).remove(&c.id);
    }
    // After the sweep, so a sender it deleted is passed over.
    for c in children.iter().chain(std::iter::once(s)) {
        delivery::bounce_queued(d, c, "deleted");
    }
    let mut notice = String::new();
    if !s.worktree_branch.is_empty() && !s.worktree_repo.is_empty() {
        let shared: bool =
            d.store()
                .conn
                .query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE cwd = ?1)", [&s.cwd], |r| {
                    r.get(0)
                })?;
        if !shared {
            notice = remove_session_worktree(d, s);
        }
    }
    d.emit(json!({ "event": "sessions" }));
    Ok(notice)
}

fn delete(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: IdArgs = params(p)?;
    let caller = ctx.optional(d)?;
    let target = agent(d, ctx, &a.session_id)?;
    if let Some(c) = &caller
        && (c.id == target.id || c.parent_id == target.id)
    {
        return Err(RpcError::new(format!(
            "a session cannot delete itself; end it with {} or {}, which wait for this turn to end",
            ctx.t("archive_self"),
            ctx.t("kill_self")
        )));
    }
    let mut v = view(d, &target, false);
    let notice = delete_session(d, &target)?;
    v["running"] = json!(false);
    let mut text = format!("deleted {}", format_session(&v));
    if !notice.is_empty() {
        text.push('\n');
        text.push_str(&notice);
        v["notice"] = json!(notice);
    }
    out(v, text)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RenameArgs {
    session_id: String,
    name: String,
}

pub fn normalize_name(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect()
}

pub fn rename(d: &Daemon, s: &Session, name: &str) -> RpcResult<String> {
    let name = normalize_name(name);
    if name.is_empty() {
        return Err(RpcError::new("name cannot be empty"));
    }
    if name.chars().any(char::is_control) {
        return Err(RpcError::new("a session name cannot contain control characters"));
    }
    d.store().set_field(&s.id, SessionColumn::Name, &name)?;
    let label = if s.group.is_empty() {
        name.clone()
    } else {
        format!("{} · {name}", s.group)
    };
    let _ = d.tmux(&[
        "set-option",
        "-t",
        &nanduti_core::tmux::session_name(&s.id),
        "status-left",
        &format!(" {} ", label.replace('#', "##")),
    ]);
    d.changed(&s.id);
    Ok(name)
}

fn rename_self(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: RenameArgs = params(p)?;
    if a.name.trim().is_empty() {
        return Err(RpcError::new("name is empty"));
    }
    let me = ctx.require(d)?;
    let applied = rename(d, &me, &a.name)?;
    out(Value::Null, format!("session renamed to {applied}"))
}

fn rename_session(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: RenameArgs = params(p)?;
    if let Some(me) = ctx.optional(d)? {
        return Err(RpcError::new(format!(
            "renaming is for the user's rename key on another machine; session {} names itself with agent-manager rename",
            me.id
        )));
    }
    let target = agent(d, ctx, &a.session_id)?;
    rename(d, &target, &a.name)?;
    let row = d.store().require_session(&target.id)?;
    let v = view(d, &row, false);
    let text = format!("renamed {}", format_session(&v));
    out(v, text)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CancelArgs {
    cancel: bool,
}

fn after_turn(d: &Daemon, ctx: &Ctx, p: &Value, action: &str) -> RpcResult {
    let a: CancelArgs = params(p)?;
    let me = ctx.require(d)?;
    if me.is_terminal() {
        return Err(RpcError::new("this session is a terminal, which has no turns to end"));
    }
    let awake = manager_awake(d);
    let st = d.store();
    if a.cancel {
        if me.pending_end().is_empty() {
            return out(json!({ "manager_awake": awake }), "no archive or kill was pending");
        }
        st.set_field(&me.id, SessionColumn::AfterTurn, "")?;
        st.set_int(&me.id, SessionIntColumn::AfterTurnAt, 0)?;
        let text = format!(
            "canceled the pending {}; this session stays as it is when the turn ends",
            me.after_turn
        );
        return out(json!({ "canceled": me.after_turn, "manager_awake": awake }), text);
    }
    let now = now_ns();
    st.conn.execute(
        "UPDATE sessions SET after_turn = ?2, after_turn_at = ?3, status = 'working', last_status_at = ?3 WHERE id = ?1",
        rusqlite::params![me.id, action, now],
    )?;
    drop(st);
    d.changed(&me.id);
    let mut v = json!({ "pending": action, "manager_awake": awake });
    let past = if action == "archive" { "archived" } else { "killed" };
    let mut text = format!("this session is {past} once the current turn ends, so finish your reply now");
    let was = me.pending_end();
    if !was.is_empty() && was != action {
        v["replaced"] = json!(was);
        text.push_str(&format!("; this replaces the pending {was}"));
    }
    if !awake {
        text.push_str("; Agent Manager is not running, so it happens once the user opens it");
    }
    out(v, text)
}

/// An end held back by a dialog gets no other rest event once it closes, and
/// an agent that exits in its last turn gets none at all.
pub fn retry_after_turn(d: &Daemon) {
    let rows = d.store().sessions(false).unwrap_or_default();
    for s in rows {
        if !s.pending_end().is_empty() && d.running(&s.id) {
            end_if(d, &s.id, |s| match s.status.as_str() {
                "idle" | "finished" | "errored" => true,
                "dead" => d.agent_exited(s) && only_idle_shells(d, s),
                _ => false,
            });
        }
    }
}

/// Nothing runs in the pane the agent left or in the terminals that end with
/// it: the user may have started something there since.
fn only_idle_shells(d: &Daemon, s: &Session) -> bool {
    let Ok(rows) = d.store().sessions(false) else {
        return false;
    };
    rows.iter()
        .filter(|c| c.id == s.id || c.parent_id == s.id)
        .all(|c| !d.running(&c.id) || sleep::idle_shell(d, &c.id))
}

/// Ends sessions that asked to and lost their pane before a daemon stop let
/// it finish. Only for the start: later, a relaunch may be between panes.
pub fn finish_ends(d: &Daemon) {
    let rows = d.store().sessions(false).unwrap_or_default();
    for s in rows {
        if s.status == "dead" && !s.pending_end().is_empty() && !d.running(&s.id) {
            run_after_turn(d, &s.id);
        }
    }
}

/// The turn that asked to end has ended: archive or kill it and its terminals.
pub fn run_after_turn(d: &Daemon, id: &str) {
    end_if(d, id, |_| true);
}

/// [`run_after_turn`] if `ready` still holds once no relaunch can start.
fn end_if(d: &Daemon, id: &str, ready: impl Fn(&Session) -> bool) {
    let gate = relaunch_lock(d, id);
    let _gate = match gate.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
        // A relaunch is under way: the next heartbeat looks again.
        Err(TryLockError::WouldBlock) => return,
    };
    let Ok(Some(s)) = d.store().session(id) else { return };
    if s.after_turn.is_empty() || !ready(&s) {
        return;
    }
    // Restored before its mail was returned: nothing was asked for.
    if s.after_turn == RETURNING_MAIL {
        let _ = d.store().set_field(id, SessionColumn::AfterTurn, "");
        return;
    }
    // A request from a run that a revive or restart already ended.
    if s.after_turn_at < s.agent_launched_at {
        let _ = d.store().set_field(id, SessionColumn::AfterTurn, "");
        return;
    }
    // Ending it under an open dialog would lose the question; retried later.
    if d.running(id) && !matches!(permission::pending(d, &s), Ok(false)) {
        return;
    }
    if s.after_turn == "archive" {
        delivery::notice_self_archive(d, &s);
    }
    let children: Vec<Session> = d
        .store()
        .sessions(false)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.parent_id == s.id)
        .collect();
    for c in children.iter().chain(std::iter::once(&s)) {
        let _ = kill_session(d, c);
        if s.after_turn == "archive" {
            let st = d.store();
            let mark = || -> rusqlite::Result<()> {
                let tx = st.conn.unchecked_transaction()?;
                st.set_field(&c.id, SessionColumn::AfterTurn, RETURNING_MAIL)?;
                st.set_archived(&c.id, true)?;
                tx.commit()
            };
            if let Err(e) = mark() {
                crate::log(format_args!("archiving {} failed: {e}", c.id));
            }
        }
    }
    // After the sweep, so a sender it archived is passed over.
    let gone = if s.after_turn == "archive" {
        "archived"
    } else {
        delivery::KILLED
    };
    for c in children.iter().chain(std::iter::once(&s)) {
        delivery::bounce_ended(d, c, gone);
    }
    let st = d.store();
    let _ = st.set_field(id, SessionColumn::AfterTurn, "");
    let _ = st.set_int(id, SessionIntColumn::AfterTurnAt, 0);
    drop(st);
    d.emit(json!({ "event": "sessions" }));
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MoveArgs {
    session_id: String,
    group: String,
}

fn move_session(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: MoveArgs = params(p)?;
    ctx.optional(d)?;
    let target = agent(d, ctx, &a.session_id)?;
    let group = trim_group(&a.group);
    if group != target.group {
        let st = d.store();
        check_group(&st, ctx, &group)?;
        let order: i64 = st.conn.query_row(
            "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM sessions WHERE group_name = ?1 AND parent_id = ''",
            [&group],
            |r| r.get(0),
        )?;
        st.conn.execute(
            "UPDATE sessions SET group_name = ?2, sort_order = ?3 WHERE id = ?1",
            rusqlite::params![target.id, group, order],
        )?;
        st.conn.execute(
            "UPDATE sessions SET group_name = ?2 WHERE parent_id = ?1",
            rusqlite::params![target.id, group],
        )?;
    }
    let row = d.store().require_session(&target.id)?;
    let v = view(d, &row, row.id == ctx.caller_id());
    d.emit(json!({ "event": "sessions" }));
    let text = format!("moved {}", format_session(&v));
    out(v, text)
}

fn focus(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: IdArgs = params(p)?;
    let enter = p.get("enter").and_then(Value::as_bool).unwrap_or(true);
    let target = agent(d, ctx, &a.session_id)?;
    d.emit(json!({ "event": "focus", "id": target.id, "enter": enter }));
    let v = view(d, &target, false);
    let text = format!("focused {}", format_session(&v));
    out(v, text)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TrackArgs {
    session_id: String,
    tool: String,
    conversation: String,
    source: String,
    launch: i64,
    from_agent: bool,
}

/// A hook reported the conversation the agent is on.
fn track_conversation(d: &Daemon, p: &Value) -> RpcResult {
    let a: TrackArgs = params(p)?;
    if a.session_id.is_empty() || a.conversation.is_empty() {
        return out(json!({ "followed": false }), "");
    }
    let Some(s) = d.store().session(&a.session_id)? else {
        return out(json!({ "followed": false }), "");
    };
    if !a.tool.is_empty() && a.tool != s.tool {
        return out(json!({ "followed": false }), "");
    }
    let st = d.store();
    if !(a.from_agent || a.source == "clear")
        || (s.agent_launched_at != 0 && a.launch != 0 && a.launch < d.launch_of(&s))
    {
        st.conn.execute(
            "INSERT OR IGNORE INTO conversation_owners (conversation_id, session_id) VALUES (?1, ?2)",
            rusqlite::params![a.conversation, s.id],
        )?;
        return out(json!({ "followed": false }), "");
    }
    if s.released_agent_session_id == a.conversation {
        return out(json!({ "followed": false }), "");
    }
    st.conn.execute(
        "UPDATE sessions SET released_agent_session_id = agent_session_id, released_launch = agent_launched_at, agent_session_id = '' \
         WHERE agent_session_id = ?1 AND id != ?2",
        rusqlite::params![a.conversation, s.id],
    )?;
    let followed = st.follow_conversation(&s.id, &a.conversation)?;
    drop(st);
    if followed {
        d.changed(&s.id);
    }
    out(json!({ "followed": followed }), "")
}
