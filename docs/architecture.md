# Architecture

## One daemon, thin clients

One daemon, `nandutid`, owns everything stateful:

- the SQLite database, in WAL mode;
- the tmux server, through a single control-mode client, so idle sessions start
  no processes;
- status, read from hook files that it watches. No Claude hook fires when a
  permission prompt or question is answered, so a `waiting` Claude session also
  has its pane re-read until the prompt is gone. While the pane shows a dialog,
  nothing is typed into it and no `archive_self` or `kill_self` runs.

The CLI, the MCP server and the TUI are thin clients. They speak JSON lines to
the daemon over `$NANDUTI_HOME/nanduti.sock`, and the first client starts the
daemon.

The daemon identifies a calling session from the client's kernel peer pid and
its process ancestry. So an `AGENT_MANAGER_SESSION_ID` inherited outside its
pane is refused.

`nandutid` is a library. The `nanduti daemon` command runs it, so there is one
binary to install.

## Crates

| crate | role |
| ----- | ---- |
| `nanduti-core` | store, tmux control client, launch plans, rpc |
| `nandutid` | the daemon: operations, delivery, MCP routing, import |
| `nanduti-mcp` | MCP stdio server (`nanduti mcp`) |
| `nanduti-tui` | ratatui session list (`nanduti`, `nanduti tui`) |
| `nanduti-vim` | vim keys for the TUI's text fields, on plain text |
| `nanduti` | the `nanduti` binary (`crates/nanduti-cli`) |

## Files

Everything is under `NANDUTI_HOME`
([where that is](configuration.md#environment-variables)).

| path | what it is |
| ---- | ---------- |
| `state.db` | sessions, groups, messages, settings |
| `nanduti.sock` | the daemon's socket |
| `daemon.lock` | the pid of the running daemon |
| `daemon.log` | the daemon's log |
| `hooks/` | per-session settings, launch and status files |
| `env/` | environment profiles |

## Lifetime

Agents run in the tmux server, not in the daemon. `nanduti restart` restarts the
daemon and leaves live sessions running.

To stop everything, stop the daemon and then the tmux server:

```sh
kill "$(cat "$NANDUTI_HOME/daemon.lock")"
tmux -L agentmgr kill-server   # ends every agent on this socket
```

`daemon.lock` outlives its daemon. Check that the pid is still a `nanduti`
process before you kill it.
