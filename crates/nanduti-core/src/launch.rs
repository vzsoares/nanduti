//! How an agent is launched in its pane: hook settings, MCP config, the
//! launch script and the agent command line. Same files and env names as
//! agent-manager v0.50.0, so the dotfiles shim and role.py keep working.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::json;

pub const STATUSES: &[&str] = &["starting", "working", "waiting", "finished", "idle", "errored", "dead"];

/// States a session is at rest in: a message may be typed in.
pub const DELIVERABLE: &[&str] = &["idle", "finished", "waiting"];

/// A word a hook writes into the status file.
pub fn hook_status(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "submitted" => Some("submitted"),
        "working" => Some("working"),
        "waiting" => Some("waiting"),
        "finished" => Some("finished"),
        "errored" => Some("errored"),
        "idle" => Some("idle"),
        _ => None,
    }
}

/// Shell single quote.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: &'static str,
    pub command: &'static str,
    pub prompt_flag: &'static str,
    pub session_id_flag: &'static str,
    pub resume_by_id: &'static str,
    /// Starts a copy of conversation `{id}`; the new id follows via `session_id_flag`.
    pub fork_by_id: &'static str,
    pub model_flag: &'static str,
    pub effort_flag: &'static str,
    /// Status comes from claude hooks rather than the pane.
    pub hooks: bool,
    pub default_status: &'static str,
}

pub const CLAUDE: Tool = Tool {
    name: "claude",
    command: "claude",
    prompt_flag: "",
    session_id_flag: "--session-id",
    resume_by_id: "claude --resume {id}",
    fork_by_id: "claude --resume {id} --fork-session",
    model_flag: "--model",
    effort_flag: "--effort",
    hooks: true,
    default_status: "idle",
};

pub const PI: Tool = Tool {
    name: "pi",
    command: "pi",
    prompt_flag: "",
    session_id_flag: "--session-id",
    resume_by_id: "pi --session {id}",
    fork_by_id: "pi --fork {id}",
    model_flag: "--model",
    effort_flag: "--thinking",
    hooks: false,
    default_status: "finished",
};

pub const OPENCODE: Tool = Tool {
    name: "opencode",
    command: "opencode",
    prompt_flag: "--prompt",
    session_id_flag: "--session",
    resume_by_id: "opencode --session {id}",
    fork_by_id: "",
    model_flag: "",
    effort_flag: "",
    hooks: false,
    default_status: "finished",
};

pub const CODEX: Tool = Tool {
    name: "codex",
    command: "codex",
    prompt_flag: "",
    session_id_flag: "",
    resume_by_id: "codex resume {id}",
    fork_by_id: "",
    model_flag: "--model",
    effort_flag: "",
    hooks: false,
    default_status: "finished",
};

pub const AGY: Tool = Tool {
    name: "agy",
    command: "agy",
    prompt_flag: "--prompt-interactive",
    session_id_flag: "",
    resume_by_id: "agy --conversation {id}",
    fork_by_id: "",
    model_flag: "--model",
    effort_flag: "--effort",
    hooks: false,
    default_status: "finished",
};

pub const TERMINAL: Tool = Tool {
    name: "terminal",
    command: "",
    prompt_flag: "",
    session_id_flag: "",
    resume_by_id: "",
    fork_by_id: "",
    model_flag: "",
    effort_flag: "",
    hooks: false,
    default_status: "idle",
};

pub fn tool(name: &str) -> Option<Tool> {
    match name {
        "claude" => Some(CLAUDE),
        "pi" => Some(PI),
        "opencode" => Some(OPENCODE),
        "codex" => Some(CODEX),
        "agy" => Some(AGY),
        "terminal" | "shell" => Some(TERMINAL),
        _ => None,
    }
}

pub const RENAME_DIRECTIVE: &str = "First, run this exact shell command once, replacing <name> with a short 2-4 word kebab-case name that describes the task: agent-manager rename \"<name>\". Then do the task:";
pub const RENAME_AVAILABLE_NOTE: &str = "This session is already named. You can rename it later with agent-manager rename \"<name>\" only if the user asks. Do not rename it now. Then do the task:";

/// The prompt as typed on the command line: the naming note, then the text.
pub fn compose_prompt(named: bool, prompt: &str) -> String {
    if prompt.is_empty() {
        return String::new();
    }
    if prompt.starts_with('/') {
        return prompt.to_string();
    }
    let note = if named { RENAME_AVAILABLE_NOTE } else { RENAME_DIRECTIVE };
    format!("{note}\n\n{prompt}")
}

pub struct Files<'a> {
    pub hooks_dir: &'a Path,
    pub exe: &'a Path,
}

impl Files<'_> {
    pub fn status_file(&self, id: &str) -> PathBuf {
        self.hooks_dir.join(format!("{id}.status"))
    }

    pub fn settings_file(&self, id: &str) -> PathBuf {
        self.hooks_dir.join(format!("{id}.settings.json"))
    }

    pub fn agent_file(&self, id: &str) -> PathBuf {
        self.hooks_dir.join(format!("{id}.agent"))
    }

    pub fn setup_file(&self, id: &str) -> PathBuf {
        self.hooks_dir.join(format!("{id}.setup"))
    }

    /// Present when the session's setup precedes a resumed conversation.
    pub fn resume_file(&self, id: &str) -> PathBuf {
        self.hooks_dir.join(format!("{id}.resume"))
    }

    pub fn mcp_file(&self) -> PathBuf {
        self.hooks_dir.join("mcp-claude.json")
    }

    pub fn pi_extension(&self) -> PathBuf {
        self.hooks_dir.join("agent-manager-pi.ts")
    }

    /// Every per-session file, for pruning on delete.
    pub fn session_files(&self, id: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(dir) = fs::read_dir(self.hooks_dir) {
            let prefix = format!("{id}.");
            for e in dir.flatten() {
                if e.file_name().to_string_lossy().starts_with(&prefix) {
                    out.push(e.path());
                }
            }
        }
        out
    }

    pub fn settings_json(&self, id: &str, launch: i64) -> serde_json::Value {
        let status = |word: &str| json!([{ "type": "command", "command": format!("printf {word} > \"$AGENT_MANAGER_STATUS_FILE\"") }]);
        let exe = sh_quote(&self.exe.to_string_lossy());
        json!({
            "env": {
                "AGENT_MANAGER_SESSION_ID": id,
                "AGENT_MANAGER_LAUNCH": launch.to_string(),
                "AGENT_MANAGER_STATUS_FILE": self.status_file(id).to_string_lossy(),
            },
            "hooks": {
                // The `.prompt` file grows a byte per prompt: a turn counter a
                // quick later status write cannot hide.
                "UserPromptSubmit": [{ "matcher": "", "hooks": [
                    { "type": "command", "command": "printf x >> \"${AGENT_MANAGER_STATUS_FILE%.status}.prompt\"" },
                    { "type": "command", "command": "printf submitted > \"$AGENT_MANAGER_STATUS_FILE\"" }
                ] }],
                "PreToolUse": [{ "matcher": "*", "hooks": status("working") }],
                "PostToolUse": [{ "matcher": "*", "hooks": status("working") }],
                "Notification": [{ "matcher": "permission_prompt|elicitation_dialog", "hooks": status("waiting") }],
                "Stop": [{ "matcher": "", "hooks": status("finished") }],
                "StopFailure": [{ "matcher": "", "hooks": status("errored") }],
                "SessionStart": [
                    { "matcher": "startup|resume|clear", "hooks": status("idle") },
                    { "hooks": [{ "type": "command", "command": format!("exec {exe} track-conversation --tool claude --key session_id --source source") }] }
                ],
                "SessionEnd": [{ "hooks": [{ "type": "command", "command": "rm -f \"$AGENT_MANAGER_STATUS_FILE\"" }] }]
            }
        })
    }

    pub fn mcp_json(&self) -> serde_json::Value {
        json!({
            "mcpServers": {
                "agent-manager": {
                    "command": self.exe.to_string_lossy(),
                    "args": ["mcp"],
                    "env": { "AGENT_MANAGER_SESSION_ID": "${AGENT_MANAGER_SESSION_ID}" }
                }
            }
        })
    }

    pub fn pi_extension_source(&self) -> String {
        let exe = serde_json::to_string(&self.exe.to_string_lossy()).unwrap_or_else(|_| "\"nanduti\"".into());
        format!(
            "import {{ execFileSync }} from \"node:child_process\";\n\
             export default function (pi: any) {{\n  pi.on(\"session_start\", async (_event: any, ctx: any) => {{\n    \
             if (!ctx.hasUI) return;\n    try {{\n      execFileSync({exe}, [\"track-conversation\", \"--tool\", \"pi\", \"--spawned\", \"--id\", ctx.sessionManager.getSessionId()]);\n    \
             }} catch {{}}\n  }});\n}}\n"
        )
    }
}

/// Write `content` to `path` only when it differs, via a temp file.
pub fn write_if_changed(path: &Path, content: &[u8]) -> Result<()> {
    if fs::read(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    let dir = path.parent().context("no parent dir")?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
    ));
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub struct Plan {
    pub id: String,
    pub tool: Tool,
    pub prompt: String,
    pub conversation: String,
    pub resume: bool,
    /// The conversation to fork from; `conversation` is the copy's new id.
    pub fork_from: String,
    pub model: String,
    pub effort: String,
    pub launch: i64,
}

/// The agent command line, before the pid wrapper.
pub fn agent_command(files: &Files, plan: &Plan) -> Result<String> {
    let t = &plan.tool;
    if t.command.is_empty() {
        return Ok(String::new());
    }
    let mut cmd = if !plan.fork_from.is_empty() {
        if t.fork_by_id.is_empty() {
            anyhow::bail!("{} cannot fork a conversation", t.name);
        }
        format!(
            "{} {} {}",
            t.fork_by_id.replace("{id}", &sh_quote(&plan.fork_from)),
            t.session_id_flag,
            plan.conversation
        )
    } else if plan.resume && !plan.conversation.is_empty() && !t.resume_by_id.is_empty() {
        t.resume_by_id.replace("{id}", &sh_quote(&plan.conversation))
    } else {
        let mut c = t.command.to_string();
        if !plan.prompt.is_empty() {
            if !t.prompt_flag.is_empty() {
                c.push(' ');
                c.push_str(t.prompt_flag);
            }
            c.push(' ');
            c.push_str(&sh_quote(&plan.prompt));
        }
        if !plan.conversation.is_empty() && !t.session_id_flag.is_empty() {
            c.push_str(&format!(" {} {}", t.session_id_flag, plan.conversation));
        }
        c
    };
    if !plan.model.is_empty() {
        if t.model_flag.is_empty() {
            anyhow::bail!("{} does not accept --model on launch", t.name);
        }
        cmd.push_str(&format!(" {} {}", t.model_flag, sh_quote(&plan.model)));
    }
    if !plan.effort.is_empty() {
        if t.name == "codex" {
            let val = serde_json::to_string(&plan.effort)?;
            cmd.push_str(&format!(" -c {}", sh_quote(&format!("model_reasoning_effort={val}"))));
        } else if t.effort_flag.is_empty() {
            anyhow::bail!("{} does not accept effort on launch", t.name);
        } else {
            cmd.push_str(&format!(" {} {}", t.effort_flag, sh_quote(&plan.effort)));
        }
    }
    if t.name == "claude" {
        write_if_changed(&files.mcp_file(), files.mcp_json().to_string().as_bytes())?;
        cmd.push_str(&format!(
            " --mcp-config {}",
            sh_quote(&files.mcp_file().to_string_lossy())
        ));
        let settings = serde_json::to_string_pretty(&files.settings_json(&plan.id, plan.launch))?;
        let _ = fs::remove_file(files.status_file(&plan.id));
        write_if_changed(&files.settings_file(&plan.id), settings.as_bytes())?;
        cmd.push_str(&format!(
            " --settings {}",
            sh_quote(&files.settings_file(&plan.id).to_string_lossy())
        ));
    } else if t.name == "pi" {
        write_if_changed(&files.pi_extension(), files.pi_extension_source().as_bytes())?;
        cmd.push_str(&format!(" -e {}", sh_quote(&files.pi_extension().to_string_lossy())));
    }
    Ok(cmd)
}

/// The values of the `agent_priority` setting; the first is the default.
pub const PRIORITIES: &[&str] = &["nice", "utility", "background", "off"];

/// The exec prefix that runs an agent tree at `level`. The tmux server and
/// the manager keep normal priority, so the UI stays responsive under agent load.
pub fn priority_prefix(level: &str) -> &'static str {
    match level {
        "off" => "",
        #[cfg(target_os = "macos")]
        "utility" => "/usr/sbin/taskpolicy -c utility ",
        #[cfg(target_os = "macos")]
        "background" => "/usr/sbin/taskpolicy -b ",
        #[cfg(not(target_os = "macos"))]
        "utility" => "nice -n 19 ",
        #[cfg(not(target_os = "macos"))]
        "background" => "chrt --idle 0 ",
        _ => "nice -n 10 ",
    }
}

/// Wrap the command so the agent's pid lands in `<id>.agent` and `ended`
/// is appended when it exits. The prefixes exec, so the pid stays the agent's.
pub fn wrap_agent(files: &Files, id: &str, launch: i64, priority: &str, command: &str) -> String {
    let agent = sh_quote(&files.agent_file(id).to_string_lossy());
    let prefix = priority_prefix(priority);
    let inner = format!(
        "export AGENT_MANAGER_AGENT_PID=$$; printf '%s %s %s\\n' \"$$\" {launch} \"$(tty)\" > {agent}; exec {prefix}{command}"
    );
    format!("sh -c {}; printf 'ended\\n' >> {agent}", sh_quote(&inner))
}

pub const RELAUNCH_HINT: &str = "agent-manager: agent exited - revive it in Agent Manager to relaunch it here.";

/// A setup command the launch script runs, in the pane, before the agent.
pub struct SetupRun<'a> {
    pub command: &'a str,
    /// Holds `running <pgid>`, `done` or `failed <code>`.
    pub marker: &'a Path,
    /// Gets `errored` when the setup fails.
    pub status_file: &'a Path,
}

/// Where a session's setup stands, from its marker file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupState {
    Running(Option<i32>),
    Done,
    Failed,
}

pub fn setup_state(marker: &Path) -> Option<SetupState> {
    let text = fs::read_to_string(marker).ok()?;
    let mut words = text.split_whitespace();
    match words.next()? {
        "running" => Some(SetupState::Running(words.next().and_then(|p| p.parse().ok()))),
        "done" => Some(SetupState::Done),
        "failed" => Some(SetupState::Failed),
        _ => None,
    }
}

fn process_start(pid: i32) -> String {
    let out = crate::command("ps")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The start time the setup job recorded in `running <pgid> <start time>`.
fn recorded_start(marker: &Path) -> Option<String> {
    let text = fs::read_to_string(marker).ok()?;
    let words: Vec<&str> = text.lines().next()?.split_whitespace().collect();
    words.get(2..).filter(|r| !r.is_empty()).map(|r| r.join(" "))
}

/// Stop the setup recorded in `marker`, if it still runs. The group leader is
/// ours when its start time is the recorded one (the command line is no help:
/// a one-command setup execs away the shell). A gone leader with a live group
/// means orphaned children, which a pid cannot be reused under. A marker
/// without a start time counts as ours only while the pane lives.
pub fn stop_recorded_setup(marker: &Path, pane_alive: bool, grace: std::time::Duration) {
    let Some(SetupState::Running(Some(pgid))) = setup_state(marker) else {
        return;
    };
    let live = process_start(pgid);
    let ours = match (live.is_empty(), recorded_start(marker)) {
        (true, _) => true,
        (false, Some(recorded)) => recorded == live,
        (false, None) => pane_alive,
    };
    if ours {
        stop_setup_group(pgid, grace);
    }
}

/// Stop a setup's process group: SIGTERM, then SIGKILL after `grace`.
pub fn stop_setup_group(pgid: i32, grace: std::time::Duration) {
    // SAFETY: a signal to a process group; pgid > 1 keeps it off init and our own group.
    let sig = |s: i32| pgid > 1 && pgid != unsafe { libc::getpgrp() } && unsafe { libc::killpg(pgid, s) } == 0;
    if !sig(libc::SIGTERM) {
        return;
    }
    let start = std::time::Instant::now();
    while start.elapsed() < grace {
        if !sig(0) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    sig(libc::SIGKILL);
}

/// The launch script body; it deletes itself first.
pub fn script(env: &BTreeMap<String, String>, command: &str) -> String {
    script_with_setup(env, None, command)
}

/// The launch script with an optional setup step. When setup fails the agent
/// does not start; the output stays in the pane.
pub fn script_with_setup(env: &BTreeMap<String, String>, setup: Option<&SetupRun>, command: &str) -> String {
    let mut s = String::from("#!/bin/sh\n'rm' -f -- \"$0\"\ntrap : INT\nset -m\n");
    s.push_str("for key in $AGENT_MANAGER_ENV_KEYS; do unset \"$key\"; done\n");
    for (k, v) in env {
        s.push_str(&format!("export {k}={}\n", sh_quote(v)));
    }
    let keys: Vec<&str> = env.keys().map(String::as_str).collect();
    s.push_str(&format!(
        "export AGENT_MANAGER_ENV_KEYS={}\n",
        sh_quote(&keys.join(" "))
    ));
    let agent = |s: &mut String| {
        if !command.is_empty() {
            s.push_str(command);
            s.push('\n');
            s.push_str(&format!("printf '%s\\n' {}\n", sh_quote(RELAUNCH_HINT)));
        }
    };
    if let Some(run) = setup {
        let marker = sh_quote(&run.marker.to_string_lossy());
        let status = sh_quote(&run.status_file.to_string_lossy());
        s.push_str(&format!(
            "printf '%s\\n' {}\n",
            sh_quote(&format!("nanduti: running setup: {}", run.command))
        ));
        // The job is its own process group (set -m); the daemon stops it by that id.
        s.push_str(&format!(
            "sh -c 'printf \"running %s %s\\n\" \"$$\" \"$(LC_ALL=C ps -o lstart= -p $$)\" > \"$1\"; exec sh -c \"$2\"' sh {marker} {}\n",
            sh_quote(run.command)
        ));
        s.push_str("rc=$?\nif [ \"$rc\" -eq 0 ]; then\n");
        s.push_str(&format!("printf 'done\\n' > {marker}\n"));
        s.push_str("printf '%s\\n' 'nanduti: setup finished'\n");
        agent(&mut s);
        s.push_str("else\n");
        s.push_str(&format!("printf 'failed %s\\n' \"$rc\" > {marker}\n"));
        s.push_str(&format!("printf errored > {status}\n"));
        s.push_str(
            "printf '%s\\n' \"nanduti: setup failed (exit $rc); the agent did not start. Revive the session to run setup again.\"\n",
        );
        s.push_str("fi\n");
    } else {
        agent(&mut s);
    }
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    s.push_str(&format!("exec {}\n", sh_quote(&shell)));
    s
}

pub fn write_script(dir: &Path, name: &str, body: &str) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::create_dir_all(dir)?;
    let path = dir.join(name);
    let mut f = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o700)
        .open(&path)?;
    f.write_all(body.as_bytes())?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

/// Validate an env profile key.
pub fn valid_env_key(k: &str) -> bool {
    let mut chars = k.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !k.starts_with("AGENT_MANAGER_")
}

/// Extra arguments and env for an agent launch: a tool's defaults, or one
/// session's own. A field set on a session replaces the default's whole field.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yolo: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
}

impl LaunchOptions {
    pub fn is_empty(&self) -> bool {
        self.yolo.is_none() && self.args.is_none() && self.env.is_none()
    }

    /// The options in effect: each field of `self` over the same field of `defaults`.
    pub fn over(&self, defaults: &LaunchOptions) -> (Vec<String>, BTreeMap<String, String>, bool) {
        (
            self.args.clone().or_else(|| defaults.args.clone()).unwrap_or_default(),
            self.env.clone().or_else(|| defaults.env.clone()).unwrap_or_default(),
            self.yolo.or(defaults.yolo).unwrap_or(false),
        )
    }

    /// Refuses flags nanduti sets itself, control characters and bad env names.
    pub fn check(&self, t: &Tool) -> std::result::Result<(), String> {
        let mut managed = vec![t.prompt_flag, t.session_id_flag, t.model_flag, t.effort_flag];
        managed.push(yolo_flag(t));
        match t.name {
            "claude" => managed.extend(["--settings", "--mcp-config", "--resume", "-r", "--fork-session"]),
            "pi" => managed.extend(["--session", "--fork", "-e", "--extension"]),
            "opencode" => managed.extend(["--session", "-s", "--prompt"]),
            "codex" => managed.extend(["--model", "-m"]),
            "agy" => managed.extend(["--conversation", "-r", "--resume", "--prompt-interactive", "-i"]),
            _ => {}
        }
        for a in self.args.iter().flatten() {
            if a.chars().any(char::is_control) {
                return Err(format!("argument {a:?} has a control character"));
            }
            let flag = a.split('=').next().unwrap_or_default();
            if managed.iter().any(|m| !m.is_empty() && *m == flag) {
                return Err(format!(
                    "{flag} is set by nanduti for every {} launch; drop it from the arguments",
                    t.name
                ));
            }
        }
        for (k, v) in self.env.iter().flatten() {
            if !valid_env_key(k) {
                return Err(format!("{k:?} is not a usable variable name"));
            }
            if v.chars().any(|c| c.is_control() && c != '\t') {
                return Err(format!("{k} has a control character in its value"));
            }
        }
        Ok(())
    }
}

pub fn yolo_flag(t: &Tool) -> &'static str {
    match t.name {
        "claude" | "agy" => "--dangerously-skip-permissions",
        "codex" => "--dangerously-bypass-approvals-and-sandbox",
        "opencode" => "--auto",
        _ => "",
    }
}

/// Strip C0/C1 controls except newline and tab.
pub fn sanitize(body: &str) -> String {
    body.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !(c.is_control()))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn setup_script_shows_the_command_and_holds_the_agent_on_failure() {
        let env = BTreeMap::new();
        let run = SetupRun {
            command: "bun install; echo 'quoted'",
            marker: Path::new("/h/ab.setup"),
            status_file: Path::new("/h/ab.status"),
        };
        let body = script_with_setup(&env, Some(&run), "claude 'hi'");
        let shown = body.find("nanduti: running setup: bun install").expect("shown");
        let ran = body.find("exec sh -c").expect("setup job");
        let agent = body.find("claude 'hi'").expect("agent");
        assert!(shown < ran && ran < agent);
        // The agent only sits on the passing branch.
        let (pass, fail) = body.split_once("else\n").expect("else");
        assert!(pass.contains("claude 'hi'") && !fail.contains("claude 'hi'"));
        assert!(fail.contains("printf errored > '/h/ab.status'"));
        assert_eq!(
            script_with_setup(&env, None, "claude 'hi'"),
            script(&env, "claude 'hi'")
        );
    }

    #[test]
    fn a_marker_with_another_start_time_leaves_the_process_alone() {
        use std::os::unix::process::CommandExt;
        let d = tempfile::tempdir().unwrap();
        let m = d.path().join("x.setup");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let grace = std::time::Duration::from_secs(2);
        fs::write(&m, format!("running {pid} Mon Jan  1 00:00:00 2001\n")).unwrap();
        stop_recorded_setup(&m, true, grace);
        assert!(child.try_wait().unwrap().is_none(), "a reused pid is not ours");
        fs::write(&m, format!("running {pid}\n")).unwrap();
        stop_recorded_setup(&m, false, grace);
        assert!(
            child.try_wait().unwrap().is_none(),
            "no start time and no pane: not ours"
        );
        fs::write(&m, format!("running {pid} {}\n", process_start(pid))).unwrap();
        stop_recorded_setup(&m, false, grace);
        assert!(child.wait().is_ok_and(|s| !s.success()));
    }

    #[test]
    fn setup_state_reads_the_marker() {
        let d = tempfile::tempdir().unwrap();
        let m = d.path().join("x.setup");
        assert_eq!(setup_state(&m), None);
        for (text, want) in [
            ("running\n", Some(SetupState::Running(None))),
            ("running 123\n", Some(SetupState::Running(Some(123)))),
            (
                "running 123 Mon Dec 22 23:05:01 2026\n",
                Some(SetupState::Running(Some(123))),
            ),
            ("done\n", Some(SetupState::Done)),
            ("failed 2\n", Some(SetupState::Failed)),
            ("junk\n", None),
        ] {
            fs::write(&m, text).unwrap();
            assert_eq!(setup_state(&m), want, "{text}");
        }
    }

    use super::*;

    #[test]
    fn claude_command_has_settings_and_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files {
            hooks_dir: dir.path(),
            exe: Path::new("/bin/nanduti"),
        };
        let plan = Plan {
            fork_from: String::new(),
            id: "abcd1234".into(),
            tool: CLAUDE,
            prompt: "hi 'there'".into(),
            conversation: "uuid-1".into(),
            resume: false,
            model: "opus".into(),
            effort: "high".into(),
            launch: 0,
        };
        let cmd = agent_command(&files, &plan).unwrap();
        assert!(cmd.starts_with(
            "claude 'hi '\\''there'\\''' --session-id uuid-1 --model 'opus' --effort 'high' --mcp-config '"
        ));
        assert!(cmd.ends_with(&format!("--settings '{}/abcd1234.settings.json'", dir.path().display())));
        let settings: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("abcd1234.settings.json")).unwrap()).unwrap();
        assert_eq!(settings["env"]["AGENT_MANAGER_SESSION_ID"], "abcd1234");
        assert!(
            settings["hooks"]["Stop"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("printf finished")
        );
        let mcp: serde_json::Value = serde_json::from_slice(&fs::read(files.mcp_file()).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["agent-manager"]["args"][0], "mcp");
    }

    #[test]
    fn wrapped_agent_keeps_its_pid_at_lower_priority() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files {
            hooks_dir: dir.path(),
            exe: Path::new("/bin/nanduti"),
        };
        let out = dir.path().join("out");
        let probe = format!(
            "sh -c {}",
            sh_quote(&format!("ps -o pid=,nice= -p $$ > {}", out.display()))
        );
        // Relative to this process: CI runners and agent shells start above 0.
        let max = if cfg!(target_os = "linux") { 19 } else { 20 };
        let mut base = None;
        for level in ["off", "nice"] {
            let wrapped = wrap_agent(&files, "x", 7, level, &probe);
            let st = std::process::Command::new("sh")
                .arg("-c")
                .arg(&wrapped)
                .status()
                .unwrap();
            assert!(st.success());
            let got = fs::read_to_string(&out).unwrap();
            let mut f = got.split_whitespace();
            let (pid, nice) = (f.next().unwrap(), f.next().unwrap());
            let agent = fs::read_to_string(files.agent_file("x")).unwrap();
            assert_eq!(agent.split_whitespace().next(), Some(pid), "{level}");
            assert!(agent.ends_with("ended\n"), "{level}");
            let nice = nice.parse::<i32>().unwrap();
            let base = *base.get_or_insert(nice);
            let want = if level == "nice" { (base + 10).min(max) } else { base };
            assert_eq!(nice, want, "{level} from base {base}");
        }
        assert_eq!(priority_prefix(PRIORITIES[0]), priority_prefix("anything else"));
    }

    #[test]
    fn resume_uses_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files {
            hooks_dir: dir.path(),
            exe: Path::new("/bin/nanduti"),
        };
        let plan = Plan {
            fork_from: String::new(),
            id: "x".into(),
            tool: PI,
            prompt: String::new(),
            conversation: "c1".into(),
            resume: true,
            model: String::new(),
            effort: "low".into(),
            launch: 5,
        };
        let cmd = agent_command(&files, &plan).unwrap();
        assert!(cmd.starts_with("pi --session 'c1' --thinking 'low' -e '"));
    }

    #[test]
    fn script_exports_literally_and_unsets_previous() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), "/a:$HOME/b".to_string());
        env.insert("ZEN_ROLE".to_string(), "worker".to_string());
        let s = script(&env, "claude");
        assert!(s.contains("export PATH='/a:$HOME/b'\n"));
        assert!(s.contains("export AGENT_MANAGER_ENV_KEYS='PATH ZEN_ROLE'\n"));
        assert!(s.contains("for key in $AGENT_MANAGER_ENV_KEYS"));
    }

    #[test]
    fn prompt_note() {
        assert!(compose_prompt(true, "do x").starts_with("This session is already named."));
        assert!(compose_prompt(false, "do x").contains("agent-manager rename"));
        assert_eq!(compose_prompt(true, "/clear"), "/clear");
        assert_eq!(compose_prompt(true, ""), "");
    }

    #[test]
    fn env_keys_and_sanitize() {
        assert!(valid_env_key("ZEN_ROLE"));
        assert!(!valid_env_key("AGENT_MANAGER_X"));
        assert!(!valid_env_key("1A"));
        assert_eq!(sanitize("a\u{1b}[1mb\n\tc\u{9b}"), "a[1mb\n\tc");
    }

    #[test]
    fn launch_options_override_whole_fields_and_refuse_managed_flags() {
        let defaults = LaunchOptions {
            yolo: Some(true),
            args: Some(vec!["--yolo".into()]),
            env: Some(BTreeMap::from([("A".into(), "1".into())])),
        };
        assert_eq!(
            LaunchOptions::default().over(&defaults),
            (vec!["--yolo".into()], BTreeMap::from([("A".into(), "1".into())]), true)
        );
        let own = LaunchOptions {
            yolo: Some(false),
            args: Some(vec![]),
            env: None,
        };
        assert_eq!(
            own.over(&defaults),
            (vec![], BTreeMap::from([("A".into(), "1".into())]), false)
        );
        let bad = |args: &[&str]| LaunchOptions {
            yolo: None,
            args: Some(args.iter().map(|a| a.to_string()).collect()),
            env: None,
        };
        assert!(bad(&["--dangerously-skip-permissions"]).check(&CLAUDE).is_err());
        assert!(bad(&["--settings=x"]).check(&CLAUDE).is_err());
        assert!(bad(&["--session-id", "x"]).check(&CLAUDE).is_err());
        assert!(bad(&["-e", "x"]).check(&PI).is_err());
        assert!(bad(&["a\nb"]).check(&CLAUDE).is_err());
        let env = LaunchOptions {
            yolo: None,
            args: None,
            env: Some(BTreeMap::from([("AGENT_MANAGER_SESSION_ID".into(), "x".into())])),
        };
        assert!(env.check(&CLAUDE).is_err());
    }

    #[test]
    fn opencode_codex_and_agy_commands() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files {
            hooks_dir: dir.path(),
            exe: Path::new("/bin/nanduti"),
        };
        let plan = |t: Tool, prompt: &str, model: &str, effort: &str, resume: bool| Plan {
            fork_from: String::new(),
            id: "x".into(),
            tool: t,
            prompt: prompt.into(),
            conversation: "c1".into(),
            resume,
            model: model.into(),
            effort: effort.into(),
            launch: 1,
        };
        assert_eq!(
            agent_command(&files, &plan(OPENCODE, "hi", "", "", false)).unwrap(),
            "opencode --prompt 'hi' --session c1"
        );
        assert_eq!(
            agent_command(&files, &plan(OPENCODE, "", "", "", true)).unwrap(),
            "opencode --session 'c1'"
        );
        assert!(agent_command(&files, &plan(OPENCODE, "", "m", "", false)).is_err());
        assert!(agent_command(&files, &plan(OPENCODE, "", "", "high", false)).is_err());
        assert!(agent_command(&files, &plan(OPENCODE, "", "", "", false)).is_ok());

        assert_eq!(
            agent_command(&files, &plan(CODEX, "hi", "gpt-5", "high", false)).unwrap(),
            "codex 'hi' --model 'gpt-5' -c 'model_reasoning_effort=\"high\"'"
        );
        assert_eq!(
            agent_command(&files, &plan(CODEX, "", "", "", true)).unwrap(),
            "codex resume 'c1'"
        );

        assert_eq!(
            agent_command(&files, &plan(AGY, "hi", "gemini", "medium", false)).unwrap(),
            "agy --prompt-interactive 'hi' --model 'gemini' --effort 'medium'"
        );
        assert_eq!(
            agent_command(&files, &plan(AGY, "", "", "", true)).unwrap(),
            "agy --conversation 'c1'"
        );

        let bad = |args: &[&str]| LaunchOptions {
            yolo: None,
            args: Some(args.iter().map(|a| a.to_string()).collect()),
            env: None,
        };
        assert!(bad(&["--prompt", "x"]).check(&OPENCODE).is_err());
        assert!(bad(&["--auto"]).check(&OPENCODE).is_err());
        assert!(bad(&["-m", "x"]).check(&CODEX).is_err());
        assert!(
            bad(&["--dangerously-bypass-approvals-and-sandbox"])
                .check(&CODEX)
                .is_err()
        );
        assert_eq!(yolo_flag(&CODEX), "--dangerously-bypass-approvals-and-sandbox");
        assert_eq!(yolo_flag(&PI), "");
        assert!(bad(&["-i", "x"]).check(&AGY).is_err());
        assert!(bad(&["--dangerously-skip-permissions"]).check(&AGY).is_err());
    }
}
