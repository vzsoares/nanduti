//! Compare ways to read pane content from tmux, on an isolated socket.
//!
//! Needs sessions from `scripts/perf/loadgen.sh up N` (names lg_0..lg_N-1).
//!
//!   tmux-access --mode none    --sessions 10 --secs 10
//!   tmux-access --mode fork    --sessions 10 --rounds 20 --interval-ms 500
//!   tmux-access --mode control --sessions 10 --rounds 20 --interval-ms 500
//!   tmux-access --mode events  --sessions 10 --secs 10
//!   tmux-access --mode pipe    --sessions 10 --secs 10
//!
//! none:    nothing; the tmux server's cost of the load itself, to subtract.
//! fork:    one `tmux capture-pane` process per session per round (agent-manager's poll).
//! control: the same captures as commands over one `tmux -C` client.
//! events:  no captures; one `tmux -C` client per session streams %output.
//! pipe:    `pipe-pane` per session into a file; tmux forks one `cat` per pane.
//!
//! CPU is counted only inside the measured window, after setup: this process
//! and its reaped children, live `tmux -C` clients, the tmux server and the
//! pipe-pane helpers.

use perf_harness::{
    checked_socket, loadavg, own_cpu_secs, parse_cputime, ps_cpu_secs, server_pid, summarize, tmux,
    tmux_out, Args, Control,
};
use std::collections::HashMap;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

struct Meter {
    t0: Instant,
    own0: f64,
    srv0: f64,
    spid: u32,
}

struct Measured {
    wall_s: f64,
    cpu_s: f64,
    server_s: f64,
}

impl Meter {
    // Own CPU is read after/before the `ps` probes so their reaped cost stays out.
    fn start(spid: u32) -> Self {
        let srv0 = ps_cpu_secs(spid);
        Meter {
            t0: Instant::now(),
            own0: own_cpu_secs(),
            srv0,
            spid,
        }
    }

    /// `extra` reads CPU of processes outside rusage (live control clients, helpers).
    fn stop(&self, extra: impl FnOnce() -> f64) -> Measured {
        let wall_s = self.t0.elapsed().as_secs_f64();
        let own = own_cpu_secs() - self.own0;
        let server_s = ps_cpu_secs(self.spid) - self.srv0;
        Measured {
            wall_s,
            cpu_s: own + extra() + server_s,
            server_s,
        }
    }
}

struct Outcome {
    m: Measured,
    ops: usize,
    latencies_ms: Vec<f64>,
    bytes: u64,
    panes_heard: usize,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("tmux-access: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let a = Args::from_env();
    let socket = checked_socket(&a.str_or("--socket", "nanduti-perf"))?;
    let mode = a.str_or("--mode", "fork");
    let sessions: usize = a.num_or("--sessions", 10);
    let rounds: usize = a.num_or("--rounds", 20);
    let interval = Duration::from_millis(a.num_or("--interval-ms", 500));
    let secs = Duration::from_secs_f64(a.num_or("--secs", 10.0));
    let names: Vec<String> = (0..sessions).map(|i| format!("lg_{i}")).collect();
    for n in &names {
        tmux_out(&socket, &["has-session", "-t", n]).map_err(|_| {
            format!("missing session {n}: run scripts/perf/loadgen.sh up {sessions}")
        })?;
    }
    let spid = server_pid(&socket)?;
    let load = loadavg();
    let out = match mode.as_str() {
        "none" => none_mode(spid, secs),
        "fork" => fork_mode(&socket, spid, &names, rounds, interval)?,
        "control" => control_mode(&socket, spid, &names, rounds, interval)?,
        "events" => events_mode(&socket, spid, &names, secs)?,
        "pipe" => pipe_mode(&socket, spid, &names, secs)?,
        m => return Err(format!("unknown --mode {m}")),
    };

    let pct = out.m.cpu_s * 100.0 / out.m.wall_s;
    let per_op = if out.ops > 0 {
        format!("{:.3}", out.m.cpu_s * 1e3 / out.ops as f64)
    } else {
        "null".to_string()
    };
    let lat = summarize(&out.latencies_ms).map_or("-".to_string(), |s| {
        format!("p50 {:.2} p95 {:.2} p99 {:.2} ms", s.p50, s.p95, s.p99)
    });
    if a.flag("--json") {
        println!(
            "{{\"mode\":\"{mode}\",\"sessions\":{sessions},\"load1\":\"{load}\",\"wall_s\":{:.2},\
\"cpu_s\":{:.3},\"server_cpu_s\":{:.3},\"cpu_pct\":{pct:.2},\"ops\":{},\"cpu_ms_per_op\":{per_op},\
\"bytes\":{},\"panes_heard\":{},\"latency\":\"{lat}\"}}",
            out.m.wall_s, out.m.cpu_s, out.m.server_s, out.ops, out.bytes, out.panes_heard
        );
    } else {
        println!(
            "{mode:<8} n={sessions:<3} load {load:<6} {:5.1}s  cpu {:.3}s (server {:.3}) = {pct:5.2}% core  ops {} ({per_op} ms/op)  bytes {}  panes {}  latency {lat}",
            out.m.wall_s, out.m.cpu_s, out.m.server_s, out.ops, out.bytes, out.panes_heard
        );
    }
    Ok(())
}

fn none_mode(spid: u32, secs: Duration) -> Outcome {
    let meter = Meter::start(spid);
    thread::sleep(secs);
    Outcome {
        m: meter.stop(|| 0.0),
        ops: 0,
        latencies_ms: Vec::new(),
        bytes: 0,
        panes_heard: 0,
    }
}

fn fork_mode(
    socket: &str,
    spid: u32,
    names: &[String],
    rounds: usize,
    interval: Duration,
) -> Result<Outcome, String> {
    let meter = Meter::start(spid);
    let mut lat = Vec::new();
    let mut bytes = 0u64;
    for _ in 0..rounds {
        let round = Instant::now();
        for n in names {
            let t = Instant::now();
            let o = tmux(socket)
                .args(["capture-pane", "-p", "-e", "-t", n])
                .output()
                .map_err(|e| format!("capture-pane: {e}"))?;
            lat.push(t.elapsed().as_secs_f64() * 1e3);
            bytes += o.stdout.len() as u64;
        }
        thread::sleep(interval.saturating_sub(round.elapsed()));
    }
    Ok(Outcome {
        m: meter.stop(|| 0.0),
        ops: lat.len(),
        latencies_ms: lat,
        bytes,
        panes_heard: names.len(),
    })
}

fn control_mode(
    socket: &str,
    spid: u32,
    names: &[String],
    rounds: usize,
    interval: Duration,
) -> Result<Outcome, String> {
    let mut c = Control::attach(socket, &names[0])?;
    c.send("refresh-client -f no-output")?;
    c.drain(Duration::from_millis(50));
    let c0 = ps_cpu_secs(c.pid());
    let meter = Meter::start(spid);
    let mut lat = Vec::new();
    let mut bytes = 0u64;
    for _ in 0..rounds {
        let round = Instant::now();
        for n in names {
            let t = Instant::now();
            let body = c.command(
                &format!("capture-pane -p -e -t {n}"),
                Duration::from_secs(10),
            )?;
            lat.push(t.elapsed().as_secs_f64() * 1e3);
            bytes += body.iter().map(|l| l.len() as u64 + 1).sum::<u64>();
        }
        thread::sleep(interval.saturating_sub(round.elapsed()));
    }
    let m = meter.stop(|| ps_cpu_secs(c.pid()) - c0);
    Ok(Outcome {
        m,
        ops: lat.len(),
        latencies_ms: lat,
        bytes,
        panes_heard: names.len(),
    })
}

fn events_mode(
    socket: &str,
    spid: u32,
    names: &[String],
    secs: Duration,
) -> Result<Outcome, String> {
    let mut clients = Vec::new();
    for n in names {
        clients.push(Control::attach(socket, n)?);
    }
    let pids: Vec<u32> = clients.iter().map(Control::pid).collect();
    let c0: f64 = pids.iter().map(|p| ps_cpu_secs(*p)).sum();
    let meter = Meter::start(spid);
    let mut per_pane: HashMap<String, u64> = HashMap::new();
    let end = Instant::now() + secs;
    while Instant::now() < end {
        let mut any = false;
        for c in &mut clients {
            while let Ok(l) = c.rx.try_recv() {
                any = true;
                if let Some(rest) = l.text.strip_prefix("%output ") {
                    let (pane, data) = rest.split_once(' ').unwrap_or((rest, ""));
                    *per_pane.entry(pane.to_string()).or_default() += data.len() as u64;
                }
            }
        }
        if !any {
            thread::sleep(Duration::from_millis(5));
        }
    }
    let m = meter.stop(|| pids.iter().map(|p| ps_cpu_secs(*p)).sum::<f64>() - c0);
    drop(clients);
    Ok(Outcome {
        m,
        ops: 0,
        latencies_ms: Vec::new(),
        bytes: per_pane.values().sum(),
        panes_heard: per_pane.len(),
    })
}

fn pipe_mode(socket: &str, spid: u32, names: &[String], secs: Duration) -> Result<Outcome, String> {
    let dir = std::env::temp_dir().join(format!("tmux-access-pipe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {e}"))?;
    for (i, n) in names.iter().enumerate() {
        let f = dir.join(format!("{i}.log"));
        tmux_out(
            socket,
            &[
                "pipe-pane",
                "-O",
                "-t",
                n,
                &format!("cat >> '{}'", f.display()),
            ],
        )?;
    }
    let meter = Meter::start(spid);
    thread::sleep(secs);
    let m = meter.stop(|| helper_cpu(spid));
    for n in names {
        tmux_out(socket, &["pipe-pane", "-t", n])?;
    }
    let mut bytes = 0u64;
    let mut heard = 0usize;
    for i in 0..names.len() {
        let len = std::fs::metadata(dir.join(format!("{i}.log"))).map_or(0, |m| m.len());
        bytes += len;
        heard += usize::from(len > 0);
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(Outcome {
        m,
        ops: 0,
        latencies_ms: Vec::new(),
        bytes,
        panes_heard: heard,
    })
}

/// CPU seconds of the server's `sh`/`cat` children (the pipe-pane helpers).
fn helper_cpu(spid: u32) -> f64 {
    let out = Command::new("ps")
        .args(["-axo", "ppid=,time=,comm="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    out.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let ppid: u32 = f.next()?.parse().ok()?;
            let time = f.next()?;
            let comm = f.next()?;
            (ppid == spid && (comm.ends_with("sh") || comm.ends_with("cat")))
                .then(|| parse_cputime(time))
        })
        .sum()
}
