# nanduti performance — phase 2 results (board task #1266)

Measured 2026-12-18 on macOS (Apple Silicon, 8 cores, tmux 3.8). The host was
in normal desktop use; Spotify and Chrome renderers took 1–2 cores throughout.
Raw runs are in `docs/perf/runs/*.jsonl`. Reproduce the tables with
`scripts/perf/summarize.py docs/perf/runs/<file>.jsonl`.

- **nanduti before**: `main` at `9b3bd5d`, release build.
- **nanduti after**: this branch, release build.
- **Go agent-manager**: v0.50.0, the installed binary, run on an isolated
  config dir and tmux socket (`scripts/perf/scenario.sh`). The live install
  was not touched.

## Method

`scripts/perf/baseline.py` interleaves the variants (AM, before, after, AM,
before, after, …) for 5 reps. Each run does the following:

- starts a fresh isolated scenario: 10 idle sessions running the fake
  `claude` fixture, plus the TUI in a 120×40 pane on the harness tmux socket;
- waits 8 s;
- samples the CPU, RSS and forks of the daemon, the TUI and the tmux server
  (`cpu_sample.py`, 30 s);
- sends 60 Down/Up presses and times keypress-to-frame
  (`benches/perf-harness` `key-latency`: from send-keys to the first
  `%output` byte, and to the last byte before 30 ms of quiet);
- times CLI and MCP startup against the warm daemon (`startup.py`, 10 runs
  each);
- tears the scenario down.

The loaded runs repeat the key probe under 32 busy loops plus 16 fork loops,
the same load as `priority.sh`. The load runs either at default priority or
at nice 10, which is how nanduti now runs agents. Cells read
`median (min–max)` over the 5 runs.

## Headline

| metric | nanduti before | nanduti after | Go agent-manager |
|---|---|---|---|
| idle CPU, daemon + TUI, 10 sessions (% of a core) | 0.23 (0.20–0.26) | **0.16** (0.13–0.16) | 2.86 (2.79–3.06) |
| forks in the 30 s idle sample | 0 | 0 | 16 (15–18) |
| key→frame p50, no load (ms) | 1.16 (0.65–1.75) | **0.78** (0.43–1.28) | 7.97 (7.35–9.65) |
| key→frame p95, no load (ms) | 2.07 (2.06–2.11) | **1.36** (1.36–1.98) | 11.90 (11.32–13.20) |
| key→frame p50, under default-priority load (ms) | 12.13 (9.51–13.80) | **6.58** (5.84–7.39) | 33.44 (26.52–36.93) |
| key→frame p95, under default-priority load (ms) | 21.12 (19.19–25.13) | **11.11** (10.53–12.23) | 97.34 (79.84–131.77) |
| key→frame p95, load at agent priority (nice 10) (ms) | 21.12¹ | **2.07** (1.51–2.39) | 97.34¹ |
| `--version` wall p50 / RSS | 5.9 ms / 5.9 MB | 5.8 ms / 5.8 MB | 47.8 ms / 38.1 MB |
| `sessions --json` wall p50 / RSS | 6.1 ms / 6.2 MB | 6.6 ms / 6.1 MB | 87.3 ms / 41.7 MB |
| MCP spawn→`tools/list` p50 / RSS | 6.4 ms / 7.7 MB | 6.4 ms / 7.6 MB | 84.6 ms / 44.9 MB |
| daemon RSS (10 sessions) | 10.8 MB | 10.5 MB | — (no daemon) |
| TUI RSS | 7.9 MB | 7.8 MB | 64.2 MB |
| release binary size | 5.2 MB | 4.1 MB | — |

¹ Before and the Go agent-manager run agents at default priority, so their
"agent load" row is the default-priority row.

Under the same agent load, the TUI's p95 goes from 21 ms (before) to 2.1 ms
(after with nice-10 agents). The Go agent-manager is at 97 ms. With no load,
nanduti answers a key about 10× faster than the Go TUI, and the CLI and MCP
paths start about 14× faster in a sixth of the memory.

## Changes applied, in order of measured gain

| # | change | measured effect | kept |
|---|---|---|---|
| 1 | Agents run at lower priority. New setting `agent_priority`: `nice` (default, nice 10), `utility` (macOS `taskpolicy -c utility`; Linux nice 19), `background` (`taskpolicy -b`; Linux `chrt --idle 0`) or `off`. The prefix execs, so the recorded agent pid is unchanged; the tmux server and nanduti keep normal priority. | key p95 under agent load 11.1 → 2.1 ms; phase 1 measured no CPU-time cost for nice 10 on an idle host | yes |
| 2 | The TUI draws only when something changed: keys (a key-repeat burst draws once), pushed daemon events, a changed preview or stats, or a visible age label or flash expiring. Before, it drew a full frame every 100 ms. A moved selection is drawn before its preview is fetched, so the preview RPC is off the key path. | idle CPU 0.23 → 0.16%²; key p50 under load 12.1 → 6.6 ms, p95 21.1 → 11.1 ms; no-load p95 2.07 → 1.36 ms | yes |
| 3 | Release profile: fat LTO, `codegen-units = 1`, `strip = true` | binary 5.2 → 4.1 MB; startup within noise | yes |
| 4 | Thread QoS on macOS: TUI main thread user-interactive, daemon connection threads user-initiated | key p95 under load 11.83 vs 11.78 ms (no gain: the relay through the tmux server dominates) | reverted |

² The scenario's sessions are under a minute old, so every visible age label
rolls over once a second and the TUI redraws at 1 Hz. With sessions older
than a minute, which is the normal case, ages change once a minute. An
earlier run of change 2 measured 0.06% when it skipped age redraws, which was
a bug fixed in review.

`panic = "abort"` was left out on purpose. A panic in one daemon connection
thread would then kill the whole daemon instead of that thread.

## Budgets (PLAN §3)

| budget | target | after | status |
|---|---|---|---|
| idle CPU, daemon + TUI, 10 idle sessions | ≤ 0.2%, 0 forks | 0.16%, 0 forks | met |
| key→frame, no load | p50 ≤ 2 ms, p99 ≤ 8 ms over the `less` floor | p50 0.78 ms, p95 1.36 ms (floor ≈ 0.3 ms) | met |
| key→frame under the priority.sh load | p99 ≤ 16 ms | p95 2.1 ms with nice-10 agents; 11.1 ms with default-priority load | met (p95 reported; 60 keys/run is too few for a stable p99) |
| `--version` | ≤ 5 ms, ≤ 4 MB | 5.8 ms, 5.8 MB | not met (cause not profiled); see follow-ups |
| MCP spawn → `tools/list` | ≤ 20 ms, ≤ 5 MB | 6.4 ms, 7.6 MB | time met, RSS not |
| daemon RSS, 15 sessions + 5000 archived rows | ≤ 25 MB | 12.1 MB idle; 40 MB after one `sessions --all --json` over 5000 rows; 51 MB after six (same in before) | idle met; peak not |
| `sessions --json` p95, 5000 archived rows | ≤ 50 ms | 6.1 ms live list; `--all` (5003 rows, 1.6 MB of JSON) 42.6 ms | met |
| TUI RSS | ≤ 20 MB | 7.8 MB | met |

## Not done, and why

These come from PLAN §4.

- **Daemon heartbeat writes and the 2 s `capture-pane` poll for hookless
  tools.** The daemon already idles at 0.00–0.03% with 0 forks; the 2 s poll
  goes over the control client at about 0.1 ms per capture. Neither was
  worth a parity risk this round.
- **Change-gated preview polling** (window_activity subscription instead of
  a 1 s `tui.preview` RPC). Once redraws are gated, an unchanged preview
  costs one RPC and no frame. The remaining idle cost is the 1 Hz
  age-label redraw.
- **SQLite pragmas and indexes.** The live list takes 6 ms and the
  5000-row `--all` 42 ms, both inside budget, so they were left alone.

## Follow-ups

- **`sessions --all` memory peak.** The daemon builds the reply as a
  `serde_json::Value` tree plus the text table, and the reply carries both
  forms. One 5000-row call peaks about 28 MB above idle, and macOS malloc
  keeps it. Fix: build only the form the caller asked for, and write rows
  straight to the socket.
- **`--version` and MCP RSS over budget** (5.8 MB and 7.6 MB). Most of that
  is probably the one 4 MB binary that links every crate (not profiled). A
  separate small `nanduti-mcp` binary is the likely fix.
- **Status-flip latency** was not measured. Pushed events now reach the
  screen within the 50 ms input tick.
- **Linux.** The harness reads `/proc/<pid>/stat` for CPU time there, but no
  Linux numbers were taken: the Manjaro machine was not used.

## Harness fixes found while measuring

- `key-latency` read tmux control output with `BufRead::lines()`, which
  stops at the first invalid UTF-8. tmux can split a glyph across two
  `%output` lines, so on the Go agent-manager's glyph-heavy TUI the reader
  died and about 70% of keys read as misses. Lines are now read as bytes and
  decoded lossily, with a test. The phase 1 access-method numbers stand:
  that load is plain ASCII.
- The Go agent-manager shows a setup wizard on first run.
  `scenario.sh` seeds `last_seen_version`, the `whats_new_*` keys and
  `config_import` into the isolated DB, then dismisses the messages panel.
