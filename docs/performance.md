# Performance compared with agent-manager

All numbers on this page come from [perf/RESULTS.md](perf/RESULTS.md).

## What was measured

| | |
| --- | --- |
| Date | 18 December 2026 |
| Machine | Apple Silicon Mac, 8 cores, macOS, tmux 3.8, in normal desktop use (other apps took 1–2 cores throughout) |
| agent-manager | v0.50.0, the installed binary, on an isolated config directory and tmux socket |
| nanduti | release build of the code at commit `a72243b` |

Newer versions of agent-manager were not measured. Newer nanduti commits were
not measured either. Linux was not measured.

## Method

The harness runs the two tools in turn, 5 times each. Every run:

1. starts an isolated setup with 10 idle sessions running a fake agent, and the
   TUI in a 120×40 pane;
2. waits 8 s;
3. samples CPU, memory (RSS) and forks of the daemon, the TUI and the tmux
   server for 30 s;
4. sends 60 up and down key presses and times each until the first output
   reaches the screen;
5. times command-line and MCP startup, 10 runs each.

The loaded runs repeat the key test with 32 busy loops and 16 process-spawning
loops running, at normal priority or at nice 10. nanduti runs agents at nice 10.

## Results

Each cell is the median (min–max) of 5 runs.

| metric | nanduti | agent-manager v0.50.0 |
| ------ | ------- | --------------------- |
| idle CPU, daemon and TUI, 10 sessions (% of a core) | 0.16 (0.13–0.16) | 2.86 (2.79–3.06) |
| processes forked in the 30 s idle sample | 0 | 16 (15–18) |
| key press to first output, p50, no load (ms) | 0.78 (0.43–1.28) | 7.97 (7.35–9.65) |
| key press to first output, p95, no load (ms) | 1.36 (1.36–1.98) | 11.90 (11.32–13.20) |
| key press to first output, p50, load at normal priority (ms) | 6.58 (5.84–7.39) | 33.44 (26.52–36.93) |
| key press to first output, p95, load at normal priority (ms) | 11.11 (10.53–12.23) | 97.34 (79.84–131.77) |
| key press to first output, p95, load at nice 10 (ms) | 2.07 (1.51–2.39) | 97.34 ¹ |
| `--version`, p50 wall time / RSS | 5.8 ms / 5.8 MB | 47.8 ms / 38.1 MB |
| `sessions --json`, p50 wall time / RSS | 6.6 ms / 6.1 MB | 87.3 ms / 41.7 MB |
| MCP server start to `tools/list`, p50 / RSS | 6.4 ms / 7.6 MB | 84.6 ms / 44.9 MB |
| daemon RSS, 10 sessions | 10.5 MB | no daemon |
| TUI RSS | 7.8 MB | 64.2 MB |
| release binary size | 4.1 MB | not measured |

¹ agent-manager runs agents at normal priority, so its row under agent load is
the normal-priority one.

## Targets nanduti set, including the ones it missed

| target | goal | measured | status |
| ------ | ---- | -------- | ------ |
| idle CPU, daemon and TUI, 10 idle sessions | ≤ 0.2%, 0 forks | 0.16%, 0 forks | met |
| key press to first output, no load | p50 ≤ 2 ms, p99 ≤ 8 ms over the `less` floor | p50 0.78 ms, p95 1.36 ms (floor about 0.3 ms) | met |
| key press to first output, under load | p99 ≤ 16 ms | p95 2.1 ms with agents at nice 10, 11.1 ms at normal priority | met (p95 reported; 60 keys a run is too few for a stable p99) |
| `--version` | ≤ 5 ms, ≤ 4 MB | 5.8 ms, 5.8 MB | **not met** (cause not profiled) |
| MCP start to `tools/list` | ≤ 20 ms, ≤ 5 MB | 6.4 ms, 7.6 MB | time met, **memory not met** |
| daemon RSS, 15 sessions and 5,000 archived rows | ≤ 25 MB | 12.1 MB idle; 40 MB after one `sessions --all --json`; 51 MB after six | idle met, **peak not met** |
| `sessions --json` p95, 5,000 archived rows | ≤ 50 ms | 6.1 ms live list; 42.6 ms with `--all` | met |
| TUI RSS | ≤ 20 MB | 7.8 MB | met |

The time from a status change to the screen was not measured.

## Reproduce it

The script is
[`scripts/perf/baseline.py`](https://github.com/vzsoares/nanduti/blob/main/scripts/perf/baseline.py).
It needs Python 3, tmux, `sqlite3`, `perl` and both binaries. From a clone:

```sh
cargo build --release
cargo build --release --manifest-path benches/perf-harness/Cargo.toml
scripts/perf/baseline.py --reps 5 --sessions 10 --startup 10 \
  --variant agent-manager=/path/to/agent-manager \
  --variant nanduti=target/release/nanduti \
  --out /tmp/idle.jsonl
scripts/perf/summarize.py /tmp/idle.jsonl
```

Add `--load` for the run under load, or `--load --load-nice 10` for load at
nice 10.

The `agent-manager` path must be the real agent-manager v0.50.0 binary. A link
named `agent-manager` that points to nanduti would compare nanduti with itself.
The script treats a binary as agent-manager when its file is named
`agent-manager`. The raw runs behind the table are in
[`docs/perf/runs/`](https://github.com/vzsoares/nanduti/tree/main/docs/perf/runs).
The plan and the budgets are in [perf/PLAN.md](perf/PLAN.md).
