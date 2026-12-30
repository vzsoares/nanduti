# Worktrees

A session can work in its own git worktree, so two agents never share a
checkout.

```sh
nanduti spawn --name fix-login --worktree --directory ~/code/acme/shop \
  --prompt "Fix the login redirect"
```

The setting `worktree_default` makes this the default. `worktree_fetch` (on by
default) fetches before the worktree is cut.

## Where it goes, and when it is removed

The worktree is in `<repo>-worktrees/<name>`, beside the repository, on a new
branch `am/<name>`. Deleting the session removes it only when it is clean: `git
status` shows nothing, and its commits are merged into the base branch or pushed.
Else it is kept, and the delete result says so.

## What a new worktree gets

You configure this per repository, keyed by the main checkout's path (`~` is
allowed). It goes in the `worktrees` section of
[`nanduti import`](configuration.md#import-and-export). All fields are optional
and unknown ones are refused. It lives only in nanduti's database, never in the
repository, so a cloned repository cannot supply a command.

```json
{ "version": 1,
  "worktrees": { "~/code/acme/shop": {
    "copy": [".env", "config/local.toml"],
    "setup": "bun install",
    "teardown": "just db-drop" } } }
```

`import --worktrees` replaces the stored section and runs nothing. Review the
commands with `nanduti export --worktrees`.

## `copy`

Git-ignored paths of the main checkout, files or directories, copied into the
new worktree before the agent's pane starts.

- It is for small secrets and local config (`.env`), not dependency folders.
  `node_modules` and `.venv` belong in `setup`.
- A spawn copies at most 2,000 files and 50 MB in all. An entry that would pass
  that is not copied at all, and the warning says to use `setup`.
- Absolute paths and `..` are refused. So is a source that resolves outside the
  checkout.
- These are skipped: a tracked path, a path the worktree's own ignore rules
  would not ignore (the worktree is cut from the base branch, whose
  `.gitignore` can differ), a missing source, and a file that already exists in
  the worktree.
- A symlink to a file inside the checkout is copied as a plain file, with a
  warning. Other links are skipped, with a warning. Warnings are in the `spawn`
  result and name the relative path, never contents.
- Copies keep their permission bits (setuid and sticky bits are dropped), so a
  `0600` `.env` stays `0600`.

## `setup`

A shell command run in the session's pane, in the worktree, before the agent
command. The pane shows it first, so its output stays on screen, and no lock is
held while it runs. The session stays `starting`.

When it exits non-zero the agent does not start. The session is `errored`, so
messages stay held. `revive` and `switch` then run setup again and start the
agent from the original prompt (a spawn that resumed a conversation resumes
it). A setup that passed does not run again on a later revive, switch or fork,
nor for sessions that did not get a new worktree. Kill, archive and delete stop
a running setup and its processes, and so does a revive after tmux was lost
mid-setup.

## `teardown`

A shell command run in the worktree when a session is deleted, after the clean
check has passed and only if the worktree is about to go.

- Everything is checked again after it. Work or commits it leaves behind keep
  the worktree, and nothing it started stays running.
- A failure or a 60 s timeout keeps the worktree and shows as a warning in the
  delete result. So does a locked worktree, a missing environment profile or an
  unreadable `worktrees` setting.
- Copied, git-ignored files do not make a worktree dirty. A copied file that you
  edited is named in the delete notice before it goes with the worktree.
- Teardown runs inside the daemon, so the TUI waits for it (up to 60 s), and it
  is outside the agent's sandbox.

## Before you enable it

`setup` and `teardown` usually call the branch's own `justfile` or
`package.json`. The branch's code then decides what runs, with your rights.
Review what they call before you enable them for a repository.

Both commands run with the daemon's environment plus the session's environment
profile.
