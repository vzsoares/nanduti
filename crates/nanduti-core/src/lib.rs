pub mod git;
pub mod launch;
pub mod paths;
pub mod rpc;
pub mod store;
pub mod sysstat;
pub mod tmux;
pub mod usage;

use std::sync::atomic::{AtomicU64, Ordering};

static SPAWNED: AtomicU64 = AtomicU64::new(0);

/// A child process command, counted so the daemon can report its forks.
pub fn command(program: &str) -> std::process::Command {
    SPAWNED.fetch_add(1, Ordering::Relaxed);
    std::process::Command::new(program)
}

/// Child processes this process has started through [`command`].
pub fn spawned() -> u64 {
    SPAWNED.load(Ordering::Relaxed)
}
