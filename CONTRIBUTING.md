# Contributing

Issues and pull requests are welcome. This is maintained on a best-effort basis,
so a reply can take a while. There is no contributor agreement to sign. Your
contribution is under the project's licence, [Apache-2.0](LICENSE).

For a large change, open an issue first, so we can agree on it before you write
it.

## Build and test

You need Rust 1.88 or newer with `clippy` and `rustfmt`, plus `tmux`, `git` and
`python3` (the test agents are Python scripts).

```sh
git clone https://github.com/vzsoares/nanduti
cd nanduti
cargo build
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```

With [`just`](https://github.com/casey/just), `just check` runs the last three.
CI runs them on macOS and Ubuntu.

`crates/nanduti-cli/tests/live.rs` drives a real daemon and tmux server with
fake agents from `tests/fixtures`. Each test uses its own temporary
`NANDUTI_HOME`, `TMUX_TMPDIR` and socket, and never touches a running
agent-manager or nanduti. `NANDUTI_IDLE_SECS` shortens the idle-fork check
(default 60). `NANDUTI_SLEEP_SECS` shortens `sleep_after` once it is on.

The benchmark in [`docs/performance.md`](docs/performance.md) has its own
harness. `just bench` runs timing checks; use a quiet machine.

## Trying your build

Keep it away from your own sessions with a separate home and socket:

```sh
export NANDUTI_HOME="$(mktemp -d)"
export NANDUTI_TMUX_SOCKET=nanduti-dev
cargo run
```

The daemon and the tmux server keep running after you quit. From the same shell,
stop them as [Architecture](docs/architecture.md#lifetime) shows.

## Pull requests

- One change per pull request.
- Write commit messages as
  [Conventional Commits](https://www.conventionalcommits.org):
  `fix: …`, `feat: …`, `docs: …`, `test: …`, `refactor: …`. Say in the body what
  was wrong and why this fixes it.
- Add a test for a bug fix or a new behaviour.
- Comments in code say only what the code cannot show.
- Update the docs page when behaviour changes.

nanduti keeps agent-manager's command line, MCP tools and storage schema. A
change to any of them needs a reason, and an entry in
[Differences](docs/differences.md).
