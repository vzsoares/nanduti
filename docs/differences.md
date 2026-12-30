# Differences from agent-manager

nanduti is a rewrite of
[agent-manager](https://github.com/wainmann/agent-manager) v0.50.0. It keeps
the command line, the MCP tools and the session names. This page lists what
differs. Later agent-manager releases were not compared.

## Scope

- The agent CLIs are `claude`, `pi`, `opencode`, `codex` and `agy`. There are
  no SSH remotes, no self-update and no `report_issue`.

## Command line

- `sessions` lists sessions that are not archived; `--all` adds archived ones.
- `spawn` refuses a name that a live session in the same group already has.
- `--json` output has sorted keys.
- An unknown command is an error. It does not open the TUI.

## Messages

- Everything waiting for a session is typed in as one prompt once it rests: a
  numbered list (`1/3`, `2/3`), oldest first, each message with its own sender
  line and fence, up to 64 KiB of text. What does not fit waits for the next
  rest. A single message arrives as before. All messages of one prompt share
  its outcome in `message-status`.
- A sender typed into one session over five times a minute is queued, not
  refused. The rest are typed in as the rate allows, and `message-status` gives
  their `queue_position`. Several messages in one prompt count once. One sender
  may hold ten undelivered messages in a recipient's queue (twenty in all).
- A message may be 64 KiB (agent-manager: 8000 bytes). `limits --json` reports
  the running daemon's cap.
- `message-status <id> --from <name>` reports a message queued with
  `send --from <name>` to a caller with no session.
- `cancel-message` (MCP `cancel_message`) withdraws your own message while it
  is still queued or held; `message-status` then reads `cancelled`. You, from a
  shell outside every session, can take back anyone's; the row then has
  `taken_back` set and `message-status` says the user did it.
- `send --replaces <id>` (`send_session` `replaces`) corrects your earlier
  message to the same session. One still waiting is withdrawn. If it was
  already typed in, the new one opens by saying which message it replaces.
- A message whose typing was cut off, or whose Enter failed, reads
  `unsubmitted` (it may be in the prompt). `dropped` means the text never
  reached the pane.

## Sessions that start sessions

- A session that comes to rest without sending a message to the session that
  started it (`spawned_by`) is reported to that parent, once, after 60 s. The
  notice quotes the last text the agent wrote (Claude) or its last screen
  lines. The wait counts from the last message the parent sent it, or from its
  start. Nothing is sent while the session has a message waiting, a background
  run pending (Claude, up to 45 minutes) or a session of its own still at work,
  nor after two notices in a row with no message from the session itself. A
  session that no session started, or whose parent is archived, is left alone.
- `archive` (`archive_session`) refuses such a session and shows its last text;
  `--force` (`force: true`) archives it. `archive-self` tells the parent first
  and is never refused. The TUI's `a` key asks nothing.
- When a session archives or kills itself, is archived, or is deleted, what
  still waits for it goes back to each sending session as one notice with the
  message ids, send times and bodies (cut to fit the size limit), and
  `message-status` says so. Messages from outside senders, terminals and
  archived sessions stay queued, as do all of a sender's when its queue has no
  room for the notice. A plain `kill` returns nothing: `revive` types them in.

## Other

- `interrupt_session` stops a working Claude session's turn with Escape and
  confirms it.
- Idle Claude sessions can
  [sleep](configuration.md#sleeping-sessions) (`sleep_after`, off by default).
- [`import` and `export`](configuration.md#import-and-export) take three more
  sections: `terminals`, `launch` and `worktrees`.
