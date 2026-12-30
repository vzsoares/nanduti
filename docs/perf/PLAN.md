# nanduti performance plan

Built on an earlier study of interface lag. Phase 1: measure the Go
agent-manager, set budgets and build the harness. Phase 2 applies this plan
to nanduti `main` in order of measured gain, and records before/after numbers
in `docs/perf/RESULTS.md`.

## 1. What the lag study found (summary)

The lag is host load. At load averages of 70–149 on 8 cores, with about 30%
`sys` time from fork/exec churn, every process waits for CPU. agent-manager
adds to that churn with a 2 s poll that forks tmux, `ps` and `vm_stat`. A
port that keeps that design would lag the same way, so nanduti targets a
zero-fork steady state.

## 2. New measurements of the Go agent-manager (2026-12-17, macOS, 8 cores)

All read-only. The live TUI and MCP servers were sampled with `ps` columns
only. Commands that could write (`sessions`, `mcp`) ran isolated (temp
`HOME`/`XDG_CONFIG_HOME`/`TMUX_TMPDIR`, `TMUX` unset).

### Processes

| Process | CPU | RSS | Notes |
|---|---|---|---|
| TUI (1 process, 19 threads) | 3.1% of a core over 60 s at load 3.6–4.4; 7.3% averaged over its 11 h life (48:25 CPU) | 56 MB | ≥31 child forks/min seen by 50 ms tree polling (a lower bound: tmux 20, ps 6, agent-manager 4, vm_stat 1) |
| `agent-manager mcp`, one per session | 0.00–0.02% idle | 25–42 MB each (4 live = 129 MB) | 8–14 threads each; no idle timers (code read) |
| tmux server `-L agentmgr` | 0.4% averaged over 13 h | 6 MB | shared, not ours |

`sample 7542 10` (TUI, 10 s): apart from idle waits (`__psynch_cvwait`,
`kevent`, `read`), the samples at the top of stack are `__wait4_nocancel`
(171), `__fork` (17), cgo stack switches and the malloc zone locks taken
around `fork`. Its CPU is fork and wait plumbing, not rendering or logic.

### Per-pass cost (code read of upstream HEAD `d083be8`, checked against the numbers above)

Every 2 s, `execution/poller.go` runs `tmux list-panes` once,
`capture-pane` once for every 40 live panes, a whole-host `ps -axo` and a
`ps -xo -p` for the children. Every 4 s it runs `vm_stat`, and `ioreg`
every 10 s. Each pass also runs about 8 SQLite queries, plus a heartbeat
write every 10 s. Every pass sends a result with no change check, so Bubble
Tea runs Update and View every 2 s even when nothing changed. Preview ticks
run every 300 ms while the selected session works. When the control client
is not serving that session, each tick forks capture-pane, display-message
and 2× `ps`.

### Cost of each forked command (`scripts/perf/startup.py`, n=20, load 7)

| Command | wall p50 | CPU p50 |
|---|---|---|
| `tmux list-panes -a -F …` (live server) | 8.9 ms | 6.5 ms |
| `tmux capture-pane -p -e` (live server) | 8.6 ms | 6.4 ms |
| `tmux display-message -p` (live server) | 9.0 ms | 6.7 ms |
| `ps -axo pid,ppid,pcpu,rss,comm` (whole host, about 710 processes) | 28.8 ms | 27.3 ms |
| `vm_stat` | 2.9 ms | 1.9 ms |
| `/usr/bin/true` (fork+exec floor) | 2.0 ms | 1.2 ms |

One idle pass costs about 6.5 + 6.4 + 27 + ~8 ≈ 48 ms of CPU, or about 2.4%
of a core every 2 s. That matches the measured 3.1%: **about three quarters
of the TUI's idle CPU is spent forking**. The client-side CPU grows with
host load (lag study: 0.17 s wall for one `list-panes` at load 70+).

### Startup cost of the binary (load 5–6)

| Invocation | wall p50 | CPU p50 | RSS |
|---|---|---|---|
| `agent-manager --version` | 49.5 ms | 51 ms | 38 MB |
| `agent-manager sessions --json` (isolated, empty DB) | 84 ms | 85 ms | 41 MB |
| `agent-manager sessions --json` (live, 483 rows) | 106 ms | 108 ms | 44 MB |
| `agent-manager mcp` until the `tools/list` reply (isolated) | 84 ms | 92 ms | 45 MB |
| status hook: `sh -c 'printf … > file'` | 6.9 ms | 4.7 ms | 2 MB |

The hooks: 7 of the 8 Claude events only run `sh -c printf > $AGENT_MANAGER_STATUS_FILE`.
Only `SessionStart` runs `agent-manager track-conversation`, which opens the
store (about 40 migration statements) and retries every 100 ms for up to
2 s. It was not run here because it writes; its floor is the
`sessions --json` row above. Each MCP server runs `tmux list-panes` and
`ps -A` at startup to resolve its caller.

### tmux access methods (`benches/perf-harness` `tmux-access`, isolated socket, 10 sessions)

Idle panes, 20 rounds of 10 captures at 2 Hz, two runs (load 3–7):

| Method | CPU per capture | capture latency p50 / p95 / p99 |
|---|---|---|
| fork `tmux capture-pane` (agent-manager's poll) | 7.52 / 7.02 ms | 7.62 / 13.96 / 15.51 ms; 6.69 / 14.10 / 21.31 ms |
| same command over one `tmux -C` client | **0.20 / 0.14 ms** | **0.11 / 0.28 / 0.37 ms; 0.11 / 0.28 / 0.55 ms** |

Streaming panes, each at 20 lines/s. The tmux server's own cost for that
load is 1.3–1.55% of a core (`--mode none`), and the table includes it:

| Method | total CPU (2 runs) | notes |
|---|---|---|
| fork capture, 10 sessions at 2 Hz | 14.0 / 14.1% of a core | about 7.1 ms/capture, p99 13.8–19.2 ms |
| control-mode capture, same rate | 2.9 / 2.85% | 1.45 ms/capture including the server, p99 1.1–2.1 ms |
| control-mode `%output` stream, 1 client per session | 2.7% | no captures at all, push only |
| `pipe-pane` into a file per session | 1.7% | one `sh`/`cat` per pane, byte-exact output |

The first run's events and pipe figures (3.1%) counted the harness's own
`ps` probes and were dropped. The figures above are from the corrected
harness.

Findings that shape the design:

- A control client gets `%output` only for panes of **its own session**.
  `refresh-client -B` subscriptions evaluated per pane are also scoped to
  the attached session.
- A format subscription can still watch **every** session from one client:
  `refresh-client -B 'act::#{S:#{session_name}=#{W:#{window_activity}} }'`
  emits `%subscription-changed` within 1 s of output in any session (tmux
  checks subscriptions at 1 Hz; `window_activity` has 1 s resolution). That
  gives change detection for every session over one connection, with no
  polling in nanduti.
- A control client costs 1.6–4.4 MB RSS and no idle CPU.

### CPU priority (`scripts/perf/priority.sh`)

**What demoting the load buys the UI.** The probe is `less` (j/k) on an
isolated socket. The load is 32 busy loops plus 16 fork/exec loops,
simulating the host's churn, run under each policy. Two runs:

| Load's policy | key→frame p50 | p95 | p99 |
|---|---|---|---|
| no load | 0.30 / 0.31 ms | 0.44 / 0.40 | 0.52 / 0.47 |
| default (today) | 8.48 / 7.12 ms | 25.5 / 26.7 | 47.9 / 28.5 |
| `nice -n 10` | 1.38 / 0.77 ms | 6.71 / 8.72 | 11.7 / 11.3 |
| `taskpolicy -c utility` | 0.22 / 0.25 ms | 0.36 / 0.42 | 0.38 / 0.49 |
| `taskpolicy -b` (background) | 0.27 / 0.22 ms | 0.42 / 0.34 | 0.74 / 0.39 |

With busy loops alone (12, no forking), `less` stayed at its floor under
every policy. The macOS scheduler already favours a thread that mostly
sleeps. The harm comes from fork churn and oversubscription, which is the
host's real load.

**What demoting costs the agents.** Wall time of 4 parallel fixed CPU jobs
on a quiet host (load about 5), two runs:

| Policy | wall | cost |
|---|---|---|
| default | 1.02 / 0.86 s | — |
| `nice -n 10` | 0.87 / 0.87 s | **none** (nice only matters under contention) |
| `taskpolicy -c utility` | 1.39 / 1.16 s | +35% (steered toward E-cores even when idle) |
| `taskpolicy -b` | 1.60 / 1.60 s | +86% (E-cores only, plus I/O throttling) |

## 3. Budgets

Each budget is a phase 2 gate. "Daemon + TUI" means nanduti's own
processes; the tmux server is reported separately because the load itself
costs it CPU.

| Budget | Target | Go agent-manager today | How it is measured |
|---|---|---|---|
| Idle CPU, daemon + TUI, 10 idle sessions, 60 s | ≤ 0.2% of a core, **0 forks** | 3.1% TUI alone, ≥31 forks/min | `cpu_sample.py --secs 60 --children <daemon> <tui>` with `loadgen.sh idle 10` |
| CPU with 10 sessions streaming at 20 lines/s, list view | ≤ 2% of a core | — | same, with `loadgen.sh up 10 20` |
| CPU per idle session | ≤ 0.01% of a core, 0 processes besides at most one tmux client | 25–42 MB MCP process + share of the poll | slope of idle CPU and RSS between 1 and 15 sessions |
| Keypress→frame, no load | p50 ≤ 2 ms, p99 ≤ 8 ms over the `less` floor | not yet measured (phase 2 baseline) | `key-latency --target tui --keys j,k --n 200` |
| Keypress→frame, under `priority.sh` load with the default agent policy | p99 ≤ 16 ms (one 60 Hz frame) | — | same probe while `priority.sh ui` load runs |
| Status flip → list | ≤ 50 ms p95 (spec: 500 ms) | up to 2 s (poll) | write the status file, time the change in `%output` of the TUI pane |
| `nanduti --version` | ≤ 5 ms wall p50, ≤ 4 MB RSS | 50 ms, 38 MB | `startup.py --n 50` |
| Hook-invoked CLI (`track-conversation` equivalent) | ≤ 10 ms wall p50, ≤ 5 ms CPU at load ≤ 8 | ~84–106 ms (`sessions` floor) | `startup.py` against an isolated daemon |
| MCP bridge, spawn → `tools/list` reply | ≤ 20 ms wall p50 | 84 ms | `startup.py --mcp --isolate` |
| MCP bridge RSS | ≤ 5 MB each | 25–45 MB | `cpu_sample.py` on the bridge PIDs |
| Daemon RSS, 15 sessions + 5000 archived rows | ≤ 25 MB | (TUI 56 MB) | `cpu_sample.py` |
| TUI RSS | ≤ 20 MB | 56 MB | `cpu_sample.py` |
| TUI first frame (daemon up) | ≤ 100 ms | — | `key-latency` with a time-to-first-output mode, or `startup.py` |
| `sessions --json`, 5000 archived rows | ≤ 50 ms p95 at load 0 and at 60+ (spec) | 106 ms with 483 rows at load 6 | `startup.py` |
| List render, 500 rows | ≤ 1 ms per frame (p95) | — | nanduti unit bench rendering into a ratatui `TestBackend` |

## 4. Techniques, ranked by expected gain

Ranks come from the measurements above, so phase 2 starts at the top.
After each change, measure again with the same harness, and revert any
change that does not pay off.

### 1. No forks in steady state (largest: about 75% of the Go TUI's idle CPU, 37× per capture)

- One persistent `tmux -C` client for commands, with
  `refresh-client -f no-output`. It runs `capture-pane`, `list-panes`,
  `send-keys`, `display` and window/session events
  (`%sessions-changed`, `%window-close`, `%unlinked-window-close`).
- Change detection for every session over that same client, using the
  `#{S:…#{W:#{window_activity}}}` subscription (≤ 1 s). Capture a pane only
  after its activity changed, and only when a view shows it.
- Live `%output` streaming only for sessions the TUI shows in the preview:
  one extra control client per shown session, with
  `refresh-client -f pause-after=<s>` so a flooding pane cannot back up the
  daemon. Coalesce `%output` into at most one preview refresh per frame.
- Process and host stats in-process: `proc_listchildpids` / `proc_pidinfo`
  (`PROC_PIDTASKINFO`) and `host_statistics64` / `sysctl` on macOS, `/proc`
  on Linux. Sample only while a TUI shows the stats bars, at 2 s, and
  sample nothing when no TUI is attached. This replaces `ps -axo` (27 ms
  CPU), `ps -p`, `vm_stat` and `ioreg`.
- `git` only on demand (diff and review), never on a timer.
- Gate: the fork-count test (`cpu_sample.py --children`) shows 0 forks in
  60 s with 10 idle sessions.

### 2. Agent process trees at lower CPU priority (p50 7–8.5 → 0.8–1.4 ms, p99 28–48 → 11 ms under churn)

- Config `[performance] agent_priority = "nice" | "utility" | "background" | "none"`,
  plus `agent_nice = 10`. **Default `nice` with 10**: it costs agents
  nothing on a quiet host (measured) and cuts UI latency under load by
  about 6× at p50 and 3–4× at p99. `utility` brings the UI back to its
  unloaded floor, but costs CPU-bound agent work (builds, tests) about 35%
  even on a quiet host, so it is opt-in. `background` costs +86% and is
  only for batch workers.
- Mechanism: the pane launcher calls `setpriority(PRIO_PROCESS, 0, n)`
  before it `exec`s the agent, so the whole tree inherits it.
  `utility`/`background` exec through `/usr/sbin/taskpolicy -c utility` /
  `-b`. That costs one extra exec at launch and nothing afterwards.
- Never demote the tmux server: it sits on every keypress path. nanduti
  never starts it under a policy; the server inherits the daemon's QoS, so
  the daemon starts it from a default-priority thread.
- Limit: an unprivileged process cannot lower its nice value again, so a
  niced agent stays niced while the user types into it. All agents are
  niced alike, so typing into an attached agent competes as today, only
  losing to non-agent work. Phase 2 measures this: `key-latency` against
  `less` started at nice 10 under the same load.
- Linux (`cfg(target_os = "linux")`): `nice` the same way. `idle` uses
  `sched_setscheduler(SCHED_IDLE)` and `ioprio_set(IOPRIO_CLASS_IDLE)` on
  the launcher before exec. No QoS classes. The UI stays at nice 0, since a
  negative nice needs `CAP_SYS_NICE`. Linux must compile; it is not tuned
  in this task.

### 3. Thin MCP bridge and fast CLI paths (multiplies by session count: 4–15 × 25–45 MB, 84 ms startup)

- `nanduti mcp` is a stdio↔Unix-socket byte pump. No DB, no tmux, no
  `ps`, no async runtime, no config parse. The daemon resolves the caller
  from the peer PID (`getsockopt LOCAL_PEERPID` on macOS, `SO_PEERCRED` on
  Linux) and an ancestry walk with libproc. Target ≤ 5 MB RSS and ≤ 20 ms
  to `tools/list`.
- CLI subcommands called by hooks (`track-conversation`) and by user
  scripts (`sessions`, `send`, `wait`, `read`) take the same path: parse
  args, send one request, print, exit. Dispatch these before any heavy
  init, and do not build a tokio runtime on these paths.
- Status hooks stay `printf > $AGENT_MANAGER_STATUS_FILE` (parity, 4.7 ms
  CPU per event, paid by the agent CLI's `sh`). The daemon picks them up
  through kqueue/inotify (`notify` crate), with no scan of `hooks/`. A
  hook event never lists a directory.
- Keep the binary small for page-in and dyld: one binary, release profile
  below, feature-gated heavy dependencies.

### 4. Event-driven state and change-gated redraw (status 2 s → ≤ 50 ms; no 2 s Update+View)

- The daemon pushes deltas (session added/changed/removed with a version
  number) to subscribed TUIs. The TUI redraws only when its model's
  version changed or the terminal resized.
- Coalesce: one redraw per 16 ms (60 Hz cap) and none when nothing is
  dirty. Use a single timer wheel for all deadlines (delivery holds, wait
  timeouts, housekeeping). No per-session timers, and no timer runs while
  nothing is armed.
- Housekeeping (inbox expiry, hook-file pruning, archived-row
  maintenance) runs every ≥ 60 s on a BACKGROUND-QoS thread, and is
  skipped when nothing has changed since the last pass.

### 5. Thread QoS and the UI thread (protects nanduti itself under load)

- macOS, `pthread_set_qos_class_self_np`:
  - USER_INTERACTIVE: the TUI's input and render threads, and the daemon
    thread that serves TUI requests and reads the tmux control client.
  - USER_INITIATED: the daemon's request handlers for CLI and MCP (an
    agent is waiting on them).
  - UTILITY: tmux command I/O not tied to a visible view, SQLite writes,
    git, process stats.
  - BACKGROUND: housekeeping, pruning, `VACUUM`/`optimize`.
- Never block the UI thread: it renders from an in-memory model and talks
  to the daemon only over a non-blocking socket. Terminal I/O is on its own
  thread. No synchronous disk or DB access on it.
- Lists: render only visible rows (virtualized), cache each row's styled
  line by (row version, width) and redraw only dirty rows. ratatui's
  buffer diff then writes only changed cells.
- Check the effect of QoS with `key-latency` under `priority.sh` load,
  with the agent policy set to `none`. That isolates what QoS alone buys.

### 6. SQLite (rusqlite)

- `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`,
  `temp_store=MEMORY`, `mmap_size=64 MiB`, `cache_size=-8000`, and
  `PRAGMA optimize` on close and every few hours.
- One writer connection owned by the daemon, which batches writes into
  one transaction per event-loop turn. A small pool of read connections
  for list queries. No leader election and no heartbeat writes: the daemon
  is the single owner.
- `prepare_cached` for every hot statement.
- Indexes: `sessions(archived, group_name)`, `sessions(agent_session_id)`,
  `session_inbox(session_id, delivered_at)`. Check every hot query with
  `EXPLAIN QUERY PLAN` in a test.
- List queries never select `launch_prompt` or `snapshot`. Archived rows
  come paged.

### 7. Build

- `[profile.release]`: `lto = "fat"`, `codegen-units = 1`,
  `panic = "abort"`, `strip = true`, `opt-level = 3`.
- A different allocator (mimalloc) only if `startup.py` and RSS show a
  gain. PGO (`cargo-pgo`) only if a CPU-bound path stays hot after
  techniques 1–6; expect a gain under 10%.
- Measure binary size and `--version` startup before and after each
  change.

## 5. Measurement protocol (phase 2)

- Same machine. Interleave the runs (A, B, C, A, B, C …), at least 5 per
  variant, short runs.
- Record `sysctl -n vm.loadavg` before and after each run. Report the
  median and the spread (min–max or IQR), plus the load range.
- Check the load average before a heavy run, and never run more than two
  heavy jobs at once.
- Go agent-manager runs isolated: `AGENT_MANAGER_CONFIG_DIR=<tmp>`,
  `TMUX_TMPDIR=<tmp>`, `TMUX` unset. It never touches `-L agentmgr` or the
  live `state.db`.
- nanduti runs on its own socket and DB. Parity tests run on an isolated
  tmux socket.

## 6. Harness

Nothing here depends on nanduti code. The Python scripts use only the
standard library; the Rust crate uses only std and is a standalone
workspace.

| Tool | Purpose |
|---|---|
| `scripts/perf/loadgen.sh` | `up N [lines/s]`, `idle N`, `tui NAME CMD…`, `burn K SECS`, `down`, on socket `nanduti-perf` (refuses `agentmgr`); server started with `-f /dev/null` |
| `scripts/perf/cpu_sample.py` | CPU seconds, %CPU, RSS and observed forks of PIDs over a window; `ps` columns only, never command lines |
| `scripts/perf/startup.py` | wall, CPU and RSS of a CLI, or of an MCP server up to its `tools/list` reply; `--isolate` for a temp HOME/TMUX_TMPDIR |
| `scripts/perf/priority.sh` | `ui`: key latency under load per policy; `cost`: agent cost of each policy |
| `benches/perf-harness` `tmux-access` | fork vs control-mode capture vs `%output` vs `pipe-pane`; CPU per op and latency |
| `benches/perf-harness` `key-latency` | keypress→first byte and →frame done for any TUI in a pane, via `send-keys` and `%output` timestamps |
| `scripts/perf/scenario.sh` | `up nanduti\|am N [BIN]`: N fake-claude sessions and the TUI on an isolated HOME, state dir and tmux socket; `pids`, `run ROOT CMD…`, `down` |
| `scripts/perf/baseline.py` | interleaved runs of several binaries: idle CPU/RSS/forks, key latency (optionally under load at a chosen nice), startup; JSON lines |
| `scripts/perf/summarize.py` | median (min–max) per variant from `baseline.py` output, as markdown |

Build the Rust tools with `cargo build --release` in `benches/perf-harness`.
Tests: `cargo test` there, and `python3 -m unittest discover -s scripts/perf`.
Phase 2 results: [RESULTS.md](RESULTS.md).

## 7. Limits of these numbers

- Fork counts from `cpu_sample.py --children` are a lower bound: children
  that live under 50 ms between polls are missed. The code read gives the
  exact per-pass counts.
- `key-latency` includes tmux's relay. Use it to compare TUIs on the same
  socket and load, not as an absolute terminal latency.
- The priority runs used `less` as the UI and synthetic load. Phase 2
  repeats them with the nanduti TUI and with an agent-like TUI at nice 10.
- Measured at load 4–40. The lag study's load of 70–149 was not reproduced on
  purpose: the host is shared.
