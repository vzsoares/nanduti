//! One tmux control-mode client (`tmux -C`) per daemon: commands go down its
//! stdin and notifications come back as events, so steady state forks nothing.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

/// Hidden session the control client attaches to.
pub const CONTROL_SESSION: &str = "_nanduti_ctl";

/// Session name prefix for agent sessions and terminals.
pub const SESSION_PREFIX: &str = "am_";

pub fn session_name(id: &str) -> String {
    format!("{SESSION_PREFIX}{id}")
}

/// Quote one argument for the tmux command parser.
pub fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains(['\'', '\n', '\r', '\t']) {
        return format!("'{arg}'");
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Build one command line from words; the first word is the command name.
pub fn command_line(words: &[&str]) -> String {
    let mut line = String::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            line.push(' ');
        }
        if i == 0 {
            line.push_str(w);
        } else {
            line.push_str(&quote(w));
        }
    }
    line
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A session was created or destroyed somewhere on the server.
    SessionsChanged,
    /// A window closed (any session).
    WindowClosed(String),
    /// The control client exited; the daemon restarts it.
    Exited,
}

type Reply = Sender<std::result::Result<Vec<String>, String>>;

struct Inner {
    stdin: ChildStdin,
    pending: VecDeque<Reply>,
    /// Set by the reader as it stops: a command queued after that is never answered.
    closed: bool,
}

/// A control-mode connection to one tmux server.
pub struct Control {
    inner: Arc<Mutex<Inner>>,
    child: Mutex<Child>,
    socket: String,
}

/// Where the tmux server lives: `-L <name>`, under `TMUX_TMPDIR` when set.
#[derive(Debug, Clone)]
pub struct Server {
    pub socket: String,
}

impl Server {
    pub fn base_command(&self) -> Command {
        let mut cmd = crate::command("tmux");
        cmd.arg("-u").arg("-L").arg(&self.socket);
        cmd.env_remove("TMUX");
        cmd
    }

    /// Run one tmux command as a child process; used only outside steady
    /// state (startup, attach).
    pub fn run(&self, args: &[&str]) -> Result<String> {
        let out = self
            .base_command()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .context("run tmux")?;
        if !out.status.success() {
            bail!(
                "tmux {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Control {
    /// Start the server if needed and attach a control client to the hidden
    /// session. Events go to `events`.
    pub fn connect(server: &Server, events: Sender<Event>) -> Result<Control> {
        // new-session -A attaches when the session exists. no-output is set at
        // attach: set later, tmux 3.3a can hold every reply behind pane output
        // queued before it.
        let mut child = server
            .base_command()
            .args([
                "-C",
                "new-session",
                "-A",
                "-f",
                "no-output",
                "-s",
                CONTROL_SESSION,
                "-x",
                "200",
                "-y",
                "50",
            ])
            .env("NANDUTI_CONTROL", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("start tmux control client")?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let inner = Arc::new(Mutex::new(Inner {
            stdin,
            pending: VecDeque::new(),
            closed: false,
        }));
        let reader_inner = Arc::clone(&inner);
        thread::Builder::new()
            .name("tmux-control".into())
            .spawn(move || read_loop(BufReader::new(stdout), reader_inner, events))?;
        let ctl = Control {
            inner,
            child: Mutex::new(child),
            socket: server.socket.clone(),
        };
        ctl.run(&["display-message", "-p", "ready"])
            .context("tmux control attach")?;
        ctl.run(&["set-option", "-t", CONTROL_SESSION, "status", "off"]).ok();
        Ok(ctl)
    }

    pub fn socket(&self) -> &str {
        &self.socket
    }

    /// Run one command; returns its output lines.
    pub fn run(&self, words: &[&str]) -> Result<Vec<String>> {
        self.run_line(&command_line(words))
    }

    pub fn run_line(&self, line: &str) -> Result<Vec<String>> {
        let (tx, rx) = mpsc::channel();
        {
            let mut inner = lock(&self.inner);
            if inner.closed {
                bail!("tmux control client exited");
            }
            inner.pending.push_back(tx);
            let res = inner
                .stdin
                .write_all(line.as_bytes())
                .and_then(|_| inner.stdin.write_all(b"\n"));
            if let Err(e) = res.and_then(|_| inner.stdin.flush()) {
                inner.pending.pop_back();
                bail!("tmux control client gone: {e}");
            }
        }
        // No tight timeout: on a loaded host tmux can answer late.
        match rx.recv_timeout(Duration::from_secs(300)) {
            Ok(Ok(lines)) => Ok(lines),
            Ok(Err(e)) => bail!("{e}"),
            Err(_) => bail!("tmux did not answer: {line}"),
        }
    }

    pub fn alive(&self) -> bool {
        if lock(&self.inner).closed {
            return false;
        }
        match self.child.lock() {
            Ok(mut c) => matches!(c.try_wait(), Ok(None)),
            Err(_) => false,
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn read_loop(mut r: impl BufRead, inner: Arc<Mutex<Inner>>, events: Sender<Event>) {
    // The command number from `%begin`; pane text can hold a line like `%end ...`.
    // Flag 1 marks a reply to a command from stdin; the attach's own block is 0.
    let mut block: Option<(String, bool, Vec<String>)> = None;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);
        if let Some((num, ours, lines)) = block.as_mut() {
            let closes = (line.starts_with("%end ") || line.starts_with("%error "))
                && line.split(' ').nth(2) == Some(num.as_str());
            if closes {
                let ok = line.starts_with("%end ");
                let ours = *ours;
                let lines = std::mem::take(lines);
                block = None;
                if ours && let Some(tx) = lock(&inner).pending.pop_front() {
                    let _ = tx.send(if ok { Ok(lines) } else { Err(lines.join("\n")) });
                }
            } else {
                lines.push(line.to_string());
            }
            continue;
        }
        if line.starts_with("%begin ") {
            let mut words = line.split(' ');
            let num = words.nth(2).unwrap_or_default().to_string();
            block = Some((num, words.next() == Some("1"), Vec::new()));
        } else if line.starts_with("%sessions-changed") {
            let _ = events.send(Event::SessionsChanged);
        } else if let Some(rest) = line
            .strip_prefix("%window-close ")
            .or(line.strip_prefix("%unlinked-window-close "))
        {
            let _ = events.send(Event::WindowClosed(rest.to_string()));
        } else if line.starts_with("%exit") {
            break;
        }
    }
    let mut inner = lock(&inner);
    inner.closed = true;
    while let Some(tx) = inner.pending.pop_front() {
        let _ = tx.send(Err("tmux control client exited".into()));
    }
    let _ = events.send(Event::Exited);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_replies_to_our_commands_reach_waiters() {
        let stream = "%begin 1 259 0\n%end 1 259 0\n%sessions-changed\n\
            %begin 1 265 1\nhi\n%end 1 264 1\n%end 1 265 1\n";
        let (tx, rx) = mpsc::channel();
        let (etx, erx) = mpsc::channel();
        let inner = Arc::new(Mutex::new(Inner {
            stdin: Command::new("true")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap()
                .stdin
                .take()
                .unwrap(),
            pending: VecDeque::from([tx]),
            closed: false,
        }));
        read_loop(stream.as_bytes(), inner, etx);
        assert_eq!(rx.recv().unwrap().unwrap(), vec!["hi", "%end 1 264 1"]);
        assert!(matches!(erx.recv(), Ok(Event::SessionsChanged)));
    }

    #[test]
    fn a_command_after_the_reader_stops_fails_at_once() {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let inner = Arc::new(Mutex::new(Inner {
            stdin: child.stdin.take().unwrap(),
            pending: VecDeque::new(),
            closed: false,
        }));
        let (etx, erx) = mpsc::channel();
        read_loop("%exit\n".as_bytes(), Arc::clone(&inner), etx);
        assert!(matches!(erx.recv(), Ok(Event::Exited)));
        let ctl = Control {
            inner,
            child: Mutex::new(child),
            socket: "t".into(),
        };
        assert!(!ctl.alive());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(ctl.run(&["list-panes"]).is_err());
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    #[test]
    fn quote_plain_uses_single_quotes() {
        assert_eq!(quote("a b $X"), "'a b $X'");
    }

    #[test]
    fn quote_escapes_when_single_quote_present() {
        assert_eq!(quote("it's $HOME \"x\" \\"), "\"it's \\$HOME \\\"x\\\" \\\\\"");
        assert_eq!(quote(""), "\"\"");
        assert_eq!(quote("a\nb"), "\"a\\nb\"");
    }
}
