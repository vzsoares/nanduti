# Cutover from agent-manager to nanduti

Moves a live agent-manager setup to nanduti without stopping its sessions.
nanduti adopts agent-manager's tmux server (`-L agentmgr`) and imports a copy
of its database. Nothing here writes agent-manager's database or hooks dir, so
rolling back is: stop nanduti, start agent-manager again.

Every step has a check. Stop at the first check that fails and roll back.

## What changes, and what does not

| Before | After |
| --- | --- |
| Go `agent-manager` TUI types queued messages in | the nanduti daemon does |
| `agent-manager` on PATH is the Go binary | `~/.local/bin/agent-manager` links to `nanduti` |
| state in `~/Library/Application Support/agent-manager` | state in `~/Library/Application Support/nanduti` (a copy) |
| tmux server `-L agentmgr` | the same server, sessions untouched |

`~/.local/bin` must hold the link: panes started by agent-manager put it
ahead of `/opt/homebrew/bin` on PATH, and `~/.cargo/bin` is not on their PATH
at all. `just install-alias` (into `~/.cargo/bin`) is not enough here.

Sessions that were running at the switch keep agent-manager's MCP server and
hooks until relaunched (step 8). Until then:

- their status still flows, through agent-manager's hooks dir, which the
  import tells nanduti to watch;
- their MCP `send_session` writes agent-manager's database, which nothing
  delivers any more; step 9 copies those messages over;
- a `/clear` in them reports the new conversation to agent-manager, so nanduti
  keeps the old one, and zen-rotate's clear check fails.

## Before the day

- nanduti `main` and dotfiles `master` hold the cutover changes, and both
  checkouts are up to date.
  From that merge until step 6, nanduti in a new shell uses its default
  home and `-L agentmgr`, which it refuses while agent-manager runs: the
  old `~/.local/state/nanduti` instance is out of reach. Check it holds no
  sessions first (`nanduti sessions` in an old shell prints none).
- `cd ~/code/personal/nanduti && just check && just install`.
  Check: `nanduti --version` prints the new version.
- `cd ~/code/personal/dotfiles/nanduti && ./link` is *not* run yet: it refuses
  until step 6.

Names used below, set in the shell that runs the steps:

```sh
GO="$HOME/Library/Application Support/agent-manager"
NH="$HOME/Library/Application Support/nanduti"
OLD="$HOME/.local/state/nanduti"
SNAP="$HOME/.cache/nanduti-cutover/$(date +%Y%m%d-%H%M)"
unset NANDUTI_HOME NANDUTI_TMUX_SOCKET
```

The `unset` matters: shells opened under the old `.zshrc` point nanduti at
`$OLD` and `-L nanduti`.

## Steps

### 1. Snapshot (read-only)

```sh
mkdir -p "$SNAP"
sqlite3 -readonly "$GO/state.db" "VACUUM INTO '$SNAP/state.db'"
cp -R "$GO/hooks" "$SNAP/hooks"
sqlite3 -readonly "$SNAP/state.db" \
  "SELECT max(id) FROM session_inbox" > "$SNAP/g0"
tmux -L agentmgr ls -F '#{session_name}' | sort > "$SNAP/tmux-before"
```

Check: `cat "$SNAP/g0"` prints a number, and `tmux-before` lists an `am_*`
line per running session.

### 2. Heads-up

Tell chief and the orchestrator the switch is starting, and to finish their
turn and stay at rest until told otherwise.

### 3. Stop the old nanduti daemon

```sh
tmux -L nanduti ls -F '#{session_name}'
ps -o comm= -p "$(cat "$OLD/daemon.lock")"
kill "$(cat "$OLD/daemon.lock")"
tmux -L nanduti kill-server
```

`daemon.lock` outlives its daemon, so the pid in it may be stale or reused:
run the `kill` only when the `ps` printed a path ending in `nanduti`.

Check: the `ls` printed only `_nanduti_ctl` before the kill (anything else
there is a session someone runs under nanduti: stop and ask), and
`tmux -L nanduti ls` now fails. Skip this step if `$OLD/daemon.lock` does not
exist. Also check that no daemon owns the new home yet: if `$NH/daemon.lock`
exists, `ps -o comm= -p "$(cat "$NH/daemon.lock")"` must not print a
`nanduti` path.

### 4. The user quits the agent-manager TUI (user only)

From here until step 5 finishes, nothing delivers messages: keep it short.

Check: the poller heartbeat stops (seconds since the last beat climb past 15):

```sh
sqlite3 -readonly "$GO/state.db" "SELECT \
  (strftime('%s','now') - value / 1000000000) \
  FROM settings WHERE key = 'poller_heartbeat'"
```

If sqlite3 cannot open the database, run it again: agent-manager
checkpoints it as it exits. The `agent-manager mcp` processes of running
sessions stay; that is expected.

### 5. Import

```sh
NANDUTI_CUTOVER=1 nanduti import-state
```

It reads a copy of `$GO/state.db` and watches `$GO/hooks`, and it starts the
daemon on `-L agentmgr`. `NANDUTI_CUTOVER=1` is needed because the
`agent-manager mcp` processes still run.

Check: it prints a count per table, `sessions` matching the snapshot;
`nanduti sessions` lists the running sessions with their real status (idle or
finished, not a stale working); `tmux -L agentmgr ls` shows `_nanduti_ctl`
plus every line of `$SNAP/tmux-before`.

### 6. Link agent-manager to nanduti

```sh
ln -s "$HOME/.cargo/bin/nanduti" "$HOME/.local/bin/agent-manager"
cd ~/code/personal/dotfiles/nanduti && ./link && ./link --terminals
```

Check: `command -v agent-manager` is `~/.local/bin/agent-manager`;
`agent-manager sessions --json` answers from nanduti; `tmux -L agentmgr ls`
gained no session: the adopted cockpit and resume-watch count as the startup
terminals, so no second one opens.

### 7. First checks

- The cockpit shows its inbox (a watcher re-reads `agent-manager` on each
  poll, so it switches by itself).
- A message reaches chief: from a session, `agent-manager send <chief id>
  "cutover check"`; chief's pane shows it once at rest.

### 8. Relaunch the adopted agents, one at a time, each at rest

For every running agent session (not terminals), when its status is idle or
finished:

```sh
agent-manager kill <id> && agent-manager revive <id>
```

The revive resumes the same conversation with nanduti's MCP server, hooks and
launch options. For chief and the orchestrator, tell chief first. A session
that will be archived soon can be left as it is.

Check per session: `agent-manager sessions --json` shows the same
`agent_session_id` as before and status idle within a few seconds; the
status file is now `$NH/hooks/<id>.status`.

### 9. Catch up messages sent to agent-manager after the switch

Agents not yet relaunched in step 8 sent their MCP messages to agent-manager.
Copy any not delivered there into nanduti's queue (safe to repeat):

```sh
sqlite3 -cmd ".parameter set :g0 $(cat "$SNAP/g0")" \
  -cmd ".parameter set :go '$GO/state.db'" "$NH/state.db" <<'EOF'
ATTACH 'file:' || :go || '?mode=ro' AS go;
INSERT INTO main.session_inbox
  (session_id, sender_id, sender_name, body, fingerprint, sent_at)
SELECT g.session_id, g.sender_id, g.sender_name, g.body,
       g.fingerprint, g.sent_at
FROM go.session_inbox g
WHERE g.id > :g0 AND g.delivered_at = 0 AND g.dropped_at = 0
  AND NOT EXISTS (SELECT 1 FROM main.session_inbox m
    WHERE m.session_id = g.session_id AND m.sender_id = g.sender_id
      AND m.sent_at = g.sent_at AND m.body = g.body);
SELECT 'caught up: ' || changes();
EOF
```

Run it again after the last relaunch. Check: the daemon types each one in
within about 10 s of its session being at rest.

### 10. Final checks

- chief and the orchestrator run and receive messages.
- An ask round-trip: a session runs `zen-inbox ask`, the user answers in the
  cockpit, and the answer reaches the asker.
- A scratch session starts and stops: `agent-manager spawn --name cutover-probe
  --prompt hi`, then `kill` and `delete` it.
- `tmux -L agentmgr ls` still lists every line of `$SNAP/tmux-before`.

### 11. Shells

Open shells started under the old `.zshrc` still carry `NANDUTI_HOME` and
`NANDUTI_TMUX_SOCKET`; a `nanduti` run there starts a second, empty daemon on
`-L nanduti`. Open a new shell, or `unset NANDUTI_HOME NANDUTI_TMUX_SOCKET`.
The nanduti TUI is `agent-manager` (or `nanduti`) in a new shell.

## Rollback

From any step. Nothing above wrote agent-manager's state, so it comes back
as it was at step 4.

```sh
kill "$(cat "$NH/daemon.lock")"
rm -f "$HOME/.local/bin/agent-manager"
tmux -L agentmgr kill-session -t _nanduti_ctl
```

Check: `command -v agent-manager` is `/opt/homebrew/bin/agent-manager`.
`_nanduti_ctl` is the daemon's control session; do not kill the tmux server
itself: the sessions live there.

Then the user starts the agent-manager TUI again (user only). Check: the
poller heartbeat from step 4 is under 15 s again, and `nanduti sessions`
now refuses `-L agentmgr`.

Agents relaunched in step 8 run nanduti's MCP server and hooks; relaunch each
under agent-manager, at rest:

```sh
agent-manager kill <id> && agent-manager revive <id>
```

It resumes the conversation agent-manager knew: one that ran `/clear` under
nanduti comes back on its pre-clear conversation.

What a rollback does not carry back:

- messages queued in nanduti and not yet delivered; list them with
  `sqlite3 -readonly "$NH/state.db" "SELECT session_id, sender_name, body
  FROM session_inbox WHERE delivered_at = 0 AND dropped_at = 0"` and resend;
- messages copied by step 9 are typed in once more by agent-manager;
- sessions created under nanduti are not in agent-manager's list; their tmux
  sessions keep running until killed.

The dotfiles changes need no revert: zen-inbox and zen-am-prune follow the
`agent-manager` on PATH, and nanduti keeps refusing `-L agentmgr` while
agent-manager runs. The cockpit and resume-watch were never restarted, so
they need nothing.
