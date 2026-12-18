//! Shared helpers for the perf harness binaries: stats, rusage, tmux control-mode client.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

pub const LIVE_SOCKET: &str = "agentmgr";

/// Refuses the live agent-manager socket so no harness run can write to it.
pub fn checked_socket(name: &str) -> Result<String, String> {
    if name == LIVE_SOCKET || name.is_empty() {
        return Err(format!("refusing socket {name:?}: use an isolated one"));
    }
    Ok(name.to_string())
}

pub fn tmux(socket: &str) -> Command {
    let mut c = Command::new("tmux");
    c.arg("-L").arg(socket).env_remove("TMUX");
    c
}

pub fn tmux_out(socket: &str, args: &[&str]) -> Result<String, String> {
    let out = tmux(socket)
        .args(args)
        .output()
        .map_err(|e| format!("tmux {args:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tmux {args:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

pub fn server_pid(socket: &str) -> Result<u32, String> {
    let s = tmux_out(socket, &["display-message", "-p", "#{pid}"])?;
    s.trim().parse().map_err(|e| format!("server pid {s:?}: {e}"))
}

/// CPU seconds of a PID: /proc on Linux, else `ps -o time=` (10 ms on macOS).
pub fn ps_cpu_secs(pid: u32) -> f64 {
    if let Some(s) = proc_cpu_secs(pid) {
        return s;
    }
    let out = Command::new("ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    parse_cputime(&out)
}

/// Linux `ps` prints TIME in whole seconds, too coarse for idle sampling.
#[cfg(target_os = "linux")]
fn proc_cpu_secs(pid: u32) -> Option<f64> {
    extern "C" {
        fn sysconf(name: i32) -> i64;
    }
    const SC_CLK_TCK: i32 = 2;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after "(comm) " start at field 3; utime and stime are 14 and 15.
    let f: Vec<&str> = stat.get(stat.rfind(')')? + 2..)?.split_whitespace().collect();
    let ticks = f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?;
    // SAFETY: sysconf only reads a configuration value.
    let hz = unsafe { sysconf(SC_CLK_TCK) };
    (hz > 0).then(|| ticks / hz as f64)
}

#[cfg(not(target_os = "linux"))]
fn proc_cpu_secs(_pid: u32) -> Option<f64> {
    None
}

pub fn parse_cputime(s: &str) -> f64 {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().unwrap_or(0.0), r),
        None => (0.0, s),
    };
    let secs = rest
        .split(':')
        .fold(0.0, |acc, p| acc * 60.0 + p.parse::<f64>().unwrap_or(0.0));
    days * 86400.0 + secs
}

#[repr(C)]
struct Timeval {
    sec: i64,
    #[cfg(target_os = "macos")]
    usec: i32,
    #[cfg(not(target_os = "macos"))]
    usec: i64,
}

#[repr(C)]
struct Rusage {
    utime: Timeval,
    stime: Timeval,
    rest: [i64; 14],
}

extern "C" {
    fn getrusage(who: i32, usage: *mut Rusage) -> i32;
}

const RUSAGE_SELF: i32 = 0;
const RUSAGE_CHILDREN: i32 = -1;

fn rusage_secs(who: i32) -> f64 {
    let mut r = Rusage {
        utime: Timeval { sec: 0, usec: 0 },
        stime: Timeval { sec: 0, usec: 0 },
        rest: [0; 14],
    };
    // SAFETY: getrusage writes one struct rusage; Rusage matches its layout on
    // 64-bit macOS and Linux (two timevals then 14 longs).
    let rc = unsafe { getrusage(who, &mut r) };
    if rc != 0 {
        return 0.0;
    }
    let tv = |t: &Timeval| t.sec as f64 + t.usec as f64 / 1e6;
    tv(&r.utime) + tv(&r.stime)
}

/// CPU seconds of this process plus its reaped children.
pub fn own_cpu_secs() -> f64 {
    rusage_secs(RUSAGE_SELF) + rusage_secs(RUSAGE_CHILDREN)
}

pub fn loadavg() -> String {
    Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .or_else(|| std::fs::read_to_string("/proc/loadavg").ok())
        .unwrap_or_default()
        .trim_matches(|c| c == '{' || c == '}' || c == ' ' || c == '\n')
        .split_whitespace()
        .next()
        .unwrap_or("?")
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Summary {
    pub n: usize,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub min: f64,
    pub max: f64,
}

pub fn summarize(xs: &[f64]) -> Option<Summary> {
    if xs.is_empty() {
        return None;
    }
    let mut s = xs.to_vec();
    s.sort_by(f64::total_cmp);
    let q = |p: f64| s[((p / 100.0) * (s.len() - 1) as f64).round() as usize];
    Some(Summary {
        n: s.len(),
        p50: q(50.0),
        p95: q(95.0),
        p99: q(99.0),
        min: s[0],
        max: s[s.len() - 1],
    })
}

/// One line from a control-mode client, stamped when read.
pub struct Line {
    pub at: Instant,
    pub text: String,
}

/// A `tmux -C` client: commands go to stdin, lines come back on a channel.
pub struct Control {
    child: Child,
    stdin: ChildStdin,
    pub rx: Receiver<Line>,
}

/// Send each line, stamped on arrival. tmux can split a UTF-8 character
/// across two `%output` lines, so a line need not be valid UTF-8.
fn forward_lines(mut r: impl BufRead, tx: &mpsc::Sender<Line>) {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let at = Instant::now();
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        if tx.send(Line { at, text }).is_err() {
            return;
        }
    }
}

impl Control {
    pub fn attach(socket: &str, target: &str) -> Result<Self, String> {
        let mut child = tmux(socket)
            .args(["-C", "attach-session", "-t", target])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("tmux -C: {e}"))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || forward_lines(BufReader::new(stdout), &tx));
        let mut c = Control { child, stdin, rx };
        c.drain(Duration::from_millis(50));
        Ok(c)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, cmd: &str) -> Result<(), String> {
        writeln!(self.stdin, "{cmd}").map_err(|e| format!("control write: {e}"))?;
        self.stdin.flush().map_err(|e| format!("control flush: {e}"))
    }

    /// Runs one command and returns its output block (between %begin and %end).
    pub fn command(&mut self, cmd: &str, timeout: Duration) -> Result<Vec<String>, String> {
        self.send(cmd)?;
        let deadline = Instant::now() + timeout;
        let mut inside = false;
        let mut body = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .rx
                .recv_timeout(left)
                .map_err(|_| format!("timeout waiting for {cmd:?}"))?;
            if line.text.starts_with("%begin") {
                inside = true;
            } else if line.text.starts_with("%end") {
                if inside {
                    return Ok(body);
                }
            } else if line.text.starts_with("%error") {
                if inside {
                    return Err(format!("{cmd:?}: {}", body.join(" ")));
                }
            } else if inside {
                body.push(line.text);
            }
        }
    }

    /// Discards lines until `quiet` passes with none, or 10 x `quiet` in total
    /// (a streaming pane is never quiet).
    pub fn drain(&mut self, quiet: Duration) -> usize {
        let end = Instant::now() + quiet * 10;
        let mut n = 0;
        while Instant::now() < end && self.rx.recv_timeout(quiet).is_ok() {
            n += 1;
        }
        n
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Minimal `--key value` / `--flag` parser.
pub struct Args(Vec<String>);

impl Args {
    pub fn from_env() -> Self {
        Args(std::env::args().skip(1).collect())
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .position(|a| a == key)
            .and_then(|i| self.0.get(i + 1))
            .map(String::as_str)
    }
    pub fn str_or(&self, key: &str, d: &str) -> String {
        self.get(key).unwrap_or(d).to_string()
    }
    pub fn num_or<T: std::str::FromStr>(&self, key: &str, d: T) -> T {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(d)
    }
    pub fn flag(&self, key: &str) -> bool {
        self.0.iter().any(|a| a == key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_utf8_does_not_stop_the_reader() {
        let (tx, rx) = mpsc::channel();
        forward_lines(&b"%output %1 \xf0\x9f\n%output %1 \xac\xb9\n%output %1 ok\n"[..], &tx);
        let got: Vec<String> = rx.try_iter().map(|l| l.text).collect();
        assert_eq!(got.len(), 3);
        assert_eq!(got[2], "%output %1 ok");
    }

    #[test]
    fn cputime_formats() {
        assert_eq!(parse_cputime("0:01.50"), 1.5);
        assert_eq!(parse_cputime("48:24.97"), 2904.97);
        assert_eq!(parse_cputime("1:00:00"), 3600.0);
        assert_eq!(parse_cputime("2-00:00:01"), 172801.0);
    }

    #[test]
    fn summary_percentiles() {
        let xs: Vec<f64> = (1..=100).map(f64::from).collect();
        let s = summarize(&xs).unwrap();
        assert_eq!((s.min, s.p50, s.max), (1.0, 51.0, 100.0));
        assert_eq!(s.p95, 95.0);
        assert!(summarize(&[]).is_none());
    }

    #[test]
    fn live_socket_refused() {
        assert!(checked_socket("agentmgr").is_err());
        assert!(checked_socket("").is_err());
        assert_eq!(checked_socket("nanduti-perf").unwrap(), "nanduti-perf");
    }

    #[test]
    fn rusage_moves() {
        let a = own_cpu_secs();
        let mut x = 0u64;
        for i in 0..20_000_000u64 {
            x = x.wrapping_add(i * i);
        }
        std::hint::black_box(x);
        assert!(own_cpu_secs() > a);
    }
}
