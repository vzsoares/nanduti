# Lint, format check, type check and tests.
check:
    cargo fmt --all --check
    cargo clippy --all-targets -- -D warnings
    cargo test --all

fmt:
    cargo fmt --all

build:
    cargo build --release

install:
    cargo install --path crates/nanduti-cli --locked

# Cutover only: the agent-manager compat alias shadows upstream on PATH.
install-alias:
    ln -sf nanduti "$HOME/.cargo/bin/agent-manager"

# Strict wall-clock bars (p95 under load); run on a quiet machine before merge.
bench:
    NANDUTI_BENCH=1 cargo test -p nanduti --test live -- --nocapture sessions_json_stays_fast a_status_flip

# Checks and the wall-clock benchmark, before landing a worker branch.
merge-gate: check bench
