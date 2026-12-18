//! Where nanduti keeps its state, and which tmux server it drives.

use std::env;
use std::path::PathBuf;

/// Default tmux socket name (`tmux -L`), kept from agent-manager for parity.
pub const DEFAULT_SOCKET: &str = "agentmgr";

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub socket_name: String,
}

impl Paths {
    /// `NANDUTI_HOME`, else `AGENT_MANAGER_CONFIG_DIR`, else the platform
    /// config dir plus `nanduti`. The tmux socket is `NANDUTI_TMUX_SOCKET`,
    /// else `agentmgr`.
    pub fn from_env() -> Paths {
        let home = env::var_os("NANDUTI_HOME")
            .filter(|v| !v.is_empty())
            .or_else(|| env::var_os("AGENT_MANAGER_CONFIG_DIR").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir().join("nanduti"));
        let socket_name = env::var("NANDUTI_TMUX_SOCKET")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_SOCKET.to_string());
        Paths { home, socket_name }
    }

    pub fn db(&self) -> PathBuf {
        self.home.join("state.db")
    }

    pub fn daemon_socket(&self) -> PathBuf {
        self.home.join("nanduti.sock")
    }

    pub fn daemon_log(&self) -> PathBuf {
        self.home.join("daemon.log")
    }

    pub fn hooks_dir(&self) -> PathBuf {
        self.home.join("hooks")
    }

    pub fn status_dir(&self) -> PathBuf {
        self.home.join("status")
    }

    pub fn review_dir(&self) -> PathBuf {
        self.home.join("review")
    }

    pub fn env_dir(&self) -> PathBuf {
        self.home.join("env")
    }
}

/// Refuses agent-manager's tmux server while the Go agent-manager runs, so
/// two managers never drive one server. `NANDUTI_CUTOVER=1` lifts it.
pub fn check_socket(paths: &Paths, exe: &std::path::Path) -> Result<(), String> {
    if paths.socket_name != DEFAULT_SOCKET || env::var("NANDUTI_CUTOVER").is_ok_and(|v| v == "1") {
        return Ok(());
    }
    match crate::sysstat::other_program("agent-manager", exe) {
        None => Ok(()),
        Some(pid) => Err(format!(
            "agent-manager (pid {pid}) drives tmux socket {DEFAULT_SOCKET}; set NANDUTI_TMUX_SOCKET to another name, \
             or NANDUTI_CUTOVER=1 when moving its sessions to nanduti"
        )),
    }
}

/// The user config dir: `$XDG_CONFIG_HOME` or `~/.config` on Linux,
/// `~/Library/Application Support` on macOS.
pub fn config_dir() -> PathBuf {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    if cfg!(target_os = "macos") {
        return home.join("Library").join("Application Support");
    }
    match env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => home.join(".config"),
    }
}

/// agent-manager's own state dir, for the one-time import.
pub fn upstream_dir() -> PathBuf {
    config_dir().join("agent-manager")
}
