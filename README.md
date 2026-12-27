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
- status, read from hook files it watches. No Claude hook fires when a
  permission prompt or question is answered, so a `waiting` Claude session
  also has its pane re-read until the prompt is gone. While the pane shows a
  dialog, nothing is typed into it and no `archive_self` or `kill_self` runs.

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
| `nanduti-vim`  | vim keys for the TUI's text fields, on plain text  |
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
| `NANDUTI_VIM`              | on; `0` gives the TUI plain text fields |

While the Go `agent-manager` runs, nanduti refuses the `agentmgr` socket
(it would drive the same tmux server); `NANDUTI_CUTOVER=1` allows it when
moving that server's sessions over. A client whose `NANDUTI_TMUX_SOCKET`
differs from the one its home's daemon drives is refused. Sessions nanduti
launches get its `NANDUTI_HOME` and `NANDUTI_TMUX_SOCKET`, so on a server
agent-manager started their agents still reach the same daemon.

Settings live in the database: `nanduti settings list`.

`sleep_after` (`off`, `15m`, `30m`, `60m` or `120m`; default `off`) stops the
process of a Claude session that has been at rest that long, with its MCP
servers, to free their memory. `sleep_exempt` names groups that never sleep,
comma-separated; it covers the groups under them too.

- A sleeping session keeps its `idle` or `finished` status. `sessions --json`
  gives `running: false` and `sleeping: true`, and the TUI marks it `zzz`. It
  stays asleep across a daemon restart, and turning the setting off wakes
  nothing.
- A message, opening it in the TUI, `revive` or `switch` starts the agent
  again in the same conversation with its launch options. A message is typed
  in once the agent rests with an empty prompt on its screen, so it never
  answers a question Claude asks on resume. Listing, `read`, `wait` and the preview do not wake
  it. If the agent cannot start, the session is `dead` and its messages stay
  queued.
- It stays awake while anything is unfinished or unclear: a message waiting, a
  report owed to its parent, text or an image in its prompt, a dialog, an
  attached client, the TUI's preview on it, a terminal it opened, an
  `after_turn` action, or a background command, subagent, timer or watch that
  its transcript does not show as over.
- Any process under the agent keeps it awake too, except MCP servers: those
  started within 60 s of the agent, with `mcp` in their command line, and
  what they started in that time. A shell anywhere keeps it awake, so an MCP
  server run through `sh` does as well. `daemon.log` says what keeps a session
  awake.
- Codex sessions never sleep: Codex (seen with 0.179.0) runs its work in an
  app server shared between sessions, so nanduti cannot tell whose is running.

Switch an existing session's provider or account profile with
`nanduti switch <session-id> --tool agy --env <profile>`. Changing only the
environment resumes the same provider conversation; changing the CLI starts a
fresh conversation with the stored task and latest request as handoff context.
Pass `--prompt "<handoff>"` to provide a custom handoff. `nanduti options
--json` lists available providers, effort settings, and profile names without
printing profile values. The TUI's `S` editor shows configured options.

`nanduti import`/`export` take three sections upstream lacks. Each, when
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

- `worktrees`: per repo, keyed by the main checkout's path (`~` allowed), what
  a new worktree gets before its agent starts. All fields are optional and
  unknown ones are refused. It lives only in nanduti's database, never in the
  repo, so a cloned repo cannot supply a command.
  - `copy`: git-ignored paths of the main checkout, files or directories,
    copied into the new worktree by nanduti before the pane starts. For small
    secrets and local config (`.env`), not dependency folders: `node_modules`
    and `.venv` belong in `setup`. A spawn copies at most 2,000 files and
    50 MB in all; an entry that would pass that is not copied at all and the
    warning says to use `setup`. Absolute paths and `..` are refused. A
    source that resolves outside the checkout is refused. A tracked path, a
    path the worktree's own ignore rules would not ignore (the worktree is cut
    from the base branch, whose `.gitignore` can differ), a missing source and
    a file that already exists in the worktree are skipped. A symlink to a
    file inside the checkout is copied as a plain file and a warning says so;
    other links are skipped with a warning. Each warning is in the `spawn`
    result and names the relative path, never contents. Copies keep their
    permission bits (setuid and sticky bits are dropped), so a `0600` `.env`
    stays `0600`.
  - `setup`: a shell command run in the session's pane, in the worktree,
    before the agent command. The pane shows it first, so its output stays on
    screen and no lock is held while it runs. The session stays `starting`.
    When it exits non-zero the agent does not start and the session is
    `errored`, so messages stay held. `revive` and `switch` then run setup
    again and start the agent from the original prompt (a spawn that resumed a
    conversation resumes it). A setup that passed does not run again on a
    later revive, switch or fork, nor for sessions that did not get a new
    worktree. Kill, archive and delete stop a running setup and its
    processes, and so does a revive after tmux was lost mid-setup.
  - `teardown`: a shell command run in the worktree when a session is deleted,
    once the existing clean check has passed and only if the worktree is about
    to go. Everything is checked again after it: work or commits it leaves
    keep the worktree, and nothing it started stays running. A failure or a
    60 s timeout is a warning in the delete result and keeps the worktree, as
    does a locked worktree, a missing environment profile or an unreadable
    `worktrees` setting. Copied, git-ignored files do not make a worktree
    dirty, but a copied file you edited is named in the delete notice before
    it goes with the worktree. Teardown runs inside the daemon, so the TUI
    waits for it (up to 60 s) and it is outside the agent's sandbox.

  `setup` and `teardown` usually call the branch's own `justfile` or
  `package.json`, so the branch's code decides what runs, with your rights.
  Review what they call before enabling them for a repo.

  Both commands run with the daemon's environment plus the session's
  environment profile. `import --worktrees` replaces the stored section and
  runs nothing; review commands with `export --worktrees`.

```json
{ "version": 1,
  "terminals": [{ "name": "cockpit", "group": "chief", "command": "zen-inbox watch" }],
  "launch": { "claude": { "args": ["--dangerously-skip-permissions"] } },
  "worktrees": { "~/code/acme/shop": {
    "copy": [".env", "config/local.toml"],
    "setup": "bun install",
    "teardown": "just db-drop" } } }
```

## Text fields in the TUI

The quick prompt (`space`), the search, a new session's name, fork, rename,
move, the group fields and a setting's value take vim keys. `NANDUTI_VIM=0`
gives plain fields: arrows, `ctrl+a e w u k`, enter and pasted text, with
no modes, files or editor.

- **Modes.** A field opens in insert mode with the cursor at the end. The last
  row says `-- INSERT --`, `-- NORMAL --`, `-- VISUAL --` or
  `-- VISUAL LINE --`, the keys typed so far and what the main keys do. Esc and
  `ctrl+c` go from insert, visual or an unfinished command to normal mode. In
  normal mode esc leaves the field and `ctrl+c` quits the TUI; both ask for a
  second press when the text changed.
- **Enter** or `ctrl+d` sends or saves in every mode. The quick prompt has many
  lines: `ctrl+j` or `alt+enter` starts a new one. When the daemon refuses, the
  field stays open with the reason above it.
- **Move:** `h j k l`, arrows, `w b e W B E`, `0 ^ $ _`, `H L` (as `^ $`),
  `gg G`, `f F t T ; ,`, `%`, with counts. `j` and `k` go by line.
- **Change:** `d c y > <` with a motion or `iw aw iW aW ip ap`, quotes,
  brackets and `<>`; `dd cc yy D C Y x X s S r J ~ p P`, `i a I A o O`, `u`,
  `ctrl+r`, `.`.
- **Visual:** `v V`, `o` for the other end, `J K` move the lines, `space p`
  puts without taking the replaced text.
- **Registers.** `y`, `d` and `p` share one register between all fields. `"+`,
  `space y` and `space Y` use the system clipboard; `"_` and `space d` keep
  nothing.
- **Paste** never submits and never runs a key of the list. In normal mode it
  goes after the cursor and is one `u`. A one-line field turns line breaks into
  spaces.
- Not there: `/` in a field, named registers, marks, macros, block visual.
- Pressed within a few milliseconds, or longer on a busy machine, `esc esc`
  counts as one esc, and `esc O` is dropped with the key after it: a terminal
  sends them as one key code.

**Files and long pastes** in the quick prompt become chips, which every key
treats as one character:

- A pasted or dragged path of an existing file becomes
  `[Image #1: shot.png · 214 KB]` or `[File #2: notes.txt · 10 B]`. `ctrl+v`
  does the same for an image or files on the clipboard, and pastes its text
  otherwise. It reads the clipboard of the machine the TUI runs on, on Linux
  with `wl-paste` or `xclip`.
- A paste of over 800 bytes or 3 lines shows as `[Pasted text #3 +40 lines]`
  and is sent in full.
- The agent gets `[Attached: <path> (214 KB)]` on a line of its own. The copy is
  in `$NANDUTI_HOME/attach/`, mode 0600, and is removed after 14 days, or when
  the prompt is left without sending.
- At most 10 MiB a file, 12 files and 25 MiB a message. The path of a folder,
  or of a file past that, is pasted as text.

**`ctrl+g`** opens the field's text in `$VISUAL`, else `$EDITOR`, else nvim: in
a tmux popup, or in place of the TUI outside tmux. The file is `.md`, mode 0600,
under `$NANDUTI_HOME/edit/`, and removed after. Long pastes are in it in full; a
file stays its label. Saving brings the text back as one `u` and never sends it.
An editor that exits non-zero (`:cq`) or is killed changes nothing, and what it
had saved by then stays there as `kept-*.md` for 14 days, named above the field.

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
- Everything waiting for a session is typed in as one prompt once it rests:
  a numbered list (`1/3`, `2/3`), oldest first, each message with its own
  sender line and fence, up to 64 KiB of text. What does not fit waits for the
  next rest, and a single message arrives as it always did. All messages of
  one prompt share its outcome in `message-status`.
- A sender typed into one session over five times a minute is queued, not
  refused: the rest are typed in as the rate allows, and `message-status`
  gives their `queue_position`. Several messages in one prompt count once.
  One sender may hold ten undelivered messages in a recipient's queue (twenty
  in all).
- `message-status <id> --from <name>` reports a message queued with
  `send --from <name>` to a caller with no session.
- `cancel-message` (`cancel_message`) withdraws your own message while it is
  still queued or held; `message-status` then reads `cancelled`. A caller with
  no session and the verified desk cockpit (`user-terminal`), which are the
  user, take back anyone's; the row then has
  `taken_back` set and `message-status` says the user did it.
- `send --replaces <id>` (`send_session` `replaces`) corrects your earlier
  message to the same session: one still waiting is withdrawn, and if it was
  already typed in, the new one opens by saying which message it replaces.
- A session that comes to rest without a message to the session that started
  it (`spawned_by`) is reported to that parent, once, after 60 s. The notice
  quotes the last text the agent wrote (Claude) or its last screen lines. It
  counts from the last message the parent sent it, or from its start. Nothing
  is sent while the session has a message waiting, a background run pending
  (Claude, up to 45 minutes) or a session of its own still at work, nor after
  two notices in a row with no message from the session itself. A session
  nobody started from a session, or whose parent is archived, is left alone.
- `archive` (`archive_session`) refuses such a session and shows its last
  text; `--force` (`force: true`) archives it. `archive-self` tells the parent
  first and is never refused. The TUI's `a` key asks nothing.
- `interrupt_session` stops a working Claude session's turn with Escape and
  confirms it.
- When a session archives or kills itself, is archived, or is deleted, what
  still waits for it goes back to each sending session as one notice with the
  message ids, send times and bodies (cut to fit the size limit), and
  `message-status` says so. Messages from outside senders, terminals and
  archived sessions stay queued, as do all of a sender's when its queue has no
  room for the notice. A plain `kill` returns nothing: `revive` types them
  in.
- A message may be 64 KiB (upstream: 8000 bytes). `limits --json` reports
  the running daemon's cap, so clients need not hardcode it.
- A message whose typing was cut off, or whose Enter failed, reads
  `unsubmitted` (it may be in the prompt), never `dropped`; `dropped`
  means the text never reached the pane.

- Idle Claude sessions can sleep (`sleep_after`, off by default).

## Development

```sh
just check   # fmt --check, clippy -D warnings, all tests
```

`crates/nanduti-cli/tests/live.rs` drives a real daemon and tmux server
with fake agents (`tests/fixtures`). Each test uses its own temp
`NANDUTI_HOME`, `TMUX_TMPDIR` and socket and never touches a running
agent-manager. Set `NANDUTI_IDLE_SECS` to shorten the idle-fork check
(default 60), and `NANDUTI_SLEEP_SECS` to shorten `sleep_after` once it is on.

## License

Apache-2.0. See `LICENSE` and `NOTICE`.
