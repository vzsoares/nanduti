# Configuration

## Environment variables

| variable | default | what it does |
| -------- | ------- | ------------ |
| `NANDUTI_HOME` | `~/Library/Application Support/nanduti` on macOS; `$XDG_CONFIG_HOME/nanduti` or `~/.config/nanduti` on Linux | where the database, socket and logs live |
| `NANDUTI_TMUX_SOCKET` | `agentmgr` | the tmux server to use (`tmux -L`) |
| `TMUX_TMPDIR` | tmux's own default | where tmux puts its sockets |
| `NANDUTI_VIM` | on | `0` gives the TUI plain text fields |

The default socket name comes from
[agent-manager](https://github.com/wainmann/agent-manager). While an
`agent-manager` process runs, nanduti refuses to start on that socket, because
both would drive the same tmux server. Use another socket name, or follow
[Migrating](migrating.md).

A client whose `NANDUTI_TMUX_SOCKET` differs from the one its home's daemon
drives is refused. Sessions that nanduti launches get its `NANDUTI_HOME` and
`NANDUTI_TMUX_SOCKET`, so their agents reach the same daemon.

## Settings

Settings live in the database.

```sh
nanduti settings list
nanduti settings set sleep_after 30m
```

`settings list` shows every key, its value and what it accepts. The TUI's `s`
screen edits them.

## Agent priority

`agent_priority` runs agent processes below the tmux server and nanduti, so the
interface stays responsive while agents build or test.

| value | macOS | Linux |
| ----- | ----- | ----- |
| `nice` (default) | nice 10 | nice 10 |
| `utility` | `taskpolicy -c utility` | nice 19 |
| `background` | `taskpolicy -b` | `chrt --idle 0` |
| `off` | normal priority | normal priority |

## Sleeping sessions

`sleep_after` (`off`, `15m`, `30m`, `60m` or `120m`; default `off`) stops the
process of a Claude session that has been at rest that long, with its MCP
servers, to free their memory. `sleep_exempt` names groups that never sleep,
separated by commas. It covers the groups under them too.

- A sleeping session keeps its `idle` or `finished` status. `sessions --json`
  gives `running: false` and `sleeping: true`, and the TUI marks it `zzz`. It
  stays asleep across a daemon restart. Turning the setting off wakes nothing.
- A message, opening it in the TUI, `revive` or `switch` starts the agent again
  in the same conversation with its launch options. A message is typed in once
  the agent rests with an empty prompt on its screen, so it never answers a
  question Claude asks on resume. Listing, `read`, `wait` and the preview do not
  wake it. If the agent cannot start, the session is `dead` and its messages
  stay queued.
- It stays awake while anything is unfinished or unclear: a message waiting, a
  report owed to its parent, text or an image in its prompt, a dialog, an
  attached client, the TUI's preview on it, a terminal it opened, a pending
  archive or kill, or a background command, subagent, timer or watch that its
  transcript does not show as over.
- Any process under the agent keeps it awake too, except MCP servers: those
  started within 60 s of the agent, with `mcp` in their command line, and what
  they started in that time. A shell anywhere keeps it awake, so an MCP server
  run through `sh` does as well. `daemon.log` says what keeps a session awake.
- Codex sessions never sleep. Codex (seen with 0.179.0) runs its work in an app
  server shared between sessions, so nanduti cannot tell whose is running.

## Environment profiles

A profile is a named set of environment variables, for example one per account.

```sh
nanduti env set work KEY=value
nanduti env list        # names, without values
```

Use it with `spawn --env work` or `switch --env work`.

## Switching a session

```sh
nanduti switch <session-id> --tool codex --env <profile>
```

Changing only the environment profile resumes the same provider conversation.
Changing the CLI starts a fresh conversation, with the stored task and latest
request as handoff context. Pass `--prompt "<handoff>"` to write your own.
`nanduti options --json` lists the available CLIs, effort settings and profile
names, without printing their values. The TUI's `S` editor shows the same
options.

## Import and export

`nanduti export` writes the configuration as JSON and `nanduti import` merges it
back. The output may contain secrets. Three sections are nanduti's own:
`terminals`, `launch` and `worktrees`. Each of them, when imported, replaces
what is stored.

```json
{ "version": 1,
  "terminals": [{ "name": "logs", "group": "shop", "command": "tail -f app.log" }],
  "launch": { "claude": { "args": ["--verbose"] } },
  "worktrees": { "~/code/acme/shop": {
    "copy": [".env", "config/local.toml"],
    "setup": "bun install",
    "teardown": "just db-drop" } } }
```

### Startup terminals

`terminals` lists terminals the daemon opens when it starts, when it restarts a
lost tmux server, and on an import that names `--terminals`. One is not opened
again while a live terminal with that name and group is running. `command` is
typed into each new shell.

### Launch options

`launch` sets, per agent CLI, a `yolo` boolean, extra `args` for the agent's
command line, and `env` set over the session's environment profile. Every
launch, revive and fork uses them.

A session can carry its own: `spawn --args '<words>' --launch-env KEY=value`,
the MCP tool `create_session` with `args` and `launch_env`, or the `#!` lines
(`tool`, `group`, `model`, `effort`, `yolo`, `args`, `env`) of the TUI's
first-prompt file. A field given there replaces the CLI's whole field
(`--args ''` launches with none). Flags that nanduti sets itself (`--settings`,
`--session-id`, `--model`, …) are refused.

Groups can also set a default CLI: `create-group --tool`, `G` in the TUI, or
`groups[].tool` in import and export.

### Yolo mode

Yolo means no permission prompts. It sets:

| CLI | flag |
| --- | ---- |
| claude, agy (Antigravity) | `--dangerously-skip-permissions` |
| codex | `--dangerously-bypass-approvals-and-sandbox` |
| opencode | `--auto` |
| pi | none; pi has no prompts |

### Worktrees

See [Worktrees](worktrees.md).
