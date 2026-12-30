# Migrating from agent-manager

This moves a running [agent-manager](https://github.com/wainmann/agent-manager)
setup to nanduti without stopping its sessions. nanduti adopts agent-manager's
tmux server (`-L agentmgr`) and imports a copy of its database. It was written
against agent-manager v0.50.0.

nanduti never writes agent-manager's database or hooks directory, so rolling
back is: stop nanduti, start agent-manager again. Step 5 writes only to
nanduti's database.

Every step has a check. Stop at the first check that fails and
[roll back](#rollback). Read [Differences](differences.md) first.

## What changes

| before | after |
| ------ | ----- |
| the agent-manager TUI types queued messages in | the nanduti daemon does |
| `agent-manager` on `PATH` is agent-manager | a link to `nanduti` |
| state in agent-manager's config directory | a copy in `NANDUTI_HOME` |
| tmux server `-L agentmgr` | the same server, sessions untouched |

Sessions that were running at the switch keep agent-manager's MCP server and
hooks until you relaunch them (step 4). Until then:

- their status still flows, through agent-manager's hooks directory, which
  nanduti watches after the import;
- their MCP `send_session` writes to agent-manager's database, which nothing
  delivers any more (step 5 copies those messages);
- a `/clear` in them reports the new conversation to agent-manager, so nanduti
  keeps the old one.

## Prepare

[Install nanduti](../README.md#install). You also need `sqlite3`. Then set these in the shell that runs
the steps. The paths are for macOS; on Linux use `~/.config` (or
`$XDG_CONFIG_HOME`) in place of `~/Library/Application Support`.

```sh
AM="$HOME/Library/Application Support/agent-manager"
NH="$HOME/Library/Application Support/nanduti"
SNAP="$HOME/.cache/nanduti-migration"
unset NANDUTI_HOME NANDUTI_TMUX_SOCKET
```

## Steps

### 1. Snapshot

```sh
mkdir -p "$SNAP"
sqlite3 -readonly "$AM/state.db" "VACUUM INTO '$SNAP/state.db'"
sqlite3 -readonly "$SNAP/state.db" \
  "SELECT coalesce(max(id), 0) FROM session_inbox" > "$SNAP/last-message"
tmux -L agentmgr ls -F '#{session_name}' | sort > "$SNAP/tmux-before"
```

`VACUUM INTO` refuses an existing file. Remove an old snapshot first.

Check: `cat "$SNAP/last-message"` prints a number, and `tmux-before` has an
`am_…` line for each running session.

### 2. Quit the agent-manager TUI

Ask your agents to finish their turn first. Then quit the TUI. From here until
step 3 is done, nothing delivers messages, so keep it short.

Check: the TUI's heartbeat stops. This prints the seconds since the last beat;
it must climb past 15:

```sh
sqlite3 -readonly "$AM/state.db" "SELECT \
  (strftime('%s','now') - value / 1000000000) \
  FROM settings WHERE key = 'poller_heartbeat'"
```

If `sqlite3` cannot open the database, run it again: agent-manager checkpoints
it as it exits. The `agent-manager mcp` processes of running sessions stay; that
is expected.

### 3. Import

```sh
NANDUTI_CUTOVER=1 nanduti import-state
```

It reads a copy of agent-manager's `state.db`, watches its `hooks` directory,
and starts the daemon on `-L agentmgr`. `NANDUTI_CUTOVER=1` is needed because
the `agent-manager mcp` processes still run. You need it again for any command
that starts the daemon while they do.

If agent-manager's files are elsewhere, name them:
`nanduti import-state <state.db> --hooks-dir <dir>`.

Check: it prints a count per table. `nanduti sessions` lists your running
sessions with their real status. `tmux -L agentmgr ls` shows `_nanduti_ctl`
and every line of `$SNAP/tmux-before`.

### 4. Link the name, then relaunch

Scripts and agents call `agent-manager`. Put a link with that name earlier on
`PATH` than the real one:

```sh
ln -s "$HOME/.cargo/bin/nanduti" "$HOME/.local/bin/agent-manager"
```

`~/.local/bin` must come before agent-manager's directory on `PATH`, both in
your shell and inside the panes.

Check: `command -v agent-manager` prints the link, and `agent-manager sessions`
answers.

Then relaunch each running agent session, one at a time, when its status is
`idle` or `finished`:

```sh
agent-manager kill <id> && agent-manager revive <id>
```

The revive resumes the same conversation with nanduti's MCP server, hooks and
launch options.

Check: `agent-manager sessions --json` shows the same `agent_session_id` as
before, and the session is `idle` within a few seconds.

### 5. Copy late messages

Messages that not-yet-relaunched agents sent went to agent-manager's database.
Copy the undelivered ones into nanduti's queue. It is safe to run again.

```sh
sqlite3 -cmd ".parameter set :g0 $(cat "$SNAP/last-message")" \
  -cmd ".parameter set :am '$AM/state.db'" "$NH/state.db" <<'EOF'
ATTACH 'file:' || :am || '?mode=ro' AS am;
INSERT INTO main.session_inbox
  (session_id, sender_id, sender_name, body, fingerprint, sent_at)
SELECT g.session_id, g.sender_id, g.sender_name, g.body,
       g.fingerprint, g.sent_at
FROM am.session_inbox g
WHERE g.id > :g0 AND g.delivered_at = 0 AND g.dropped_at = 0
  AND NOT EXISTS (SELECT 1 FROM main.session_inbox m
    WHERE m.session_id = g.session_id AND m.sender_id = g.sender_id
      AND m.sent_at = g.sent_at AND m.body = g.body);
SELECT 'caught up: ' || changes();
EOF
```

Run it again after the last relaunch. Check: each message is typed in once its
session is at rest.

### 6. Final checks

- A message sent with `agent-manager send <id> "hello" --from me` shows up in
  that session.
- A scratch session starts and stops: `agent-manager spawn --name probe
  --prompt hi`, then `kill` and `delete` it.
- `tmux -L agentmgr ls` still lists every line of `$SNAP/tmux-before`.

Open a new shell, or `unset NANDUTI_HOME NANDUTI_TMUX_SOCKET` in old ones.

## Rollback

You can roll back from any step.

```sh
ps -o comm= -p "$(cat "$NH/daemon.lock")"   # must print a nanduti path
kill "$(cat "$NH/daemon.lock")"
rm -f "$HOME/.local/bin/agent-manager"
tmux -L agentmgr kill-session -t _nanduti_ctl
```

`_nanduti_ctl` is the daemon's control session. Do not kill the tmux server
itself: your sessions live there.

Start the agent-manager TUI again. Check: the heartbeat from step 2 is under 15 s
again, `command -v agent-manager` is the real one, and `nanduti sessions` now refuses `-L agentmgr`.

Sessions you relaunched in step 4 run nanduti's MCP server and hooks. Relaunch
each under agent-manager, at rest, with the same `kill` and `revive`. It resumes
the conversation agent-manager knew: a session that ran `/clear` under nanduti
comes back on the conversation from before the clear.

A rollback does not carry back:

- messages queued in nanduti and not yet delivered (list them and send again):

  ```sh
  sqlite3 -readonly "$NH/state.db" \
    "SELECT session_id, sender_name, body FROM session_inbox
     WHERE delivered_at = 0 AND dropped_at = 0"
  ```

- messages copied in step 5, which agent-manager types in once more;
- sessions created under nanduti. agent-manager does not list them; their tmux
  sessions keep running until you kill them.
