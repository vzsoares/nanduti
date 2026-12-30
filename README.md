# nanduti

A terminal manager for coding agents. Each agent runs in its own tmux session.
One list shows which are working, which wait for your answer and which are done.
It runs Claude Code, Codex, pi, OpenCode and agy (Antigravity), on macOS and
Linux.

[Website](https://vzsoares.github.io/nanduti/) · [Documentation](#documentation)

![The nanduti session list on the left, with groups and status marks, and the screen of the selected agent on the right](docs/images/tui.png)

*A real capture of the interface, with stand-in agents and made-up projects.*

## Install

```sh
cargo install --git https://github.com/vzsoares/nanduti --locked nanduti
```

You need:

- Rust 1.88 or newer (`cargo`);
- `tmux` and `git`;
- at least one of the agent CLIs above, installed and signed in;
- an editor in `$EDITOR`; without one, nanduti opens `nvim`. Reviewing a diff
  inside nanduti needs `nvim`.

Agents are asked to call the tool by the name `agent-manager`, for example to
name their session. If you do not have
[agent-manager](https://github.com/wainmann/agent-manager) installed, add that
name:

```sh
ln -s nanduti ~/.cargo/bin/agent-manager
```

## Quick start

Open the manager in your project's folder:

```sh
cd ~/code/shop
nanduti
```

Press `n`, type a name for the session and press enter. It starts in the
group's directory if it has one, else the selected session's, else the current
folder. Your editor opens. Write
the first prompt at the top; the `#!` lines below it set the tool, group and
model. Save and quit, and the agent starts. Press `enter` to attach to it,
`ctrl+q` to come back, `?` for all keys and `q` to quit. Agents keep running
after you quit.

The same from a shell:

```sh
nanduti spawn --name fix-login --tool claude \
  --directory ~/code/shop --prompt "Fix the login redirect"
nanduti sessions                 # shows each session's id and status
nanduti read <id>                # what is on its screen
nanduti send <id> "Add a test" --from me   # typed in once it is at rest
nanduti kill <id>
```

From your own shell, `send` needs `--from` with a name for you. The agent is told
that a sender of that name, on another of your machines, sent the message, so it
does not try to reply. Help and error messages call the tool `agent-manager`.

The first command starts a background daemon. Its files are in
`~/Library/Application Support/nanduti` on macOS and `~/.config/nanduti` on
Linux.

If agent-manager is running, nanduti refuses to start. See
[Migrating](docs/migrating.md), or set `NANDUTI_TMUX_SOCKET` to another name.

## What it does

- Groups sessions, and shows each one's status and screen.
- Forks a conversation (Claude Code and pi), or gives a session its own git
  worktree.
- Lets agents start other sessions and send them messages, through MCP tools
  (Claude Code) or the `nanduti` command (any CLI).
- Stops idle Claude sessions to free memory, if you turn that on.
- Opens the session's diff in nvim and sends your notes to the agent.

It is a Rust rewrite of agent-manager v0.50.0 and keeps its command line, MCP
tools and session names. In a measurement on 18 December 2026, its idle CPU use
with 10 sessions was 0.16% of a core, against 2.86% for agent-manager v0.50.0.
[Method, all numbers and the targets it missed](docs/performance.md).

## Known limits

- When the daemon starts, it finishes a pending archive or kill for a session
  whose pane is gone. That closes the session's nested terminals too, even if
  something is running in them.
- A terminal whose shell has any child process, such as a helper started by a
  prompt theme, never counts as idle. So when an agent has exited after asking
  to be archived or killed, that terminal holds the request back.

## Documentation

- [The terminal interface](docs/tui.md)
- [Configuration](docs/configuration.md)
- [Worktrees](docs/worktrees.md)
- [Differences from agent-manager](docs/differences.md)
- [Architecture](docs/architecture.md)
- [Migrating from agent-manager](docs/migrating.md)
- [Performance](docs/performance.md)

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md).
Report security problems as described in [SECURITY.md](SECURITY.md).

## Licence and credit

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE). nanduti is based on the
design and contracts of [agent-manager](https://github.com/wainmann/agent-manager)
by Yoan Wai and its contributors.
