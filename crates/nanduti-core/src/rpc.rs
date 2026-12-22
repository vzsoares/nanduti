//! Client side of the daemon protocol: one JSON object per line over a Unix
//! socket. Requests are `{"method","params","caller"}`; replies are
//! `{"result"}` or `{"error":{"message","code"}}`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::paths::Paths;

/// Who is calling: the agent session the client runs in, if any.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Caller {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The client's pid; the daemon walks its ancestry to a pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    /// `CLAUDE_CODE_SESSION_ID`, looked up in conversation_owners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    /// `$TMUX` and `$TMUX_PANE`, for terminals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
}

impl Caller {
    pub fn from_env() -> Caller {
        Caller {
            session_id: env_nonempty("AGENT_MANAGER_SESSION_ID"),
            cwd: std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()),
            pid: Some(std::process::id().try_into().unwrap_or(0)),
            conversation: env_nonempty("CLAUDE_CODE_SESSION_ID"),
            tmux: env_nonempty("TMUX"),
            pane: env_nonempty("TMUX_PANE"),
        }
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

/// Env a daemon must not inherit from the session that happened to start it.
pub fn inherited_session_env(key: &str) -> bool {
    key.starts_with("AGENT_MANAGER_")
        || key.starts_with("CLAUDE")
        || key == "ZEN_ROLE"
        || key == "TMUX"
        || key == "TMUX_PANE"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub caller: Caller,
    /// The tmux socket the client means; the daemon refuses another.
    #[serde(default)]
    pub socket: String,
}

/// An error the daemon returns; `code` is the CLI exit code to use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub message: String,
    #[serde(default = "one")]
    pub code: i32,
    /// Extra JSON for `--json` refusals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

fn one() -> i32 {
    1
}

impl RpcError {
    pub fn new(message: impl Into<String>) -> RpcError {
        RpcError {
            message: message.into(),
            code: 1,
            data: None,
        }
    }

    pub fn with_code(mut self, code: i32) -> RpcError {
        self.code = code;
        self
    }

    pub fn with_data(mut self, data: Value) -> RpcError {
        self.data = Some(data);
        self
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

impl From<anyhow::Error> for RpcError {
    fn from(e: anyhow::Error) -> RpcError {
        RpcError::new(format!("{e:#}"))
    }
}

impl From<rusqlite::Error> for RpcError {
    fn from(e: rusqlite::Error) -> RpcError {
        RpcError::new(format!("store: {e}"))
    }
}

pub type RpcResult<T = Value> = Result<T, RpcError>;

pub fn reply_line(res: &RpcResult) -> String {
    let v = match res {
        Ok(v) => json!({ "result": v }),
        Err(e) => json!({ "error": e }),
    };
    let mut s = v.to_string();
    s.push('\n');
    s
}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    caller: Caller,
    socket: String,
}

impl Client {
    /// Connect, starting the daemon when nothing listens.
    pub fn connect(paths: &Paths, caller: Caller) -> RpcResult<Client> {
        let sock = paths.daemon_socket();
        let stream = match UnixStream::connect(&sock) {
            Ok(s) => s,
            Err(_) => {
                let child = start_daemon(paths)?;
                wait_for_socket(paths, child, Duration::from_secs(60))?
            }
        };
        let writer = stream
            .try_clone()
            .map_err(|e| RpcError::new(format!("daemon socket: {e}")))?;
        Ok(Client {
            reader: BufReader::new(stream),
            writer,
            caller,
            socket: paths.socket_name.clone(),
        })
    }

    pub fn call(&mut self, method: &str, params: Value) -> RpcResult {
        let req = Request {
            method: method.to_string(),
            params,
            caller: self.caller.clone(),
            socket: self.socket.clone(),
        };
        let mut line = serde_json::to_string(&req).map_err(|e| RpcError::new(e.to_string()))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .map_err(|e| RpcError::new(format!("daemon socket: {e}")))?;
        self.read_reply()
    }

    /// Read the next line: a reply or, after `subscribe`, an event.
    pub fn read_reply(&mut self) -> RpcResult {
        let mut buf = String::new();
        let n = self
            .reader
            .read_line(&mut buf)
            .map_err(|e| RpcError::new(format!("daemon socket: {e}")))?;
        if n == 0 {
            return Err(RpcError::new("nanduti daemon closed the connection"));
        }
        let v: Value = serde_json::from_str(&buf).map_err(|e| RpcError::new(format!("daemon reply: {e}")))?;
        if let Some(err) = v.get("error") {
            let e: RpcError = serde_json::from_value(err.clone()).unwrap_or_else(|_| RpcError::new(err.to_string()));
            return Err(e);
        }
        Ok(v.get("result").cloned().unwrap_or(v))
    }

    pub fn set_read_timeout(&self, d: Option<Duration>) {
        let _ = self.reader.get_ref().set_read_timeout(d);
    }
}

/// One call on a fresh connection.
pub fn call(paths: &Paths, method: &str, params: Value) -> RpcResult {
    Client::connect(paths, Caller::from_env())?.call(method, params)
}

fn start_daemon(paths: &Paths) -> RpcResult<std::process::Child> {
    std::fs::create_dir_all(&paths.home).map_err(|e| RpcError::new(format!("create {}: {e}", paths.home.display())))?;
    let exe = std::env::current_exe().map_err(|e| RpcError::new(format!("find nanduti binary: {e}")))?;
    crate::paths::check_socket(paths, &exe).map_err(RpcError::new)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.daemon_log())
        .map_err(|e| RpcError::new(format!("daemon log: {e}")))?;
    let log2 = log.try_clone().map_err(|e| RpcError::new(e.to_string()))?;
    let mut cmd = Command::new(exe);
    for (k, _) in std::env::vars_os() {
        if inherited_session_env(&k.to_string_lossy()) {
            cmd.env_remove(&k);
        }
    }
    cmd.arg("daemon")
        .env("NANDUTI_HOME", &paths.home)
        .env("NANDUTI_TMUX_SOCKET", &paths.socket_name)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log2);
    // SAFETY: getdtablesize has no preconditions.
    let max_fd = unsafe { libc::getdtablesize() }.clamp(3, FALLBACK_FD_CAP);
    // SAFETY: setsid, close_range and fcntl are async-signal-safe and allocate
    // nothing. setsid detaches the daemon from the caller's terminal and process group.
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            mark_cloexec_from_3(max_fd);
            Ok(())
        });
    }
    cmd.spawn()
        .map_err(|e| RpcError::new(format!("start nanduti daemon: {e}")))
}

/// Upper bound of the per-fd fallback walk; reached only where close_range is missing.
const FALLBACK_FD_CAP: libc::c_int = 1 << 20;

/// Per-fd fallback; fcntl is async-signal-safe.
fn walk_cloexec_from_3(max_fd: libc::c_int) {
    for fd in 3..max_fd {
        // SAFETY: F_SETFD on any integer is memory-safe.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
}

/// Marks every descriptor above stderr close-on-exec so a leaked caller pipe
/// cannot outlive the caller in the daemon or tmux. Marked, not closed: std's
/// exec-error pipe is in this range. Runs between fork and exec.
#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn mark_cloexec_from_3(max_fd: libc::c_int) {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;
    // SAFETY: close_range(3, ~0, CLOEXEC) only sets flags on open descriptors.
    let r = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            !0 as libc::c_uint,
            CLOSE_RANGE_CLOEXEC,
        )
    };
    if r == 0 {
        return;
    }
    // shortcut: kernels before 5.11 or a seccomp filter fall back to a bounded walk, fds past FALLBACK_FD_CAP stay inherited.
    walk_cloexec_from_3(max_fd);
}

/// macOS has no close_range; its descriptor table never exceeds getdtablesize.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
unsafe fn mark_cloexec_from_3(max_fd: libc::c_int) {
    walk_cloexec_from_3(max_fd);
}

fn wait_for_socket(paths: &Paths, mut child: std::process::Child, limit: Duration) -> RpcResult<UnixStream> {
    let sock = paths.daemon_socket();
    let start = Instant::now();
    let mut delay = Duration::from_millis(10);
    let mut exited = false;
    loop {
        if let Ok(s) = UnixStream::connect(&sock) {
            return Ok(s);
        }
        // A daemon that lost the single-instance race exits while the
        // winner, still holding the lock, binds; any other exit is a failure.
        if !exited && let Ok(Some(status)) = child.try_wait() {
            exited = true;
            if !status.success() && !daemon_lost_race(paths) {
                return Err(RpcError::new(format!(
                    "nanduti daemon exited ({status}): {}",
                    last_log_line(paths)
                )));
            }
        }
        if start.elapsed() > limit {
            return Err(RpcError::new(format!(
                "nanduti daemon did not start: {}; see {}",
                last_log_line(paths),
                paths.daemon_log().display()
            )));
        }
        thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(250));
    }
}

fn last_log_line(paths: &Paths) -> String {
    std::fs::read_to_string(paths.daemon_log())
        .unwrap_or_default()
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no log")
        .to_string()
}

/// Whether a live daemon holds the single-instance lock.
fn daemon_lost_race(paths: &Paths) -> bool {
    use std::os::unix::io::AsRawFd;
    let Ok(f) = std::fs::File::open(paths.home.join("daemon.lock")) else {
        return false;
    };
    // SAFETY: flock on an owned, open descriptor; released when f drops.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}
