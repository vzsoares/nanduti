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
