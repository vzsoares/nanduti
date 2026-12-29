//! Stops the process of an agent that has long been at rest. What wakes it
//! is `delivery::wake`. A check that cannot be decided keeps it running.

use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, LazyLock, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use nanduti_core::launch;
use nanduti_core::rpc::{RpcError, RpcResult};
use nanduti_core::store::{Session, SessionIntColumn, now_ns, ns};
use nanduti_core::tmux;

use crate::{Daemon, Kick, delivery, lock, ops, permission, transcript};

/// Replaces the length of `sleep_after` when that is on. For tests.
const WINDOW_OVERRIDE: &str = "NANDUTI_SLEEP_SECS";
/// The TUI reads its preview every second.
const LOOKED_AT: Duration = Duration::from_secs(15);
/// How long a session that had to stay awake is left before it is checked again.
const RECHECK: Duration = Duration::from_secs(60);
/// MCP servers start with the agent; what starts later is work.
const SERVER_START: u64 = 60;
const EXIT_WAIT: Duration = Duration::from_secs(5);
const EXIT_POLL: Duration = Duration::from_millis(50);
const SHELLS: [&str; 10] = ["sh", "bash", "zsh", "fish", "dash", "ksh", "csh", "tcsh", "nu", "pwsh"];
/// tmux's word for the pane, read by [`Pane::parse`].
const PANE: &str = "#{session_attached} #{session_windows} #{window_panes} #{pane_pid} #{cursor_x} #{cursor_y}";

/// `Some(why)` keeps the session awake.
type Awake = Option<String>;

fn because(why: &str) -> Awake {
    Some(why.to_string())
}

/// Put to sleep what has been at rest for the time in `sleep_after`.
pub fn pass(d: &Arc<Daemon>) {
    static CHECKED: LazyLock<Mutex<Checked>> = LazyLock::new(Default::default);
    let setting = d.store().setting("sleep_after").ok().flatten().unwrap_or_default();
    let Some(window) = window(&setting, std::env::var(WINDOW_OVERRIDE).ok().as_deref()) else {
        return;
    };
    let due: Vec<String> = {
        let st = d.store();
        // An unreadable list of exempt groups exempts them all.
        let Ok(exempt) = st.setting("sleep_exempt") else { return };
        let exempt = exempt.unwrap_or_default();
        let now = now_ns();
        let rows = st.sessions(false).unwrap_or_default();
        rows.into_iter()
            .filter(|s| row(s, &exempt, window, now).is_none())
            .map(|s| s.id)
            .collect()
    };
    if due.is_empty() {
        return;
    }
    // Off the main loop: a transcript can be large.
    let d = Arc::clone(d);
    let _ = thread::Builder::new().name("sleep".into()).spawn(move || {
        let mut checked = match CHECKED.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        checked.0.retain(|id, _| due.contains(id));
        checked.1.retain(|id, _| due.contains(id));
        for id in &due {
            let recent = checked.0.get(id).filter(|(at, _)| at.elapsed() < RECHECK.min(window));
            if recent.is_some() {
                continue;
            }
            let why = match put_to_sleep(&d, id, window, &mut checked.1) {
                Ok(None) => {
                    crate::log(format_args!("{id} sleeps after {} at rest", ops::go_duration(window)));
                    checked.0.remove(id);
                    continue;
                }
                Ok(Some(why)) => why,
                Err(e) => format!("it cannot be checked: {}", e.message),
            };
            let news = checked.0.get(id).is_none_or(|(_, last)| *last != why);
            if news {
                crate::log(format_args!("{id} stays awake: {why}"));
            }
            checked.0.insert(id.clone(), (Instant::now(), why));
        }
    });
}

/// When and why each session was last kept awake, and the transcripts read.
#[derive(Default)]
struct Checked(HashMap<String, (Instant, String)>, Reads);

/// What is unfinished in each session's transcript, reused while the file is unchanged.
type Reads = HashMap<String, (SystemTime, u64, Vec<String>)>;

fn window(setting: &str, secs: Option<&str>) -> Option<Duration> {
    let minutes: u64 = setting.strip_suffix('m')?.parse().ok()?;
    match secs.and_then(|s| s.parse().ok()) {
        Some(secs) => Some(Duration::from_secs(secs)),
        None => Some(Duration::from_secs(minutes * 60)),
    }
}

/// At startup: a daemon that stopped while it put `s` to sleep left it marked
/// asleep with its pane open.
pub fn settle(d: &Daemon, s: &Session) {
    if !s.sleeping || !d.running(&s.id) {
        return;
    }
    if d.agent_alive(s) {
        let _ = d.store().set_int(&s.id, SessionIntColumn::Sleeping, 0);
    } else {
        let _ = d.tmux(&["kill-session", "-t", &tmux::session_name(&s.id)]);
    }
}

/// The checks that need only the session's row.
fn row(s: &Session, exempt: &str, window: Duration, now: i64) -> Awake {
    if s.is_terminal() || s.tool != "claude" {
        return because("only claude sessions sleep");
    }
    if s.sleeping || s.archived {
        return because("it is asleep or archived");
    }
    if s.status != "idle" && s.status != "finished" {
        return because("it is not at rest");
    }
    if s.last_status_at <= 0 || now - s.last_status_at < ns(window) {
        return because("it came to rest lately");
    }
    if s.agent_session_id.is_empty() {
        return because("it has no conversation to resume");
    }
    if !s.after_turn.is_empty() {
        return because("it is about to be archived or killed");
    }
    let in_group = |g: &str| s.group == g || s.group.strip_prefix(g).is_some_and(|rest| rest.starts_with('/'));
    if exempt.split(',').map(str::trim).any(|g| !g.is_empty() && in_group(g)) {
        return because("its group never sleeps");
    }
    None
}

/// Stops the session's process. `Some(why)` when it has to stay awake.
fn put_to_sleep(d: &Daemon, id: &str, window: Duration, reads: &mut Reads) -> RpcResult<Awake> {
    if let Err(why) = check(d, id, window, reads)? {
        return Ok(Some(why));
    }
    let gate = ops::relaunch_lock(d, id);
    let _gate = lock(&gate);
    let pane = delivery::pane_lock(id);
    let _pane = lock(&pane);
    // Nothing is typed in and nothing relaunches it from here on.
    let (s, tree) = match check(d, id, window, reads)? {
        Ok(ready) => ready,
        Err(why) => return Ok(Some(why)),
    };
    let Some(screen) = ops::screen(d, id, true)? else {
        return Ok(because("its screen cannot be read"));
    };
    {
        // Who opens it either is seen here or finds it asleep and wakes it.
        let looked = lock(&d.looked);
        if looked_at(looked.get(id)) {
            return Ok(because("the user is looking at it"));
        }
        if !d.store().fall_asleep(id, s.agent_launched_at, &screen)? {
            return Ok(because("it was given something to do"));
        }
    }
    let clear = || d.store().set_int(id, SessionIntColumn::Sleeping, 0);
    let attached = pane_state(d, id).map(|p| p.attached);
    if !matches!(attached, Ok(false)) {
        clear()?;
        return Ok(because("a terminal is attached to it"));
    }
    let killed = d.tmux(&["kill-session", "-t", &tmux::session_name(id)]);
    let _ = d.refresh_panes();
    if d.running(id) {
        clear()?;
        return Ok(Some(match killed {
            Err(e) => format!("its pane does not close: {}", e.message),
            Ok(_) => "its pane does not close".to_string(),
        }));
    }
    end(&tree);
    // Its last hooks wrote here while it ended.
    let _ = fs::remove_file(d.files().status_file(id));
    d.changed(id);
    // For a message sent while it was being stopped.
    d.kick(Kick::Deliver(id.to_string()));
    Ok(None)
}

/// The session and its processes when it may sleep, or why it may not.
fn check(
    d: &Daemon,
    id: &str,
    window: Duration,
    reads: &mut Reads,
) -> RpcResult<Result<(Session, Vec<Process>), String>> {
    let (s, awake) = {
        let st = d.store();
        let s = st.require_session(id)?;
        let exempt = st.setting("sleep_exempt")?.unwrap_or_default();
        let mail = st.queued_count(id)?;
        let owed = st.unreported(id)?.is_some_and(|u| u.notice_due());
        let awake = row(&s, &exempt, window, now_ns()).or_else(|| waiting(mail, owed));
        (s, awake)
    };
    if let Some(why) = awake {
        return Ok(Err(why));
    }
    if lock(&d.typed).contains_key(id) {
        return Ok(Err("a message was just typed into it".into()));
    }
    if looked_at(lock(&d.looked).get(id)) {
        return Ok(Err("the user is looking at it".into()));
    }
    let rows = d.store().sessions(false)?;
    if rows.iter().any(|t| terminal_of(t, id) && d.running(&t.id)) {
        return Ok(Err("a terminal it opened is running".into()));
    }
    if !d.running(id) || !d.agent_alive(&s) {
        return Ok(Err("its agent is not running".into()));
    }
    let raw = fs::read_to_string(d.status_file_for(&s)).unwrap_or_default();
    if !matches!(launch::hook_status(&raw), Some("idle" | "finished")) || permission::pending(d, &s)? {
        return Ok(Err("it may be on a dialog or mid-turn".into()));
    }
    let pane = pane_state(d, id)?;
    if let Some(why) = pane.awake() {
        return Ok(Err(why));
    }
    if !empty_prompt(d, id)? {
        return Ok(Err("its prompt is not empty, or cannot be read".into()));
    }
    if let Some(why) = unfinished(d, &s, window, reads) {
        return Ok(Err(why));
    }
    Ok(agent_tree(&processes()?, pane.pid, &s.tool).map(|tree| (s, tree)))
}

fn waiting(mail: i64, owed: bool) -> Awake {
    if mail != 0 {
        return because("a message waits for it");
    }
    if owed {
        return because("its parent has yet to hear that it stopped");
    }
    None
}

fn looked_at(at: Option<&Instant>) -> bool {
    at.is_some_and(|at| at.elapsed() < LOOKED_AT)
}

fn terminal_of(t: &Session, id: &str) -> bool {
    t.is_terminal() && (t.parent_id == id || t.created_by == id)
}

#[derive(Debug, PartialEq)]
struct Pane {
    attached: bool,
    /// It has a window or a pane besides the agent's.
    split: bool,
    pid: i32,
    cursor: (usize, usize),
}

impl Pane {
    fn parse(line: &str) -> Option<Pane> {
        let f: Vec<usize> = line.split(' ').map(str::parse).collect::<Result<_, _>>().ok()?;
        let [attached, windows, panes, pid, x, y] = f[..] else {
            return None;
        };
        Some(Pane {
            attached: attached > 0,
            split: windows != 1 || panes != 1,
            pid: i32::try_from(pid).ok()?,
            cursor: (x, y),
        })
    }

    fn awake(&self) -> Awake {
        if self.attached {
            return because("a terminal is attached to it");
        }
        self.split.then(|| "it has another window or pane".to_string())
    }
}

fn pane_state(d: &Daemon, id: &str) -> RpcResult<Pane> {
    let line = d.tmux(&["display-message", "-p", "-t", &Daemon::target(id), PANE])?;
    line.first()
        .and_then(|l| Pane::parse(l))
        .ok_or_else(|| RpcError::new("tmux says nothing about its pane"))
}

/// The session's one pane is a shell that runs nothing, not even a job in the
/// background. False when that cannot be read.
pub(crate) fn idle_shell(d: &Daemon, id: &str) -> bool {
    let (Ok(pane), Ok(all)) = (pane_state(d, id), processes()) else {
        return false;
    };
    !pane.split && is_idle_shell(&all, pane.pid)
}

fn is_idle_shell(all: &[Process], pid: i32) -> bool {
    all.iter().any(|p| p.pid == pid && p.is_bare_shell()) && all.iter().all(|p| p.parent != pid)
}

/// What a pane is used for once the agent launched in it is thought to be gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneUse {
    /// Its shell waits for a command.
    Free,
    /// The launch script has yet to hand over to the agent or to the shell.
    Launching,
    /// Some agent runs in it, also one the user started.
    Agent,
    /// An agent is stopped or in the background: the shell reads the keys.
    Behind,
    Other,
}

/// What runs in the pane whose first process is `pid`.
pub(crate) fn pane_use(pid: i32) -> RpcResult<PaneUse> {
    let all = processes()?;
    let out = nanduti_core::command("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .map_err(|e| RpcError::new(format!("ps: {e}")))?;
    // `+` marks the terminal's foreground: there, the shell itself reads the keys.
    let foreground = String::from_utf8_lossy(&out.stdout).contains('+');
    Ok(use_of(&all, pid, foreground))
}

fn use_of(all: &[Process], pid: i32, foreground: bool) -> PaneUse {
    let Some(first) = all.iter().find(|p| p.pid == pid) else {
        return PaneUse::Other;
    };
    let mut next = vec![first];
    while let Some(p) = next.pop() {
        if p.names().any(|n| ops::AGENT_TOOLS.contains(&n)) {
            return if foreground && first.is_bare_shell() {
                PaneUse::Behind
            } else {
                PaneUse::Agent
            };
        }
        next.extend(all.iter().filter(|c| c.parent == p.pid));
    }
    let script = |a: &str| a.contains("/am-launch-") || a.contains("/am-relaunch-");
    if first.is_shell() && first.args.split_whitespace().any(script) {
        PaneUse::Launching
    } else if foreground && first.is_bare_shell() {
        PaneUse::Free
    } else {
        PaneUse::Other
    }
}

/// Whether the agent's screen shows a prompt with nothing in it.
pub(crate) fn empty_prompt(d: &Daemon, id: &str) -> RpcResult<bool> {
    let lines = d.tmux(&["capture-pane", "-p", "-e", "-t", &Daemon::target(id)])?;
    Ok(empty_composer(&lines, pane_state(d, id)?.cursor))
}

/// The cursor is right after `❯ ` and only dim text, a placeholder, follows.
fn empty_composer(lines: &[String], (x, y): (usize, usize)) -> bool {
    let Some(line) = lines.get(y) else { return false };
    let cells = cells(line);
    let start = cells.iter().take_while(|(c, _)| matches!(c, '│' | ' ')).count();
    if cells.get(start).is_none_or(|(c, _)| *c != '❯') || x != start + 2 {
        return false;
    }
    let after = &cells[start + 1..];
    let blank = |c: char| c.is_whitespace() || c == '│';
    let placeholder: String = after.iter().map(|(c, _)| *c).collect();
    if placeholder.contains("[Image") || placeholder.contains("[Pasted") {
        return false;
    }
    // The cursor can be drawn as a block over the placeholder's first letter.
    let shown = |(i, (c, look)): (usize, &(char, Look))| blank(*c) || look.dim || (i == 1 && look.inverse);
    after.iter().enumerate().all(shown)
        && lines[y + 1..]
            .iter()
            .map(|l| ops::strip_ansi(l))
            .take_while(|l| !l.trim_start().starts_with(['─', '╰']))
            .all(|l| l.chars().all(blank))
}

#[derive(Debug, Clone, Copy, Default)]
struct Look {
    dim: bool,
    inverse: bool,
}

/// The characters of a line `capture-pane -e` wrote, and how each looks.
fn cells(line: &str) -> Vec<(char, Look)> {
    let mut out = Vec::new();
    let mut look = Look::default();
    let mut rest = line.chars();
    while let Some(c) = rest.next() {
        if c != '\u{1b}' {
            out.push((c, look));
            continue;
        }
        // Only colours are understood: any other sequence counts as text.
        if rest.next() != Some('[') {
            out.push((c, Look::default()));
            continue;
        }
        let codes: String = rest.by_ref().take_while(|c| *c != 'm').collect();
        let mut codes = codes.split([';', ':']);
        while let Some(code) = codes.next() {
            match code {
                "" | "0" => look = Look::default(),
                "2" => look.dim = true,
                "22" => look.dim = false,
                "7" => look.inverse = true,
                "27" => look.inverse = false,
                // A colour's own numbers follow: 5;n or 2;r;g;b.
                "38" | "48" | "58" => match codes.next() {
                    Some("5") => drop(codes.next()),
                    Some("2") => drop(codes.nth(2)),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    out
}

/// What the conversation says the agent still waits for.
fn unfinished(d: &Daemon, s: &Session, window: Duration, reads: &mut Reads) -> Awake {
    let mut read = || -> Option<Vec<String>> {
        let path = delivery::conversation_file(d, s)?;
        let meta = fs::metadata(&path).ok()?;
        let (written, len) = (meta.modified().ok()?, meta.len());
        if written.elapsed().is_ok_and(|e| e < window) {
            return Some(vec!["writing its conversation".into()]);
        }
        if let Some((at, size, left)) = reads.get(&s.id)
            && (*at, *size) == (written, len)
        {
            return Some(left.clone());
        }
        let text = String::from_utf8_lossy(&fs::read(&path).ok()?).into_owned();
        // Without an answer in it there is nothing to resume.
        if transcript::parse(&text).last_text.is_empty() {
            return None;
        }
        let left = transcript::unfinished(&text);
        reads.insert(s.id.clone(), (written, len, left.clone()));
        Some(left)
    };
    match read() {
        None => because("its conversation cannot be read"),
        Some(left) if left.is_empty() => None,
        Some(left) => Some(format!("it still waits for {}", left.join(", "))),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Process {
    pid: i32,
    parent: i32,
    /// Seconds since it started.
    age: u64,
    /// Can hold secrets: never log it.
    args: String,
}

impl Process {
    /// The names it may go by: its program, and the script an interpreter runs.
    fn names(&self) -> impl Iterator<Item = &str> {
        self.args
            .split_whitespace()
            .take(2)
            .map(|w| w.rsplit('/').next().unwrap_or(w).trim_start_matches('-'))
    }

    /// With an argument it can be a script.
    fn is_bare_shell(&self) -> bool {
        self.is_shell() && self.args.split_whitespace().count() == 1
    }

    fn is_shell(&self) -> bool {
        self.names().next().is_some_and(|n| SHELLS.contains(&n))
    }
}

fn processes() -> RpcResult<Vec<Process>> {
    let out = nanduti_core::command("ps")
        .args(["-axww", "-o", "pid=,ppid=,etime=,args="])
        .output()
        .map_err(|e| RpcError::new(format!("ps: {e}")))?;
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(process)
        .collect())
}

fn process(line: &str) -> Option<Process> {
    let mut rest = line.trim_start();
    let mut word = || {
        let (w, tail) = rest.split_once(char::is_whitespace)?;
        rest = tail.trim_start();
        Some(w)
    };
    let (pid, parent, age) = (word()?.parse().ok()?, word()?.parse().ok()?, age(word()?)?);
    Some(Process {
        pid,
        parent,
        age,
        args: rest.to_string(),
    })
}

/// `ps`'s `[[days-]hours:]minutes:seconds`, in seconds.
fn age(etime: &str) -> Option<u64> {
    let (days, clock) = etime.split_once('-').unwrap_or(("0", etime));
    let mut secs = 0;
    for part in clock.split(':') {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(days.parse::<u64>().ok()? * 86400 + secs)
}

/// The pane's processes, when they are the agent and its MCP servers and
/// nothing else. A server is a child of the agent with `mcp` in its command.
fn agent_tree(all: &[Process], pane: i32, tool: &str) -> Result<Vec<Process>, String> {
    let children = |of: i32| all.iter().filter(move |p| p.parent == of);
    let unclear = || "its processes are not the ones expected".to_string();
    let mut agent = all.iter().find(|p| p.pid == pane).ok_or_else(unclear)?;
    let mut tree = vec![agent.clone()];
    // The launch script and wrappers, one inside the other, down to the agent.
    while !agent.names().any(|n| n == tool) {
        let mut below = children(agent.pid);
        agent = match (below.next(), below.next()) {
            (Some(only), None) => only,
            _ => return Err(unclear()),
        };
        tree.push(agent.clone());
    }
    let mut next: Vec<&Process> = children(agent.pid).collect();
    if next.iter().any(|p| !p.args.to_lowercase().contains("mcp")) {
        return Err("a command it started is running".into());
    }
    while let Some(p) = next.pop() {
        if p.is_shell() || p.age + SERVER_START < agent.age {
            return Err("a command it started is running".into());
        }
        tree.push(p.clone());
        next.extend(children(p.pid));
    }
    Ok(tree)
}

/// Wait for the processes of a closed pane, and end what stays.
fn end(tree: &[Process]) {
    let left = || -> Vec<i32> {
        tree.iter()
            .map(|p| p.pid)
            .filter(|p| nanduti_core::sysstat::alive(*p))
            .collect()
    };
    let start = Instant::now();
    while !left().is_empty() && start.elapsed() < EXIT_WAIT {
        thread::sleep(EXIT_POLL);
    }
    if left().is_empty() {
        return;
    }
    // A pid can be another process by now.
    let Ok(now) = processes() else { return };
    for p in tree {
        if now.iter().any(|n| n.pid == p.pid && n.args == p.args && n.age >= p.age) {
            // SAFETY: a plain signal to a process just seen to be the agent's.
            unsafe { libc::kill(p.pid, libc::SIGTERM) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);
    const NOW: i64 = 1_800_000_000_000_000_000;

    /// Claude, at rest for exactly an hour.
    fn rested() -> Session {
        Session {
            id: "a1".into(),
            tool: "claude".into(),
            status: "finished".into(),
            group: "work/api".into(),
            agent_session_id: "c1".into(),
            last_status_at: NOW - ns(HOUR),
            ..Default::default()
        }
    }

    fn row_of(change: impl FnOnce(&mut Session)) -> Awake {
        let mut s = rested();
        change(&mut s);
        row(&s, "", HOUR, NOW)
    }

    #[test]
    fn a_rested_session_may_sleep() {
        assert_eq!(row_of(|_| ()), None);
        assert_eq!(row_of(|s| s.status = "idle".into()), None);
    }

    #[test]
    fn a_session_short_of_the_window_stays_awake() {
        assert!(row_of(|s| s.last_status_at += 1).is_some());
        assert!(row_of(|s| s.last_status_at = 0).is_some());
    }

    #[test]
    fn a_session_not_at_rest_stays_awake() {
        for status in ["starting", "working", "waiting", "errored", "dead"] {
            assert!(row_of(|s| s.status = status.into()).is_some(), "{status}");
        }
    }

    /// Codex shares one server between sessions, so its work cannot be seen.
    #[test]
    fn a_codex_session_never_sleeps() {
        for tool in ["codex", "pi", "opencode", "agy", "terminal"] {
            assert!(row_of(|s| s.tool = tool.into()).is_some(), "{tool}");
        }
    }

    #[test]
    fn a_session_with_no_conversation_stays_awake() {
        assert!(row_of(|s| s.agent_session_id.clear()).is_some());
    }

    #[test]
    fn an_archived_or_sleeping_session_is_left_alone() {
        assert!(row_of(|s| s.archived = true).is_some());
        assert!(row_of(|s| s.sleeping = true).is_some());
    }

    #[test]
    fn a_session_with_an_after_turn_action_stays_awake() {
        assert!(row_of(|s| s.after_turn = "archive".into()).is_some());
    }

    #[test]
    fn an_exempt_group_and_those_under_it_stay_awake() {
        let exempt = |list: &str| row(&rested(), list, HOUR, NOW).is_some();
        assert!(exempt("work/api"));
        assert!(exempt("chief, work"));
        assert!(!exempt("chief"));
        assert!(!exempt("wor"));
        assert!(!exempt("work/api/v2"));
        assert!(!exempt(" , "));
    }

    #[test]
    fn a_waiting_message_or_an_owed_notice_keeps_it_awake() {
        assert_eq!(waiting(0, false), None);
        assert!(waiting(1, false).is_some());
        assert!(waiting(0, true).is_some());
    }

    #[test]
    fn a_session_the_user_looks_at_stays_awake() {
        assert!(!looked_at(None));
        assert!(looked_at(Some(&Instant::now())));
        let before = Instant::now().checked_sub(LOOKED_AT);
        assert!(!looked_at(before.as_ref()));
    }

    #[test]
    fn a_child_terminal_is_one_it_owns_or_opened() {
        let terminal = |parent: &str, creator: &str, kind: &str| Session {
            kind: kind.into(),
            parent_id: parent.into(),
            created_by: creator.into(),
            ..Default::default()
        };
        assert!(terminal_of(&terminal("a1", "", "terminal"), "a1"));
        assert!(terminal_of(&terminal("", "a1", "terminal"), "a1"));
        assert!(!terminal_of(&terminal("b2", "b2", "terminal"), "a1"));
        assert!(!terminal_of(&terminal("a1", "", ""), "a1"));
    }

    #[test]
    fn an_attached_or_split_pane_keeps_it_awake() {
        let awake = |line: &str| Pane::parse(line).map(|p| p.awake().is_some());
        assert_eq!(awake("0 1 1 4242 2 20"), Some(false));
        assert_eq!(awake("1 1 1 4242 2 20"), Some(true));
        assert_eq!(awake("0 2 1 4242 2 20"), Some(true));
        assert_eq!(awake("0 1 2 4242 2 20"), Some(true));
        assert_eq!(awake("0 1 1  2 20"), None);
        assert_eq!(awake(""), None);
    }

    #[test]
    fn only_an_empty_composer_lets_it_sleep() {
        let rule = "\u{1b}[38;5;244m────────────\u{1b}[39m";
        let empty = |line: &str, x: usize| empty_composer(&[rule.into(), line.into(), rule.into()], (x, 1));
        let placeholder = "❯\u{a0}\u{1b}[2mTry \"fix lint errors\"\u{1b}[0m";
        assert!(empty(placeholder, 2));
        assert!(empty("❯\u{a0}\u{1b}[7mT\u{1b}[0;2mry it\u{1b}[0m", 2));
        assert!(empty("❯", 2));
        assert!(empty("│ ❯                │", 4));
        assert!(!empty("❯ half a thought", 16));
        // The cursor went back to the start of the draft.
        assert!(!empty("❯ half a thought", 2));
        assert!(!empty("❯ \u{1b}[38;5;2mhalf\u{1b}[39m", 2));
        assert!(!empty("❯ \u{1b}[2m[Image #1]\u{1b}[0m", 2));
        assert!(!empty("❯ [Pasted text #1 +11 lines]", 2));
        assert!(!empty(placeholder, 5));
        assert!(!empty("$ ", 2));
        assert!(!empty("❯ \u{1b}[2m\u{1b}]8;;http://made.up/m\u{1b}\\", 2));
        let below = ["❯".to_string(), "  second line".into(), rule.into(), "  status".into()];
        assert!(!empty_composer(&below, (2, 0)));
        let clear = ["❯".to_string(), String::new(), rule.into(), "  status".into()];
        assert!(empty_composer(&clear, (2, 0)));
        assert!(!empty_composer(&[], (2, 0)));
    }

    /// A launch script, a wrapper, the agent an hour old, and two servers.
    const RESTING: [&str; 7] = [
        "  10     1    01:00:02 sh /tmp/am-launch.sh",
        "  11    10    01:00:02 uv run role.py launch",
        "  12    11    01:00:00 /opt/bin/claude --resume c1",
        "  13    12       59:59 node /opt/qmd mcp",
        "  14    13       59:58 bun /opt/qmd.js",
        "  15    12       59:00 agent-manager mcp",
        "  99     1  2-01:00:00 zsh",
    ];

    fn tree(extra: &[&str]) -> Result<Vec<i32>, String> {
        let all: Vec<Process> = RESTING
            .iter()
            .chain(extra)
            .map(|l| process(l).expect("a line of ps"))
            .collect();
        let mut pids: Vec<i32> = agent_tree(&all, 10, "claude")?.iter().map(|p| p.pid).collect();
        pids.sort_unstable();
        Ok(pids)
    }

    #[test]
    fn only_a_bare_shell_with_no_child_is_idle() {
        for (lines, idle) in [
            (&["10 1 05:00 /bin/zsh"][..], true),
            (&["10 1 05:00 -bash", "20 1 05:00 make"], true),
            (&["10 1 05:00 /bin/zsh", "20 10 00:01 make"], false),
            (&["10 1 05:00 bash build.sh"], false),
            (&["10 1 05:00 claude"], false),
            (&["20 1 05:00 /bin/zsh"], false),
        ] {
            let all: Vec<Process> = lines.iter().map(|l| process(l).expect("a line of ps")).collect();
            assert_eq!(is_idle_shell(&all, 10), idle, "{lines:?}");
        }
    }

    #[test]
    fn a_pane_is_free_only_with_its_shell_in_front_and_no_agent_in_it() {
        for (lines, foreground, want) in [
            (&["10 1 05:00 /bin/zsh"][..], true, PaneUse::Free),
            (&["10 1 05:00 -zsh", "20 10 05:00 gitstatusd"], true, PaneUse::Free),
            (&["10 1 05:00 /bin/zsh", "20 10 00:01 vim notes"], false, PaneUse::Other),
            (
                &["10 1 05:00 zsh", "20 10 00:01 claude --resume c"],
                false,
                PaneUse::Agent,
            ),
            // Stopped with ctrl+z, or behind a wrapper.
            (&["10 1 05:00 zsh", "20 10 00:01 claude"], true, PaneUse::Behind),
            (
                &[
                    "10 1 05:00 sh /t/am-launch-a.sh",
                    "20 10 00:01 sh -c x",
                    "21 20 00:01 python3 /b/claude",
                ],
                false,
                PaneUse::Agent,
            ),
            (&["10 1 05:00 sh /t/tmp/am-launch-a.sh"], true, PaneUse::Launching),
            (
                &["10 1 05:00 sh /t/tmp/am-relaunch-a-1.sh", "20 10 00:01 make"],
                false,
                PaneUse::Launching,
            ),
            (&["10 1 05:00 bash build.sh"], true, PaneUse::Other),
            (&["20 1 05:00 /bin/zsh"], true, PaneUse::Other),
        ] {
            let all: Vec<Process> = lines.iter().map(|l| process(l).expect("a line of ps")).collect();
            assert_eq!(use_of(&all, 10, foreground), want, "{lines:?}");
        }
    }

    #[test]
    fn an_agent_with_only_its_servers_may_sleep() {
        assert_eq!(tree(&[]), Ok(vec![10, 11, 12, 13, 14, 15]));
    }

    #[test]
    fn a_running_background_command_keeps_it_awake() {
        for extra in [
            "20 12 00:05 /bin/zsh -c sleep 600",
            // Any shell, however old and whatever it names.
            "20 12 59:59 sh -c start mcp",
            "20 13 59:59 -bash",
            // No shell: `sh -c` runs a single command in its own place.
            "20 12 59:59 sleep 600",
            "20 12 58:59 node mcp",
            "20 14 10:00 chrome --headless",
        ] {
            assert!(tree(&[extra]).is_err(), "{extra}");
        }
    }

    #[test]
    fn a_tree_that_is_not_understood_keeps_it_awake() {
        assert!(tree(&["20 11 01:00:00 other"]).is_err());
        let all: Vec<Process> = RESTING.iter().filter_map(|l| process(l)).collect();
        assert!(agent_tree(&all, 77, "claude").is_err());
        assert!(agent_tree(&all, 99, "claude").is_err());
        assert!(agent_tree(&all, 10, "codex").is_err());
    }

    #[test]
    fn ps_times_are_read() {
        assert_eq!(age("00:07"), Some(7));
        assert_eq!(age("02:03:04"), Some(7384));
        assert_eq!(age("3-00:00:01"), Some(259_201));
        assert_eq!(age("-"), None);
    }

    /// Off, a heartbeat costs one read of the setting: no other query, no file, no thread.
    #[test]
    fn turned_off_a_pass_is_one_setting_read() {
        use rusqlite::ffi;
        use std::os::raw::{c_int, c_uint, c_void};
        use std::sync::atomic::{AtomicUsize, Ordering};

        static RUN: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn count(_: c_uint, _: *mut c_void, _: *mut c_void, _: *mut c_void) -> c_int {
            RUN.fetch_add(1, Ordering::SeqCst);
            0
        }

        let dir = tempfile::tempdir().unwrap();
        let paths = nanduti_core::paths::Paths {
            home: dir.path().to_path_buf(),
            socket_name: "none".into(),
        };
        let d = Daemon::new(paths, "nanduti".into()).unwrap();
        let old = Session {
            name: "old".into(),
            created_at: 1_000_000_000_000,
            ..rested()
        };
        d.store().insert_session(&old).unwrap();
        // SAFETY: the connection is open, and the callback is static and takes no context.
        let code = unsafe {
            ffi::sqlite3_trace_v2(
                d.store().conn.handle(),
                ffi::SQLITE_TRACE_STMT as c_uint,
                Some(count),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(code, ffi::SQLITE_OK);
        pass(&d);
        assert_eq!(RUN.swap(0, Ordering::SeqCst), 1, "never set");
        d.store().set_setting("sleep_after", "off").unwrap();
        RUN.store(0, Ordering::SeqCst);
        pass(&d);
        assert_eq!(RUN.swap(0, Ordering::SeqCst), 1, "off");
        // The counter does see the queries of a pass that is on.
        d.store().set_setting("sleep_after", "15m").unwrap();
        RUN.store(0, Ordering::SeqCst);
        pass(&d);
        assert!(RUN.load(Ordering::SeqCst) >= 3);
    }

    #[test]
    fn the_test_window_never_turns_sleep_on() {
        assert_eq!(window("60m", None), Some(HOUR));
        assert_eq!(window("60m", Some("2")), Some(Duration::from_secs(2)));
        for off in ["off", ""] {
            assert_eq!(window(off, None), None);
            assert_eq!(window(off, Some("2")), None);
        }
    }
}
