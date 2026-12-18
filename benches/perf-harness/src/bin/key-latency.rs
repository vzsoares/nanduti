//! Keypress-to-frame latency of a TUI running in a pane on an isolated socket.
//!
//!   key-latency --socket nanduti-perf --target tui --keys j,k --n 100
//!
//! For each sample it sends one key with `send-keys` over a `tmux -C` client
//! and stamps the first `%output` from the target pane (first byte of the new
//! frame) and the last one before --settle-ms of quiet (frame complete, the
//! quiet window not included). Keys alternate so every press changes the
//! screen; a press with no output within --timeout-ms counts as a miss.
//! tmux's own relay cost is in both numbers, so compare apps under the same
//! socket and load rather than reading them as absolute.

use perf_harness::{checked_socket, loadavg, summarize, tmux_out, Args, Control};
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    if let Err(e) = run() {
        eprintln!("key-latency: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let a = Args::from_env();
    let socket = checked_socket(&a.str_or("--socket", "nanduti-perf"))?;
    let target = a.str_or("--target", "tui");
    let keys: Vec<String> = a
        .str_or("--keys", "j,k")
        .split(',')
        .map(str::to_string)
        .collect();
    let n: usize = a.num_or("--n", 100);
    let settle = Duration::from_millis(a.num_or("--settle-ms", 30));
    let timeout = Duration::from_millis(a.num_or("--timeout-ms", 2000));
    let gap = Duration::from_millis(a.num_or("--gap-ms", 150));
    let label = a.str_or("--label", &target);

    let pane = tmux_out(
        &socket,
        &["display-message", "-p", "-t", &target, "#{pane_id}"],
    )?;
    let mut c = Control::attach(&socket, &target)?;
    let prefix = format!("%output {pane} ");
    let load0 = loadavg();

    let mut first = Vec::with_capacity(n);
    let mut done = Vec::with_capacity(n);
    let mut misses = 0usize;
    for i in 0..n {
        c.drain(Duration::from_millis(20));
        let key = &keys[i % keys.len()];
        let t0 = Instant::now();
        c.send(&format!("send-keys -t {target} {key}"))?;
        let mut t_first = None;
        let mut t_last = None;
        loop {
            let left = timeout.saturating_sub(t0.elapsed());
            if left.is_zero() {
                break;
            }
            let wait = match t_last {
                None => left,
                Some(_) => settle.min(left),
            };
            match c.rx.recv_timeout(wait) {
                Ok(line) if line.text.starts_with(&prefix) => {
                    t_first.get_or_insert(line.at);
                    t_last = Some(line.at);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        match (t_first, t_last) {
            (Some(f), Some(l)) => {
                first.push((f - t0).as_secs_f64() * 1e3);
                done.push((l - t0).as_secs_f64() * 1e3);
            }
            _ => misses += 1,
        }
        thread::sleep(gap);
    }
    let load1 = loadavg();

    let fmt = |name: &str, xs: &[f64]| {
        summarize(xs).map_or(format!("{name}: no samples"), |s| {
            format!(
                "{name}: p50 {:.2} p95 {:.2} p99 {:.2} max {:.2} ms",
                s.p50, s.p95, s.p99, s.max
            )
        })
    };
    if a.flag("--json") {
        let j = |xs: &[f64]| {
            summarize(xs).map_or("null".to_string(), |s| {
                format!(
                    "{{\"p50\":{:.2},\"p95\":{:.2},\"p99\":{:.2},\"max\":{:.2},\"n\":{}}}",
                    s.p50, s.p95, s.p99, s.max, s.n
                )
            })
        };
        println!(
            "{{\"label\":\"{label}\",\"load1_before\":\"{load0}\",\"load1_after\":\"{load1}\",\"misses\":{misses},\"first_byte_ms\":{},\"frame_done_ms\":{}}}",
            j(&first),
            j(&done)
        );
    } else {
        println!(
            "{label}  load {load0}->{load1}  n={n} misses={misses}\n  {}\n  {}",
            fmt("first byte", &first),
            fmt("frame done", &done)
        );
    }
    Ok(())
}
