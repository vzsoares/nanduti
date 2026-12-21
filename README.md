# nanduti

A Rust rewrite of [agent-manager](https://github.com/YoanWai/agent-manager)
v0.50.0: a tmux-backed manager for coding-agent sessions (Claude Code, pi,
OpenCode, Codex, agy).
It keeps upstream's command line, MCP tools and session names, so scripts
and agents written for agent-manager run unchanged.

## How it works

One daemon, `nandutid`, owns everything stateful:

- the SQLite database (WAL);
- the tmux server, through a single control-mode client, so idle sessions
  start no processes;
- status, read from hook files it watches.

The CLI, the MCP server and the TUI are thin clients. They speak JSON lines
to the daemon over `$NANDUTI_HOME/nanduti.sock`, and the first client starts
the daemon. The daemon identifies a calling session from the client's
kernel peer pid and its process ancestry, so an inherited
`AGENT_MANAGER_SESSION_ID` outside its pane is refused.

| crate          | role                                               |
| -------------- | -------------------------------------------------- |
| `nanduti-core` | store, tmux control client, launch plans, rpc      |
| `nandutid`     | the daemon: ops, delivery, MCP routing, import     |
| `nanduti-mcp`  | MCP stdio server (`nanduti mcp`)                   |
| `nanduti-tui`  | ratatui session list (`nanduti`, `nanduti tui`)    |
| `nanduti`      | the `nanduti` binary (`crates/nanduti-cli`)       |

Diffs, reviews and long prompts open in `$EDITOR`/nvim in a tmux popup:
diffview.nvim when installed, else `git difftool -t nvimdiff`. Review notes
are written as `file:line: comment` lines and sent to the session's agent.

## Install

```sh
cargo install --path crates/nanduti-cli --locked
```

It needs tmux, git and, for reviews, nvim. To run it in place of
agent-manager, put the compat name on PATH ahead of upstream:

```sh
just install-alias   # ~/.cargo/bin/agent-manager -> nanduti
```

## Configuration

| variable                   | default                          |
| -------------------------- | -------------------------------- |
| `NANDUTI_HOME`             | the platform config dir + `nanduti` |
| `NANDUTI_TMUX_SOCKET`      | `agentmgr` (`tmux -L`)           |
| `TMUX_TMPDIR`              | tmux's own default               |

While the Go `agent-manager` runs, nanduti refuses the `agentmgr` socket
(it would drive the same tmux server); `NANDUTI_CUTOVER=1` allows it when
moving that server's sessions over. A client whose `NANDUTI_TMUX_SOCKET`
differs from the one its home's daemon drives is refused. Sessions nanduti
launches get its `NANDUTI_HOME` and `NANDUTI_TMUX_SOCKET`, so on a server
agent-manager started their agents still reach the same daemon.

Settings live in the database: `nanduti settings list`.

Switch an existing session's provider or account profile with
`nanduti switch <session-id> --tool agy --env <profile>`. Changing only the
environment resumes the same provider conversation; changing the CLI starts a
fresh conversation with the stored task and latest request as handoff context.
Pass `--prompt "<handoff>"` to provide a custom handoff. `nanduti options
--json` lists available providers, effort settings, and profile names without
printing profile values. The TUI's `S` editor shows configured options.

`nanduti import`/`export` take two sections upstream lacks. Each, when
imported, replaces what is stored.

- `terminals`: terminals the daemon opens when it starts, when it restarts a
  lost tmux server, and on an import that names `--terminals`, unless a live
  terminal with that name and group is running. `command` is typed into each
  new shell.
- `launch`: per tool, a `yolo` boolean, extra `args` for the agent's command
  line, and `env` set over the session's environment profile. Every launch, revive and fork
  uses them. A session can carry its own: `spawn --args '<words>'
  --launch-env KEY=value`, `create_session` `args`/`launch_env`, or the `#!` lines (`tool`, `group`,
  `model`, `effort`, `yolo`, `args`, `env`) of the TUI's first-prompt file.
  A field given there replaces the tool's whole field (`--args ''` launches with none).
  Flags nanduti sets itself (`--settings`, `--session-id`, `--model`, …) are
  refused. Groups can also set a default tool (`create-group --tool`, `G` in
  the TUI, or `groups[].tool` in import/export). Yolo (no permission prompts)
  is `--dangerously-skip-permissions` for claude and agy (Antigravity),
  `--dangerously-bypass-approvals-and-sandbox` for codex, `--auto` for
  opencode; pi has no prompts.

```json
{ "version": 1,
  "terminals": [{ "name": "cockpit", "group": "chief", "command": "zen-inbox watch" }],
  "launch": { "claude": { "args": ["--dangerously-skip-permissions"] } } }
```

## Moving from agent-manager

```sh
nanduti import-state             # upstream's default state.db
nanduti import-state path/to/state.db --hooks-dir path/to/hooks
```

It copies rows from a snapshot of the old database and never writes to it.
Live `am_*` tmux sessions on the same socket keep running and are adopted:
their status keeps coming from agent-manager's hooks dir until they are
relaunched.

## Differences from upstream

- The `claude`, `pi`, `opencode`, `codex` and `agy` tools; no SSH remotes,
  self-update or `report_issue`.
- `sessions` lists non-archived sessions; `--all` adds archived ones.
- Two live sessions cannot share a name.
- `--json` output has sorted keys.
- An unknown command is an error rather than opening the TUI.
- A sender over five messages a minute to one session is queued, not
  refused: the rest are typed in as the rate allows, and `message-status`
  gives their `queue_position`. One sender may hold ten undelivered
  messages in a recipient's queue (twenty in all).
- `message-status <id> --from <name>` reports a message queued with
  `send --from <name>` to a caller with no session.
- `cancel-message` (`cancel_message`) withdraws your own message while it is
  still queued or held.
- `interrupt_session` stops a working Claude session's turn with Escape and
  confirms it.
- A message may be 64 KiB (upstream: 8000 bytes). `limits --json` reports
  the running daemon's cap, so clients need not hardcode it.
- A message whose typing was cut off, or whose Enter failed, reads
  `unsubmitted` (it may be in the prompt), never `dropped`; `dropped`
  means the text never reached the pane.

## Development

```sh
just check   # fmt --check, clippy -D warnings, all tests
```

`crates/nanduti-cli/tests/live.rs` drives a real daemon and tmux server
with fake agents (`tests/fixtures`). Each test uses its own temp
`NANDUTI_HOME`, `TMUX_TMPDIR` and socket and never touches a running
agent-manager. Set `NANDUTI_IDLE_SECS` to shorten the idle-fork check
(default 60).

## License

Apache-2.0. See `LICENSE` and `NOTICE`.
