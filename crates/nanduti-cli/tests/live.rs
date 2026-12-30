//! End-to-end tests against a real daemon and tmux server, each on its own
//! socket dir and state dir, with a fake `claude` from `tests/fixtures`.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Timing tests run alone: their load is the one they generate, not the
/// rest of the suite's daemons and agents.
static SUITE: RwLock<()> = RwLock::new(());

struct Env {
    dir: tempfile::TempDir,
    extra: Vec<(String, String)>,
    _shared: Option<RwLockReadGuard<'static, ()>>,
    _alone: Option<RwLockWriteGuard<'static, ()>>,
    _watchdog: mpsc::Sender<()>,
}

const POPUP_STAND_IN: &str = "popup:";

/// A test still running after this long is hung.
const WATCHDOG: Duration = Duration::from_secs(300);

fn watchdog(dir: PathBuf) -> mpsc::Sender<()> {
    let (tx, rx) = mpsc::channel();
    let name = thread::current().name().unwrap_or("?").to_string();
    thread::spawn(move || {
        if rx.recv_timeout(WATCHDOG) == Err(mpsc::RecvTimeoutError::Timeout) {
            // Not eprintln!: the harness captures it and exit would drop it.
            let _ = writeln!(
                std::io::stderr(),
                "watchdog: {name} hung for {WATCHDOG:?}, fixture {}",
                dir.display()
            );
            teardown(&dir);
            std::process::exit(101);
        }
    });
    tx
}

/// A command with only the fixture's env, so tmux cannot reach the user's server.
fn fixture_cmd(dir: &Path, program: &str) -> Command {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = format!("{}:{}", fixtures.display(), std::env::var("PATH").unwrap_or_default());
    let mut c = Command::new(program);
    c.env_clear()
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .env("PATH", path)
        .env("TMUX_TMPDIR", dir.join("tmux"))
        .env("NANDUTI_HOME", dir.join("home"))
        .env("NANDUTI_TMUX_SOCKET", "ntest")
        .env("SHELL", "/bin/sh")
        .env("TERM", "xterm-256color")
        .env("LANG", "en_US.UTF-8")
        .env("FAKE_CLAUDE_LOG", dir.join("claude.log"))
        .env("FAKE_AGENT_LOG", dir.join("agents.log"))
        .current_dir(dir.join("work"));
    c
}

/// Stops the fixture's daemon and tmux server.
fn teardown(dir: &Path) {
    // A live daemon restarts a killed server, and a client left in a pane
    // restarts a killed daemon, so repeat until neither comes back.
    let alive = |pid: &str| {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    // A spare daemon still starting has no pid in daemon.lock, but holds
    // daemon.log open from its spawn on. `-c` spares any other reader of it.
    let daemons = || {
        let lsof = Command::new("lsof")
            .args(["-a", "-c", "nanduti", "-t"])
            .arg(dir.join("home/daemon.log"))
            .output();
        let pids = match lsof {
            Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "lsof: {e}, a spare daemon may be left");
                std::fs::read_to_string(dir.join("home/daemon.lock")).unwrap_or_default()
            }
        };
        pids.split_whitespace()
            .filter(|p| p.parse::<i32>().is_ok_and(|p| p > 1) && alive(p))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    for _ in 0..5 {
        let live = daemons();
        for pid in &live {
            let _ = Command::new("kill").arg(pid).stderr(Stdio::null()).status();
        }
        until(Duration::from_secs(5), || !live.iter().any(|p| alive(p)));
        let _ = fixture_cmd(dir, "tmux").args(["-L", "ntest", "kill-server"]).output();
        if live.is_empty() {
            break;
        }
    }
}

fn until(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    f()
}

impl Env {
    fn new() -> Env {
        Env::in_slot(Some(SUITE.read().unwrap_or_else(PoisonError::into_inner)), None)
    }

    fn timed() -> Env {
        Env::in_slot(None, Some(SUITE.write().unwrap_or_else(PoisonError::into_inner)))
    }

    fn in_slot(shared: Option<RwLockReadGuard<'static, ()>>, alone: Option<RwLockWriteGuard<'static, ()>>) -> Env {
        let dir = tempfile::Builder::new()
            .prefix("nt")
            .tempdir_in("/tmp")
            .expect("tempdir");
        for sub in ["tmux", "home", "work"] {
            std::fs::create_dir_all(dir.path().join(sub)).expect("mkdir");
        }
        let _watchdog = watchdog(dir.path().to_path_buf());
        Env {
            _watchdog,
            dir,
            extra: Vec::new(),
            _shared: shared,
            _alone: alone,
        }
    }

    fn with(mut self, k: &str, v: &str) -> Env {
        self.extra.push((k.into(), v.into()));
        self
    }

    /// `HOME` inside the fixture, so no lookup reaches the user's files.
    fn own_home(self) -> Env {
        let home = self.dir.path().display().to_string();
        self.with("HOME", &home)
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("claude.log")
    }

    fn base(&self, program: &str) -> Command {
        let mut c = fixture_cmd(self.dir.path(), program);
        for (k, v) in &self.extra {
            c.env(k, v);
        }
        c
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = self.base(env!("CARGO_BIN_EXE_nanduti"));
        c.args(args);
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run nanduti")
    }

    /// Runs nanduti from inside `caller`'s pane (the fake agent's `$ ` hook),
    /// so the daemon finds the caller by process ancestry.
    fn run_as(&self, caller: &str, args: &[&str]) -> Output {
        let mut cmd = format!("'{}'", env!("CARGO_BIN_EXE_nanduti"));
        for a in args {
            cmd.push(' ');
            cmd.push_str(&format!("'{}'", a.replace('\'', "'\\''")));
        }
        self.shell_as(caller, &cmd)
    }

    /// `send` with a body too long to type into the pane: the pane's shell
    /// reads it from a file.
    fn send_file_as(&self, caller: &str, to: &str, body: &str) -> Output {
        static N: AtomicUsize = AtomicUsize::new(0);
        let file = self
            .dir
            .path()
            .join(format!("body-{}", N.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&file, body).expect("write body");
        self.shell_as(
            caller,
            &format!(
                "'{}' send {to} \"$(cat '{}')\" --json",
                env!("CARGO_BIN_EXE_nanduti"),
                file.display()
            ),
        )
    }

    /// Runs a shell command line from inside `caller`'s pane.
    fn shell_as(&self, caller: &str, line: &str) -> Output {
        self.pane_env_as(
            caller,
            &format!(
                "export NANDUTI_HOME='{}' NANDUTI_TMUX_SOCKET=ntest TMUX_TMPDIR='{}'; {line}",
                self.home().display(),
                self.dir.path().join("tmux").display()
            ),
        )
    }

    /// Runs a shell command line in `caller`'s pane with only the env the pane has.
    fn pane_env_as(&self, caller: &str, line: &str) -> Output {
        static N: AtomicUsize = AtomicUsize::new(0);
        let marker = format!(" #run{}", N.fetch_add(1, Ordering::Relaxed));
        let cmd = format!("$ {line}{marker}");
        // Keys typed before the agent puts its tty in cbreak mode are flushed.
        let ready = ["idle", "finished", "working", "submitted", "waiting"];
        assert_ne!(
            self.wait_status(caller, &ready, Duration::from_secs(20)),
            "starting",
            "{caller} never started"
        );
        let pane = format!("am_{caller}:^.0");
        assert!(
            self.tmux(&["send-keys", "-t", &pane, "-l", &cmd]).status.success(),
            "no pane for {caller}"
        );
        self.tmux(&["send-keys", "-t", &pane, "Enter"]);
        let start = Instant::now();
        loop {
            if let Some(v) = self
                .typed()
                .into_iter()
                .find(|v| v["ran"].as_str().is_some_and(|r| r.ends_with(&marker)))
            {
                let code = i32::try_from(v["code"].as_i64().unwrap_or(1)).unwrap_or(1);
                return Output {
                    status: ExitStatus::from_raw(code << 8),
                    stdout: v["stdout"].as_str().unwrap_or("").as_bytes().to_vec(),
                    stderr: v["stderr"].as_str().unwrap_or("").as_bytes().to_vec(),
                };
            }
            assert!(start.elapsed() < Duration::from_secs(60), "{caller} never ran {line}");
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut a = args.to_vec();
        a.push("--json");
        serde_json::from_str(&self.ok(&a)).expect("json output")
    }

    fn tmux(&self, args: &[&str]) -> Output {
        let mut c = self.base("tmux");
        c.arg("-L").arg("ntest").args(args);
        c.output().expect("run tmux")
    }

    fn session(&self, id: &str) -> Value {
        let all = self.json(&["sessions", "--all"]);
        all.as_array()
            .and_then(|a| a.iter().find(|s| s["id"] == id))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn spawn(&self, name: &str, prompt: &str) -> String {
        let mut args = vec!["spawn", "--name", name];
        if !prompt.is_empty() {
            args.extend(["--prompt", prompt]);
        }
        self.json(&args)["id"].as_str().expect("id").to_string()
    }

    fn wait_status(&self, id: &str, want: &[&str], limit: Duration) -> String {
        let start = Instant::now();
        loop {
            let s = self.session(id)["status"].as_str().unwrap_or("").to_string();
            if want.contains(&s.as_str()) || start.elapsed() > limit {
                return s;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn until(&self, limit: Duration, f: impl FnMut() -> bool) -> bool {
        until(limit, f)
    }

    fn typed(&self) -> Vec<Value> {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    fn agent_logs(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("agents.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Prompts that carry messages; one can carry several.
    fn envelopes(&self) -> Vec<String> {
        self.typed()
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .filter(|t| t.contains("[agent-manager] Message from"))
            .collect()
    }

    fn status_of(&self, caller: &str, msg: i64) -> Value {
        let o = self.run_as(caller, &["message-status", &msg.to_string(), "--json"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).expect("json")
    }

    /// Runs the TUI in a 160x40 tmux session `tui` on the test server.
    fn start_tui(&self) {
        self.start_tui_with("", "fake-editor");
    }

    /// `before` is shell text the pane runs ahead of the TUI.
    fn start_tui_with(&self, before: &str, editor: &str) {
        self.start_tui_in(before, editor, "");
    }

    /// `keep` is further `env` words, taken from the pane's shell. An `editor`
    /// after [`POPUP_STAND_IN`] gets the `fixtures/popup` tmux.
    fn start_tui_in(&self, before: &str, editor: &str, keep: &str) {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut path = format!("{}:{}", fixtures.display(), std::env::var("PATH").unwrap_or_default());
        if editor.starts_with(POPUP_STAND_IN) {
            path = format!("{}:{path}", fixtures.join("popup").display());
        }
        let editor = editor.strip_prefix(POPUP_STAND_IN).unwrap_or(editor);
        let vars = [
            ("PATH", path),
            ("HOME", std::env::var("HOME").unwrap_or_default()),
            ("TMUX_TMPDIR", self.dir.path().join("tmux").display().to_string()),
            ("NANDUTI_HOME", self.home().display().to_string()),
            ("NANDUTI_TMUX_SOCKET", "ntest".into()),
            ("TERM", "xterm-256color".into()),
            ("LANG", "en_US.UTF-8".into()),
            ("EDITOR", editor.into()),
            ("FAKE_EDITOR_TEXT", "build the thing".into()),
            ("FAKE_NVIM_REVIEW", "src.txt:2: use three".into()),
            ("FAKE_CLAUDE_LOG", self.log().display().to_string()),
        ];
        let mut cmd = format!("{before}env -i{keep}");
        for (k, v) in &vars {
            cmd.push_str(&format!(" {k}='{v}'"));
        }
        cmd.push_str(&format!(" '{}' tui", env!("CARGO_BIN_EXE_nanduti")));
        let o = self.tmux(&[
            "new-session",
            "-d",
            "-s",
            "tui",
            "-x",
            "160",
            "-y",
            "40",
            "-c",
            self.work().to_str().expect("utf8"),
            &cmd,
            // In one call, so that no output comes before the pipe.
            ";",
            "pipe-pane",
            "-t",
            "tui",
            &format!("cat >> '{}'", self.tui_output().display()),
        ]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    /// All that the TUI's pane was sent.
    fn tui_output(&self) -> PathBuf {
        self.dir.path().join("tui.out")
    }

    /// Whether the TUI's pane brackets pastes, and its cursor style. Read from
    /// its output: tmux 3.4 has no format for either.
    fn tui_modes(&self) -> (bool, String) {
        let sent = String::from_utf8_lossy(&std::fs::read(self.tui_output()).unwrap_or_default()).into_owned();
        let brackets = sent.rfind("\x1b[?2004h") > sent.rfind("\x1b[?2004l");
        let style = sent.rmatch_indices(" q").find_map(|(at, _)| {
            let (_, n) = sent[..at].rsplit_once("\x1b[")?;
            n.parse::<u8>().is_ok().then(|| n.to_string())
        });
        (brackets, style.unwrap_or_else(|| "0".into()))
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if thread::panicking() {
            for f in [self.home().join("daemon.log"), self.log()] {
                let text = std::fs::read_to_string(&f).unwrap_or_default();
                let tail: Vec<&str> = text.lines().rev().take(30).collect();
                eprintln!(
                    "--- {}\n{}",
                    f.display(),
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }
        }
        teardown(self.dir.path());
    }
}

fn send_as(e: &Env, caller: &str, to: &str, body: &str) -> Value {
    let o = e.run_as(caller, &["send", to, body, "--json"]);
    assert!(o.status.success(), "send: {}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).expect("json")
}

#[test]
fn delivery_waits_for_rest_and_types_once() {
    let e = Env::new().with("FAKE_CLAUDE_TURN", "2");
    let sender = e.spawn("sender", "");
    let target = e.spawn("target", "long task");
    assert_eq!(e.wait_status(&target, &["working"], Duration::from_secs(10)), "working");
    let r = send_as(&e, &sender, &target, "please rebase");
    let id = r["message_id"].as_i64().expect("message id");
    assert_eq!(r["queue_position"], 1);
    assert_eq!(e.status_of(&sender, id)["state"], "queued");
    assert!(e.envelopes().is_empty(), "typed while the target was working");
    assert!(e.until(Duration::from_secs(15), || e.status_of(&sender, id)["state"]
        == "delivered"));
    // Delivered is set at Enter; the agent logs the turn after its submit hook.
    assert!(e.until(Duration::from_secs(10), || !e.envelopes().is_empty()));
    let env = e.envelopes();
    assert_eq!(env.len(), 1, "{env:?}");
    assert!(env[0].contains(&format!("\"sender\" (session {sender})")));
    assert!(env[0].contains("\nplease rebase\n"));
    assert!(env[0].ends_with(&format!(
        "reply with the send_session tool, session_id \"{sender}\". If the work is done, stop."
    )));
    thread::sleep(Duration::from_secs(3));
    assert_eq!(e.envelopes().len(), 1, "typed twice");
}

#[test]
fn codex_permission_is_visible_and_blocks_delivery_at_rest() {
    let e = Env::new();
    let trigger = e.dir.path().join("permission");
    let agent_log = e.dir.path().join("agents.log");
    let sender = e.spawn("sender", "");
    let target = e.json(&[
        "spawn",
        "--name",
        "codex-target-with-a-long-name",
        "--tool",
        "codex",
        "--launch-env",
        &format!("FAKE_AGENT_LOG={}", agent_log.display()),
        "--launch-env",
        &format!("FAKE_CODEX_PERMISSION={}", trigger.display()),
    ]);
    let target = target["id"].as_str().unwrap();
    // Pane-polled tools reach `finished` at the 10 s heartbeat, so 15 s was too tight under load.
    assert_eq!(
        e.wait_status(target, &["finished"], Duration::from_secs(25)),
        "finished"
    );
    let paths = nanduti_core::paths::Paths {
        home: e.home(),
        socket_name: "ntest".into(),
    };
    let mut client = nanduti_core::rpc::Client::connect(&paths, nanduti_core::rpc::Caller::default()).unwrap();
    e.start_tui();
    e.tmux(&["resize-window", "-t", "tui", "-x", "42", "-y", "40"]);
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    for status in ["finished", "idle"] {
        if status == "idle" {
            client.call("tui.ack", json!({"id":target})).unwrap();
        }
        std::fs::write(&trigger, "").unwrap();
        assert!(
            e.until(Duration::from_secs(5), || e.session(target)["permission_pending"]
                == true)
        );
        assert_eq!(e.session(target)["status"], status);
        assert!(
            e.until(Duration::from_secs(5), || screen().contains("PERM!")),
            "{}",
            screen()
        );
        let denied = client.call("tui.type", json!({"id":target,"text":"do not type this"}));
        assert!(denied.unwrap_err().message.contains("waiting for permission"));
        let msg = send_as(&e, &sender, target, &format!("queued until dismissal while {status}"))["message_id"]
            .as_i64()
            .unwrap();
        let held = e.status_of(&sender, msg);
        assert_eq!(held["state"], "held");
        assert!(held["reason"].as_str().unwrap().contains("sitting on a dialog"));
        assert!(
            e.agent_logs()
                .iter()
                .all(|entry| entry.get("permission_input").is_none())
        );
        std::fs::remove_file(&trigger).unwrap();
        assert!(
            e.until(Duration::from_secs(5), || e.session(target)["permission_pending"]
                == false)
        );
        assert!(
            e.until(Duration::from_secs(5), || !screen().contains("PERM!")),
            "{}",
            screen()
        );
        assert!(e.until(Duration::from_secs(15), || e.status_of(&sender, msg)["state"]
            == "delivered"));
        assert!(
            e.agent_logs()
                .iter()
                .all(|entry| entry.get("permission_input").is_none())
        );
        assert_eq!(
            e.wait_status(target, &["finished"], Duration::from_secs(15)),
            "finished"
        );
    }
}

/// A session with a prompt drawn as Claude draws it, and mail queued for it.
fn at_a_prompt(e: &Env, how: &str) -> (String, String, i64) {
    let sender = e.spawn("sender", "");
    let target = e.spawn("target", &format!("REALPERM {how}"));
    assert_eq!(e.wait_status(&target, &["waiting"], Duration::from_secs(10)), "waiting");
    let id = send_as(e, &sender, &target, "are you there")["message_id"]
        .as_i64()
        .expect("id");
    assert_eq!(e.status_of(&sender, id)["state"], "held");
    (sender, target, id)
}

fn press(e: &Env, id: &str, key: &str) {
    e.tmux(&["send-keys", "-t", &format!("am_{id}:^.0"), key]);
}

#[test]
fn an_open_prompt_stays_red_and_takes_no_message() {
    let e = Env::new();
    let (sender, target, id) = at_a_prompt(&e, "open");
    // Longer than a still screen takes to count as at rest.
    thread::sleep(Duration::from_secs(14));
    assert_eq!(e.session(&target)["status"], "waiting");
    assert_eq!(e.status_of(&sender, id)["state"], "held");
    assert!(e.envelopes().is_empty());
}

#[test]
fn accepting_clears_red_while_the_command_still_runs() {
    let e = Env::new();
    let (sender, target, id) = at_a_prompt(&e, "accept");
    press(&e, &target, "1");
    assert_eq!(e.wait_status(&target, &["working"], Duration::from_secs(6)), "working");
    thread::sleep(Duration::from_secs(8));
    assert_eq!(e.session(&target)["status"], "working");
    assert_eq!(e.status_of(&sender, id)["state"], "queued");
    assert!(e.envelopes().is_empty());
    assert!(e.until(Duration::from_secs(30), || !e.envelopes().is_empty()));
}

/// The queued message reaches the session once the prompt is gone.
fn closes_to_rest(how: &str, key: &str) {
    let e = Env::new();
    let (sender, target, id) = at_a_prompt(&e, how);
    press(&e, &target, key);
    assert!(e.until(Duration::from_secs(10), || e.status_of(&sender, id)["state"]
        == "delivered"));
    assert_eq!(e.envelopes().len(), 1);
    assert_ne!(e.session(&target)["status"], "waiting");
}

#[test]
fn refusing_a_prompt_clears_red_and_releases_mail() {
    closes_to_rest("refuse", "4");
}

#[test]
fn declining_a_question_clears_red_and_releases_mail() {
    closes_to_rest("decline", "Escape");
}

#[test]
fn a_prompt_that_expires_clears_red() {
    let e = Env::new();
    let (_, target, _) = at_a_prompt(&e, "expire");
    assert_eq!(e.wait_status(&target, &["working"], Duration::from_secs(12)), "working");
}

/// The draft is cleared with the dialog still open, and the status is then
/// set to rest by hand, standing in for a screen misread as closed.
fn misread_as_closed(e: &Env, id: &str) {
    press(e, id, "C-u");
    thread::sleep(Duration::from_secs(1));
    std::fs::write(e.home().join("hooks").join(format!("{id}.status")), "idle").expect("status");
    assert_eq!(e.wait_status(id, &["idle"], Duration::from_secs(6)), "idle");
}

#[test]
fn a_dialog_over_a_draft_stays_red_and_takes_nothing() {
    let e = Env::new();
    let (sender, target, id) = at_a_prompt(&e, "draft");
    e.tmux(&["resize-window", "-t", &format!("am_{target}"), "-x", "40", "-y", "12"]);
    thread::sleep(Duration::from_secs(14));
    assert_eq!(e.session(&target)["status"], "waiting");
    misread_as_closed(&e, &target);
    let at = e.tmux(&[
        "display-message",
        "-p",
        "-t",
        &format!("am_{target}:^.0"),
        "#{cursor_x}",
    ]);
    assert_eq!(String::from_utf8_lossy(&at.stdout).trim(), "1");
    // Longer than a heartbeat, which retries held mail.
    thread::sleep(HEARTBEAT);
    let st = e.status_of(&sender, id);
    assert_eq!(st["state"], "held", "{st}");
    assert!(
        st["reason"].as_str().unwrap_or("").contains("is sitting on a dialog"),
        "{st}"
    );
    assert!(e.envelopes().is_empty());
    assert!(e.agent_logs().iter().all(|l| l.get("prompt_closed_by").is_none()));
    press(&e, &target, "4");
    assert!(e.until(Duration::from_secs(30), || e.status_of(&sender, id)["state"]
        == "delivered"));
}

#[test]
fn a_dialog_opening_mid_paste_is_not_answered_and_the_text_is_reported() {
    let e = Env::new();
    let sender = e.spawn("sender", "");
    let queued = e.spawn("queued", "");
    let typed = e.spawn("typed", "");
    let id = send_as(&e, &sender, &queued, "DIALOGNOW queued")["message_id"]
        .as_i64()
        .expect("id");
    assert!(
        e.until(Duration::from_secs(20), || e.status_of(&sender, id)["state"]
            == "unsubmitted"),
        "{}",
        e.status_of(&sender, id)
    );
    let paths = nanduti_core::paths::Paths {
        home: e.home(),
        socket_name: "ntest".into(),
    };
    let mut client = nanduti_core::rpc::Client::connect(&paths, nanduti_core::rpc::Caller::default()).expect("connect");
    let refused = client.call("tui.type", json!({"id": typed, "text": "DIALOGNOW typed"}));
    let why = refused.expect_err("typed under a dialog").message;
    assert!(why.contains("may still be in the prompt"), "{why}");
    let keys: Vec<String> = e
        .agent_logs()
        .iter()
        .filter_map(|l| l["dialog_keys"].as_str().map(str::to_string))
        .collect();
    assert!(keys.iter().all(|k| !k.contains('\r')), "{keys:?}");
}

#[test]
fn a_session_is_not_killed_under_an_open_dialog() {
    let e = Env::new();
    let target = e.spawn("target", "REALPERM draft");
    assert_eq!(e.wait_status(&target, &["waiting"], Duration::from_secs(10)), "waiting");
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    db.busy_timeout(Duration::from_secs(10)).expect("timeout");
    db.execute(
        "UPDATE sessions SET after_turn = 'kill', after_turn_at = ?2 WHERE id = ?1",
        rusqlite::params![target, nanduti_core::store::now_ns()],
    )
    .expect("ask");
    misread_as_closed(&e, &target);
    thread::sleep(HEARTBEAT);
    assert_eq!(e.session(&target)["running"], true);
    press(&e, &target, "4");
    assert!(e.until(Duration::from_secs(30), || e.session(&target)["running"] == false));
}

#[test]
fn a_resting_claude_still_gets_its_mail() {
    let e = Env::new();
    let sender = e.spawn("sender", "");
    for (n, kind) in ["plain", "vim", "suggestion"].into_iter().enumerate() {
        let target = e.spawn(kind, &format!("REALIDLE {kind}"));
        assert_eq!(
            e.wait_status(&target, &["finished"], Duration::from_secs(10)),
            "finished"
        );
        let id = send_as(&e, &sender, &target, &format!("hello {kind}"))["message_id"]
            .as_i64()
            .expect("id");
        assert!(
            e.until(Duration::from_secs(20), || e.status_of(&sender, id)["state"]
                == "delivered"),
            "{kind}: {}",
            e.status_of(&sender, id)
        );
        assert_eq!(e.envelopes().len(), n + 1);
    }
}

#[test]
fn never_typed_onto_a_permission_prompt() {
    let e = Env::new();
    let sender = e.spawn("sender", "");
    let target = e.spawn("target", "ASKPERM now");
    assert_eq!(e.wait_status(&target, &["waiting"], Duration::from_secs(10)), "waiting");
    let id = send_as(&e, &sender, &target, "are you there")["message_id"]
        .as_i64()
        .expect("id");
    let st = e.status_of(&sender, id);
    assert_eq!(st["state"], "held");
    assert!(
        st["reason"].as_str().unwrap_or("").contains("is sitting on a dialog"),
        "{st}"
    );
    thread::sleep(Duration::from_secs(3));
    assert!(e.envelopes().is_empty());
    let target_pane = format!("am_{target}:^.0");
    e.tmux(&["send-keys", "-t", &target_pane, "1"]);
    assert!(
        e.until(Duration::from_secs(10), || e.status_of(&sender, id)["state"]
            == "delivered"),
        "{}\n{}",
        e.status_of(&sender, id),
        std::fs::read_to_string(e.home().join("daemon.log")).unwrap_or_default()
    );
    // Delivered is set at Enter; the agent logs the turn after its submit hook.
    assert!(e.until(Duration::from_secs(10), || !e.envelopes().is_empty()));
    assert_eq!(e.envelopes().len(), 1);
}

#[test]
fn a_draft_in_the_composer_holds_delivery() {
    let e = Env::new();
    let sender = e.spawn("sender", "");
    let target = e.spawn("target", "");
    assert_eq!(e.wait_status(&target, &["idle"], Duration::from_secs(10)), "idle");
    let pane = format!("am_{target}:^.0");
    e.tmux(&["send-keys", "-t", &pane, "-l", "half a thought"]);
    thread::sleep(Duration::from_millis(300));
    let id = send_as(&e, &sender, &target, "status?")["message_id"]
        .as_i64()
        .expect("id");
    let st = e.status_of(&sender, id);
    assert_eq!(st["state"], "held", "{st}");
    assert!(st["reason"].as_str().unwrap_or("").contains("has text in its prompt"));
    thread::sleep(Duration::from_secs(3));
    assert!(e.envelopes().is_empty(), "typed onto a draft");
    for _ in 0.."half a thought".len() {
        e.tmux(&["send-keys", "-t", &pane, "BSpace"]);
    }
    assert!(e.until(Duration::from_secs(10), || e.status_of(&sender, id)["state"]
        == "delivered"));
}

#[test]
fn send_limits_dedupe_and_pacing() {
    let e = Env::new().with("FAKE_CLAUDE_TURN", "30");
    let sender = e.spawn("sender", "");
    let target = e.spawn("target", "busy");
    let long = "x".repeat(65537);
    let o = e.send_file_as(&sender, &target, &long);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).trim(),
        "agent-manager: message is 65537 bytes, over the 65536 byte limit; shorten it to the instruction and point the agent at a file or a task for the detail"
    );
    let o = e.send_file_as(&sender, &target, &"y".repeat(65536));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = e.send_file_as(&sender, &target, &"y".repeat(65536));
    assert!(String::from_utf8_lossy(&o.stderr).contains("an identical message is already queued or was just sent"));
    for i in 0..9 {
        assert!(e.run_as(&sender, &["send", &target, &format!("m{i}")]).status.success());
    }
    let o = e.run_as(&sender, &["send", &target, "m10"]);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("too many of your messages are already waiting for this session")
    );
    let o = e.run_as(&sender, &["send", &sender, "me"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("a session cannot message itself"));
}

/// An idle session whose composer holds a draft, so its mail waits.
fn spawn_with_draft(e: &Env, name: &str) -> (String, String) {
    let id = e.spawn(name, "");
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(10)), "idle");
    let pane = format!("am_{id}:^.0");
    e.tmux(&["send-keys", "-t", &pane, "-l", "draft"]);
    assert!(e.until(Duration::from_secs(5), || {
        String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", &pane]).stdout).contains("draft")
    }));
    (id, pane)
}

fn clear_draft(e: &Env, pane: &str) {
    for _ in 0.."draft".len() {
        e.tmux(&["send-keys", "-t", pane, "BSpace"]);
    }
}

#[test]
fn a_cancelled_message_is_kept_and_never_typed() {
    let e = Env::new();
    let sender = e.spawn("sender", "");
    let (target, pane) = spawn_with_draft(&e, "target");
    let old = send_as(&e, &sender, &target, "use port 1")["message_id"]
        .as_i64()
        .expect("id");
    let cancel = || e.run_as(&sender, &["cancel-message", &old.to_string()]);
    assert!(cancel().status.success());
    assert!(String::from_utf8_lossy(&cancel().stderr).contains("is already cancelled"));
    let st = e.status_of(&sender, old);
    assert_eq!(st["state"], "cancelled", "{st}");
    fits_message_status_schema(&st);
    let o = e.run_as(&sender, &["wait", &target, "--timeout", "3s", "--json"]);
    let waited: Value = serde_json::from_slice(&o.stdout).expect("json");
    assert_eq!(waited["outcome"], "reached", "wait counts the cancelled message");
    let again = send_as(&e, &sender, &target, "use port 1")["message_id"]
        .as_i64()
        .expect("same text again");
    clear_draft(&e, &pane);
    assert!(e.until(Duration::from_secs(20), || e.status_of(&sender, again)["state"]
        == "delivered"));
    assert!(e.until(Duration::from_secs(10), || !e.envelopes().is_empty()));
    assert_eq!(e.envelopes().len(), 1);
    assert_eq!(e.status_of(&sender, old)["state"], "cancelled");
}

#[test]
fn a_caller_with_no_session_takes_back_any_queued_message() {
    let e = Env::new();
    let (sender, other) = (e.spawn("sender", ""), e.spawn("other", ""));
    let (target, pane) = spawn_with_draft(&e, "target");
    let id_of = |v: &Value| v["message_id"].as_i64().expect("id").to_string();
    let theirs = id_of(&send_as(&e, &sender, &target, "taken-body"));
    let kept = id_of(&send_as(&e, &sender, &target, "kept-body"));
    let users = send_from_outside(&e, &target, "user-body").to_string();

    for id in [&theirs, &users] {
        let o = e.run_as(&other, &["cancel-message", id]);
        assert!(!o.status.success());
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("was not sent by this session"), "{err}");
    }
    for id in [&theirs, &users] {
        let v = e.json(&["cancel-message", id]);
        assert_eq!((&v["session_id"], &v["taken_back"]), (&json!(target), &json!(true)));
    }
    let o = e.run(&["cancel-message", &theirs]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("is already cancelled"));
    let o = e.run(&["cancel-message", "999"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("message 999 does not exist"));
    let st = e.status_of(&sender, theirs.parse().expect("number"));
    assert_eq!(st["state"], "cancelled");
    assert!(
        st["reason"]
            .as_str()
            .expect("reason")
            .starts_with("the user took it back"),
        "{st}"
    );
    fits_message_status_schema(&st);

    clear_draft(&e, &pane);
    assert!(e.until(Duration::from_secs(20), || times_typed(&e, "kept-body") == 1));
    let o = e.run(&["cancel-message", &kept]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("so it cannot be cancelled"));
    assert_eq!(times_typed(&e, "taken-body") + times_typed(&e, "user-body"), 0);
}

/// The three callers that count as sessions: the desk cockpit takes back any
/// queued message; another terminal running the same command and an agent do not.
#[test]
fn only_the_verified_cockpit_takes_back_from_inside_a_session() {
    let e = Env::new();
    let bin = e.dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    std::os::unix::fs::symlink("/bin/bash", bin.join("zen-inbox")).expect("link bash");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = format!(
        "{}:{}:{}",
        bin.display(),
        fixtures.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let e = e.with("PATH", &path);
    let (sender, agent) = (e.spawn("sender", ""), e.spawn("agent", ""));
    let (target, _) = spawn_with_draft(&e, "target");
    let id = send_as(&e, &sender, &target, "taken-body")["message_id"]
        .as_i64()
        .expect("id");
    let o = e.run_as(&agent, &["cancel-message", &id.to_string()]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("was not sent by this session"), "{err}");

    let out = e.dir.path().join("cancel");
    let read = |name: &str| std::fs::read_to_string(format!("{}.{name}", out.display())).unwrap_or_default();
    let ran = |name: &str| e.until(Duration::from_secs(30), || !read(&format!("{name}.code")).is_empty());
    let watch = |name: &str, id: i64| {
        let dir = e.work().join(name);
        std::fs::create_dir_all(&dir).expect("terminal dir");
        std::fs::write(
            dir.join("watch"),
            format!(
                "export NANDUTI_HOME='{home}' NANDUTI_TMUX_SOCKET=ntest TMUX_TMPDIR='{tmux}'\n\
                 '{exe}' cancel-message {id} --json > '{out}.{name}' 2>&1\n\
                 echo $? > '{out}.{name}.code'\n",
                home = e.home().display(),
                tmux = e.dir.path().join("tmux").display(),
                exe = env!("CARGO_BIN_EXE_nanduti"),
                out = out.display(),
            ),
        )
        .expect("watch script");
        dir
    };

    // A process that outlives its shell has no pane among its parents.
    let orphan = watch("orphan", id).join("watch");
    e.shell_as(
        &agent,
        &format!("(sleep 1; /bin/sh '{}') >/dev/null 2>&1 &", orphan.display()),
    );
    assert!(ran("orphan"), "the orphan never ran");
    assert!(
        read("orphan").contains("was not sent by this session"),
        "{}",
        read("orphan")
    );

    let mut terminals = Vec::new();
    for name in ["helper", "cockpit"] {
        let dir = watch(name, id);
        terminals.push(json!({ "name": name, "group": "chief", "directory": dir, "command": "zen-inbox watch" }));
        let config = json!({
            "version": 1,
            "groups": [{ "name": "chief", "path": e.work() }],
            "terminals": terminals,
        });
        for flags in [&[][..], &["--terminals"]] {
            let o = import_json(&e, flags, &config);
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
        assert!(ran(name), "{name} never ran");
        if name == "helper" {
            assert!(read(name).contains("was not sent by this session"), "{}", read(name));
            assert_ne!(e.status_of(&sender, id)["state"], "cancelled");
        } else {
            assert_eq!(read("cockpit.code").trim(), "0", "{}", read(name));
            let v: Value = serde_json::from_str(&read(name)).expect("json");
            assert_eq!(v["taken_back"], true);
            assert_eq!(e.status_of(&sender, id)["state"], "cancelled");
        }
    }

    // The user's own entry vouches for a second terminal of that name.
    let id = send_as(&e, &sender, &target, "agent-made")["message_id"]
        .as_i64()
        .expect("id");
    let dir = watch("fake", id);
    let made = e.run_as(
        &agent,
        &[
            "terminal",
            "create",
            "--name",
            "cockpit",
            "--group",
            "chief",
            "--nest=false",
            "--directory",
            &dir.display().to_string(),
            "--json",
        ],
    );
    let made: Value = serde_json::from_slice(&made.stdout).expect("terminal");
    let pane = format!("am_{}:^.0", made["id"].as_str().expect("terminal id"));
    e.tmux(&["send-keys", "-t", &pane, "zen-inbox watch", "Enter"]);
    assert!(ran("fake"), "the agent's cockpit never ran");
    assert!(
        read("fake").contains("was not sent by this session"),
        "{}",
        read("fake")
    );
    assert_ne!(e.status_of(&sender, id)["state"], "cancelled");
    assert_eq!(times_typed(&e, "taken-body"), 0);
}

/// Where a lost message was taken back and sent on, the original must not follow.
#[test]
fn a_restored_session_does_not_get_what_was_taken_back() {
    let e = Env::new();
    let (target, _) = spawn_with_draft(&e, "target");
    let taken = send_from_outside(&e, &target, "forwarded-body");
    send_from_outside(&e, &target, "waiting-body");
    e.ok(&["kill", &target]);
    e.ok(&["archive", &target, "--force"]);
    e.ok(&["cancel-message", &taken.to_string()]);
    e.ok(&["archive", &target, "--restore"]);
    e.ok(&["revive", &target]);
    assert!(e.until(Duration::from_secs(20), || times_typed(&e, "waiting-body") == 1));
    assert_eq!(times_typed(&e, "forwarded-body"), 0);
}

/// A session started from inside `parent`'s pane, once its first turn ended.
fn spawn_from(e: &Env, parent: &str, name: &str) -> String {
    let o = e.run_as(parent, &["spawn", "--name", name, "--prompt", "made-up work", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: Value = serde_json::from_slice(&o.stdout).expect("json");
    let id = v["id"].as_str().expect("id").to_string();
    assert_eq!(v["spawned_by"], parent);
    assert_eq!(e.wait_status(&id, &["finished"], Duration::from_secs(20)), "finished");
    id
}

/// Makes the session's rest look `secs` old.
fn rest_for(e: &Env, id: &str, secs: i64) {
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    db.busy_timeout(Duration::from_secs(10)).expect("timeout");
    db.execute(
        "UPDATE sessions SET last_status_at = ?2 WHERE id = ?1",
        rusqlite::params![id, nanduti_core::store::now_ns() - secs * 1_000_000_000],
    )
    .expect("backdate");
}

fn write_transcript(e: &Env, id: &str, records: &[Value]) {
    let dir = e.dir.path().join(".claude/projects/-made-up");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let conversation = e.session(id)["agent_session_id"].as_str().expect("id").to_string();
    let text: String = records.iter().map(|r| format!("{r}\n")).collect();
    std::fs::write(dir.join(format!("{conversation}.jsonl")), text).expect("write");
}

fn said(text: &str) -> Value {
    json!({ "type": "assistant", "message": { "id": "m1", "content": [{ "type": "text", "text": text }] } })
}

fn notices(e: &Env, about: &str) -> Vec<String> {
    e.typed()
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .filter(|t| t.contains("[agent-manager] Notice about session") && t.contains(&format!("(session {about})")))
        .collect()
}

/// Longer than one heartbeat, so every resting session has been looked at.
const HEARTBEAT: Duration = Duration::from_secs(12);

#[test]
fn a_silent_stop_reaches_the_parent_once_and_archiving_it_needs_force() {
    let e = Env::new().own_home();
    let parent = e.spawn("parent", "");
    let silent = spawn_from(&e, &parent, "silent");
    let reported = spawn_from(&e, &parent, "reported");
    let alone = e.spawn("alone", "made-up work");
    assert_eq!(
        e.wait_status(&alone, &["finished"], Duration::from_secs(20)),
        "finished"
    );
    write_transcript(&e, &silent, &[said("I couldn't finish")]);
    send_as(&e, &reported, &parent, "all done");
    for id in [&reported, &alone, &silent] {
        rest_for(&e, id, 61);
    }
    assert!(e.until(Duration::from_secs(40), || !notices(&e, &silent).is_empty()));
    let n = notices(&e, &silent);
    eprintln!("notice as typed:\n{}\n", n[0]);
    assert!(n[0].contains("It has been at rest for 1m"), "{}", n[0]);
    assert!(
        n[0].contains("\n> I couldn't finish\n----CROSS-SESSION-MESSAGE-"),
        "{}",
        n[0]
    );
    thread::sleep(HEARTBEAT);
    assert_eq!(notices(&e, &silent).len(), 1);
    assert!(notices(&e, &reported).is_empty() && notices(&e, &alone).is_empty());

    let o = e.run_as(&parent, &["archive", &silent]);
    let refusal = String::from_utf8_lossy(&o.stderr).into_owned();
    eprintln!("refusal:\n{refusal}");
    assert!(!o.status.success());
    for part in ["\"parent\"", "--force", "> I couldn't finish"] {
        assert!(refusal.contains(part), "{part}: {refusal}");
    }
    assert!(!e.run(&["archive", &silent]).status.success(), "the user's shell too");
    assert_eq!(e.session(&silent)["archived"], false);
    e.ok(&["archive", &silent, "--force"]);
    assert_eq!(e.session(&silent)["archived"], true);
    e.ok(&["archive", &silent, "--restore"]);
    e.ok(&["archive", &reported]);
    e.ok(&["archive", &alone]);
}

#[test]
fn a_session_waiting_on_a_run_or_a_child_has_not_stopped() {
    let e = Env::new().own_home();
    let parent = e.spawn("parent", "");
    let runner = spawn_from(&e, &parent, "runner");
    let waiter = spawn_from(&e, &parent, "waiter");
    let control = spawn_from(&e, &parent, "control");
    write_transcript(
        &e,
        &runner,
        &[
            json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "content": "Command running in background with ID: run-7. Output is" }] } }),
            said("The suite is running"),
        ],
    );
    let o = e.run_as(
        &waiter,
        &["spawn", "--name", "reviewer", "--prompt", "ASKPERM", "--json"],
    );
    let v: Value = serde_json::from_slice(&o.stdout).expect("json");
    let reviewer = v["id"].as_str().expect("id").to_string();
    assert_eq!(
        e.wait_status(&reviewer, &["waiting"], Duration::from_secs(20)),
        "waiting"
    );
    for id in [&runner, &waiter, &control] {
        rest_for(&e, id, 61);
    }
    assert!(e.until(Duration::from_secs(40), || !notices(&e, &control).is_empty()));
    assert!(notices(&e, &control)[0].contains("the last lines of its screen"));
    thread::sleep(HEARTBEAT);
    assert!(notices(&e, &runner).is_empty() && notices(&e, &waiter).is_empty());

    rest_for(&e, &runner, 45 * 60 + 1);
    e.ok(&["kill", &reviewer]);
    assert!(e.until(Duration::from_secs(40), || !notices(&e, &runner).is_empty()
        && !notices(&e, &waiter).is_empty()));
    let n = &notices(&e, &runner)[0];
    assert!(n.contains("with background run run-7 still pending"), "{n}");
}

#[test]
fn a_parent_that_acknowledges_each_notice_does_not_loop() {
    let e = Env::new().own_home();
    let parent = e.spawn("parent", "");
    let kid = spawn_from(&e, &parent, "kid");
    for lap in 1..=2 {
        rest_for(&e, &kid, 61);
        assert!(
            e.until(Duration::from_secs(40), || notices(&e, &kid).len() == lap),
            "lap {lap}"
        );
        let thanks = format!("ok, thanks {lap}");
        send_as(&e, &parent, &kid, &thanks);
        assert!(e.until(Duration::from_secs(20), || {
            e.envelopes().iter().any(|t| t.contains(&thanks)) && e.session(&kid)["status"] == "finished"
        }));
    }
    rest_for(&e, &kid, 61);
    thread::sleep(HEARTBEAT);
    assert_eq!(notices(&e, &kid).len(), 2);
    assert!(!e.run(&["archive", &kid]).status.success(), "still refused");
}

#[test]
fn the_first_start_after_the_upgrade_sends_no_notice() {
    let e = Env::new().own_home();
    let parent = e.spawn("parent", "");
    let kids: Vec<String> = (0..3).map(|i| spawn_from(&e, &parent, &format!("kid{i}"))).collect();
    let pid = std::fs::read_to_string(e.home().join("daemon.lock")).expect("pid");
    assert!(Command::new("kill").arg(&pid).status().expect("kill").success());
    let gone = || {
        !Command::new("kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    assert!(e.until(Duration::from_secs(10), gone));
    {
        let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
        db.execute_batch(
            "ALTER TABLE sessions DROP COLUMN rest_notice_at; ALTER TABLE session_inbox DROP COLUMN auto;",
        )
        .expect("the store as the last release left it");
    }
    for id in &kids {
        rest_for(&e, id, 3600);
    }
    assert_eq!(e.session(&kids[0])["status"], "finished", "restarted");
    thread::sleep(HEARTBEAT);
    for id in &kids {
        assert!(notices(&e, id).is_empty(), "{id}");
    }
    send_as(&e, &parent, &kids[0], "new work");
    assert!(e.until(Duration::from_secs(20), || {
        !e.envelopes().is_empty() && e.session(&kids[0])["status"] == "finished"
    }));
    rest_for(&e, &kids[0], 61);
    assert!(e.until(Duration::from_secs(40), || !notices(&e, &kids[0]).is_empty()));
    assert!(notices(&e, &kids[1]).is_empty() && notices(&e, &kids[2]).is_empty());
}

#[test]
fn archive_self_without_a_report_tells_the_parent_first() {
    let e = Env::new().own_home();
    let parent = e.spawn("parent", "");
    let silent = spawn_from(&e, &parent, "silent");
    let reported = spawn_from(&e, &parent, "reported");
    write_transcript(&e, &silent, &[said("Nothing more to do here")]);
    send_as(&e, &reported, &parent, "all done");
    for id in [&reported, &silent] {
        assert!(e.run_as(id, &["archive-self"]).status.success());
        let pane = format!("am_{id}:^.0");
        e.tmux(&["send-keys", "-t", &pane, "-l", "last turn"]);
        e.tmux(&["send-keys", "-t", &pane, "Enter"]);
        assert!(
            e.until(Duration::from_secs(20), || e.session(id)["archived"] == true),
            "{id} never archived"
        );
    }
    assert!(e.until(Duration::from_secs(20), || !notices(&e, &silent).is_empty()));
    let n = &notices(&e, &silent)[0];
    assert!(
        n.contains("It archived itself.") && n.contains("> Nothing more to do here"),
        "{n}"
    );
    assert!(n.contains("archived false"), "{n}");
    thread::sleep(HEARTBEAT);
    assert!(notices(&e, &reported).is_empty());
    assert_eq!(notices(&e, &silent).len(), 1);
}

#[test]
fn send_replaces_an_earlier_message() {
    let e = Env::new();
    let sender = e.spawn("sender", "");
    let other = e.spawn("other", "");
    let (target, pane) = spawn_with_draft(&e, "target");
    let replace = |from: &str, to: &str, body: &str, old: i64| {
        e.run_as(from, &["send", to, body, "--replaces", &old.to_string(), "--json"])
    };
    let first = send_as(&e, &sender, &target, "use port 1")["message_id"]
        .as_i64()
        .expect("id");
    for (o, why) in [
        (replace(&other, &target, "no", first), "was not sent by this session"),
        (replace(&sender, &other, "no", first), "so nothing was sent"),
        (replace(&sender, &target, "no", 999), "was not sent by this session"),
    ] {
        assert!(!o.status.success());
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(err.contains(why), "{err}");
    }
    assert_eq!(e.status_of(&sender, first)["state"], "held");

    let o = replace(&sender, &target, "use port 2", first);
    let r: Value = serde_json::from_slice(&o.stdout).expect("json");
    assert_eq!(
        (&r["replaces"], &r["replaced_state"]),
        (&json!(first), &json!("cancelled"))
    );
    assert_eq!(r["queue_position"], 1);
    let second = r["message_id"].as_i64().expect("id");
    let st = e.status_of(&sender, first);
    assert_eq!(st["state"], "cancelled");
    assert!(
        st["reason"]
            .as_str()
            .is_some_and(|r| r.contains(&format!("message {second} was sent to replace it"))),
        "{st}"
    );
    clear_draft(&e, &pane);
    assert!(
        e.until(Duration::from_secs(20), || e.status_of(&sender, second)["state"]
            == "delivered")
    );

    let o = e.run_as(
        &sender,
        &["send", &target, "use port 3", "--replaces", &second.to_string()],
    );
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(
        text.contains(&format!("message {second} was already typed in")),
        "{text}"
    );
    assert!(e.until(Duration::from_secs(20), || e.envelopes().len() == 2));
    let env = e.envelopes();
    assert!(env[0].contains("\nuse port 2\n"), "{}", env[0]);
    let note = format!("----\nThis replaces message {second}, sent ");
    assert!(env[1].contains(&note), "{}", env[1]);
    assert!(
        env[1].contains(", which you already have.\n\nuse port 3\n"),
        "{}",
        env[1]
    );
    let st = e.status_of(&sender, second);
    assert_eq!(st["state"], "delivered");
    fits_message_status_schema(&st);
}

#[test]
fn a_message_at_the_limit_arrives_whole() {
    let e = Env::new();
    let limits = e.json(&["limits"]);
    assert_eq!(
        limits,
        json!({ "max_message_bytes": 65536, "max_sender_name_bytes": 64 })
    );
    let sender = e.spawn("sender", "");
    let target = e.spawn("target", "");
    assert_eq!(
        e.wait_status(&target, &["idle", "finished"], Duration::from_secs(10)),
        "idle"
    );
    let line = "2026-12-18T10:00:00Z [build] step: compiling crate ção ok ✓\n";
    let mut body = line.repeat((65536 - 64) / line.len());
    body.push_str("END");
    body.push_str(&"z".repeat(65536 - body.len()));
    assert_eq!(body.len(), 65536);
    let o = e.send_file_as(&sender, &target, &body);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let r: Value = serde_json::from_slice(&o.stdout).expect("json");
    let id = r["message_id"].as_i64().expect("message id");
    assert!(e.until(Duration::from_secs(30), || e.status_of(&sender, id)["state"]
        == "delivered"));
    let env = e.envelopes();
    assert_eq!(env.len(), 1);
    assert!(env[0].contains(&format!("----\n{body}\n----")), "body cut or altered");
}

#[test]
fn over_rate_sends_queue_and_wait() {
    let e = Env::new().with("FAKE_CLAUDE_TURN", "0.2");
    let sender = e.spawn("sender", "");
    let target = e.spawn("target", "");
    assert_eq!(e.wait_status(&target, &["idle"], Duration::from_secs(10)), "idle");
    let send = |i: usize| {
        send_as(&e, &sender, &target, &format!("note {i}"))["message_id"]
            .as_i64()
            .expect("id")
    };
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(send(i));
        assert!(
            e.until(Duration::from_secs(10), || e.envelopes().len() == i + 1),
            "note {i}"
        );
    }
    ids.extend([send(5), send(6)]);
    thread::sleep(Duration::from_secs(3));
    assert_eq!(e.envelopes().len(), 5, "typed past the rate");
    let st = e.status_of(&sender, ids[5]);
    assert_eq!(st["state"], "queued", "{st}");
    assert!(
        st["reason"].as_str().unwrap_or("").contains("once that rate allows"),
        "{st}"
    );
    fits_message_status_schema(&st);
    let text = |id: i64| {
        let o = e.run_as(&sender, &["message-status", &id.to_string()]);
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    assert!(text(ids[5]).contains("is queued at position 1"), "{}", text(ids[5]));
    assert!(text(ids[6]).contains("is queued at position 2"), "{}", text(ids[6]));
}

fn fits_message_status_schema(v: &Value) {
    const LISTED: [&str; 7] = [
        "body",
        "delivered_at",
        "message_id",
        "queue_position",
        "reason",
        "session_id",
        "state",
    ];
    let tools: Value = serde_json::from_str(include_str!("../../nanduti-mcp/src/tools-onrequest.json")).expect("tools");
    let schema = tools
        .as_array()
        .and_then(|t| t.iter().find(|t| t["name"] == "message_status"))
        .map(|t| t["outputSchema"].clone())
        .expect("schema");
    let mut listed: Vec<&str> = schema["properties"]
        .as_object()
        .expect("properties")
        .keys()
        .map(String::as_str)
        .collect();
    listed.sort_unstable();
    assert_eq!(listed, LISTED, "message_status outputSchema changed");
    assert_eq!(schema["additionalProperties"], false);
    for k in v.as_object().expect("object").keys() {
        assert!(LISTED.contains(&k.as_str()), "{k} is not in the schema: {v}");
    }
}

#[test]
fn a_cut_off_batch_reads_unsubmitted_and_is_never_typed_again() {
    let e = Env::new();
    let sender = e.spawn("sender", "");
    let target = e.spawn("target", "");
    assert_eq!(e.wait_status(&target, &["idle"], Duration::from_secs(10)), "idle");
    let old = nanduti_core::store::now_ns() - 31_000_000_000;
    let ids: Vec<i64> = {
        let mut db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
        db.busy_timeout(Duration::from_secs(10)).expect("timeout");
        let tx = db.transaction().expect("begin");
        let ids = [("still waiting", 0), ("cut off 1", old), ("cut off 2", old)]
            .map(|(body, claimed)| {
                tx.execute(
                    "INSERT INTO session_inbox (session_id, sender_id, sender_name, body, fingerprint, sent_at, claimed_at) \
                     VALUES (?1, ?2, 'sender', ?3, ?3, ?4, ?5)",
                    rusqlite::params![target, sender, body, old, claimed],
                )
                .expect("seed");
                tx.last_insert_rowid()
            })
            .to_vec();
        tx.commit().expect("commit");
        ids
    };
    for id in &ids[1..] {
        assert!(e.until(Duration::from_secs(30), || e.status_of(&sender, *id)["state"]
            == "unsubmitted"));
        fits_message_status_schema(&e.status_of(&sender, *id));
    }
    assert!(
        e.until(Duration::from_secs(30), || e.status_of(&sender, ids[0])["state"]
            == "delivered")
    );
    assert!(e.until(Duration::from_secs(10), || !e.envelopes().is_empty()));
    thread::sleep(Duration::from_secs(2));
    let env = e.envelopes();
    assert_eq!(env.len(), 1, "{env:?}");
    assert!(env[0].starts_with("[agent-manager] Message from"), "{}", env[0]);
    assert!(!env[0].contains("cut off"), "{}", env[0]);
}

#[test]
fn messages_sent_during_a_turn_arrive_as_one_turn() {
    let e = Env::new().with("FAKE_CLAUDE_TURN", "8");
    let senders = ["red", "green"].map(|n| e.spawn(n, ""));
    let target = e.spawn("target", "long task");
    assert_eq!(e.wait_status(&target, &["working"], Duration::from_secs(10)), "working");
    let sent: Vec<(&String, i64)> = [&senders[0], &senders[1], &senders[0]]
        .into_iter()
        .enumerate()
        .map(|(i, from)| {
            let r = send_as(&e, from, &target, &format!("item {i}"));
            (from, r["message_id"].as_i64().expect("id"))
        })
        .collect();
    let withdrawn = send_as(&e, &senders[1], &target, "never mind this")["message_id"]
        .as_i64()
        .expect("id");
    let o = e.run_as(&senders[1], &["cancel-message", &withdrawn.to_string()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(e.envelopes().is_empty(), "typed while the target was working");
    assert!(e.until(Duration::from_secs(20), || !e.envelopes().is_empty()));
    for (from, id) in &sent {
        assert!(e.until(Duration::from_secs(10), || e.status_of(from, *id)["state"]
            == "delivered"));
    }
    assert_eq!(e.status_of(&senders[1], withdrawn)["state"], "cancelled");
    assert_eq!(
        e.wait_status(&target, &["finished"], Duration::from_secs(20)),
        "finished"
    );
    thread::sleep(Duration::from_secs(2));
    let env = e.envelopes();
    assert_eq!(env.len(), 1, "one turn: {env:?}");
    let text = &env[0];
    assert!(
        text.starts_with("3 messages are waiting for you, oldest first."),
        "{text}"
    );
    assert!(!text.contains("never mind this"), "{text}");
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s} missing: {text}"));
    let order = [
        at("\n1/3\n"),
        at("\nitem 0\n"),
        at("\n2/3\n"),
        at("\nitem 1\n"),
        at("\n3/3\n"),
        at("\nitem 2\n"),
    ];
    assert!(order.is_sorted(), "{text}");
}

#[test]
fn the_users_message_an_agents_and_a_notice_share_one_turn() {
    let e = Env::new().own_home();
    let parent = e.spawn("parent", "");
    let kid = spawn_from(&e, &parent, "kid");
    write_transcript(&e, &kid, &[said("I couldn't finish the made-up work")]);
    let agent = e.spawn("agent", "");
    let pane = format!("am_{parent}:^.0");
    e.tmux(&["send-keys", "-t", &pane, "-l", "draft"]);
    assert!(e.until(Duration::from_secs(5), || pane_text(&e, &parent).contains("draft")));
    let by_agent = send_as(&e, &agent, &parent, "the build is green")["message_id"]
        .as_i64()
        .expect("id");
    let by_user =
        e.json(&["send", &parent, "Yes to 1, no to 2.", "--from", "laptop", "--json"])["message_id"].to_string();
    rest_for(&e, &kid, 61);
    let queued = || {
        rusqlite::Connection::open(e.home().join("state.db"))
            .and_then(|db| {
                db.query_row(
                    "SELECT COUNT(*) FROM session_inbox WHERE session_id = ?1 AND delivered_at = 0",
                    [&parent],
                    |r| r.get::<_, i64>(0),
                )
            })
            .is_ok_and(|n| n == 3)
    };
    assert!(e.until(Duration::from_secs(40), queued), "the notice is queued");
    clear_draft(&e, &pane);
    assert!(e.until(Duration::from_secs(20), || !e.envelopes().is_empty()));
    assert!(
        e.until(Duration::from_secs(10), || e.status_of(&agent, by_agent)["state"]
            == "delivered")
    );
    let user_state = || e.json(&["message-status", &by_user, "--from", "laptop", "--json"])["state"].clone();
    assert_eq!(user_state(), "delivered");
    thread::sleep(HEARTBEAT);
    let env = e.envelopes();
    assert_eq!(env.len(), 1, "{env:?}");
    println!("{}", env[0]);
    for part in [
        "\n1/3\n[agent-manager] Message from another of the user's agent sessions: \"agent\"",
        "----\nthe build is green\n----",
        "\n2/3\n[agent-manager] Message from a sender on another of the user's machines: \"laptop\"",
        "----\nYes to 1, no to 2.\n----",
        "\n3/3\n[agent-manager] Notice about session \"kid\"",
        "\n> I couldn't finish the made-up work\n",
    ] {
        assert!(env[0].contains(part), "{part} missing: {}", env[0]);
    }
    assert_eq!(notices(&e, &kid).len(), 1, "told once");
}

#[test]
fn concurrent_senders_each_land_once() {
    let e = Env::new().with("FAKE_CLAUDE_TURN", "0.2");
    let target = e.spawn("target", "");
    let senders: Vec<String> = (0..6).map(|i| e.spawn(&format!("s{i}"), "")).collect();
    assert_eq!(e.wait_status(&target, &["idle"], Duration::from_secs(10)), "idle");
    thread::scope(|s| {
        for (i, from) in senders.iter().enumerate() {
            let e = &e;
            let target = &target;
            s.spawn(move || {
                let o = e.run_as(from, &["send", target, &format!("note {i}")]);
                assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            });
        }
    });
    let times = |i: usize| e.envelopes().join("\n").matches(&format!("\nnote {i}\n")).count();
    assert!(e.until(Duration::from_secs(30), || (0..6).all(|i| times(i) > 0)));
    thread::sleep(Duration::from_secs(2));
    for i in 0..6 {
        assert_eq!(times(i), 1, "note {i}: {:?}", e.envelopes());
    }
}

#[test]
fn a_daemon_inherits_no_caller_descriptors() {
    let e = Env::timed();
    let mut fds = [0; 2];
    // SAFETY: pipe writes two descriptors into the array.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: both are open and owned by no one else.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: lim is a valid rlimit out-pointer.
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) }, 0);
    let want: libc::rlim_t = 70_100;
    if lim.rlim_cur < want {
        lim.rlim_cur = want.min(lim.rlim_max);
        // SAFETY: lim is a valid rlimit; the child inherits the raised soft limit.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
    }
    // Duplicates of the write end, inherited without CLOEXEC; below and at the old cap, sparse above.
    let mut dups = Vec::new();
    // SAFETY: getdtablesize has no preconditions.
    let top = unsafe { libc::getdtablesize() } - 1;
    for min in [3, top, 65_535, 65_536, 70_000] {
        // SAFETY: F_DUPFD returns a new owned descriptor >= min, or -1 when the limit forbids it.
        let fd = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_DUPFD, min) };
        if fd >= 0 {
            // SAFETY: fd was just created and is owned by no one else.
            dups.push(unsafe { OwnedFd::from_raw_fd(fd) });
        } else {
            eprintln!("skipping fd >= {min}: soft NOFILE limit {}", lim.rlim_cur);
        }
    }
    // macOS caps descriptors at kern.maxfilesperproc (61440), below the old walk limit.
    if cfg!(target_os = "linux") && lim.rlim_cur > 65_536 {
        assert!(dups.iter().any(|d| d.as_raw_fd() >= 65_536), "no high fd created");
    }
    e.ok(&["sessions"]);
    drop(dups);
    drop(write);
    let mut p = libc::pollfd {
        fd: read.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    let ready = unsafe { libc::poll(&mut p, 1, 10_000) };
    assert_eq!(ready, 1, "the daemon or tmux holds the caller's pipe");
    let mut rest = Vec::new();
    assert_eq!(std::fs::File::from(read).read_to_end(&mut rest).expect("read"), 0);
    let pid = std::fs::read_to_string(e.home().join("daemon.lock")).expect("daemon.lock");
    // SAFETY: signal 0 only checks that the process exists.
    assert_eq!(
        unsafe { libc::kill(pid.trim().parse().expect("pid"), 0) },
        0,
        "daemon gone"
    );
}

#[test]
fn spawn_race_keeps_one_live_session_per_name() {
    let e = Env::new();
    let wins = Mutex::new(0);
    thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                if e.run(&["spawn", "--name", "same", "--json"]).status.success() {
                    *wins.lock().expect("lock") += 1;
                }
            });
        }
    });
    assert_eq!(*wins.lock().expect("lock"), 1);
    let live: Vec<Value> = e.json(&["sessions"]).as_array().cloned().unwrap_or_default();
    assert_eq!(live.iter().filter(|s| s["name"] == "same").count(), 1);
}

#[test]
fn conversation_follows_clear_and_revive() {
    let e = Env::new();
    let id = e.spawn("conv", "");
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(10)), "idle");
    let first = e.session(&id)["agent_session_id"].as_str().unwrap_or("").to_string();
    assert!(!first.is_empty());
    let pane = format!("am_{id}:^.0");
    e.tmux(&["send-keys", "-t", &pane, "-l", "/clear"]);
    e.tmux(&["send-keys", "-t", &pane, "Enter"]);
    assert!(e.until(Duration::from_secs(10), || {
        let now = e.session(&id)["agent_session_id"].as_str().unwrap_or("").to_string();
        !now.is_empty() && now != first
    }));
    let second = e.session(&id)["agent_session_id"].as_str().unwrap_or("").to_string();
    e.ok(&["kill", &id]);
    assert_eq!(e.session(&id)["status"], "dead");
    e.ok(&["revive", &id]);
    assert!(e.until(Duration::from_secs(10), || {
        e.typed().iter().filter_map(|v| v["argv"].as_array().cloned()).any(|a| {
            let a: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
            a.windows(2).any(|w| w == ["--resume", second.as_str()])
        })
    }));
    assert_eq!(e.session(&id)["agent_session_id"], second.as_str());
}

#[test]
fn a_late_hook_does_not_revive_a_killed_session() {
    let e = Env::new();
    let id = e.spawn("late", "");
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(10)), "idle");
    e.ok(&["kill", &id]);
    std::fs::write(e.home().join("hooks").join(format!("{id}.status")), "idle").expect("write");
    thread::sleep(Duration::from_secs(2));
    assert_eq!(e.session(&id)["status"], "dead");
}

#[test]
fn import_reads_a_copy_and_leaves_the_source_alone() {
    let e = Env::new();
    let src_dir = e.dir.path().join("upstream");
    std::fs::create_dir_all(&src_dir).expect("mkdir");
    let src = src_dir.join("state.db");
    {
        let st = nanduti_core::store::Store::open(&src).expect("open");
        st.conn
            .execute(
                "INSERT INTO sessions (id, name, tool, cwd, group_name, status, created_at, last_status_at, archived) \
                 VALUES ('0ld1', 'from-upstream', 'claude', '/tmp', '', 'dead', 1, 1, 1), \
                        ('0ld2', 'gone', 'claude', '/tmp', '', 'working', 1, 1, 0)",
                [],
            )
            .expect("seed");
        st.set_setting("theme", "dracula").expect("setting");
        // agent-manager's sessions table lacks nanduti's newer columns.
        for c in ["kind", "agent_pid", "launch_options"] {
            st.conn
                .execute(&format!("ALTER TABLE sessions DROP COLUMN {c}"), [])
                .expect("drop column");
        }
    }
    let before = std::fs::read(&src).expect("read");
    let out = e.ok(&["import-state", src.to_str().expect("utf8")]);
    assert!(out.contains("sessions: 2"), "{out}");
    assert_eq!(e.session("0ld2")["status"], "dead", "no pane, so not working");
    assert_eq!(e.session("0ld1")["name"], "from-upstream");
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    let (kind, pid): (String, i64) = db
        .query_row("SELECT kind, agent_pid FROM sessions WHERE id = '0ld1'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("row");
    assert_eq!((kind.as_str(), pid), ("", 0));
    assert_eq!(e.ok(&["settings", "get", "theme"]).trim(), "dracula");
    assert_eq!(std::fs::read(&src).expect("reread"), before);
    assert!(
        e.ok(&["import-state", src.to_str().expect("utf8")])
            .contains("nothing new to import")
    );
}

#[test]
fn ten_idle_sessions_start_no_processes() {
    let e = Env::new();
    let ids: Vec<String> = (0..10).map(|i| e.spawn(&format!("idle{i}"), "")).collect();
    for id in &ids {
        assert_eq!(e.wait_status(id, &["idle"], Duration::from_secs(20)), "idle");
    }
    thread::sleep(Duration::from_secs(3));
    let ping = |e: &Env| -> u64 {
        let mut c = e.cmd(&["__ping"]);
        c.stdout(Stdio::piped());
        let o = c.output().expect("ping");
        String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(u64::MAX)
    };
    let start = ping(&e);
    let secs: u64 = std::env::var("NANDUTI_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    thread::sleep(Duration::from_secs(secs));
    assert_eq!(
        ping(&e),
        start,
        "the daemon started processes while every session sat idle"
    );
}

fn p95(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[(v.len() * 95).div_ceil(100) - 1]
}

/// Load only adds delay, so the lower quartile tracks the work done.
fn p25(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 4]
}

/// Strict wall-clock bars run only with `NANDUTI_BENCH=1` (`just bench`): on
/// a small shared runner they measure the scheduler, not nanduti.
fn bench() -> bool {
    std::env::var("NANDUTI_BENCH").is_ok_and(|v| v == "1")
}

#[test]
fn sessions_json_stays_fast_with_5000_archived_rows() {
    let e = Env::timed();
    // Same live sessions and no archive: the baseline, measured on this runner.
    let bare = Env::in_slot(None, None);
    {
        let st = nanduti_core::store::Store::open(&e.home().join("state.db")).expect("open");
        let tx = st.conn.unchecked_transaction().expect("tx");
        for i in 0..5000 {
            tx.execute(
                "INSERT INTO sessions (id, name, tool, cwd, group_name, status, created_at, last_status_at, archived, launch_prompt, snapshot) \
                 VALUES (?1, ?2, 'claude', '/tmp', 'old', 'dead', ?3, ?3, 1, ?4, ?4)",
                rusqlite::params![format!("{i:08x}"), format!("old-{i}"), i64::from(i), "p".repeat(2000)],
            )
            .expect("seed");
        }
        tx.commit().expect("commit");
    }
    for env in [&e, &bare] {
        for i in 0..5 {
            env.spawn(&format!("live{i}"), "");
        }
    }
    let live = e.json(&["sessions"]);
    assert_eq!(live.as_array().map(Vec::len), Some(5), "{live}");
    let time = |env: &Env| {
        let t = Instant::now();
        let o = env.run(&["sessions", "--json"]);
        let took = t.elapsed();
        assert!(o.status.success());
        took
    };
    // Interleaved, so both sides see the same moment of the runner.
    let measure = || {
        let (mut seeded, mut base) = (Vec::new(), Vec::new());
        for _ in 0..100 {
            seeded.push(time(&e));
            base.push(time(&bare));
        }
        (seeded, base)
    };
    let (seeded, base) = measure();
    let (q, bq) = (p25(seeded.clone()), p25(base));
    let ratio = q.as_secs_f64() / bq.as_secs_f64();
    eprintln!("sessions --json p25: 5000 archived {q:?}, no archive {bq:?}; ratio {ratio:.2}");
    assert!(ratio < 1.5, "5000 archived rows cost {ratio:.2}x the baseline");
    if !bench() {
        return;
    }
    let idle = p95(seeded);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let loaded = thread::scope(|s| {
        // The spec's bar is a load average of 60 or more.
        let cpus = thread::available_parallelism().map(usize::from).unwrap_or(4);
        for _ in 0..(cpus * 4).max(64) {
            s.spawn(|| {
                let mut x = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    std::hint::black_box(x);
                }
            });
        }
        thread::sleep(Duration::from_millis(500));
        let r = p95(measure().0);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        r
    });
    eprintln!("sessions --json p95: idle {idle:?}, loaded {loaded:?}");
    assert!(idle < Duration::from_millis(50), "idle p95 {idle:?}");
    assert!(loaded < Duration::from_millis(50), "loaded p95 {loaded:?}");
}

#[test]
fn a_status_flip_shows_within_500ms() {
    let e = Env::timed().with("FAKE_CLAUDE_TURN", "3");
    let id = e.spawn("flip", "");
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(10)), "idle");
    let pane = format!("am_{id}:^.0");
    let mut events = e.cmd(&["__watch"]);
    events.stdout(Stdio::piped());
    let mut child = events.spawn().expect("watch");
    let mut reader = std::io::BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut line).expect("subscribed");
    e.tmux(&["send-keys", "-t", &pane, "-l", "go"]);
    let t = Instant::now();
    e.tmux(&["send-keys", "-t", &pane, "Enter"]);
    let seen = loop {
        line.clear();
        if std::io::BufRead::read_line(&mut reader, &mut line).unwrap_or(0) == 0 {
            break None;
        }
        let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        if v["id"] == id.as_str() && v["status"] == "working" {
            break Some(t.elapsed());
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    let seen = seen.expect("status event");
    eprintln!("status flip seen after {seen:?}");
    assert!(seen < Duration::from_millis(500), "{seen:?}");
}

#[test]
fn cli_contract_texts_and_exit_codes() {
    let e = Env::new();
    let o = e.run(&["read"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "agent-manager: usage: agent-manager read <session-id> [--styled] [--json]\n"
    );
    let o = e.run(&["message-status", "abc"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).trim(),
        "agent-manager: message id \"abc\" is not a number; agent-manager send prints the id it queued"
    );
    let o = e.run(&["wait", "x", "--timeout", "abc"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("invalid value \"abc\" for flag -timeout: parse error"));
    let o = e.run(&["task", "frob"]);
    assert_eq!(
        String::from_utf8_lossy(&o.stderr).trim(),
        "agent-manager: task has no \"frob\" command; it takes list, create, claim, finish, release, delete"
    );
    let o = e.run(&["send", "deadbeef", "hi"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("not inside an Agent Manager session or terminal"));
    assert_eq!(e.ok(&["sessions"]).trim(), "no agent sessions");
    assert_eq!(e.ok(&["groups"]).trim(), "no groups; sessions live in the root");
    assert_eq!(e.ok(&["create-group", "work"]).trim(), "created group work");
    assert_eq!(e.ok(&["create-group", "work/api"]).trim(), "created group work/api");
    let o = e.run(&["create-group", "nope/x"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("parent group \"nope\" does not exist; create it first"));
    let id = e.spawn("w", "");
    // The panel rewords these refusals by these words.
    for (args, words) in [
        (
            &["move", &id, "nope"][..],
            "group \"nope\" does not exist; call ".to_string(),
        ),
        (
            &["spawn", "--name", "w", "--directory", "/"],
            format!("a session named \"w\" already runs in the root group (id {id}); message it with "),
        ),
        (
            &["revive", &id],
            format!("session {id} is still running; revive brings back"),
        ),
    ] {
        let o = e.run(args);
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains(&words), "{args:?}: {err}");
    }
    let o = e
        .cmd(&["send", &id, "hi"])
        .env("AGENT_MANAGER_SESSION_ID", &id)
        .output()
        .expect("send");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("was inherited by a process outside one"),
        "an inherited session id outside its pane was trusted: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let moved = e.ok(&["move", &id, "work/api"]);
    assert!(
        moved.starts_with(&format!("moved w (id {id}) running claude in work/api at ")),
        "{moved}"
    );
    assert_eq!(
        e.ok(&["delete-group", "work"]).trim(),
        format!("deleted work, work/api; 1 session(s) moved to the root group: {id}")
    );
    assert_eq!(e.ok(&["settings", "set", "theme", "nord"]).trim(), "theme set to nord");
    let o = e.run(&["settings", "set", "theme", "neon"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("theme does not take \"neon\"; it takes classic, "));
    assert_eq!(e.ok(&["env", "set", "prod", "B=2", "A=1"]).trim(), "set A B on prod");
    assert_eq!(
        e.json(&["env", "show", "prod"]),
        json!({ "name": "prod", "keys": ["A", "B"], "vars": { "A": "1", "B": "2" } })
    );
    assert_eq!(
        e.ok(&["prompts", "add", "review", "Review the diff."]).trim(),
        "saved review"
    );
    let exported = e.ok(&["export"]);
    let v: Value = serde_json::from_str(&exported).expect("export json");
    assert_eq!(v["version"], 1);
    assert_eq!(v["presets"][0]["name"], "review");
    let mut imp = e.cmd(&["import", "--presets", "-"]);
    imp.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = imp.spawn().expect("import");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), exported.as_bytes()).expect("write");
    let o = child.wait_with_output().expect("import done");
    assert!(
        String::from_utf8_lossy(&o.stdout)
            .starts_with("Imported 0 settings, 1 presets, 0 groups and 0 SSH connections.")
    );
    let o = e.run(&["wait", &id, "--until", "working", "--timeout", "1s"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).starts_with("agent-manager: timed out: w (id "));
}

#[test]
fn terminals_and_tasks() {
    let e = Env::new();
    let owner = e.spawn("owner", "");
    let o = e.run_as(&owner, &["terminal", "create", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let t: Value = serde_json::from_slice(&o.stdout).expect("json");
    let tid = t["id"].as_str().expect("id").to_string();
    assert_eq!(t["parent_id"], owner.as_str());
    assert_eq!(t["name"], "terminal-owner");
    let o = e.run_as(
        &owner,
        &["terminal", "send", &tid, "--command", "echo hi-from-terminal"],
    );
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        format!("sent command to terminal {tid}")
    );
    assert!(e.until(Duration::from_secs(5), || {
        String::from_utf8_lossy(&e.run_as(&owner, &["terminal", "read", &tid]).stdout).contains("\nhi-from-terminal")
    }));
    let o = e.run(&["terminal", "send", &tid, "--keys", "C-c"]);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("was opened in Agent Manager, not by a caller with no session")
    );
    let o = e.run_as(&owner, &["terminal", "close", &tid]);
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        format!("closed terminal {tid}")
    );

    let o = e.run_as(&owner, &["task", "create", "first", "--json"]);
    let a: Value = serde_json::from_slice(&o.stdout).expect("json");
    let a_id = a["task"]["id"].as_str().expect("id").to_string();
    let o = e.run_as(&owner, &["task", "create", "second", "--depends-on", &a_id, "--json"]);
    let b: Value = serde_json::from_slice(&o.stdout).expect("json");
    assert_eq!(b["task"]["blocked"], true);
    let o = e.run_as(&owner, &["task", "claim", "--json"]);
    let c: Value = serde_json::from_slice(&o.stdout).expect("json");
    assert_eq!(c["task"]["id"], a_id.as_str());
    let o = e.run_as(&owner, &["task", "claim"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("no task is ready to claim"));
    let o = e.run_as(&owner, &["task", "finish", &a_id]);
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        format!("finished first ({a_id}) [done] held by owner"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let o = e.run_as(&owner, &["reserve", "src/a.rs", "--json"]);
    let r: Value = serde_json::from_slice(&o.stdout).expect("json");
    assert_eq!(r["reserved"][0]["expires_in"], "30m0s");
}

#[test]
fn tui_lists_spawns_and_sends_a_review() {
    let e = Env::new();
    let work = e.work();
    let git = |args: &[&str]| {
        let o = e.base("git").args(args).output().expect("git");
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(work.join("src.txt"), "one\ntwo\n").expect("write");
    git(&["add", "."]);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
    std::fs::write(work.join("src.txt"), "one\n2\n").expect("write");
    e.ok(&["create-group", "work"]);
    e.ok(&["spawn", "--name", "al-pha", "--group", "work"]);
    let beta = e.spawn("beta", "");

    e.start_tui();
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    let keys = |k: &[&str]| {
        let mut a = vec!["send-keys", "-t", "tui"];
        a.extend_from_slice(k);
        e.tmux(&a);
    };
    let log = || std::fs::read_to_string(e.log()).unwrap_or_default();

    assert!(
        e.until(Duration::from_secs(10), || {
            let s = screen();
            s.contains("al-pha") && s.contains("beta") && s.contains("nanduti")
        }),
        "{}",
        screen()
    );
    keys(&["?"]);
    assert!(
        e.until(Duration::from_secs(5), || screen().contains("fork the conversation")),
        "{}",
        screen()
    );
    keys(&["Escape"]);
    // A key right after Escape can arrive as one Alt sequence.
    assert!(
        e.until(Duration::from_secs(5), || !screen().contains("fork the conversation")),
        "{}",
        screen()
    );

    keys(&["/"]);
    // Search also reads the directory; tempdir names never hold a dash.
    keys(&["-l", "l-p"]);
    assert!(
        e.until(Duration::from_secs(5), || {
            let s = screen();
            s.contains("al-pha") && !s.contains("beta")
        }),
        "{}",
        screen()
    );
    keys(&["Enter"]);
    keys(&["Escape"]);
    assert!(
        e.until(Duration::from_secs(5), || screen().contains("beta")),
        "{}",
        screen()
    );
    let alpha_id = e
        .json(&["sessions"])
        .as_array()
        .and_then(|a| a.iter().find(|s| s["name"] == "al-pha").cloned())
        .expect("alpha")["id"]
        .as_str()
        .expect("id")
        .to_string();
    for (target, name) in [(&beta, "beta"), (&alpha_id, "al-pha")] {
        e.ok(&["select", target]);
        assert!(
            e.until(Duration::from_secs(5), || screen()
                .contains(&format!("│ {name} · claude"))),
            "select {target} did not move the selection:\n{}",
            screen()
        );
    }

    keys(&["n"]);
    keys(&["-l", "fresh"]);
    keys(&["Enter"]);
    assert!(
        e.until(Duration::from_secs(15), || log().contains("build the thing")),
        "{}\n{}",
        screen(),
        log()
    );
    let fresh = e
        .json(&["sessions"])
        .as_array()
        .and_then(|a| a.iter().find(|s| s["name"] == "fresh").cloned())
        .expect("fresh session");
    assert_eq!(fresh["group"], "work");
    let id = fresh["id"].as_str().expect("id").to_string();
    // The launch argv already holds the prompt, and the agent reads idle
    // before its first turn starts.
    assert_eq!(e.wait_status(&id, &["finished"], Duration::from_secs(10)), "finished");
    assert!(
        e.until(Duration::from_secs(5), || screen().contains("› build the thing")),
        "{}",
        screen()
    );

    keys(&["C-r"]);
    assert!(
        e.until(Duration::from_secs(15), || log()
            .contains("Code review of the uncommitted changes in")),
        "{}\n{}",
        screen(),
        log()
    );
    assert!(log().contains("src.txt:2 (code: `2`): use three"), "{}", log());
    let nvim = std::fs::read_to_string(format!("{}.nvim", e.log().display())).unwrap_or_default();
    assert!(nvim.contains(".comments"), "{nvim}");

    keys(&["q"]);
    assert!(e.until(Duration::from_secs(5), || {
        !e.tmux(&["has-session", "-t", "tui"]).status.success()
    }));
}

#[test]
fn attach_unpins_a_window_and_the_preview_crops_it() {
    let e = Env::new();
    let owner = e.spawn("owner", "");
    let o = e.run_as(&owner, &["terminal", "create", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let t: Value = serde_json::from_slice(&o.stdout).expect("json");
    let tid = t["id"].as_str().expect("id").to_string();
    let name = format!("am_{tid}");
    // resize-window pins window-size to manual, larger than any preview box.
    let o = e.tmux(&["resize-window", "-t", &name, "-x", "200", "-y", "60"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let window = || {
        String::from_utf8_lossy(
            &e.tmux(&[
                "list-windows",
                "-t",
                &name,
                "-F",
                "#{window_width}x#{window_height} #{window-size}",
            ])
            .stdout,
        )
        .trim()
        .to_string()
    };
    assert_eq!(window(), "200x60 manual");
    e.run_as(
        &owner,
        &[
            "terminal",
            "send",
            &tid,
            "--command",
            "seq 1 80; printf 'LEFT%0150dEND\\n' 0; echo BOTTOM-MARK",
        ],
    );

    e.start_tui();
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    e.ok(&["select", &owner]);
    assert!(
        e.until(Duration::from_secs(10), || screen().contains("terminal-owner")),
        "{}",
        screen()
    );
    e.tmux(&["send-keys", "-t", "tui", "Down"]);
    // The preview keeps the bottom rows and clips the right of each line, never wrapping it.
    assert!(
        e.until(Duration::from_secs(10), || {
            let s = screen();
            let lines: Vec<&str> = s.lines().collect();
            lines
                .windows(2)
                .any(|w| w[0].contains("LEFT0000") && w[1].contains("BOTTOM-MARK"))
        }),
        "{}",
        screen()
    );
    let s = screen();
    assert!(!s.contains("0END"), "{s}");
    assert!(s.contains("79"), "{s}");

    e.tmux(&["send-keys", "-t", "tui", "Enter"]);
    let client = || {
        String::from_utf8_lossy(&e.tmux(&["list-clients", "-t", &name, "-F", "#{client_width}"]).stdout)
            .trim()
            .to_string()
    };
    assert!(
        e.until(Duration::from_secs(10), || !client().is_empty()),
        "never attached:\n{}",
        screen()
    );
    let width = client();
    assert!(
        e.until(Duration::from_secs(5), || window().starts_with(&format!("{width}x"))
            && window().ends_with(" latest")),
        "window {} does not follow the {width}-column client",
        window()
    );
    assert!(
        e.until(Duration::from_secs(5), || {
            let s = screen();
            s.contains("0END") && s.contains("BOTTOM-MARK")
        }),
        "the attached view cuts the pane:\n{}",
        screen()
    );
    println!("attached view:\n{}", screen());
    e.tmux(&["detach-client", "-s", &name]);

    // A full-screen app taller than the preview keeps its top rows there, with no client attached.
    e.run_as(
        &owner,
        &[
            "terminal",
            "send",
            &tid,
            "--command",
            "printf '\\033[?1049h\\033[H'; echo TOP-MARK; seq 2 36; printf FOOT-MARK; sleep 600",
        ],
    );
    assert!(
        e.until(Duration::from_secs(10), || {
            let s = screen();
            s.contains("TOP-MARK") && s.contains(" 20") && !s.contains("FOOT-MARK")
        }),
        "{}",
        screen()
    );
    assert!(window().starts_with(&format!("{width}x")), "{}", window());
    println!("preview of a {} full-screen app:\n{}", window(), screen());
}

#[test]
fn mcp_over_stdio_from_a_session() {
    let e = Env::new();
    let me = e.spawn("caller", "");
    let other = e.spawn("other", "");
    let reqs = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "list_sessions", "arguments": {} } }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "send_session", "arguments": { "session_id": other, "message": "from mcp" } } }),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "send_session", "arguments": { "session_id": other } } }),
        json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "send_session", "arguments": { "session_id": 7 } } }),
    ];
    let input: String = reqs.iter().map(|r| format!("{r}\n")).collect();
    let file = e.dir.path().join("mcp-in.jsonl");
    std::fs::write(&file, input).expect("write");
    let o = e.shell_as(
        &me,
        &format!("'{}' mcp < '{}'", env!("CARGO_BIN_EXE_nanduti"), file.display()),
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let replies: Vec<Value> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let by_id = |id: i64| replies.iter().find(|r| r["id"] == id).cloned().unwrap_or(Value::Null);
    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(by_id(1)["result"]["serverInfo"]["name"], "agent-manager");
    assert_eq!(by_id(2)["result"]["tools"].as_array().map(Vec::len), Some(31));
    let sessions = &by_id(3)["result"]["structuredContent"]["sessions"];
    let mine = sessions
        .as_array()
        .and_then(|a| a.iter().find(|s| s["id"] == me.as_str()))
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(mine["self"], true, "{}", by_id(3));
    assert_eq!(by_id(4)["result"]["isError"], Value::Null, "{}", by_id(4));
    assert!(
        by_id(4)["result"]["structuredContent"]["message_id"].is_number(),
        "{}",
        by_id(4)
    );
    assert_eq!(by_id(5)["result"]["isError"], true);
    assert_eq!(by_id(5)["result"]["content"][0]["text"], "message is empty");
    assert_eq!(by_id(6)["result"]["isError"], true);
    assert!(
        by_id(6)["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .starts_with("validating \"arguments\""),
        "{}",
        by_id(6)
    );
    assert!(e.until(Duration::from_secs(10), || {
        e.envelopes().iter().any(|t| t.contains("\nfrom mcp\n"))
    }));
}

/// Sessions sleep after two seconds at rest.
fn sleepy() -> Env {
    sleepy_booting("0")
}

/// As `sleepy`, with agents that take `secs` to start.
fn sleepy_booting(secs: &str) -> Env {
    sleepy_on(Env::new(), secs)
}

fn sleepy_on(e: Env, secs: &str) -> Env {
    let e = e
        .own_home()
        .with("NANDUTI_SLEEP_SECS", "2")
        .with("FAKE_CLAUDE_BOOT", secs);
    e.ok(&["settings", "set", "sleep_after", "15m"]);
    e
}

/// Sleep looks once a heartbeat, and again at one it had to leave awake.
const ASLEEP_WITHIN: Duration = Duration::from_secs(45);

/// A session at rest whose conversation could be resumed.
fn resumable(e: &Env, name: &str) -> (String, String) {
    let (id, conv) = idle_session(e, name);
    write_transcript(e, &id, &[said("made-up answer")]);
    (id, conv)
}

fn sleeps(e: &Env, id: &str) -> bool {
    e.session(id)["sleeping"] == true
}

fn assert_sleeps(e: &Env, id: &str) {
    assert!(
        e.until(ASLEEP_WITHIN, || sleeps(e, id)),
        "{}\n{}",
        e.session(id),
        std::fs::read_to_string(e.home().join("daemon.log")).unwrap_or_default()
    );
}

fn has_pane(e: &Env, id: &str) -> bool {
    e.tmux(&["has-session", "-t", &format!("=am_{id}")]).status.success()
}

fn agent_pid(e: &Env, id: &str) -> String {
    let record = std::fs::read_to_string(e.home().join(format!("hooks/{id}.agent"))).expect("agent record");
    record.split_whitespace().next().expect("pid").to_string()
}

fn process_runs(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// How often a message holding `body` was typed in.
fn times_typed(e: &Env, body: &str) -> usize {
    e.envelopes().iter().map(|t| t.matches(body).count()).sum()
}

fn send_from_outside(e: &Env, to: &str, body: &str) -> i64 {
    e.json(&["send", to, body, "--from", "tester"])["message_id"]
        .as_i64()
        .expect("id")
}

#[test]
fn an_idle_session_sleeps_and_a_message_wakes_it_once() {
    let e = sleepy_booting("4");
    let (id, conv) = resumable(&e, "worker");
    let agent = agent_pid(&e, &id);
    let screen = e.ok(&["read", &id]);
    assert_sleeps(&e, &id);
    let s = e.session(&id);
    assert_eq!((&s["status"], &s["running"]), (&json!("idle"), &json!(false)), "{s}");
    assert!(!has_pane(&e, &id));
    assert!(e.until(Duration::from_secs(10), || !process_runs(&agent)));

    // Looking at it does not wake it.
    assert_eq!(e.ok(&["read", &id]).trim_end(), screen.trim_end());
    let start = Instant::now();
    let w = e.json(&["wait", &id, "--timeout", "20s"]);
    assert_eq!(
        (&w["outcome"], &w["session"]["status"]),
        (&json!("reached"), &json!("idle"))
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(sleeps(&e, &id));
    assert_eq!(launches(&e, &conv).len(), 1);

    // Released MCP clients validate this list, so it says nothing new.
    let sender = e.spawn("sender", "");
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "list_sessions", "arguments": {} } });
    let o = e.shell_as(
        &sender,
        &format!("echo '{list}' | '{}' mcp", env!("CARGO_BIN_EXE_nanduti")),
    );
    let reply: Value = serde_json::from_slice(&o.stdout).expect("reply");
    let listed = reply["result"]["structuredContent"]["sessions"]
        .as_array()
        .expect("list");
    let find = |id: &str| listed.iter().find(|s| s["id"] == id).and_then(Value::as_object);
    let (asleep, awake) = (find(&id).expect("asleep"), find(&sender).expect("awake"));
    assert_eq!((&asleep["running"], &asleep["status"]), (&json!(false), &json!("idle")));
    for key in asleep.keys() {
        assert!(awake.contains_key(key), "{key}");
    }

    // One is withdrawn while the agent comes back; the rest go in together.
    let id_of = |v: Value| v["message_id"].as_i64().expect("id");
    id_of(send_as(&e, &sender, &id, "first-body"));
    let gone = id_of(send_as(&e, &sender, &id, "withdrawn-body"));
    let o = e.run_as(&sender, &["cancel-message", &gone.to_string()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(e.until(Duration::from_secs(30), || times_typed(&e, "first-body") > 0));
    assert_eq!(e.wait_status(&id, &["finished"], Duration::from_secs(20)), "finished");
    thread::sleep(HEARTBEAT);
    assert_eq!(times_typed(&e, "first-body"), 1);
    assert_eq!(times_typed(&e, "withdrawn-body"), 0);
    let starts = launches(&e, &conv);
    assert_eq!(starts.len(), 2, "{starts:?}");
    assert!(has_pair(&starts[1], "--resume", &conv), "{starts:?}");
    let limits: Vec<Value> = e.typed().iter().map(|v| v["resume_limit"].clone()).collect();
    assert_eq!(
        limits.iter().filter(|l| l.is_string()).count(),
        1,
        "only the wake: {limits:?}"
    );
}

#[test]
fn a_session_with_something_to_do_stays_awake() {
    let e = sleepy();
    let ids: Vec<String> = [
        "free", "command", "helper", "draft", "attached", "terminal", "unread", "exempt",
    ]
    .iter()
    .map(|n| idle_session(&e, n).0)
    .collect();
    let [free, command, helper, draft, attached, terminal, unread, exempt] = &ids[..] else {
        unreachable!()
    };
    e.ok(&["create-group", "chief"]);
    e.ok(&["move", exempt, "chief"]);
    e.ok(&["settings", "set", "sleep_exempt", "chief"]);
    let type_in = |id: &str, text: &str, enter: bool| {
        let pane = format!("am_{id}:^.0");
        e.tmux(&["send-keys", "-t", &pane, "-l", text]);
        if enter {
            e.tmux(&["send-keys", "-t", &pane, "Enter"]);
        }
    };
    // A shell runs a single command in its own place, so this one has no shell.
    let marker = e.work().join("bg.pid");
    type_in(
        command,
        &format!("$& echo $$ > '{}'; exec sleep 600", marker.display()),
        true,
    );
    type_in(draft, "half a thought", false);
    let o = e.run_as(terminal, &["terminal", "create", "--name", "shell", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let shell: Value = serde_json::from_slice(&o.stdout).expect("json");
    e.tmux(&[
        "new-session",
        "-d",
        "-s",
        "viewer",
        "-x",
        "120",
        "-y",
        "30",
        "sleep 600",
    ]);
    let attach = format!("env -u TMUX tmux -L ntest attach -t am_{attached}");
    e.tmux(&["new-window", "-t", "viewer", &attach]);
    let ask = json!({ "type": "assistant", "message": { "id": "m2", "content": [
        { "type": "tool_use", "id": "a1", "name": "Agent", "input": {} }] } });
    let answer = json!({ "type": "user", "toolUseResult": { "status": "async_launched", "agentId": "g1" },
        "message": { "content": [{ "type": "tool_result", "tool_use_id": "a1", "content": "ok" }] } });
    for id in [free, command, draft, attached, terminal, exempt] {
        write_transcript(&e, id, &[said("made-up answer")]);
    }
    write_transcript(&e, helper, &[said("made-up answer"), ask, answer]);

    assert_sleeps(&e, free);
    // Two more looks at the others.
    thread::sleep(HEARTBEAT * 2);
    for id in &ids[1..] {
        let s = e.session(id);
        assert_eq!((&s["running"], &s["sleeping"]), (&json!(true), &Value::Null), "{s}");
    }
    let log = std::fs::read_to_string(e.home().join("daemon.log")).expect("log");
    for (id, why) in [
        (command, "a command it started is running"),
        (helper, "it still waits for Agent"),
        (draft, "its prompt is not empty"),
        (attached, "a terminal is attached to it"),
        (terminal, "a terminal it opened is running"),
        (unread, "its conversation cannot be read"),
    ] {
        assert!(log.contains(&format!("{id} stays awake: {why}")), "{why}\n{log}");
    }

    // Each sleeps once that is over.
    let pid = std::fs::read_to_string(&marker).expect("pid");
    assert!(Command::new("kill").arg(pid.trim()).status().expect("kill").success());
    for _ in "half a thought".chars() {
        e.tmux(&["send-keys", "-t", &format!("am_{draft}:^.0"), "BSpace"]);
    }
    e.tmux(&["kill-session", "-t", "viewer"]);
    let o = e.run_as(terminal, &["terminal", "close", shell["id"].as_str().expect("id")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    e.ok(&["settings", "set", "sleep_exempt", ""]);
    write_transcript(&e, unread, &[said("made-up answer")]);
    for id in [command, draft, attached, terminal, exempt, unread] {
        assert_sleeps(&e, id);
    }
    assert!(!sleeps(&e, helper));
}

#[test]
fn a_session_sleeps_through_a_daemon_restart_and_a_dead_server() {
    let e = sleepy();
    let (id, conv) = resumable(&e, "worker");
    let (killed, _) = resumable(&e, "killed");
    assert_sleeps(&e, &id);
    assert_sleeps(&e, &killed);
    e.ok(&["restart"]);
    e.tmux(&["kill-server"]);
    thread::sleep(HEARTBEAT);
    let s = e.session(&id);
    assert_eq!((&s["sleeping"], &s["status"]), (&json!(true), &json!("idle")), "{s}");
    assert_eq!(launches(&e, &conv).len(), 1);

    e.ok(&["kill", &killed]);
    let s = e.session(&killed);
    assert_eq!((&s["sleeping"], &s["status"]), (&Value::Null, &json!("dead")), "{s}");

    send_from_outside(&e, &id, "after-restart");
    assert!(e.until(Duration::from_secs(30), || times_typed(&e, "after-restart") == 1));
    let starts = launches(&e, &conv);
    assert_eq!(starts.len(), 2, "{starts:?}");
    assert!(has_pair(&starts[1], "--resume", &conv));
}

#[test]
fn a_send_racing_the_sleep_loses_and_repeats_nothing() {
    let e = sleepy();
    let ids: Vec<String> = (0..6).map(|i| resumable(&e, &format!("racer{i}")).0).collect();
    // All are due at the same look, one after the other; the sends spread over it.
    let first = |ids: &[String]| ids.iter().any(|id| !has_pane(&e, id));
    assert!(e.until(ASLEEP_WITHIN, || first(&ids)));
    thread::scope(|s| {
        for (i, id) in ids.iter().enumerate() {
            let e = &e;
            s.spawn(move || {
                for n in 0..5 {
                    send_from_outside(e, id, &format!("<{i}-{n}>"));
                    thread::sleep(Duration::from_millis(40 * (1 + u64::try_from(i).unwrap_or(0))));
                }
            });
        }
    });
    let all = || (0..6).all(|i| (0..5).all(|n| times_typed(&e, &format!("<{i}-{n}>")) >= 1));
    assert!(e.until(Duration::from_secs(60), all), "{:?}", e.envelopes());
    thread::sleep(HEARTBEAT);
    for i in 0..6 {
        for n in 0..5 {
            assert_eq!(times_typed(&e, &format!("<{i}-{n}>")), 1, "<{i}-{n}>");
        }
    }
    for id in &ids {
        assert_ne!(e.session(id)["status"], "dead");
    }
}

#[test]
fn a_failed_wake_leaves_the_session_dead_and_its_message_queued() {
    let e = sleepy();
    let dir = e.dir.path().join("gone");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let v = e.json(&[
        "spawn",
        "--name",
        "homeless",
        "--directory",
        dir.to_str().expect("utf8"),
    ]);
    let homeless = v["id"].as_str().expect("id").to_string();
    assert_eq!(e.wait_status(&homeless, &["idle"], Duration::from_secs(20)), "idle");
    write_transcript(&e, &homeless, &[said("made-up answer")]);
    let (lost, _) = resumable(&e, "lost");
    assert_sleeps(&e, &homeless);
    assert_sleeps(&e, &lost);
    std::fs::remove_dir_all(&dir).expect("rmdir");
    // The agent starts and says the conversation is not there.
    std::fs::write(e.dir.path().join("no-resume"), "").expect("write");
    for id in [&homeless, &lost] {
        let msg = send_from_outside(&e, id, "still-here");
        assert_eq!(e.wait_status(id, &["dead"], Duration::from_secs(20)), "dead");
        assert!(!sleeps(&e, id));
        let v = e.json(&["message-status", &msg.to_string(), "--from", "tester"]);
        // "held" where no pane is left, "queued" where the agent left its shell.
        assert!(v["state"] == "held" || v["state"] == "queued", "{v}");
        assert_eq!(v["queue_position"], 1, "{v}");
    }
    assert_eq!(times_typed(&e, "still-here"), 0);

    // Fixed, a revive brings the conversation back and the message with it.
    std::fs::remove_file(e.dir.path().join("no-resume")).expect("rm");
    e.ok(&["revive", &lost]);
    assert!(e.until(Duration::from_secs(30), || times_typed(&e, "still-here") == 1));
}

#[test]
fn an_owed_notice_goes_out_before_the_session_sleeps_and_wakes_its_parent_once() {
    let e = sleepy();
    let (parent, _) = resumable(&e, "parent");
    let kid = spawn_from(&e, &parent, "kid");
    write_transcript(&e, &kid, &[said("made-up answer")]);
    assert_sleeps(&e, &parent);
    assert!(!sleeps(&e, &kid), "it owes a notice");
    rest_for(&e, &kid, 61);
    assert!(e.until(Duration::from_secs(40), || notices(&e, &kid).len() == 1));
    assert_sleeps(&e, &kid);
    send_from_outside(&e, &kid, "wake-up");
    assert!(e.until(Duration::from_secs(30), || times_typed(&e, "wake-up") == 1));
    assert_eq!(e.wait_status(&kid, &["finished"], Duration::from_secs(20)), "finished");
    rest_for(&e, &kid, 61);
    thread::sleep(HEARTBEAT * 2);
    assert_eq!(notices(&e, &kid).len(), 1, "told once");
}

#[test]
fn revive_and_switch_wake_with_the_same_conversation() {
    let e = sleepy();
    let (revived, conv) = resumable(&e, "revived");
    let (switched, other) = resumable(&e, "switched");
    assert_sleeps(&e, &revived);
    assert_sleeps(&e, &switched);
    e.ok(&["revive", &revived]);
    assert!(has_pane(&e, &revived) && !sleeps(&e, &revived));
    e.ok(&["switch", &switched, "--expect-conversation", &other, "--effort", "high"]);
    assert_eq!(e.wait_status(&switched, &["idle"], Duration::from_secs(20)), "idle");
    assert!(has_pane(&e, &switched) && !sleeps(&e, &switched));
    for conv in [&conv, &other] {
        assert!(e.until(Duration::from_secs(10), || launches(&e, conv).len() == 2));
        assert!(has_pair(&launches(&e, conv)[1], "--resume", conv));
    }
    assert!(has_pair(&launches(&e, &other)[1], "--effort", "high"));
}

#[test]
fn the_tui_marks_a_sleeping_session_and_opening_it_wakes_it() {
    let e = sleepy();
    let (id, conv) = resumable(&e, "worker");
    let (typed, _) = resumable(&e, "typed");
    assert_sleeps(&e, &id);
    assert_sleeps(&e, &typed);
    e.start_tui();
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    e.ok(&["select", &id]);
    let shown = || screen().contains("zzz worker") && screen().contains("asleep, wakes on enter or message");
    assert!(e.until(Duration::from_secs(10), shown), "{}", screen());
    thread::sleep(Duration::from_secs(3));
    assert!(sleeps(&e, &id), "the preview woke it");

    e.tmux(&["send-keys", "-t", "tui", "Enter"]);
    let attached = || {
        let o = e.tmux(&[
            "display-message",
            "-p",
            "-t",
            &format!("am_{id}:"),
            "#{session_attached}",
        ]);
        String::from_utf8_lossy(&o.stdout).trim() == "1"
    };
    assert!(e.until(Duration::from_secs(20), attached), "{}", screen());
    assert!(e.until(Duration::from_secs(10), || launches(&e, &conv).len() == 2));
    assert!(has_pair(&launches(&e, &conv)[1], "--resume", &conv));
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
    // Attached, it stays up past the time to sleep.
    thread::sleep(HEARTBEAT * 2);
    assert!(attached() && !sleeps(&e, &id));
    e.tmux(&["detach-client", "-s", &format!("am_{id}")]);

    // A prompt typed at a sleeping session waits for its agent.
    assert!(
        e.until(Duration::from_secs(10), || screen().contains("zzz typed")),
        "{}",
        screen()
    );
    e.ok(&["select", &typed]);
    assert!(
        e.until(Duration::from_secs(10), || screen()
            .contains("asleep, wakes on enter or message")),
        "{}",
        screen()
    );
    e.tmux(&["send-keys", "-t", "tui", "Space"]);
    e.tmux(&["send-keys", "-t", "tui", "-l", "typed in the list"]);
    e.tmux(&["send-keys", "-t", "tui", "Enter"]);
    let arrived = || e.typed().iter().filter(|v| *v == "typed in the list").count() == 1;
    assert!(e.until(Duration::from_secs(20), arrived), "{}", screen());

    // One that is dead, not asleep, is refused at once and stays dead.
    e.ok(&["kill", &typed]);
    e.tmux(&["send-keys", "-t", "tui", "Space"]);
    e.tmux(&["send-keys", "-t", "tui", "-l", "to nobody"]);
    e.tmux(&["send-keys", "-t", "tui", "Enter"]);
    let refused = || screen().contains("is not running");
    assert!(e.until(Duration::from_secs(5), refused), "{}", screen());
    assert_eq!(e.session(&typed)["status"], "dead");
}

#[test]
fn nothing_is_typed_into_a_question_a_woken_agent_asks() {
    let e = sleepy();
    let (id, _) = resumable(&e, "worker");
    assert_sleeps(&e, &id);
    std::fs::write(e.dir.path().join("resume-dialog"), "").expect("write");
    let msg = send_from_outside(&e, &id, "not-an-answer");
    let pane = format!("am_{id}:^.0");
    let asks = || {
        String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", &pane]).stdout).contains("Resume from summary")
    };
    assert!(e.until(Duration::from_secs(20), asks));
    thread::sleep(HEARTBEAT * 2);
    let answers = || e.typed().iter().filter(|v| v["answered"].is_string()).count();
    assert_eq!((answers(), times_typed(&e, "not-an-answer")), (0, 0));
    let v = e.json(&["message-status", &msg.to_string(), "--from", "tester"]);
    assert_eq!(v["state"], "held", "{v}");
    assert!(
        v["reason"].as_str().expect("reason").contains("shows no empty prompt"),
        "{v}"
    );
    assert!(!sleeps(&e, &id));

    e.tmux(&["send-keys", "-t", &pane, "2"]);
    assert!(e.until(Duration::from_secs(30), || times_typed(&e, "not-an-answer") == 1));
    assert_eq!(answers(), 1);
}

/// The daemon stopped after it marked them asleep and before it closed them.
#[test]
fn a_daemon_stopped_while_putting_to_sleep_settles_at_its_next_start() {
    let e = Env::new().own_home();
    let (alive, conv) = resumable(&e, "alive");
    let (ended, other) = resumable(&e, "ended");
    let daemon = std::fs::read_to_string(e.home().join("daemon.lock")).expect("pid");
    assert!(
        Command::new("kill")
            .arg(daemon.trim())
            .status()
            .expect("kill")
            .success()
    );
    assert!(e.until(Duration::from_secs(10), || !process_runs(daemon.trim())));
    let agent = agent_pid(&e, &ended);
    assert!(Command::new("kill").arg(&agent).status().expect("kill").success());
    assert!(e.until(Duration::from_secs(10), || !process_runs(&agent)));
    assert!(has_pane(&e, &ended), "its shell is left");
    {
        let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
        db.execute("UPDATE sessions SET sleeping = 1", []).expect("mark");
    }
    let s = e.session(&alive);
    assert_eq!((&s["running"], s.get("sleeping")), (&json!(true), None), "{s}");
    let s = e.session(&ended);
    assert_eq!((&s["running"], &s["sleeping"]), (&json!(false), &json!(true)), "{s}");
    assert!(!has_pane(&e, &ended));
    send_from_outside(&e, &alive, "to-alive");
    send_from_outside(&e, &ended, "to-ended");
    let both = || times_typed(&e, "to-alive") == 1 && times_typed(&e, "to-ended") == 1;
    assert!(e.until(Duration::from_secs(40), both), "{:?}", e.envelopes());
    assert_eq!((launches(&e, &conv).len(), launches(&e, &other).len()), (1, 2));
}

#[test]
fn off_no_session_sleeps() {
    let e = Env::new().own_home().with("NANDUTI_SLEEP_SECS", "1");
    let (id, conv) = resumable(&e, "worker");
    rest_for(&e, &id, 3 * 3600);
    thread::sleep(HEARTBEAT * 2);
    let s = e.session(&id);
    assert_eq!((&s["running"], s.get("sleeping")), (&json!(true), None), "{s}");
    assert_eq!(launches(&e, &conv).len(), 1);
}

#[test]
fn sessions_on_a_server_nanduti_did_not_start_find_its_daemon() {
    let e = Env::new();
    // As agent-manager left it: a live server whose env has no NANDUTI_*.
    let pre = e
        .base("tmux")
        .env_remove("NANDUTI_HOME")
        .env_remove("NANDUTI_TMUX_SOCKET")
        .args(["-L", "ntest", "new-session", "-d", "-s", "upstream", "sleep 600"])
        .status()
        .expect("tmux");
    assert!(pre.success());
    let id = e.spawn("probe", "");
    let o = e.pane_env_as(&id, "echo \"$NANDUTI_HOME|$NANDUTI_TMUX_SOCKET|$TMUX_TMPDIR\"");
    let want = format!("{}|ntest|{}\n", e.home().display(), e.dir.path().join("tmux").display());
    assert_eq!(String::from_utf8_lossy(&o.stdout), want);
}

#[test]
fn a_client_for_another_tmux_socket_is_refused() {
    let e = Env::new();
    e.ok(&["sessions"]);
    let o = e
        .cmd(&["sessions"])
        .env("NANDUTI_TMUX_SOCKET", "other")
        .output()
        .expect("run");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    assert!(err.contains("drives tmux -L ntest, not -L other"), "{err}");
    e.ok(&["sessions"]);
}

#[test]
fn a_daemon_that_cannot_start_fails_fast() {
    let e = Env::new();
    std::fs::write(e.home().join("hooks"), "not a dir").expect("write");
    let start = Instant::now();
    let o = e.run(&["sessions"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success());
    assert!(err.contains("nanduti daemon exited"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(10), "took {:?}", start.elapsed());
}

fn import_json(e: &Env, flags: &[&str], body: &Value) -> Output {
    let mut args = vec!["import"];
    args.extend(flags);
    args.push("-");
    let mut imp = e.cmd(&args);
    imp.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = imp.spawn().expect("import");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), body.to_string().as_bytes()).expect("write");
    child.wait_with_output().expect("import done")
}

#[test]
fn launch_options_apply_per_tool_and_per_session() {
    let e = Env::new();
    let yolo = "--dangerously-skip-permissions";
    let config = json!({
        "version": 1,
        "launch": { "claude": { "yolo": true, "args": ["--verbose-default"], "env": { "LAUNCH_PROBE": "tool" } } }
    });
    for (bad, want) in [
        (json!({ "bogus": { "args": ["--x"] } }), "which nanduti does not launch"),
        (json!({ "claude": { "args": ["--settings", "x"] } }), "set by nanduti"),
        (
            json!({ "claude": { "env": { "1BAD": "x" } } }),
            "not a usable variable name",
        ),
    ] {
        let o = import_json(&e, &["--launch"], &json!({ "version": 1, "launch": bad }));
        assert!(
            String::from_utf8_lossy(&o.stderr).contains(want),
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    let o = import_json(&e, &["--launch"], &config);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("Launch options set for claude"));

    // Each launch of conversation `conv`: its argv and the probe variable.
    let launches = |conv: &str| -> Vec<(Vec<String>, Value)> {
        e.typed()
            .into_iter()
            .filter_map(|v| {
                let argv: Vec<String> = v["argv"]
                    .as_array()?
                    .iter()
                    .filter_map(|a| a.as_str().map(String::from))
                    .collect();
                argv.iter().any(|a| a == conv).then(|| (argv, v["probe"].clone()))
            })
            .collect()
    };
    let started = |id: &str, n: usize| {
        let conv = e.session(id)["agent_session_id"].as_str().unwrap_or("").to_string();
        assert!(
            e.until(Duration::from_secs(10), || launches(&conv).len() >= n),
            "{id}: {:?}",
            e.typed()
        );
        launches(&conv)
    };

    let plain = e.spawn("plain", "");
    let l = started(&plain, 1);
    assert!(l[0].0.iter().any(|a| a == yolo), "{:?}", l[0].0);
    assert!(l[0].0.iter().any(|a| a == "--verbose-default"), "{:?}", l[0].0);
    assert_eq!(l[0].1, "tool");

    let own = e.json(&[
        "spawn",
        "--name",
        "own",
        "--args",
        "--verbose 'two words'",
        "--launch-env",
        "LAUNCH_PROBE=own",
    ])["id"]
        .as_str()
        .expect("id")
        .to_string();
    let l = started(&own, 1);
    assert!(
        l[0].0.windows(2).any(|w| w == ["--verbose", "two words"]),
        "{:?}",
        l[0].0
    );
    assert!(l[0].0.iter().any(|a| a == yolo));
    assert_eq!(l[0].1, "own");

    let none = e.json(&["spawn", "--name", "none", "--args", "", "--yolo=false"])["id"]
        .as_str()
        .expect("id")
        .to_string();
    assert_eq!(e.session(&none)["yolo"], false);
    let l = started(&none, 1);
    assert!(!l[0].0.iter().any(|a| a == yolo), "{:?}", l[0].0);
    assert_eq!(l[0].1, "tool");

    let o = e.run(&["spawn", "--name", "bad", "--args", "--model x"]);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("set by nanduti"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );

    assert_eq!(e.wait_status(&own, &["idle"], Duration::from_secs(10)), "idle");
    e.ok(&["kill", &own]);
    e.ok(&["revive", &own]);
    let l = started(&own, 2);
    assert!(l[1].0.contains(&"--resume".to_string()), "{:?}", l[1].0);
    assert!(
        l[1].0.windows(2).any(|w| w == ["--verbose", "two words"]),
        "{:?}",
        l[1].0
    );
    assert_eq!(l[1].1, "own");

    let o = e.run(&["export", "--launch", "-"]);
    let out: Value = serde_json::from_slice(&o.stdout).expect("export json");
    assert_eq!(out["launch"], config["launch"]);
    let o = import_json(&e, &["--presets"], &json!({ "version": 1, "presets": [] }));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = e.run(&["export", "--launch", "-"]);
    let out: Value = serde_json::from_slice(&o.stdout).expect("export json");
    assert_eq!(out["launch"], config["launch"]);
}

/// An agy session whose agent draws nothing for `delay` seconds, next to a
/// codex one that has the panes read every 2 s instead of every 10.
fn slow_agy(e: &Env, delay: &str) -> String {
    let log = e.dir.path().join("agents.log").display().to_string();
    let first = e.json(&[
        "spawn",
        "--tool",
        "codex",
        "--launch-env",
        &format!("FAKE_AGENT_LOG={log}"),
    ]);
    let first = first["id"].as_str().expect("id");
    assert_eq!(e.wait_status(first, &["finished"], Duration::from_secs(25)), "finished");
    let s = e.json(&[
        "spawn",
        "--name",
        "slow",
        "--tool",
        "agy",
        "--launch-env",
        &format!("FAKE_AGENT_LOG={log}"),
        "--launch-env",
        &format!("FAKE_AGY_DELAY={delay}"),
    ]);
    s["id"].as_str().expect("id").to_string()
}

#[test]
fn a_blank_screen_is_still_starting_until_the_agent_draws() {
    let e = Env::new();
    let id = slow_agy(&e, "8");
    let begun = Instant::now();
    let mut early = Vec::new();
    let drew = || e.agent_logs().iter().any(|l| l["tool"] == "agy");
    while !drew() && begun.elapsed() < Duration::from_secs(20) {
        let status = e.session(&id)["status"].as_str().unwrap_or("").to_string();
        if status != "starting" && !drew() {
            early.push(status);
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(drew(), "the agent never started");
    assert!(early.is_empty(), "before it drew anything: {early:?}");
    assert_eq!(e.wait_status(&id, &["finished"], Duration::from_secs(25)), "finished");
}

#[test]
fn a_tool_that_never_draws_does_not_start_for_ever() {
    let e = Env::new();
    let id = slow_agy(&e, "600");
    assert_eq!(e.wait_status(&id, &["finished"], Duration::from_secs(60)), "finished");
    assert!(e.agent_logs().iter().all(|l| l["tool"] != "agy"));
}

#[test]
fn a_revive_right_after_a_kill_never_reads_dead() {
    let e = Env::new();
    let log = e.dir.path().join("agents.log").display().to_string();
    let launch_env = format!("FAKE_AGENT_LOG={log}");
    let s = e.json(&["spawn", "--tool", "codex", "--launch-env", &launch_env]);
    let id = s["id"].as_str().expect("id").to_string();
    let begun = Instant::now();
    let (mut laps, mut dead) = (0, 0);
    while begun.elapsed() < Duration::from_secs(15) {
        e.ok(&["kill", &id]);
        e.ok(&["revive", &id]);
        laps += 1;
        // Long enough for the events of the kill to be handled.
        thread::sleep(Duration::from_millis(150));
        dead += usize::from(e.session(&id)["status"] == "dead");
    }
    assert_eq!(dead, 0, "of {laps} revives");
}

#[test]
fn codex_and_agy_resume_and_report_status_from_the_pane() {
    let e = Env::timed();
    for (name, tool, conversation, yolo_flag) in [
        (
            "codex-resume",
            "codex",
            "codex-session-id",
            "--dangerously-bypass-approvals-and-sandbox",
        ),
        ("agy-resume", "agy", "agy-session-id", "--dangerously-skip-permissions"),
    ] {
        let agent_log = e.dir.path().join("agents.log").to_string_lossy().to_string();
        let session = e.json(&[
            "spawn",
            "--name",
            name,
            "--tool",
            tool,
            "--resume",
            conversation,
            "--yolo",
            "--launch-env",
            &format!("FAKE_AGENT_LOG={agent_log}"),
        ]);
        let id = session["id"].as_str().expect("session id");
        assert_eq!(session["agent_session_id"], conversation);
        let status = e.wait_status(id, &["finished", "dead"], Duration::from_secs(15));
        assert_eq!(
            status,
            "finished",
            "tool={tool}; logs={:?}; session={:?}",
            e.agent_logs(),
            e.session(id)
        );
        let logs = e.agent_logs();
        let entry = logs
            .into_iter()
            .find(|entry| entry["tool"] == tool)
            .unwrap_or_else(|| panic!("missing {tool} agent log; session={:?}", e.session(id)));
        let argv = entry["argv"].as_array().expect("argv");
        assert!(argv.iter().any(|arg| arg == conversation), "{argv:?}");
        assert!(argv.iter().any(|arg| arg == yolo_flag), "{argv:?}");

        e.ok(&["kill", id]);
        e.ok(&["revive", id]);
        assert!(e.until(Duration::from_secs(10), || {
            e.agent_logs().iter().filter(|entry| entry["tool"] == tool).count() >= 2
        }));
        let status = e.wait_status(id, &["finished"], Duration::from_secs(15));
        assert_eq!(
            status,
            "finished",
            "tool={tool}; logs={:?}; session={:?}",
            e.agent_logs(),
            e.session(id)
        );
        let revived = e
            .agent_logs()
            .into_iter()
            .filter(|entry| entry["tool"] == tool)
            .rev()
            .find(|entry| entry["tool"] == tool)
            .expect("revived agent log");
        assert!(
            revived["argv"]
                .as_array()
                .is_some_and(|args| { args.iter().any(|arg| arg == conversation) })
        );
    }
}

/// Each fake claude launch whose argv names `conv`, oldest first.
fn launches(e: &Env, conv: &str) -> Vec<Vec<String>> {
    e.typed()
        .into_iter()
        .filter_map(|v| {
            let argv: Vec<String> = v["argv"]
                .as_array()?
                .iter()
                .filter_map(|a| a.as_str().map(String::from))
                .collect();
            argv.iter().any(|a| a == conv).then_some(argv)
        })
        .collect()
}

/// A fresh session at rest, with its conversation id.
fn idle_session(e: &Env, name: &str) -> (String, String) {
    let id = e.spawn(name, "");
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
    let conv = e.session(&id)["agent_session_id"]
        .as_str()
        .expect("conversation")
        .to_string();
    (id, conv)
}

fn has_pair(argv: &[String], flag: &str, value: &str) -> bool {
    argv.windows(2).any(|w| w[0] == flag && w[1] == value)
}

#[test]
fn switch_resumes_the_same_conversation_with_new_settings() {
    let e = Env::new();
    let yolo = "--dangerously-skip-permissions";
    let (id, conv) = idle_session(&e, "toggle");
    assert_eq!(e.session(&id)["yolo"], false);
    let count = || launches(&e, &conv).len();
    assert_eq!(count(), 1);

    let stale = e.run(&["switch", &id, "--expect-conversation", "stale", "--yolo=true"]);
    assert!(!stale.status.success());
    assert!(
        String::from_utf8_lossy(&stale.stderr).contains("expected running conversation"),
        "{}",
        String::from_utf8_lossy(&stale.stderr)
    );
    let bad = e.run(&["switch", &id, "--expect-conversation", &conv, "--effort", "max"]);
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("not one of claude's levels"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
    let tool = e.run(&["switch", &id, "--expect-conversation", &conv, "--tool", "codex"]);
    assert!(!tool.status.success());
    thread::sleep(Duration::from_millis(500));
    let row = e.session(&id);
    assert_eq!(row["running"], true);
    assert_eq!(row["agent_session_id"], conv.as_str());
    assert_eq!(row["tool"], "claude");
    assert_eq!(count(), 1, "a refused switch relaunched: {:?}", e.typed());

    let switch = |flags: &[&str]| -> (Value, Vec<String>) {
        assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
        let before = count();
        let mut args = vec!["switch", id.as_str(), "--expect-conversation", conv.as_str()];
        args.extend(flags);
        let v = e.json(&args);
        assert_eq!(v["id"], id.as_str());
        assert_eq!(v["agent_session_id"], conv.as_str());
        assert!(v.get("previous_agent_session_id").is_none(), "{v}");
        assert!(
            e.until(Duration::from_secs(10), || count() > before),
            "{flags:?} never relaunched: {:?}",
            e.typed()
        );
        let argv = launches(&e, &conv).pop().expect("launch");
        assert_eq!(argv[..2], ["--resume", conv.as_str()], "{argv:?}");
        let listed = e.session(&id);
        assert_eq!(listed["running"], true);
        assert_eq!(listed["agent_session_id"], conv.as_str());
        (listed, argv)
    };

    let (listed, argv) = switch(&["--yolo=true"]);
    assert_eq!(listed["yolo"], true);
    assert!(argv.iter().any(|a| a == yolo), "{argv:?}");
    let (listed, argv) = switch(&["--yolo=false"]);
    assert_eq!(listed["yolo"], false);
    assert!(!argv.iter().any(|a| a == yolo), "{argv:?}");
    switch(&["--yolo=true"]);
    let (listed, argv) = switch(&["--model", "opus"]);
    assert_eq!(listed["model"], "opus");
    assert_eq!(listed["yolo"], true);
    assert!(
        has_pair(&argv, "--model", "opus") && argv.iter().any(|a| a == yolo),
        "{argv:?}"
    );
    let (listed, argv) = switch(&["--effort", "high"]);
    assert_eq!(listed["effort"], "high");
    assert!(
        has_pair(&argv, "--effort", "high") && has_pair(&argv, "--model", "opus"),
        "{argv:?}"
    );

    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
    let before = count();
    e.ok(&["kill", &id]);
    e.ok(&["revive", &id]);
    assert!(e.until(Duration::from_secs(10), || count() > before));
    let argv = launches(&e, &conv).pop().expect("revived");
    assert_eq!(argv[..2], ["--resume", conv.as_str()], "{argv:?}");
    assert!(argv.iter().any(|a| a == yolo), "{argv:?}");
    assert!(
        has_pair(&argv, "--effort", "high") && has_pair(&argv, "--model", "opus"),
        "{argv:?}"
    );

    // No handoff: nothing was ever typed in as a prompt.
    assert!(e.typed().iter().all(|v| !v.is_string()), "{:?}", e.typed());
}

#[test]
fn switch_refuses_yolo_for_a_tool_without_the_flag() {
    let e = Env::new();
    let id = e.json(&["spawn", "--name", "pi", "--tool", "pi"])["id"]
        .as_str()
        .expect("id")
        .to_string();
    let o = e.run(&["switch", &id, "--yolo=true"]);
    assert!(!o.status.success());
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("tool does not support yolo"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(e.session(&id).get("yolo").is_none());
}

#[test]
fn switch_refuses_a_busy_session() {
    let e = Env::new().with("FAKE_CLAUDE_TURN", "3");
    let (id, conv) = idle_session(&e, "busy");
    let pane = format!("am_{id}:^.0");
    e.tmux(&["send-keys", "-t", &pane, "-l", "a long turn"]);
    e.tmux(&["send-keys", "-t", &pane, "Enter"]);
    assert_eq!(e.wait_status(&id, &["working"], Duration::from_secs(10)), "working");
    let refused = |why: &str| {
        let o = e.run(&["switch", &id, "--expect-conversation", &conv, "--yolo=true"]);
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success());
        assert!(err.contains("is busy: ") && err.contains(why), "{err}");
        assert_eq!(e.session(&id)["running"], true);
        assert_eq!(launches(&e, &conv).len(), 1);
    };
    refused("status is working");

    assert!(e.until(Duration::from_secs(10), || {
        let s = e.session(&id)["status"].clone();
        s == "finished" || s == "idle"
    }));
    let msg = {
        let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
        db.execute(
            "INSERT INTO session_inbox (session_id, sender_id, sender_name, body, fingerprint, sent_at, claimed_at) \
             VALUES (?1, ?1, 'busy', 'mid-paste', 'mid-paste', ?2, ?2)",
            rusqlite::params![id, nanduti_core::store::now_ns()],
        )
        .expect("seed");
        db.last_insert_rowid()
    };
    refused("message");

    rusqlite::Connection::open(e.home().join("state.db"))
        .expect("open")
        .execute(
            "UPDATE session_inbox SET delivered_at = ?2 WHERE id = ?1",
            rusqlite::params![msg, nanduti_core::store::now_ns()],
        )
        .expect("settle");
    let v = e.json(&["switch", &id, "--expect-conversation", &conv, "--yolo=true"]);
    assert_eq!(v["yolo"], true);
    assert!(e.until(Duration::from_secs(10), || launches(&e, &conv).len() == 2));
}

#[test]
fn only_the_user_changes_yolo() {
    let e = Env::new();
    let (target, conv) = idle_session(&e, "target");
    let (agent, _) = idle_session(&e, "agent");
    for args in [
        vec![
            "switch",
            target.as_str(),
            "--expect-conversation",
            conv.as_str(),
            "--yolo=true",
        ],
        vec!["switch", target.as_str(), "--yolo=false"],
    ] {
        let o = e.run_as(&agent, &args);
        assert!(!o.status.success());
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("only the user can change YOLO"),
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    thread::sleep(Duration::from_millis(500));
    assert_eq!(launches(&e, &conv).len(), 1);
    assert_eq!(e.session(&target)["yolo"], false);

    let o = e.run_as(
        &agent,
        &["switch", &target, "--expect-conversation", &conv, "--effort", "high"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(e.until(Duration::from_secs(10), || launches(&e, &conv).len() == 2));
    assert_eq!(e.session(&target)["effort"], "high");

    for o in [e.run(&["user-terminal"]), e.run_as(&agent, &["user-terminal"])] {
        assert!(!o.status.success());
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("not a verified user cockpit"),
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

#[test]
fn an_agent_cannot_reach_yolo_through_a_tool_default() {
    let e = Env::new();
    let config = json!({ "version": 1, "launch": { "codex": { "yolo": true } } });
    let o = import_json(&e, &["--launch"], &config);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let (target, conv) = idle_session(&e, "target");
    let (agent, _) = idle_session(&e, "agent");
    let o = e.run_as(&agent, &["switch", &target, "--tool", "codex"]);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("only the user can change YOLO"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let row = e.session(&target);
    assert_eq!(row["tool"], "claude");
    assert_eq!(row["agent_session_id"], conv.as_str());
    assert_eq!(row["running"], true);
}

#[test]
fn the_verified_cockpit_changes_yolo() {
    let e = Env::new();
    // The cockpit check reads `zen-inbox watch` off the process table; bash
    // linked as zen-inbox runs ./watch as that process (macOS kills a copy).
    let bin = e.dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    std::os::unix::fs::symlink("/bin/bash", bin.join("zen-inbox")).expect("link bash");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = format!(
        "{}:{}:{}",
        bin.display(),
        fixtures.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let e = e.with("PATH", &path);
    let (id, conv) = idle_session(&e, "target");
    let out = e.dir.path().join("cockpit");
    std::fs::write(
        e.work().join("watch"),
        format!(
            "export NANDUTI_HOME='{home}' NANDUTI_TMUX_SOCKET=ntest TMUX_TMPDIR='{tmux}'\n\
             '{exe}' user-terminal --json > '{out}.ut' 2>&1\n\
             '{exe}' switch {id} --expect-conversation {conv} --yolo=true --json > '{out}.switch' 2>&1\n\
             echo $? > '{out}.code'\n",
            home = e.home().display(),
            tmux = e.dir.path().join("tmux").display(),
            exe = env!("CARGO_BIN_EXE_nanduti"),
            out = out.display(),
        ),
    )
    .expect("watch script");
    let config = json!({
        "version": 1,
        "groups": [{ "name": "chief", "path": e.work() }],
        "terminals": [{ "name": "cockpit", "group": "chief", "directory": e.work(), "command": "zen-inbox watch" }],
    });
    for flags in [&[][..], &["--terminals"]] {
        let o = import_json(&e, flags, &config);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
    let read = |ext: &str| std::fs::read_to_string(format!("{}.{ext}", out.display())).unwrap_or_default();
    assert!(
        e.until(Duration::from_secs(30), || !read("code").is_empty()),
        "cockpit never ran: {:?}",
        String::from_utf8_lossy(&e.tmux(&["list-sessions", "-F", "#{session_name}"]).stdout)
            .lines()
            .map(|n| String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", n]).stdout).into_owned())
            .collect::<Vec<_>>()
    );
    let verified: Value = serde_json::from_str(&read("ut")).unwrap_or_else(|_| panic!("{}", read("ut")));
    assert_eq!(verified["verified"], true);
    assert_eq!(read("code").trim(), "0", "{}", read("switch"));
    assert!(e.until(Duration::from_secs(10), || launches(&e, &conv).len() == 2));
    let argv = launches(&e, &conv).pop().expect("relaunch");
    assert!(argv.iter().any(|a| a == "--dangerously-skip-permissions"), "{argv:?}");
    assert_eq!(e.session(&id)["yolo"], true);
}

#[test]
fn switch_and_revive_never_both_start_a_pane() {
    let e = Env::new();
    let (id, conv) = idle_session(&e, "race");
    for effort in ["high", "low", "medium"] {
        assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
        let before = launches(&e, &conv).len();
        thread::scope(|s| {
            let sw = s.spawn(|| e.run(&["switch", &id, "--expect-conversation", &conv, "--effort", effort]));
            let rv = s.spawn(|| e.run(&["revive", &id]));
            let sw = sw.join().expect("switch thread");
            assert!(sw.status.success(), "{}", String::from_utf8_lossy(&sw.stderr));
            assert!(!rv.join().expect("revive thread").status.success());
        });
        assert!(e.until(Duration::from_secs(10), || launches(&e, &conv).len() > before));
        thread::sleep(Duration::from_secs(1));
        assert_eq!(launches(&e, &conv).len(), before + 1, "{:?}", e.typed());
        let panes = e.tmux(&["list-panes", "-s", "-t", &format!("am_{id}")]);
        assert_eq!(String::from_utf8_lossy(&panes.stdout).lines().count(), 1);
    }
}

#[test]
fn switch_keeps_the_row_and_starts_a_fresh_provider_conversation() {
    let e = Env::new();
    let id = e.spawn("switch-me", "original task");
    assert!(e.until(Duration::from_secs(10), || {
        !e.session(&id)["agent_session_id"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    }));
    let old = e.session(&id)["agent_session_id"].as_str().unwrap().to_string();
    let switched = e.json(&["switch", &id, "--tool", "agy"]);
    assert_eq!(switched["id"], id);
    assert!(e.until(Duration::from_secs(10), || {
        e.agent_logs().iter().any(|entry| entry["tool"] == "agy")
    }));
    let session = e.session(&id);
    assert_eq!(session["tool"], "agy");
    assert_ne!(session["agent_session_id"], old);
    let agy = e
        .agent_logs()
        .into_iter()
        .find(|entry| entry["tool"] == "agy")
        .expect("agy launch log");
    let argv = agy["argv"].as_array().expect("agy argv");
    assert!(
        argv.iter()
            .any(|arg| arg.as_str().is_some_and(|s| s.contains("token limit")))
    );
    assert!(
        argv.iter()
            .any(|arg| arg.as_str().is_some_and(|s| s.contains("original task")))
    );
}

#[test]
fn options_lists_tools_and_profile_names_without_profile_values() {
    let e = Env::new();
    e.ok(&["env", "set", "second-account", "ACCOUNT_SECRET=do-not-print"]);
    let options = e.json(&["options"]);
    assert!(options["tools"].as_array().is_some_and(|tools| {
        tools.iter().any(|tool| tool["name"] == "claude") && tools.iter().any(|tool| tool["name"] == "agy")
    }));
    assert!(
        options["profiles"]
            .as_array()
            .is_some_and(|profiles| profiles.iter().any(|profile| profile == "second-account"))
    );
    assert!(!options.to_string().contains("do-not-print"));
}

#[test]
fn group_default_tool_is_inherited_and_overridable() {
    let e = Env::new();
    let g = e.json(&["create-group", "pi-team", "--tool", "pi"]);
    assert_eq!(g["tool"], "pi");
    e.ok(&["create-group", "pi-team/sub"]);

    let paths = nanduti_core::paths::Paths {
        home: e.home(),
        socket_name: "ntest".into(),
    };
    let mut client = nanduti_core::rpc::Client::connect(&paths, nanduti_core::rpc::Caller::default()).expect("connect");
    let d = client
        .call("tui.launch-defaults", json!({ "group": "pi-team/sub" }))
        .expect("launch-defaults");
    assert_eq!(d["json"]["tool"], "pi");
    assert_eq!(d["json"]["tools"], json!(["claude", "pi", "opencode", "codex", "agy"]));

    let inherited = e.json(&["spawn", "--name", "inh", "--group", "pi-team/sub"]);
    assert_eq!(inherited["tool"], "pi");

    let overridden = e.json(&["spawn", "--name", "ovr", "--group", "pi-team/sub", "--tool", "claude"]);
    assert_eq!(overridden["tool"], "claude");

    let o = e.run(&["create-group", "bad-team", "--tool", "nope"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("invalid tool"));
}

#[test]
fn restart_replaces_daemon_pid() {
    let e = Env::new();
    e.ok(&["serve"]);
    let before = std::fs::read_to_string(e.home().join("daemon.lock"))
        .expect("lock before")
        .trim()
        .to_string();
    let out = e.ok(&["restart"]);
    assert!(out.contains("restarted nanduti daemon"), "{out}");
    let after = std::fs::read_to_string(e.home().join("daemon.lock"))
        .expect("lock after")
        .trim()
        .to_string();
    assert!(!after.is_empty());
    assert_ne!(before, after);
}

#[test]
fn startup_terminals_open_and_come_back() {
    let e = Env::new();
    let ran = e.dir.path().join("cockpit.log");
    let config = json!({
        "version": 1,
        "groups": [{ "name": "ops", "path": e.work() }],
        "terminals": [{ "name": "cockpit", "group": "ops", "command": format!("echo up >> '{}'", ran.display()) }],
    });
    let runs = || std::fs::read_to_string(&ran).unwrap_or_default().lines().count();
    let panes = || -> Vec<String> {
        String::from_utf8_lossy(&e.tmux(&["list-sessions", "-F", "#{session_name}"]).stdout)
            .lines()
            .filter(|l| l.starts_with("am_"))
            .map(str::to_string)
            .collect()
    };

    let dup = json!({ "version": 1, "terminals": [{ "name": "c" }, { "name": "c" }] });
    let o = import_json(&e, &["--terminals"], &dup);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("duplicate terminal \"c\" in group \"\""),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );

    let o = import_json(&e, &["--terminals"], &config);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("needs group \"ops\""),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );

    // An import without --terminals stores them but runs nothing yet.
    let o = import_json(&e, &[], &config);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("they open when the daemon next starts"));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(runs(), 0);
    assert!(panes().is_empty());

    let o = import_json(&e, &["--terminals"], &config);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("opens now"));
    assert!(
        e.until(Duration::from_secs(20), || runs() == 1),
        "cockpit never ran its command"
    );
    let first = panes();
    assert_eq!(first.len(), 1, "{first:?}");
    let exported: Value = serde_json::from_str(&e.ok(&["export", "--terminals"])).expect("export json");
    assert_eq!(exported["terminals"], config["terminals"]);

    // A section left out of an import keeps the stored list.
    let o = import_json(&e, &["--presets"], &json!({ "version": 1, "terminals": [] }));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let exported: Value = serde_json::from_str(&e.ok(&["export", "--terminals"])).expect("export json");
    assert_eq!(exported["terminals"], config["terminals"]);

    // The daemon restarts a lost tmux server and reopens the same terminal.
    e.tmux(&["kill-server"]);
    assert!(e.until(Duration::from_secs(20), || runs() == 2), "cockpit not reopened");
    assert_eq!(panes(), first);

    // A new daemon finds it running and types nothing.
    let pid = std::fs::read_to_string(e.home().join("daemon.lock")).expect("lock");
    let _ = Command::new("kill").arg(pid.trim()).status();
    assert!(e.until(Duration::from_secs(5), || {
        !Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }));
    e.ok(&["sessions"]);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(runs(), 2);
    assert_eq!(panes(), first);
}

#[test]
fn tui_divider_drags_with_the_mouse_and_remembers_the_width() {
    let e = Env::new();
    e.ok(&["create-group", "work"]);
    e.start_tui();
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    let divider = || screen().lines().nth(5).and_then(|l| l.chars().position(|c| c == '│'));
    // 160 columns at the default 45% preview: the list's border is column 87.
    assert!(
        e.until(Duration::from_secs(10), || divider() == Some(87)),
        "{}",
        screen()
    );
    let flags = e.tmux(&[
        "display-message",
        "-p",
        "-t",
        "tui",
        "#{mouse_button_flag} #{mouse_sgr_flag} #{mouse_all_flag}",
    ]);
    assert_eq!(
        String::from_utf8_lossy(&flags.stdout).trim(),
        "1 1 0",
        "button-event SGR tracking, no any-motion reports"
    );
    let sgr = |seq: &str| {
        let hex: Vec<String> = format!("\x1b[<{seq}").bytes().map(|b| format!("{b:02x}")).collect();
        let mut a = vec!["send-keys", "-t", "tui", "-H"];
        a.extend(hex.iter().map(String::as_str));
        e.tmux(&a);
    };
    sgr("0;88;6M");
    sgr("32;70;6M");
    sgr("32;60;6M");
    sgr("0;60;6m");
    assert!(
        e.until(Duration::from_secs(5), || divider() == Some(59)),
        "{}",
        screen()
    );
    let saved = e.home().join("tui-split");
    assert!(
        e.until(Duration::from_secs(5), || std::fs::read_to_string(&saved)
            .is_ok_and(|t| t.trim() == "625")),
        "{:?}",
        std::fs::read_to_string(&saved)
    );

    e.tmux(&["send-keys", "-t", "tui", "q"]);
    assert!(e.until(Duration::from_secs(5), || divider().is_none()), "{}", screen());
    e.tmux(&["kill-session", "-t", "tui"]);
    e.start_tui();
    assert!(
        e.until(Duration::from_secs(10), || divider() == Some(59)),
        "{}",
        screen()
    );
}

#[test]
fn tui_sizes_the_cockpit_to_the_preview_and_hands_it_back_on_attach() {
    let e = Env::new();
    let agent = e.spawn("agent", "");
    let o = e.run(&["terminal", "create", "--name", "cockpit", "--nest=false", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let t: Value = serde_json::from_slice(&o.stdout).expect("json");
    let id = t["id"].as_str().expect("id").to_string();
    let session = format!("am_{id}");
    let window = format!("{session}:^");
    // A full-screen panel drawn from the top, redrawn to each new size.
    let panel = r"printf '\033[?1049h'; while :; do printf '\033[2J\033[HTOPROW\033[999;1HBOTTOM'; sleep 0.2; done";
    e.ok(&["terminal", "send", &id, "--command", panel]);
    let state = |w: &str| {
        let o = e.tmux(&[
            "display-message",
            "-p",
            "-t",
            w,
            "#{window_width}x#{window_height} #{window-size} #{session_attached}",
        ]);
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let agent_window = format!("am_{agent}:^");
    let agent_size = state(&agent_window);
    e.start_tui();
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    let divider = || screen().lines().nth(5).and_then(|l| l.chars().position(|c| c == '│'));
    assert!(
        e.until(Duration::from_secs(10), || divider() == Some(87)
            && screen().contains("cockpit")),
        "{}",
        screen()
    );
    // The cockpit's whole panel, top and bottom row, fits the preview text area.
    let fits = |w: u16| {
        e.until(Duration::from_secs(5), || {
            let s = screen();
            state(&window).starts_with(&format!("{w}x"))
                && state(&window).ends_with(" manual 0")
                && s.contains("TOPROW")
                && s.contains("BOTTOM")
        })
    };
    let mut seen = false;
    for _ in 0..4 {
        if fits(70) {
            seen = true;
            break;
        }
        e.tmux(&["send-keys", "-t", "tui", "j"]);
    }
    assert!(seen, "{} {}", state(&window), screen());
    // 160 columns, list 88 with its border: the preview is 72, inset by 2.
    for (cols, rows, text) in [(120, 30, 52), (200, 50, 88), (160, 40, 70)] {
        e.tmux(&[
            "resize-window",
            "-t",
            "tui",
            "-x",
            &cols.to_string(),
            "-y",
            &rows.to_string(),
        ]);
        assert!(fits(text), "tui {cols}x{rows}: {} {}", state(&window), screen());
    }
    let rows: String = state(&window).split(['x', ' ']).nth(1).unwrap_or_default().to_string();

    let sgr = |seq: &str| {
        let hex: Vec<String> = format!("\x1b[<{seq}").bytes().map(|b| format!("{b:02x}")).collect();
        let mut a = vec!["send-keys", "-t", "tui", "-H"];
        a.extend(hex.iter().map(String::as_str));
        e.tmux(&a);
    };
    sgr("0;88;6M");
    sgr("32;70;6M");
    sgr("32;60;6M");
    sgr("0;60;6m");
    assert!(fits(98), "the window grows with the preview: {}", state(&window));
    assert_eq!(state(&window), format!("98x{rows} manual 0"));

    e.tmux(&["send-keys", "-t", "tui", "Enter"]);
    // The client's whole pane, less its status line.
    assert!(
        e.until(Duration::from_secs(5), || state(&window) == "160x39 latest 1"),
        "attached: {}",
        state(&window)
    );
    e.tmux(&["detach-client", "-s", &session]);
    assert!(fits(98), "detached: {}", state(&window));

    // An attach that skips the TUI also gets the client's size.
    e.tmux(&["new-session", "-d", "-s", "other", "-x", "150", "-y", "45", "sleep 600"]);
    e.tmux(&[
        "new-window",
        "-t",
        "other",
        &format!("env -u TMUX tmux -L ntest attach -t {session}"),
    ]);
    assert!(
        e.until(Duration::from_secs(5), || state(&window) == "150x44 latest 1"),
        "attached outside the TUI: {}",
        state(&window)
    );
    e.tmux(&["kill-session", "-t", "other"]);
    assert!(fits(98), "detached again: {}", state(&window));

    assert_eq!(state(&agent_window), agent_size, "an agent's window keeps its size");
    e.tmux(&["send-keys", "-t", "tui", "k"]);
    assert!(
        e.until(Duration::from_secs(5), || !screen().contains("TOPROW")),
        "{}",
        screen()
    );
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        state(&agent_window),
        agent_size,
        "previewing an agent leaves its size alone"
    );
}

// ---- worktree setup ----

fn git_in(e: &Env, dir: &Path, args: &[&str]) {
    let o = e.base("git").arg("-C").arg(dir).args(args).output().expect("git");
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// A repo with a tracked file and an ignored 0600 `.env`.
fn wt_repo(e: &Env, name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let root = e.dir.path().join(name);
    std::fs::create_dir_all(&root).expect("mkdir");
    git_in(e, &root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join(".gitignore"), ".env\nnode_modules/\n").expect("write");
    std::fs::write(root.join("tracked.txt"), "t").expect("write");
    git_in(e, &root, &["add", "."]);
    git_in(
        e,
        &root,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"],
    );
    std::fs::write(root.join(".env"), "TOKEN=hunter2").expect("write");
    std::fs::set_permissions(root.join(".env"), std::fs::Permissions::from_mode(0o600)).expect("chmod");
    root
}

fn set_worktrees(e: &Env, root: &Path, cfg: Value) {
    let file = e.dir.path().join("worktrees.json");
    let doc = json!({ "version": 1, "worktrees": { root.to_str().expect("utf8"): cfg } });
    std::fs::write(&file, doc.to_string()).expect("write");
    e.ok(&["import", "--worktrees", file.to_str().expect("utf8")]);
}

fn spawn_wt(e: &Env, root: &Path, name: &str, prompt: &str) -> Value {
    e.json(&[
        "spawn",
        "--name",
        name,
        "--directory",
        root.to_str().expect("utf8"),
        "--worktree",
        "--prompt",
        prompt,
    ])
}

fn pane_text(e: &Env, id: &str) -> String {
    let pane = format!("am_{id}:^.0");
    String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", &pane]).stdout).into_owned()
}

fn agent_started(e: &Env, prompt: &str) -> bool {
    e.typed().iter().any(|v| {
        v["argv"]
            .as_array()
            .is_some_and(|a| a.iter().filter_map(Value::as_str).any(|w| w.ends_with(prompt)))
    })
}

fn exported(e: &Env, args: &[&str]) -> Value {
    serde_json::from_str(&e.ok(args)).expect("export json")
}

fn at_rest(e: &Env, id: &str) -> bool {
    ["idle", "finished"].contains(
        &e.wait_status(id, &["idle", "finished"], Duration::from_secs(10))
            .as_str(),
    )
}

fn process_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn setup_runs_in_the_pane_before_the_agent_gets_its_prompt() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    set_worktrees(
        &e,
        &root,
        json!({ "copy": [".env", "missing.txt"], "setup": "sleep 2; echo ready > setup.out" }),
    );
    let v = spawn_wt(&e, &root, "alpha", "first prompt");
    let id = v["id"].as_str().expect("id").to_string();
    let wt = PathBuf::from(v["directory"].as_str().or(v["cwd"].as_str()).expect("cwd"));
    assert!(v["warning"].as_str().is_some_and(|w| w.contains("missing.txt")), "{v}");
    assert!(!v["warning"].as_str().unwrap_or("").contains("hunter2"));
    assert_eq!(
        std::fs::read_to_string(wt.join(".env")).expect("copied"),
        "TOKEN=hunter2"
    );
    assert_eq!(
        std::fs::metadata(wt.join(".env")).expect("meta").permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(e.session(&id)["status"], "starting");
    assert!(
        e.until(Duration::from_secs(5), || pane_text(&e, &id)
            .contains("nanduti: running setup: sleep 2")),
        "{}",
        pane_text(&e, &id)
    );
    assert!(!agent_started(&e, "first prompt"), "the agent waits for setup");
    assert_eq!(e.session(&id)["status"], "starting", "a quiet setup stays starting");
    assert!(
        e.until(Duration::from_secs(20), || agent_started(&e, "first prompt")),
        "{}",
        pane_text(&e, &id)
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("setup.out")).expect("setup ran").trim(),
        "ready"
    );
    assert!(
        e.until(Duration::from_secs(10), || e
            .typed()
            .iter()
            .any(|v| v.as_str().is_some_and(|t| t.ends_with("first prompt")))),
        "the prompt reaches the agent"
    );
    assert!(at_rest(&e, &id));
    // A later revive does not run setup again.
    e.ok(&["kill", &id]);
    std::fs::remove_file(wt.join("setup.out")).expect("rm");
    e.ok(&["revive", &id]);
    assert!(at_rest(&e, &id));
    assert!(!wt.join("setup.out").exists());
}

#[test]
fn a_failed_setup_holds_the_agent_and_revive_runs_it_again() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let gate = e.dir.path().join("gate");
    set_worktrees(&e, &root, json!({ "setup": format!("test -f {}", gate.display()) }));
    let id = spawn_wt(&e, &root, "beta", "do the thing")["id"]
        .as_str()
        .expect("id")
        .to_string();
    assert_eq!(e.wait_status(&id, &["errored"], Duration::from_secs(10)), "errored");
    let screen = pane_text(&e, &id);
    assert!(screen.contains("nanduti: running setup: test -f"), "{screen}");
    assert!(screen.contains("setup failed (exit 1)"), "{screen}");
    assert!(!agent_started(&e, "do the thing"));
    let conversation = e.session(&id)["agent_session_id"].as_str().unwrap_or("").to_string();
    // Revive with the same failure stays errored.
    e.ok(&["revive", &id]);
    assert_eq!(e.wait_status(&id, &["errored"], Duration::from_secs(10)), "errored");
    std::fs::write(&gate, "").expect("gate");
    e.ok(&["revive", &id]);
    assert!(
        e.until(Duration::from_secs(20), || agent_started(&e, "do the thing")),
        "{}",
        pane_text(&e, &id)
    );
    let argv: Vec<String> = e
        .typed()
        .iter()
        .filter_map(|v| v["argv"].as_array().cloned())
        .flatten()
        .filter_map(|w| w.as_str().map(str::to_string))
        .collect();
    assert!(!argv.iter().any(|w| w == "--resume"), "a fresh conversation: {argv:?}");
    assert!(argv.contains(&conversation), "{argv:?}");
    assert!(at_rest(&e, &id));
}

#[test]
fn a_daemon_restart_during_setup_leaves_a_revivable_session() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let gate = e.dir.path().join("gate");
    set_worktrees(
        &e,
        &root,
        json!({ "setup": format!("sleep 3; test -f {}", gate.display()) }),
    );
    let id = spawn_wt(&e, &root, "gamma", "after restart")["id"]
        .as_str()
        .expect("id")
        .to_string();
    let pid = std::fs::read_to_string(e.home().join("daemon.lock")).expect("lock");
    let pid = pid.split_whitespace().next().expect("pid").to_string();
    assert!(Command::new("kill").arg(&pid).status().expect("kill").success());
    assert!(e.until(Duration::from_secs(5), || !process_alive(&pid)));
    thread::sleep(Duration::from_secs(5));
    assert_eq!(e.wait_status(&id, &["errored"], Duration::from_secs(10)), "errored");
    std::fs::write(&gate, "").expect("gate");
    e.ok(&["revive", &id]);
    assert!(
        e.until(Duration::from_secs(20), || agent_started(&e, "after restart")),
        "{}",
        pane_text(&e, &id)
    );
}

#[test]
fn killing_or_deleting_a_session_stops_a_running_setup_and_its_children() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let pids = e.dir.path().join("pids");
    set_worktrees(
        &e,
        &root,
        json!({ "setup": format!("nohup sleep 60 >/dev/null 2>&1 & echo $! >> {}; wait", pids.display()) }),
    );
    let first = spawn_wt(&e, &root, "delta", "x");
    let id = first["id"].as_str().expect("id").to_string();
    let read_pid = |n: usize| {
        let mut got = None;
        e.until(Duration::from_secs(10), || {
            got = std::fs::read_to_string(&pids)
                .unwrap_or_default()
                .lines()
                .nth(n)
                .map(str::to_string);
            got.is_some()
        });
        got.expect("setup child pid")
    };
    let child = read_pid(0);
    // nohup: the child survives the pane's SIGHUP, so only nanduti's own stop ends it.
    assert!(process_alive(&child));
    e.ok(&["kill", &id]);
    assert!(
        e.until(Duration::from_secs(10), || !process_alive(&child)),
        "kill left the child"
    );
    // Delete during setup removes the clean worktree like any other.
    let second = spawn_wt(&e, &root, "epsilon", "x");
    let wt = PathBuf::from(second["directory"].as_str().or(second["cwd"].as_str()).expect("cwd"));
    let child = read_pid(1);
    assert!(wt.exists());
    e.ok(&["delete", second["id"].as_str().expect("id")]);
    assert!(
        e.until(Duration::from_secs(10), || !process_alive(&child)),
        "delete left the child"
    );
    assert!(!wt.exists(), "the worktree goes as for any other session");
}

#[test]
fn teardown_runs_only_in_a_clean_worktree_and_a_failure_keeps_it() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let log = e.dir.path().join("teardown.log");
    set_worktrees(
        &e,
        &root,
        json!({ "copy": [".env"], "teardown": format!("echo \"$PWD\" >> {}", log.display()) }),
    );
    let wt_of = |v: &Value| PathBuf::from(v["directory"].as_str().or(v["cwd"].as_str()).expect("cwd"));
    // Clean apart from the copied, ignored file: teardown runs, worktree goes.
    let a = spawn_wt(&e, &root, "clean", "");
    let wt = wt_of(&a);
    assert!(wt.join(".env").exists());
    e.ok(&["delete", a["id"].as_str().expect("id")]);
    let ran = std::fs::read_to_string(&log).expect("teardown ran");
    assert!(ran.trim_end().ends_with("clean"), "{ran}");
    assert!(!wt.exists());
    // Dirty: no teardown, worktree kept.
    let b = spawn_wt(&e, &root, "dirty", "");
    let wt = wt_of(&b);
    std::fs::write(wt.join("work.txt"), "unsaved").expect("write");
    let out = e.ok(&["delete", b["id"].as_str().expect("id")]);
    assert!(out.contains("worktree kept"), "{out}");
    assert_eq!(std::fs::read_to_string(&log).expect("log").lines().count(), 1);
    assert!(wt.exists());
    // A failing teardown keeps the worktree and says so.
    set_worktrees(&e, &root, json!({ "teardown": "exit 4" }));
    let c = spawn_wt(&e, &root, "failing", "");
    let wt = wt_of(&c);
    let out = e.ok(&["delete", c["id"].as_str().expect("id")]);
    assert!(out.contains("teardown failed (exit 4)"), "{out}");
    assert!(wt.exists());
    // A teardown that leaves work behind keeps it too.
    set_worktrees(&e, &root, json!({ "teardown": "echo x > leftover.txt" }));
    let d = spawn_wt(&e, &root, "leaves", "");
    let wt = wt_of(&d);
    let out = e.ok(&["delete", d["id"].as_str().expect("id")]);
    assert!(out.contains("worktree kept"), "{out}");
    assert!(wt.join("leftover.txt").exists());
}

#[test]
fn without_a_worktrees_entry_spawn_revive_and_delete_are_unchanged() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let other = wt_repo(&e, "other");
    set_worktrees(
        &e,
        &other,
        json!({ "copy": [".env"], "setup": "false", "teardown": "false" }),
    );
    let v = spawn_wt(&e, &root, "plain", "hello");
    let id = v["id"].as_str().expect("id").to_string();
    let wt = PathBuf::from(v["directory"].as_str().or(v["cwd"].as_str()).expect("cwd"));
    assert!(v.get("warning").is_none(), "{v}");
    assert!(!wt.join(".env").exists());
    assert!(e.until(Duration::from_secs(20), || agent_started(&e, "hello")));
    assert!(!pane_text(&e, &id).contains("nanduti: running setup"));
    assert!(!e.home().join("hooks").join(format!("{id}.setup")).exists());
    e.ok(&["kill", &id]);
    e.ok(&["revive", &id]);
    assert!(at_rest(&e, &id));
    let out = e.ok(&["delete", &id]);
    assert!(!out.contains("kept") && !out.contains("teardown"), "{out}");
    assert!(!wt.exists());
}

#[test]
fn worktrees_round_trip_through_export_and_import_and_bad_entries_are_refused() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let cfg = json!({ "copy": [".env", "config/local.toml"], "setup": "bun install", "teardown": "just wt-db --drop" });
    set_worktrees(&e, &root, cfg.clone());
    let out = exported(&e, &["export", "--worktrees"]);
    assert_eq!(out["worktrees"][root.to_str().expect("utf8")], cfg);
    // The default export carries it too; an import naming it replaces it.
    assert!(exported(&e, &["export"])["worktrees"].is_object());
    let file = e.dir.path().join("again.json");
    std::fs::write(&file, json!({ "version": 1, "worktrees": {} }).to_string()).expect("write");
    e.ok(&["import", "--worktrees", file.to_str().expect("utf8")]);
    assert!(exported(&e, &["export", "--worktrees"]).get("worktrees").is_none());
    for bad in [
        json!({ "copy": ["../x"] }),
        json!({ "copy": ["/etc/passwd"] }),
        json!({ "setup": "x", "run": "y" }),
    ] {
        let doc = json!({ "version": 1, "worktrees": { root.to_str().expect("utf8"): bad } });
        std::fs::write(&file, doc.to_string()).expect("write");
        let o = e.run(&["import", "--worktrees", file.to_str().expect("utf8")]);
        assert!(!o.status.success(), "{bad}");
    }
    let doc = json!({ "version": 1, "worktrees": { "relative/path": {} } });
    std::fs::write(&file, doc.to_string()).expect("write");
    assert!(
        !e.run(&["import", "--worktrees", file.to_str().expect("utf8")])
            .status
            .success()
    );
}

#[test]
fn a_quiet_setup_does_not_read_as_a_finished_pane_tool() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    set_worktrees(&e, &root, json!({ "setup": "sleep 12" }));
    let o = e.json(&[
        "spawn",
        "--name",
        "quiet",
        "--tool",
        "codex",
        "--directory",
        root.to_str().expect("utf8"),
        "--worktree",
    ]);
    let id = o["id"].as_str().expect("id").to_string();
    let quiet = Instant::now();
    while quiet.elapsed() < Duration::from_secs(9) {
        assert_eq!(e.session(&id)["status"], "starting", "{}", pane_text(&e, &id));
        thread::sleep(Duration::from_millis(100));
    }
    let logged = || e.agent_logs().iter().any(|v| v["tool"] == "codex");
    assert!(e.until(Duration::from_secs(20), logged), "{}", pane_text(&e, &id));
}

fn argv_all(e: &Env) -> Vec<Vec<String>> {
    e.typed()
        .iter()
        .filter_map(|v| v["argv"].as_array())
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .collect()
}

#[test]
fn switch_after_a_failed_setup_runs_setup_and_sends_the_original_prompt() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let gate = e.dir.path().join("gate");
    set_worktrees(&e, &root, json!({ "setup": format!("test -f {}", gate.display()) }));
    let id = spawn_wt(&e, &root, "sw", "original task")["id"]
        .as_str()
        .expect("id")
        .to_string();
    assert_eq!(e.wait_status(&id, &["errored"], Duration::from_secs(10)), "errored");
    std::fs::write(&gate, "").expect("gate");
    e.ok(&["switch", &id, "--tool", "claude", "--model", "sonnet"]);
    assert!(
        e.until(Duration::from_secs(20), || agent_started(&e, "original task")),
        "{}",
        pane_text(&e, &id)
    );
    assert!(pane_text(&e, &id).contains("nanduti: setup finished"));
    assert!(!argv_all(&e).iter().flatten().any(|w| w == "--resume"));
}

#[test]
fn revive_after_a_failed_setup_resumes_a_resumed_spawn() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let gate = e.dir.path().join("gate");
    set_worktrees(&e, &root, json!({ "setup": format!("test -f {}", gate.display()) }));
    let v = e.json(&[
        "spawn",
        "--name",
        "rs",
        "--directory",
        root.to_str().expect("utf8"),
        "--worktree",
        "--resume",
        "old-conv",
    ]);
    let id = v["id"].as_str().expect("id").to_string();
    assert_eq!(e.wait_status(&id, &["errored"], Duration::from_secs(10)), "errored");
    std::fs::write(&gate, "").expect("gate");
    e.ok(&["revive", &id]);
    assert!(
        e.until(Duration::from_secs(20), || {
            argv_all(&e)
                .iter()
                .any(|a| a.windows(2).any(|w| w == ["--resume", "old-conv"]))
        }),
        "{}",
        pane_text(&e, &id)
    );
}

#[test]
fn a_setup_left_by_a_lost_tmux_server_is_stopped_on_revive() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let pids = e.dir.path().join("pids");
    set_worktrees(
        &e,
        &root,
        json!({ "setup": format!("nohup sleep 60 >/dev/null 2>&1 & echo $! >> {}; wait", pids.display()) }),
    );
    let id = spawn_wt(&e, &root, "lost", "x")["id"].as_str().expect("id").to_string();
    let read_pid = |n: usize| {
        let mut got = None;
        e.until(Duration::from_secs(10), || {
            got = std::fs::read_to_string(&pids)
                .unwrap_or_default()
                .lines()
                .nth(n)
                .map(str::to_string);
            got.is_some()
        });
        got.expect("setup child pid")
    };
    let first = read_pid(0);
    // The pane dies without the daemon stopping the setup; nohup keeps the child alive.
    e.tmux(&["kill-session", "-t", &format!("am_{id}")]);
    assert!(e.until(Duration::from_secs(10), || e.session(&id)["status"] == "dead"));
    assert!(process_alive(&first), "the first child outlives its pane");
    e.ok(&["revive", &id]);
    assert!(
        e.until(Duration::from_secs(10), || !process_alive(&first)),
        "revive left the first child"
    );
    let second = read_pid(1);
    e.ok(&["kill", &id]);
    assert!(e.until(Duration::from_secs(10), || !process_alive(&second)));
}

#[test]
fn delete_keeps_the_worktree_when_teardown_cannot_run_as_configured() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let log = e.dir.path().join("teardown.log");
    set_worktrees(
        &e,
        &root,
        json!({ "teardown": format!("echo ran >> {}", log.display()) }),
    );
    e.ok(&["env", "set", "prof", "A=1"]);
    let spawn = |name: &str| {
        e.json(&[
            "spawn",
            "--name",
            name,
            "--directory",
            root.to_str().expect("utf8"),
            "--worktree",
            "--env",
            "prof",
        ])
    };
    let a = spawn("gone-profile");
    let wt = PathBuf::from(a["directory"].as_str().expect("dir"));
    e.ok(&["env", "rm", "prof"]);
    let out = e.ok(&["delete", a["id"].as_str().expect("id")]);
    assert!(
        out.contains("worktree kept") && out.contains("environment profile"),
        "{out}"
    );
    assert!(wt.exists() && !log.exists());
    // An unreadable worktrees setting is said, not hidden.
    e.ok(&["env", "set", "prof", "A=1"]);
    let b = spawn("bad-setting");
    let wt = PathBuf::from(b["directory"].as_str().expect("dir"));
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    db.execute(
        "UPDATE settings SET value = 'not json' WHERE key = 'worktree_config'",
        [],
    )
    .expect("update");
    drop(db);
    let out = e.ok(&["delete", b["id"].as_str().expect("id")]);
    assert!(out.contains("cannot read the worktrees setting"), "{out}");
    assert!(wt.exists() && !log.exists());
}

#[test]
fn delete_names_a_copied_file_that_was_edited() {
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    set_worktrees(&e, &root, json!({ "copy": [".env"] }));
    let v = spawn_wt(&e, &root, "edit", "");
    let wt = PathBuf::from(v["directory"].as_str().expect("dir"));
    std::fs::write(wt.join(".env"), "TOKEN=edited-secret").expect("write");
    let out = e.ok(&["delete", v["id"].as_str().expect("id")]);
    assert!(out.contains("edited in the worktree") && out.contains(".env"), "{out}");
    assert!(!out.contains("edited-secret") && !out.contains("hunter2"));
    assert!(!wt.exists());
}

#[test]
fn a_one_command_setup_that_ignores_sighup_is_stopped_on_kill() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new();
    let root = wt_repo(&e, "repo");
    let pids = e.dir.path().join("pids");
    let script = e.dir.path().join("hupproof");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ntrap '' HUP\necho $$ >> {}\nsleep 60 & wait\n",
            pids.display()
        ),
    )
    .expect("write");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    // The shell execs the script, so no shell is left to carry a marker word.
    set_worktrees(&e, &root, json!({ "setup": script.display().to_string() }));
    let id = spawn_wt(&e, &root, "one", "x")["id"].as_str().expect("id").to_string();
    let mut leader = String::new();
    e.until(Duration::from_secs(10), || {
        leader = std::fs::read_to_string(&pids).unwrap_or_default().trim().to_string();
        !leader.is_empty()
    });
    assert!(process_alive(&leader));
    e.ok(&["kill", &id]);
    assert!(
        e.until(Duration::from_secs(10), || !process_alive(&leader)),
        "kill left the setup"
    );
}

#[test]
fn mail_to_a_session_that_ends_goes_back_to_its_sender() {
    let e = Env::new();
    let ann = e.spawn("ann", "");
    let bob = e.spawn("bob", "");
    let tester = e.spawn("tester", "");
    let came_back = |e: &Env| -> Vec<String> {
        e.typed()
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .filter(|t| t.contains("Your messages came back"))
            .collect()
    };
    assert!(e.run_as(&tester, &["archive-self"]).status.success());
    let held = send_as(&e, &ann, &tester, "hold the recording")["message_id"]
        .as_i64()
        .expect("id");
    send_as(&e, &bob, &tester, "use the new tip");
    let pane = format!("am_{tester}:^.0");
    e.tmux(&["send-keys", "-t", &pane, "-l", "last turn"]);
    e.tmux(&["send-keys", "-t", &pane, "Enter"]);
    assert!(e.until(Duration::from_secs(20), || came_back(&e).len() == 2));
    for text in came_back(&e) {
        assert!(text.contains(&format!("\"tester\" ({tester}) was archived")), "{text}");
        let (own, other) = if text.contains("> hold the recording") {
            ("> hold the recording", "use the new tip")
        } else {
            ("> use the new tip", "hold the recording")
        };
        assert!(text.contains(own) && !text.contains(other), "{text}");
    }
    let status = e.status_of(&ann, held);
    assert_eq!(status["state"], "cancelled");
    assert!(
        status["reason"].as_str().is_some_and(|r| r.contains("returned to you")),
        "{status}"
    );

    let (target, pane) = spawn_with_draft(&e, "target");
    send_as(&e, &ann, &target, "never typed there");
    e.ok(&["archive", &target]);
    assert!(e.until(Duration::from_secs(20), || came_back(&e).len() == 3));
    e.ok(&["archive", &target, "--restore"]);
    clear_draft(&e, &pane);
    thread::sleep(HEARTBEAT);
    assert!(
        !e.typed()
            .iter()
            .filter_map(Value::as_str)
            .any(|t| t.contains("never typed there") && !t.contains("Your messages came back")),
        "a returned message was typed in"
    );
}

#[test]
fn a_turn_that_ends_while_the_daemon_starts_is_seen() {
    let e = Env::new().with("FAKE_CLAUDE_TURN", "60");
    let id = e.spawn("target", "long task");
    assert_eq!(e.wait_status(&id, &["working"], Duration::from_secs(10)), "working");
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    db.busy_timeout(Duration::from_secs(10)).expect("timeout");
    // The new daemon reads "working" and then waits for the store.
    db.execute_batch("BEGIN IMMEDIATE").expect("lock");
    thread::scope(|s| {
        let restart = s.spawn(|| e.run(&["restart"]));
        thread::sleep(Duration::from_secs(3));
        std::fs::write(e.home().join("hooks").join(format!("{id}.status")), "finished").expect("status");
        db.execute_batch("COMMIT").expect("unlock");
        assert!(restart.join().expect("join").status.success());
    });
    assert_eq!(e.wait_status(&id, &["finished"], Duration::from_secs(10)), "finished");
}

#[test]
fn an_agent_that_exits_in_its_last_turn_is_still_archived() {
    let e = Env::new();
    let ann = e.spawn("ann", "");
    let target = e.spawn("target", "");
    assert!(e.run_as(&target, &["archive-self"]).status.success());
    send_as(&e, &ann, &target, "too late");
    let pid = std::fs::read_to_string(e.home().join("hooks").join(format!("{target}.agent"))).expect("record");
    let pid = pid.split_whitespace().next().expect("pid").to_string();
    assert!(
        Command::new("kill")
            .args(["-9", &pid])
            .status()
            .expect("kill")
            .success()
    );
    assert!(e.until(Duration::from_secs(20), || e.session(&target)["archived"] == true));
    assert!(e.until(Duration::from_secs(20), || {
        e.typed()
            .iter()
            .filter_map(Value::as_str)
            .any(|t| t.contains("Your messages came back") && t.contains("> too late"))
    }));
}

#[test]
fn an_end_waits_while_the_user_runs_something_in_the_left_pane() {
    let e = Env::new();
    let target = e.spawn("target", "");
    let record = e.home().join("hooks").join(format!("{target}.agent"));
    assert_eq!(e.wait_status(&target, &["idle"], Duration::from_secs(20)), "idle");
    let text = std::fs::read_to_string(&record).expect("record");
    let pid = text.split_whitespace().next().expect("pid").to_string();
    assert!(
        Command::new("kill")
            .args(["-9", &pid])
            .status()
            .expect("kill")
            .success()
    );
    assert_eq!(e.wait_status(&target, &["dead"], Duration::from_secs(20)), "dead");
    let pane = format!("am_{target}:^.0");
    assert!(
        e.tmux(&["send-keys", "-t", &pane, "sleep 300", "Enter"])
            .status
            .success()
    );
    let runs = || {
        let out = e.tmux(&["display-message", "-p", "-t", &pane, "#{pane_current_command}"]);
        String::from_utf8_lossy(&out.stdout).trim() == "sleep"
    };
    assert!(e.until(Duration::from_secs(20), runs));
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    db.busy_timeout(Duration::from_secs(10)).expect("timeout");
    db.execute(
        "UPDATE sessions SET after_turn = 'archive', after_turn_at = agent_launched_at + 1 WHERE id = ?1",
        [&target],
    )
    .expect("as its last turn asked");
    // Longer than a heartbeat.
    thread::sleep(Duration::from_secs(12));
    assert_eq!(e.session(&target)["archived"], false);
    assert!(runs());
    e.tmux(&["send-keys", "-t", &pane, "C-c"]);
    assert!(e.until(Duration::from_secs(25), || e.session(&target)["archived"] == true));
}

#[test]
fn a_restart_finishes_a_return_it_cut_off() {
    let e = Env::new();
    let ann = e.spawn("ann", "");
    let (target, _pane) = spawn_with_draft(&e, "target");
    send_as(&e, &ann, &target, "queued before the stop");
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    db.busy_timeout(Duration::from_secs(10)).expect("timeout");
    db.execute(
        "UPDATE sessions SET archived = 1, after_turn = 'archived' WHERE id = ?1",
        [&target],
    )
    .expect("as the stop left it");
    e.ok(&["restart"]);
    assert!(e.until(Duration::from_secs(20), || {
        e.typed()
            .iter()
            .filter_map(Value::as_str)
            .any(|t| t.contains("Your messages came back") && t.contains("> queued before the stop"))
    }));
}

/// Runs `keys` in a TUI whose editor fails and waits for `want` on screen.
fn after_a_failed_editor(e: &Env, keys: &[&[&str]], want: &str) {
    e.start_tui_with("", "false");
    fails_in_the_tui(e, keys, want);
}

/// The same in a popup that exits 0 although the editor failed.
fn after_a_failed_popup(e: &Env, keys: &[&[&str]], want: &str) {
    let editor = format!("{POPUP_STAND_IN}false");
    e.start_tui_in("", &editor, " TMUX=\"$TMUX\" TMUX_PANE=\"$TMUX_PANE\"");
    fails_in_the_tui(e, keys, want);
}

fn fails_in_the_tui(e: &Env, keys: &[&[&str]], want: &str) {
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    let shows = |what: &str| {
        assert!(
            e.until(Duration::from_secs(5), || screen().contains(what)),
            "no {what:?} on screen\n{}",
            screen()
        );
    };
    shows("beta");
    for k in keys {
        let mut a = vec!["send-keys", "-t", "tui"];
        a.extend_from_slice(k);
        e.tmux(&a);
    }
    shows(want);
}

#[test]
fn tui_starts_no_session_when_the_editor_fails() {
    let e = Env::new();
    e.spawn("beta", "");
    after_a_failed_editor(&e, &[&["n"], &["-l", "gamma"], &["Enter"]], "new session cancelled");
    assert_eq!(e.json(&["sessions"]).as_array().map(Vec::len), Some(1));
}

#[test]
fn tui_switches_nothing_when_the_editor_fails() {
    let e = Env::new();
    e.spawn("beta", "");
    let launches = || {
        std::fs::read_to_string(e.log())
            .unwrap_or_default()
            .matches("\"argv\"")
            .count()
    };
    assert!(e.until(Duration::from_secs(5), || launches() == 1));
    after_a_failed_editor(&e, &[&["S"]], "switch cancelled");
    assert_eq!(launches(), 1);
}

#[test]
fn tui_starts_no_session_when_the_editor_fails_in_a_popup() {
    let e = Env::new();
    e.spawn("beta", "");
    after_a_failed_popup(
        &e,
        &[&["n"], &["-l", "gamma"], &["Enter"]],
        "new session cancelled: editor failed",
    );
    assert_eq!(e.json(&["sessions"]).as_array().map(Vec::len), Some(1));
}

#[test]
fn tui_switches_nothing_when_the_editor_fails_in_a_popup() {
    let e = Env::new();
    e.spawn("beta", "");
    let launches = || {
        std::fs::read_to_string(e.log())
            .unwrap_or_default()
            .matches("\"argv\"")
            .count()
    };
    assert!(e.until(Duration::from_secs(5), || launches() == 1));
    after_a_failed_popup(&e, &[&["S"]], "switch cancelled: editor failed");
    assert_eq!(launches(), 1);
}

#[test]
fn tui_runs_its_own_editor_in_a_real_popup() {
    let e = Env::new();
    e.spawn("beta", "");
    // The tmux server has no EDITOR, so only the TUI's `false` can fail here.
    e.start_tui_in("", "false", " TMUX=\"$TMUX\" TMUX_PANE=\"$TMUX_PANE\"");
    // A terminal client, which every tmux draws popups on.
    let attach = "env -u TMUX tmux -L ntest attach-session -t tui";
    assert!(e.tmux(&["new-session", "-d", "-s", "outer", attach]).status.success());
    assert!(e.until(Duration::from_secs(5), || {
        !e.tmux(&["list-clients", "-t", "tui"]).stdout.is_empty()
    }));
    fails_in_the_tui(
        &e,
        &[&["n"], &["-l", "gamma"], &["Enter"]],
        "new session cancelled: editor failed",
    );
    assert_eq!(e.json(&["sessions"]).as_array().map(Vec::len), Some(1));
}

#[test]
fn tui_starts_no_session_when_the_editor_popup_does_not_open() {
    let e = Env::new();
    e.spawn("beta", "");
    e.start_tui_in("", "false", " TMUX=\"$TMUX\" TMUX_PANE=\"$TMUX_PANE\"");
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    let shows = |what: &str| {
        assert!(
            e.until(Duration::from_secs(5), || screen().contains(what)),
            "no {what:?} on screen\n{}",
            screen()
        );
    };
    shows("beta");
    // On a control-mode client tmux 3.8 opens no popup and reports success; 3.6
    // runs the command there, unseen. Either way nothing may start.
    let mut client = e
        .base("tmux")
        .args(["-L", "ntest", "-C", "attach-session", "-t", "tui"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("tmux");
    assert!(e.until(Duration::from_secs(5), || {
        !e.tmux(&["list-clients", "-t", "tui"]).stdout.is_empty()
    }));
    for k in [&["n"][..], &["-l", "gamma"], &["Enter"]] {
        let mut a = vec!["send-keys", "-t", "tui"];
        a.extend_from_slice(k);
        e.tmux(&a);
    }
    shows("new session cancelled");
    drop(client.stdin.take());
    let _ = client.wait();
    assert_eq!(e.json(&["sessions"]).as_array().map(Vec::len), Some(1));
}

#[test]
fn a_send_with_no_session_and_no_from_names_the_flag() {
    let e = Env::new();
    let id = e.spawn("beta", "");
    let o = e.run(&["send", &id, "hi"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("not inside an Agent Manager session or terminal"), "{err}");
    assert!(err.contains("--from <name>"), "{err}");
}

#[test]
fn tui_takes_a_paste_as_text_and_never_as_keys() {
    let e = Env::new();
    let beta = e.spawn("beta", "");
    // Held back so that the first paste lands before the TUI is up.
    e.start_tui_with("sleep 1; ", "fake-editor");
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    let keys = |k: &[&str]| {
        let mut a = vec!["send-keys", "-t", "tui"];
        a.extend_from_slice(k);
        e.tmux(&a);
    };
    // Brackets only if the pane asked for them, newlines as CR: what a terminal does.
    let paste = |text: &str| {
        e.tmux(&["set-buffer", "-b", "clip", "--", text]);
        let o = e.tmux(&["paste-buffer", "-p", "-d", "-b", "clip", "-t", "tui"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    let shows = |want: &str| {
        assert!(
            e.until(Duration::from_secs(10), || screen().contains(want)),
            "no {want:?} on screen\n{}",
            screen()
        );
    };
    let bracketed = || e.until(Duration::from_secs(10), || e.tui_modes().0);
    let log = || std::fs::read_to_string(e.log()).unwrap_or_default();
    // Unbracketed, this is `x` then `y`: kill. The `?` proves the list was reading.
    paste("x\ny\n");
    // The only row, so no `select`: its late focus event would close the prompt.
    shows("beta");
    assert!(bracketed(), "{}", screen());
    keys(&["?"]);
    shows("fork the conversation");
    keys(&["Escape"]);
    assert!(e.until(Duration::from_secs(5), || !screen().contains("fork the conversation")));
    assert!(!screen().contains("(y/n)"), "{}", screen());
    assert!(e.tmux(&["has-session", "-t", &format!("am_{beta}")]).status.success());

    keys(&["Space"]);
    shows("prompt:");
    paste("first line\nq second line");
    shows("prompt: first line");
    shows("         q second line");
    shows("-- INSERT --");
    assert!(!log().contains("first line"), "submitted by the paste: {}", log());
    keys(&["Enter"]);
    assert!(
        e.until(Duration::from_secs(10), || log()
            .contains(r#""first line\nq second line""#)),
        "{}",
        log()
    );

    // In the list every one of these is a command; the `?` after proves they were read.
    paste("q\nx\nd\ny");
    keys(&["?"]);
    shows("fork the conversation");
    keys(&["Escape"]);
    assert!(e.until(Duration::from_secs(5), || !screen().contains("fork the conversation")));
    assert!(!screen().contains("(y/n)"), "{}", screen());

    keys(&["x"]);
    shows("kill beta? (y/n)");
    paste("y");
    keys(&["n"]);
    assert!(e.until(Duration::from_secs(5), || !screen().contains("(y/n)")));
    assert!(e.tmux(&["has-session", "-t", &format!("am_{beta}")]).status.success());

    keys(&["r"]);
    shows("rename to: beta");
    keys(&["C-u"]);
    paste("two words\nand more\n");
    shows("rename to: two words and more");
    keys(&["Escape"]);
    shows("-- NORMAL --");
    keys(&["Escape"]);
    shows("esc again drops the change");
    keys(&["Escape"]);
    assert!(e.until(Duration::from_secs(5), || !screen().contains("rename to")));

    // Attaching releases the terminal, and the tmux client switches the mode off as it leaves.
    keys(&["Enter"]);
    let client = || e.tmux(&["list-clients", "-t", &format!("am_{beta}")]).stdout;
    assert!(
        e.until(Duration::from_secs(10), || !client().is_empty()),
        "{}",
        screen()
    );
    keys(&["C-q"]);
    assert!(e.until(Duration::from_secs(10), || client().is_empty()), "{}", screen());
    shows("nanduti");
    assert!(bracketed(), "off after attach\n{}", screen());
    keys(&["Space"]);
    shows("prompt:");
    paste("third\nfourth");
    shows("prompt: third");
    shows("         fourth");
    // An esc and a left arrow in one write, then the letter it stands on.
    keys(&["-H", "1b", "1b", "5b", "44"]);
    shows("-- NORMAL --");
    keys(&["x"]);
    shows("         fourh");
}

#[test]
fn tui_reads_no_key_while_the_editor_runs_and_takes_the_terminal_back() {
    let e = Env::new();
    let beta = e.spawn("beta", "");
    let dir = e.dir.path();
    // Leaves the terminal as a killed editor would, and waits to be told how to end.
    let script = dir.join("editor.sh");
    std::fs::write(
        &script,
        r#"d=$(dirname "$0")
stty raw -echo
printf '\033[?2004l\033[5 q\033[?1002h'
echo up >"$d/up"
while [ ! -s "$d/go" ]; do sleep 0.05; done
printf 'from the editor\n' >>"$1"
[ "$(cat "$d/go")" = die ] && kill -9 $$
exit 0
"#,
    )
    .expect("script");
    // What the shell had on screen, and where it goes on after the TUI.
    e.start_tui_with(
        "seq 101 112; trap 'echo back; sleep 60' EXIT; ",
        &format!("sh {}", script.display()),
    );
    let screen = || String::from_utf8_lossy(&e.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout).into_owned();
    let keys = |k: &[&str]| {
        let mut a = vec!["send-keys", "-t", "tui"];
        a.extend_from_slice(k);
        e.tmux(&a);
    };
    let shows = |want: &str| {
        assert!(
            e.until(Duration::from_secs(10), || screen().contains(want)),
            "no {want:?} on screen\n{}",
            screen()
        );
    };
    shows("beta");
    assert!(e.until(Duration::from_secs(10), || e.tui_modes().0), "{}", screen());
    let before = e.tui_modes();
    keys(&["Space"]);
    shows("-- INSERT --");
    keys(&["-l", "my words"]);
    for (end, text) in [("die", "my words"), ("save", "from the editor")] {
        for f in ["up", "go"] {
            let _ = std::fs::remove_file(dir.join(f));
        }
        keys(&["C-g"]);
        assert!(
            e.until(Duration::from_secs(10), || dir.join("up").exists()),
            "{}",
            screen()
        );
        let as_left = (false, "5".to_string());
        assert!(e.until(Duration::from_secs(5), || e.tui_modes() == as_left));
        // Commands of the list, an enter that would send, and ctrl+c.
        keys(&["Escape", "q", "x", "y", "Enter", "C-c", "C-c"]);
        std::fs::write(dir.join("go"), end).expect("go");
        shows("-- INSERT --");
        shows(text);
        if end == "die" {
            shows("text unchanged; your save is in");
        }
        assert!(
            e.until(Duration::from_secs(5), || e.tui_modes() == before),
            "{:?} {before:?}",
            e.tui_modes()
        );
        // The keys typed into the editor are gone, not waiting.
        keys(&["-l", "!"]);
        shows("!");
        assert!(screen().contains("-- INSERT --"), "{}", screen());
    }
    let log = || std::fs::read_to_string(e.log()).unwrap_or_default();
    assert!(!log().contains("my words"), "sent without enter: {}", log());
    assert!(e.tmux(&["has-session", "-t", &format!("am_{beta}")]).status.success());
    keys(&["Enter"]);
    assert!(
        e.until(Duration::from_secs(10), || log().contains("from the editor")),
        "{}\n{}",
        screen(),
        log()
    );
    keys(&["q"]);
    shows("111\n112\nback");
}

/// An `Env` whose tmux damages its answers as [`faults`] says.
fn faulty() -> Env {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = format!(
        "{0}/faulty:{0}:{1}",
        fixtures.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let e = Env::new();
    let file = e.dir.path().join("faults").display().to_string();
    e.with("PATH", &path).with("TMUX_FAULTS", &file)
}

fn faults(e: &Env, lines: &str) {
    std::fs::write(e.dir.path().join("faults"), lines).expect("faults");
}

fn daemon_log(e: &Env) -> String {
    std::fs::read_to_string(e.home().join("daemon.log")).unwrap_or_default()
}

fn logs(e: &Env, text: &str) {
    let seen = e.until(Duration::from_secs(15), || daemon_log(e).contains(text));
    assert!(seen, "no {text:?} in {}", daemon_log(e));
}

/// A session came or went, so the daemon lists the panes again.
fn relist(e: &Env) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let name = format!("other{}", N.fetch_add(1, Ordering::Relaxed));
    assert!(e.tmux(&["new-session", "-d", "-s", &name, "cat"]).status.success());
}

fn stop_daemon(e: &Env) {
    let pid = std::fs::read_to_string(e.home().join("daemon.lock")).expect("daemon.lock");
    let kill = |args: &[&str]| Command::new("kill").args(args).stderr(Stdio::null()).status();
    assert!(kill(&[pid.trim()]).expect("kill").success());
    assert!(e.until(Duration::from_secs(10), || {
        !kill(&["-0", pid.trim()]).expect("kill").success()
    }));
}

fn record_of(e: &Env, id: &str) -> PathBuf {
    e.home().join("hooks").join(format!("{id}.agent"))
}

/// What a revive that starts nothing leaves alone.
fn kept(e: &Env, id: &str) -> (String, String, i64, String) {
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    let (status, launch, conversation) = db
        .query_row(
            "SELECT status, agent_launched_at, agent_session_id FROM sessions WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("row");
    let record = std::fs::read_to_string(record_of(e, id)).unwrap_or_default();
    (record, status, launch, conversation)
}

fn idle_agent(e: &Env, name: &str) -> String {
    let id = e.spawn(name, "");
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
    id
}

/// The agent's process ends and leaves its pane to the shell.
fn end_agent(e: &Env, id: &str) {
    let record = std::fs::read_to_string(record_of(e, id)).expect("record");
    let pid = record.split_whitespace().next().expect("pid");
    assert!(Command::new("kill").arg(pid).status().expect("kill").success());
    assert_eq!(e.wait_status(id, &["dead"], Duration::from_secs(20)), "dead");
}

fn refused(e: &Env, args: &[&str]) -> String {
    let o = e.run(args);
    let text = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(!o.status.success(), "{args:?} went through");
    text
}

fn send_refused(e: &Env, sender: &str, to: &str) -> String {
    let o = e.run_as(sender, &["send", to, "hello"]);
    assert!(!o.status.success(), "a send went through");
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn agents_started(e: &Env) -> usize {
    e.typed().iter().filter(|v| v["argv"].is_array()).count()
}

fn shown_in(e: &Env, id: &str) -> String {
    let o = e.tmux(&["capture-pane", "-p", "-J", "-t", &format!("am_{id}:^.0")]);
    assert!(o.status.success(), "no pane for {id}");
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// `/clear` in the agent gives it a new conversation, which its row follows.
fn follows_clear(e: &Env, id: &str) -> bool {
    let before = kept(e, id).3;
    let pane = format!("am_{id}:^.0");
    assert!(e.tmux(&["send-keys", "-t", &pane, "-l", "/clear"]).status.success());
    assert!(e.tmux(&["send-keys", "-t", &pane, "Enter"]).status.success());
    e.until(Duration::from_secs(15), || {
        let now = kept(e, id).3;
        !now.is_empty() && now != before
    })
}

#[test]
fn a_damaged_pane_list_loses_no_session() {
    let e = faulty();
    let id = idle_agent(&e, "kept");
    let sender = idle_agent(&e, "sender");
    let before = kept(&e, &id);
    for (n, (fault, says)) in [
        (
            "empty".to_string(),
            "is not believed: it is not a list of all panes".to_string(),
        ),
        (
            format!("cut {id}"),
            "is not believed: 1 of its rows were cut short".into(),
        ),
        (format!("drop {id}"), format!("the pane list left out {id}")),
    ]
    .into_iter()
    .enumerate()
    {
        faults(&e, &fault);
        relist(&e);
        logs(&e, &says);
        let said = refused(&e, &["revive", &id]);
        assert!(said.contains("is still running"), "{fault}: {said}");
        assert_eq!(kept(&e, &id), before, "{fault}");
        let o = e.run_as(&sender, &["send", &id, &format!("note {n}"), "--json"]);
        assert!(o.status.success(), "{fault}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(
            e.until(Duration::from_secs(20), || e.envelopes().len() == n + 1),
            "{fault}"
        );
        assert_eq!(e.wait_status(&id, &["finished"], Duration::from_secs(20)), "finished");
        e.ok(&["read", &id]);
        let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
        db.execute("UPDATE sessions SET status = 'idle' WHERE id = ?1", [&id])
            .expect("idle");
    }
    assert_eq!(agents_started(&e), 2);
    assert!(!shown_in(&e, &id).contains("exec sh"));
    faults(&e, "");
    assert!(
        e.tmux(&["kill-session", "-t", &format!("=am_{sender}")])
            .status
            .success()
    );
    logs(&e, &format!("panes closed: {sender} (2 before, 1 now)"));
    for line in daemon_log(&e).lines() {
        assert!(
            line.starts_with("20") && line.as_bytes().get(10) == Some(&b'T'),
            "{line}"
        );
    }
}

#[test]
fn revive_asks_tmux_before_it_trusts_an_empty_pane_map() {
    let e = faulty();
    let id = idle_agent(&e, "live");
    let sender = idle_agent(&e, "sender");
    let before = kept(&e, &id);
    stop_daemon(&e);
    // A daemon that starts while tmux says nothing of the session.
    faults(&e, &format!("drop {id}\nmute {id}"));
    assert_eq!(e.session(&id)["status"], "idle", "not known is not dead");
    let said = refused(&e, &["revive", &id]);
    assert!(said.contains("whether it is running is not known"), "{said}");
    let said = send_refused(&e, &sender, &id);
    assert!(said.contains("nothing was sent"), "{said}");
    assert_eq!(kept(&e, &id), before);
    faults(&e, "");
    let said = refused(&e, &["revive", &id]);
    assert!(said.contains("is still running"), "{said}");
    logs(&e, &format!("the pane of {id} is open; the pane list had it otherwise"));
    assert_eq!(kept(&e, &id), before);
    assert_eq!(agents_started(&e), 2);
    assert!(!shown_in(&e, &id).contains("exec sh"));
    assert!(follows_clear(&e, &id));
}

#[test]
fn a_revive_that_meets_the_open_session_changes_nothing() {
    let e = faulty();
    let id = idle_agent(&e, "twin");
    let before = kept(&e, &id);
    faults(&e, &format!("drop {id}\nhide {id}"));
    relist(&e);
    logs(&e, &format!("panes closed: {id} (1 before, 0 now)"));
    let before = (before.0, "dead".to_string(), before.2, before.3);
    assert_eq!(e.wait_status(&id, &["dead"], Duration::from_secs(10)), "dead");
    let said = refused(&e, &["revive", &id]);
    assert!(said.contains("is still running"), "{said}");
    logs(
        &e,
        &format!("nothing was started for {id}: tmux already has its session"),
    );
    assert_eq!(kept(&e, &id), before);
    assert_eq!(agents_started(&e), 1);
    faults(&e, "");
    let said = refused(&e, &["revive", &id]);
    assert!(said.contains("is still running"), "{said}");
    assert!(follows_clear(&e, &id), "the failed revive must not outdate the agent");
}

#[test]
fn a_relaunch_that_fails_keeps_the_record() {
    let e = faulty();
    let id = idle_agent(&e, "fails");
    e.ok(&["kill", &id]);
    let before = kept(&e, &id);
    assert!(!before.0.is_empty() && before.2 > 0);
    faults(&e, &format!("refuse {id}"));
    refused(&e, &["revive", &id]);
    logs(&e, &format!("a relaunch of {id} failed"));
    assert_eq!(kept(&e, &id), before);
    // One that ended by itself has its last status on file.
    let ended = idle_agent(&e, "ended");
    end_agent(&e, &ended);
    assert!(
        e.tmux(&["kill-session", "-t", &format!("=am_{ended}")])
            .status
            .success()
    );
    logs(&e, &format!("panes closed: {ended}"));
    let was = kept(&e, &ended);
    faults(&e, &format!("refuse {ended}"));
    refused(&e, &["revive", &ended]);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(kept(&e, &ended), was);
    // Started, but the answer says otherwise.
    faults(&e, &format!("lost {id}"));
    e.ok(&["revive", &id]);
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
    let after = kept(&e, &id);
    assert!(
        after.2 > before.2 && after.0.contains(&after.2.to_string()),
        "{after:?}"
    );
    assert_eq!(agents_started(&e), 3);
}

#[test]
fn a_stale_adopted_record_does_not_end_a_working_agent() {
    let e = faulty().with("FAKE_CLAUDE_TURN", "6");
    let id = idle_agent(&e, "adopted");
    let sender = idle_agent(&e, "sender");
    let old = e.dir.path().join("old-hooks");
    std::fs::create_dir(&old).expect("mkdir");
    std::fs::write(old.join(format!("{id}.agent")), "1999999 5 /dev/ttys003\n").expect("write");
    let dir = old.display().to_string();
    let db = rusqlite::Connection::open(e.home().join("state.db")).expect("open");
    db.execute(
        "INSERT INTO settings (key, value) VALUES ('nanduti_adopted_hooks_dir', ?1)",
        [&dir],
    )
    .expect("setting");
    let pane = format!("am_{id}:^.0");
    assert!(
        e.tmux(&["send-keys", "-t", &pane, "-l", "a long turn"])
            .status
            .success()
    );
    assert!(e.tmux(&["send-keys", "-t", &pane, "Enter"]).status.success());
    assert_eq!(e.wait_status(&id, &["working"], Duration::from_secs(20)), "working");
    std::fs::remove_file(record_of(&e, &id)).expect("remove");
    let o = e.run_as(&sender, &["send", &id, "one more", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let sent: Value = serde_json::from_slice(&o.stdout).expect("json");
    assert_eq!(sent["queue_position"], 1, "{sent}");
    assert_eq!(e.session(&id)["status"], "working");
    let said = refused(&e, &["revive", &id]);
    assert!(said.contains("is still running"), "{said}");
    assert!(e.until(Duration::from_secs(20), || e.envelopes().len() == 1));
}

#[test]
fn a_revive_types_only_into_a_free_shell() {
    let e = faulty();
    let id = idle_agent(&e, "ended");
    let sender = idle_agent(&e, "sender");
    end_agent(&e, &id);
    let said = send_refused(&e, &sender, &id);
    assert!(
        said.contains("is not running (its agent has exited); revive it with"),
        "{said}"
    );
    let pane = format!("am_{id}:^.0");
    let runs = |line: &str| {
        assert!(e.tmux(&["send-keys", "-t", &pane, "-l", line]).status.success());
        assert!(e.tmux(&["send-keys", "-t", &pane, "Enter"]).status.success());
    };
    let before = kept(&e, &id);
    runs("cat");
    let in_front = |name: &str| {
        let o = e.tmux(&["display-message", "-p", "-t", &pane, "#{pane_current_command}"]);
        String::from_utf8_lossy(&o.stdout).trim() == name
    };
    assert!(e.until(Duration::from_secs(10), || in_front("cat")));
    let said = send_refused(&e, &sender, &id);
    assert!(
        said.contains("its agent has exited") && !said.contains("revive"),
        "{said}"
    );
    let said = refused(&e, &["revive", &id]);
    assert!(said.contains("another program runs in its pane"), "{said}");
    assert_eq!(kept(&e, &id), before);
    assert!(!shown_in(&e, &id).contains("exec sh"));
    assert!(e.tmux(&["send-keys", "-t", &pane, "C-c"]).status.success());
    assert!(e.until(Duration::from_secs(10), || !in_front("cat")));
    e.ok(&["revive", &id]);
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
    assert_eq!(agents_started(&e), 3);
}

#[test]
fn two_revives_on_a_slow_tmux_start_one_agent() {
    let e = faulty();
    let id = idle_agent(&e, "raced");
    for (n, closed) in [(2, false), (3, true)] {
        if closed {
            e.ok(&["kill", &id]);
        } else {
            end_agent(&e, &id);
        }
        faults(&e, "slow");
        let went: Vec<bool> = thread::scope(|s| {
            let both: Vec<_> = (0..2)
                .map(|_| s.spawn(|| e.run(&["revive", &id]).status.success()))
                .collect();
            both.into_iter().map(|t| t.join().expect("join")).collect()
        });
        faults(&e, "");
        assert_eq!(went.iter().filter(|ok| **ok).count(), 1, "{went:?}\n{}", daemon_log(&e));
        assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
        assert_eq!(agents_started(&e), n);
    }
}

#[test]
fn an_end_during_a_revive_leaves_no_agent_behind() {
    let e = faulty();
    for end in ["kill", "delete"] {
        for wait in [0, 1300] {
            faults(&e, "");
            let id = idle_agent(&e, &format!("{end}{wait}"));
            e.ok(&["kill", &id]);
            faults(&e, "slow");
            let (began, ended) = thread::scope(|s| {
                let revive = s.spawn(|| e.run(&["revive", &id]));
                thread::sleep(Duration::from_millis(wait));
                let began = nanduti_core::store::now_ns();
                let ended = e.run(&[end, &id]).status.success();
                revive.join().expect("join");
                (began, ended)
            });
            assert!(ended, "{end} after {wait} ms");
            let row = e.session(&id);
            if end == "delete" {
                assert!(row.is_null() && !has_pane(&e, &id), "{wait} ms: {row}");
            } else if has_pane(&e, &id) {
                assert!(kept(&e, &id).2 > began, "{wait} ms: revived before the kill, and alive");
            } else {
                assert_eq!(row["status"], "dead", "{wait} ms");
            }
        }
    }
}

/// A message for a sleeping session, while tmux does not say whether it has a pane.
#[test]
fn a_wake_without_an_answer_from_tmux_is_made_again() {
    let e = sleepy_on(faulty(), "0");
    let (id, conv) = resumable(&e, "sleeper");
    assert_sleeps(&e, &id);
    let sender = idle_agent(&e, "sender");
    let send = |text: &str| {
        let o = e.run_as(&sender, &["send", &id, text]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    faults(&e, &format!("mute {id}"));
    send("plum-1");
    logs(&e, &format!("waking {id} for its messages failed"));
    assert!(sleeps(&e, &id), "{}", e.session(&id));
    // The agent starts, and tmux says neither that nor whether it is there.
    faults(&e, &format!("dark {id}"));
    send("plum-2");
    logs(&e, &format!("a relaunch of {id} failed"));
    assert!(e.until(Duration::from_secs(20), || launches(&e, &conv).len() == 2));
    faults(&e, "");
    send("plum-3");
    let all = || e.envelopes().join("\n");
    let texts = ["plum-1", "plum-2", "plum-3"];
    assert!(
        e.until(Duration::from_secs(40), || texts.iter().all(|t| all().contains(t))),
        "{}\n{}",
        all(),
        daemon_log(&e)
    );
    for t in texts {
        assert_eq!(all().matches(t).count(), 1, "{t}: {}", all());
    }
    assert_eq!(launches(&e, &conv).len(), 2, "woken once");
}

#[test]
fn a_restart_that_starts_nothing_keeps_the_conversation() {
    let e = faulty();
    let id = idle_agent(&e, "again");
    let conversation = kept(&e, &id).3;
    faults(&e, &format!("refuse {id}"));
    let paths = nanduti_core::paths::Paths {
        home: e.home(),
        socket_name: "ntest".into(),
    };
    let mut client = nanduti_core::rpc::Client::connect(&paths, nanduti_core::rpc::Caller::default()).expect("connect");
    assert!(client.call("tui.restart", json!({ "id": id })).is_err());
    assert_eq!(kept(&e, &id).3, conversation);
    faults(&e, "");
    e.ok(&["revive", &id]);
    assert!(e.until(Duration::from_secs(15), || {
        launches(&e, &conversation)
            .iter()
            .any(|l| has_pair(l, "--resume", &conversation))
    }));
}

#[test]
fn a_kill_ends_an_agent_the_pane_map_does_not_have() {
    let e = faulty();
    let id = idle_agent(&e, "unseen");
    stop_daemon(&e);
    faults(&e, &format!("drop {id}\nmute {id}"));
    assert_eq!(e.session(&id)["status"], "idle");
    faults(&e, "");
    e.ok(&["kill", &id]);
    assert!(!has_pane(&e, &id));
    assert_eq!(e.session(&id)["status"], "dead");
}

/// Replies are paired with commands by their order, so one more or one less
/// would hand a command the answer to another.
#[test]
fn tmux_answers_each_command_line_once() {
    let e = Env::new();
    let cwd = e.work().display().to_string();
    let lines = [
        "display-message -p ready".to_string(),
        "set-option -t _ctl status off".into(),
        "set-hook -g after-list-panes 'display-message -p hooked'".into(),
        "set-hook -g after-new-session 'list-panes -a'".into(),
        format!("new-session -d -s am_1 -x 80 -y 24 -c '{cwd}' 'exec cat'"),
        "new-session -d -s am_1 'exec cat'".into(),
        "list-panes -a -F '#{session_name}'".into(),
        "list-panes -s -t '=am_1:'".into(),
        "list-panes -s -t '=am_2:'".into(),
        "set-buffer -b b 'two\nlines'".replace('\n', " "),
        "paste-buffer -p -d -b b -t '=am_1:^.0'".into(),
        "paste-buffer -b none -t '=am_1:^.0'".into(),
        "send-keys -t '=am_1:^.0' -l 'a ; b'".into(),
        "send-keys -t '=am_1:^.0' Enter".into(),
        "copy-mode -t '=am_1:^.0'".into(),
        "send-keys -t '=am_1:^.0' -X cancel".into(),
        "capture-pane -p -t '=am_1:^.0'".into(),
        "resize-window -t am_1 -x 90 -y 20".into(),
        "no-such-command".into(),
        "kill-session -t am_1".into(),
        "kill-session -t am_1".into(),
        "display-message -p last".into(),
    ];
    let mut tmux = e.base("tmux");
    tmux.args(["-L", "ntest", "-C", "new-session", "-A", "-s", "_ctl"]);
    let mut tmux = tmux.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().expect("tmux");
    let mut keys = tmux.stdin.take().expect("stdin");
    keys.write_all((lines.join("\n") + "\n").as_bytes()).expect("write");
    let (tx, rx) = mpsc::channel();
    let mut out = tmux.stdout.take().expect("stdout");
    let reader = thread::spawn(move || {
        let mut all = Vec::new();
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = out.read(&mut buf) {
            all.extend_from_slice(&buf[..n]);
            if String::from_utf8_lossy(&all).contains("\nlast\n") {
                let _ = tx.send(());
            }
        }
        String::from_utf8_lossy(&all).into_owned()
    });
    rx.recv_timeout(Duration::from_secs(20)).expect("the last answer");
    // Time for an answer too many.
    thread::sleep(Duration::from_millis(500));
    drop(keys);
    let _ = tmux.wait();
    let all = reader.join().expect("reader");
    let answers = all
        .lines()
        .filter(|l| l.starts_with("%begin ") && l.ends_with(" 1"))
        .count();
    assert_eq!(answers, lines.len(), "{all}");
}

fn tui(e: &Env, op: &str, params: Value) -> Result<Value, String> {
    let paths = nanduti_core::paths::Paths {
        home: e.home(),
        socket_name: "ntest".into(),
    };
    let mut client = nanduti_core::rpc::Client::connect(&paths, nanduti_core::rpc::Caller::default()).expect("connect");
    client.call(op, params).map_err(|e| e.to_string())
}

/// The record goes while the agent runs. When the agent exits, it says only
/// "ended", or nothing if it goes again.
#[test]
fn no_message_runs_in_the_shell_of_an_agent_without_a_record() {
    let e = Env::new().with("FAKE_CLAUDE_TURN", "4");
    let sender = idle_agent(&e, "sender");
    for left in ["ended", "nothing"] {
        let id = idle_agent(&e, left);
        let made = e.dir.path().join(format!("made-{left}"));
        let line = format!("touch {}", made.display());
        let record = record_of(&e, &id);
        let pid = std::fs::read_to_string(&record).expect("record");
        let pid = pid.split_whitespace().next().expect("pid");
        std::fs::remove_file(&record).expect("remove");
        assert!(e.run_as(&sender, &["send", &id, "a turn"]).status.success());
        assert_eq!(e.wait_status(&id, &["working"], Duration::from_secs(20)), "working");
        let o = e.run_as(&sender, &["send", &id, &line]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(Command::new("kill").arg(pid).status().expect("kill").success());
        let ended = || std::fs::read_to_string(&record).is_ok_and(|t| t == "ended\n");
        assert!(e.until(Duration::from_secs(10), ended));
        if left == "nothing" {
            std::fs::remove_file(&record).expect("remove");
        }
        // As if the agent had come to rest just before it went.
        std::fs::write(e.home().join(format!("hooks/{id}.status")), "idle").expect("status");
        let o = e.run_as(&sender, &["send", &id, &format!("{line} {}-2", made.display())]);
        thread::sleep(HEARTBEAT);
        assert!(!made.exists(), "{left}: the message ran\n{}", shown_in(&e, &id));
        assert!(!o.status.success(), "{left}: sent into a shell");
        let said = String::from_utf8_lossy(&o.stderr);
        assert!(said.contains("its agent has exited"), "{left}: {said}");
        assert!(
            tui(&e, "tui.type", json!({ "id": id, "text": line })).is_err(),
            "{left}"
        );
        thread::sleep(HEARTBEAT);
        assert!(!made.exists(), "{left}: the message ran\n{}", shown_in(&e, &id));
        assert!(!shown_in(&e, &id).contains("touch"), "{left}: {}", shown_in(&e, &id));
        e.ok(&["revive", &id]);
        assert!(
            e.until(Duration::from_secs(20), || e
                .envelopes()
                .iter()
                .any(|m| m.contains(&format!("made-{left}")))),
            "{left}: the first message arrives after a revive"
        );
        assert!(!made.exists());
    }
}

#[test]
fn an_end_does_not_wait_for_the_fetch_of_a_spawn() {
    let e = Env::new();
    let root = wt_repo(&e, "far");
    let far = e.dir.path().join("fetching");
    let ssh = format!("touch {}; sleep 4; false", far.display());
    git_in(&e, &root, &["remote", "add", "origin", "ssh://127.0.0.1/none"]);
    git_in(&e, &root, &["config", "core.sshCommand", &format!("sh -c '{ssh}' ssh")]);
    let live = idle_agent(&e, "live");
    let ids: Vec<(&str, String)> = ["kill", "archive", "delete"]
        .map(|end| (end, idle_agent(&e, end)))
        .into();
    for (_, id) in &ids {
        e.ok(&["kill", id]);
    }
    let quick = |what: &str, began: Instant| {
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "{what}: {:?}",
            began.elapsed()
        );
    };
    thread::scope(|s| {
        let spawn = s.spawn(|| spawn_wt(&e, &root, "fetches", ""));
        assert!(e.until(Duration::from_secs(10), || far.exists()));
        let revives: Vec<_> = ids
            .iter()
            .map(|(end, id)| (*end, s.spawn(|| e.run(&["revive", id]))))
            .collect();
        thread::sleep(Duration::from_millis(700));
        let began = Instant::now();
        let said = refused(&e, &["revive", &live]);
        assert!(said.contains("is still running"), "{said}");
        quick("a refusal", began);
        for (end, id) in &ids {
            let began = Instant::now();
            tui(&e, &format!("tui.{end}"), json!({ "id": id })).expect(end);
            quick(end, began);
        }
        assert!(!spawn.is_finished(), "the fetch was over too soon to tell");
        for (end, revive) in revives {
            let o = revive.join().expect("join");
            let said = String::from_utf8_lossy(&o.stderr);
            assert!(!o.status.success(), "{end}: the revive went through");
            assert!(end != "kill" || said.contains("was killed while this waited"), "{said}");
        }
        spawn.join().expect("join");
    });
    for (end, id) in &ids {
        assert!(!has_pane(&e, id), "{end} left an agent");
    }
}

#[test]
fn a_session_that_ended_itself_takes_mail_after_an_unconfirmed_revive() {
    let e = faulty();
    let id = idle_agent(&e, "selfish");
    let sender = idle_agent(&e, "sender");
    assert!(e.run_as(&id, &["kill-self"]).status.success());
    let pane = format!("am_{id}:^.0");
    e.tmux(&["send-keys", "-t", &pane, "-l", "last turn"]);
    e.tmux(&["send-keys", "-t", &pane, "Enter"]);
    assert_eq!(e.wait_status(&id, &["dead"], Duration::from_secs(20)), "dead");
    assert!(e.until(Duration::from_secs(10), || !has_pane(&e, &id)));
    let before = kept(&e, &id).2;
    faults(&e, &format!("dark {id}"));
    refused(&e, &["revive", &id]);
    assert!(e.until(Duration::from_secs(20), || agents_started(&e) == 3));
    faults(&e, "");
    assert_eq!(e.wait_status(&id, &["idle"], Duration::from_secs(20)), "idle");
    let o = e.run_as(&sender, &["send", &id, "plum"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(e.until(Duration::from_secs(20), || {
        e.envelopes().iter().any(|m| m.contains("plum"))
    }));
    let (record, _, launch, _) = kept(&e, &id);
    assert!(
        launch > before && record.contains(&launch.to_string()),
        "{record} {launch}"
    );
}
