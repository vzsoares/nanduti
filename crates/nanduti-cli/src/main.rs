//! `nanduti`: the agent-manager command line, the daemon, the MCP bridge and
//! the TUI in one binary. Commands are thin calls to the daemon.

mod flags;

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use flags::{Error, Kind, Parsed, parse};
use nanduti_core::paths::{self, Paths};
use nanduti_core::rpc::{self, Caller, Client, RpcError};
use serde_json::{Map, Value, json};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ANY: usize = usize::MAX;

use Kind::{Bool, List, Repeat, Value as Val};

enum Fail {
    Help,
    Msg(String),
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        match e {
            Error::Help => Fail::Help,
            Error::Usage(m) => Fail::Msg(m),
        }
    }
}

impl From<RpcError> for Fail {
    fn from(e: RpcError) -> Fail {
        Fail::Msg(e.message)
    }
}

type Res = Result<(), Fail>;

struct Cmd {
    name: &'static str,
    usage: &'static str,
    about: &'static str,
}

const fn cmd(name: &'static str, usage: &'static str, about: &'static str) -> Cmd {
    Cmd { name, usage, about }
}

const SECTIONS: &[(&str, &[Cmd])] = &[
    (
        "Sessions:",
        &[
            cmd(
                "sessions",
                "sessions [--all] [--json]",
                "list agent sessions; --all adds archived ones",
            ),
            cmd(
                "spawn",
                "spawn [--name <name>] [--prompt <text>] [--saved <name>] [--tool <cli>] [--model <model>] [--effort <level>] [--yolo[=true|false]] [--profile <name>] [--env <name>] [--group <path>] [--directory <path>] [--worktree] [--resume <id>] [--args <shell words>] [--launch-env <KEY=value>]... [--json]",
                "start a new agent session",
            ),
            cmd(
                "send",
                "send <session-id> [\"<message>\"] [--saved <name>] [--from <name>] [--replaces <message-id>] [--json]",
                "queue a message; it is typed in once the session is at rest; --replaces withdraws your earlier one to that session, or says so if it was already typed in",
            ),
            cmd(
                "message-status",
                "message-status <message-id> [--from <name>] [--json]",
                "where a message you sent stands",
            ),
            cmd(
                "cancel-message",
                "cancel-message <message-id> [--json]",
                "withdraw a message you sent that is still queued; outside every session or in the cockpit, anyone's",
            ),
            cmd(
                "read",
                "read <session-id> [--styled] [--json]",
                "read a session's screen",
            ),
            cmd(
                "wait",
                "wait <session-id> [--until <state>] [--timeout <duration>] [--json]",
                "wait for a session to reach a state",
            ),
            cmd(
                "focus",
                "focus <session-id> [--json]",
                "select a session in the manager and open it",
            ),
            cmd(
                "select",
                "select <session-id> [--json]",
                "select a session in the manager",
            ),
            cmd("kill", "kill <session-id> [--json]", "end a session's agent and pane"),
            cmd(
                "revive",
                "revive <session-id> [--json]",
                "relaunch an agent that exited",
            ),
            cmd(
                "switch",
                "switch <session-id> [--expect-conversation <id>] [--tool <cli>] [--env <name>] [--model <model>] [--effort <level>] [--yolo[=true|false]] [--prompt <handoff>] [--json]",
                "switch a session's CLI, account profile, or launch options; --expect-conversation resumes that same conversation and refuses a busy session or --tool; --yolo only from the user's own shell or the cockpit terminal",
            ),
            cmd(
                "delete",
                "delete <session-id> [--json]",
                "delete a session and its worktree when clean",
            ),
            cmd(
                "archive",
                "archive <session-id> [--restore] [--force] [--json]",
                "archive a session, or restore it; --force when it never reported to the session that started it",
            ),
            cmd(
                "move",
                "move <session-id> <group> [--json]",
                "move a session to another group",
            ),
            cmd("rename", "rename \"<name>\"", "rename this session"),
            cmd(
                "rename-session",
                "rename-session <session-id> \"<name>\" [--json]",
                "rename a session",
            ),
            cmd(
                "archive-self",
                "archive-self [--cancel] [--json]",
                "archive this session once its turn ends",
            ),
            cmd(
                "kill-self",
                "kill-self [--cancel] [--json]",
                "kill this session once its turn ends",
            ),
        ],
    ),
    (
        "Groups:",
        &[
            cmd("groups", "groups [--json]", "list groups"),
            cmd(
                "create-group",
                "create-group <path> [--directory <path>] [--tool <name>] [--json]",
                "add a group",
            ),
            cmd(
                "delete-group",
                "delete-group <path> [--with-sessions=<id,...>] [--json]",
                "delete a group; its sessions move to the root",
            ),
            cmd(
                "rename-group",
                "rename-group <path> \"<name>\" [--json]",
                "rename a group where it stands",
            ),
        ],
    ),
    (
        "Coordination:",
        &[
            cmd(
                "task",
                "task <list|create|claim|finish|release|delete>",
                "the work list every session shares",
            ),
            cmd(
                "reserve",
                "reserve <path>... [--mode exclusive|shared] [--note <text>] [--ttl <duration>] [--json]",
                "declare the files you are about to edit",
            ),
            cmd(
                "release-files",
                "release-files [<path>...] [--json]",
                "give file leases back",
            ),
            cmd(
                "reservations",
                "reservations [--json]",
                "see which files other sessions hold",
            ),
            cmd(
                "review-repo",
                "review-repo <path>",
                "set the repository this session's review shows",
            ),
            cmd(
                "review-base",
                "review-base <ref>|--clear",
                "set the base the review diffs against",
            ),
            cmd(
                "review-mode",
                "review-mode <uncommitted|branch|commit|staged>",
                "set the review scope",
            ),
            cmd(
                "review-comment",
                "review-comment <comment-id> [--reopen]",
                "mark a review comment handled",
            ),
        ],
    ),
    (
        "Terminals:",
        &[cmd(
            "terminal",
            "terminal <list|create|send|read|close>",
            "terminals the user can watch",
        )],
    ),
    (
        "Configuration:",
        &[
            cmd("prompts", "prompts <list|add|rm>", "saved prompts"),
            cmd("env", "env <list|show|set|unset|rm>", "environment profiles"),
            cmd(
                "options",
                "options [--json]",
                "list configured providers, profiles, and supported launch options",
            ),
            cmd(
                "user-terminal",
                "user-terminal [--json]",
                "succeed only when called from the configured cockpit startup terminal",
            ),
            cmd("settings", "settings <list|get|set>", "settings"),
            cmd(
                "export",
                "export [--settings] [--presets] [--groups] [--connections] [--terminals] [--launch] [--worktrees] [file|-]",
                "export configuration as JSON. All sections by default. May contain secrets",
            ),
            cmd(
                "import",
                "import [--settings] [--presets] [--groups] [--connections] [--terminals] [--launch] [--worktrees] [file|-]",
                "merge JSON configuration by matching keys and names. Unrelated entries remain",
            ),
        ],
    ),
    (
        "nanduti:",
        &[
            cmd(
                "daemon",
                "daemon",
                "run the daemon in the foreground (clients start it on demand)",
            ),
            cmd("serve", "serve [--background]", "make sure the daemon runs"),
            cmd(
                "restart",
                "restart",
                "restart the daemon (live tmux sessions keep running)",
            ),
            cmd("mcp", "mcp", "the MCP server over stdio"),
            cmd(
                "import-state",
                "import-state [<state.db>] [--hooks-dir <dir>]",
                "copy agent-manager's sessions and settings in; its database is read from a copy and left untouched",
            ),
            cmd("tui", "tui", "open the manager"),
            cmd(
                "limits",
                "limits [--json]",
                "the daemon's size limits: the largest message send takes, in bytes",
            ),
        ],
    ),
];

/// A verb of a command group: name, usage, about.
type Verb = (&'static str, &'static str, &'static str);

const VERBS: &[(&str, &[Verb])] = &[
    (
        "task",
        &[
            (
                "list",
                "task list [--json]",
                "read the work list every session shares: what is pending, who holds what, and what is blocked",
            ),
            (
                "create",
                "task create <title> [--body <text>] [--depends-on <id,id>] [--json]",
                "put a piece of work on the shared list so any session can pick it up",
            ),
            (
                "claim",
                "task claim [<task-id>] [--json]",
                "take a task before you start it; omit the id to take the oldest pending task nothing is blocking",
            ),
            (
                "finish",
                "task finish <task-id> [--json]",
                "mark a task you claimed as done, which unblocks everything waiting on it",
            ),
            (
                "release",
                "task release <task-id> [--json]",
                "hand a task you claimed back to the list for another session",
            ),
            ("delete", "task delete <task-id>", "remove a task nobody needs any more"),
        ],
    ),
    (
        "terminal",
        &[
            (
                "list",
                "terminal list [--json]",
                "find a running terminal to reuse before opening another one",
            ),
            (
                "create",
                "terminal create [--name <name>] [--group <path>] [--directory <path>] [--nest=false] [--json]",
                "open a terminal for work the user should see, such as SSH into a host; it hangs under this session unless --nest=false",
            ),
            (
                "send",
                "terminal send <terminal-id> --command \"<text>\" | --keys <key,key> [--json]",
                "run a command there, or send exact tmux keys such as C-c to control what is running",
            ),
            (
                "read",
                "terminal read <terminal-id> [--styled] [--json]",
                "read what that terminal's screen currently shows",
            ),
            (
                "close",
                "terminal close <terminal-id>",
                "close a terminal opened under this session once its job is done, killing the pane and deleting the row",
            ),
        ],
    ),
    (
        "prompts",
        &[
            ("list", "prompts list [--json]", "list saved prompts by name"),
            (
                "add",
                "prompts add <name> <text> [--json]",
                "save a named prompt, replacing one that already has that name",
            ),
            ("rm", "prompts rm <name> [--json]", "delete a saved prompt"),
        ],
    ),
    (
        "env",
        &[
            (
                "list",
                "env list [--json]",
                "list environment profiles with the variables each sets, values left out",
            ),
            (
                "show",
                "env show <name> [--json]",
                "print a profile's variables with their values",
            ),
            (
                "set",
                "env set <name> <KEY=VALUE>... [--json]",
                "set variables on a profile, creating it when it is new; the next launch of every session under it picks them up",
            ),
            (
                "unset",
                "env unset <name> <KEY>... [--json]",
                "remove variables from a profile",
            ),
            (
                "rm",
                "env rm <name> [--json]",
                "delete a profile; sessions still naming it refuse to launch until it is set again",
            ),
        ],
    ),
    (
        "settings",
        &[
            (
                "list",
                "settings list [--json]",
                "every setting with its value, its Settings row and the values it takes",
            ),
            (
                "get",
                "settings get <key> [--json]",
                "print one setting's value, or its default when none is stored",
            ),
            (
                "set",
                "settings set <key> <value> [--json]",
                "change a setting from a shell; the value is checked against the ones its Settings row steps through",
            ),
        ],
    ),
];

fn help() -> String {
    let mut h = String::from(
        "Usage: agent-manager [command]\n\nRun the interactive manager when no command is given.\n\nToken limit?\n  agent-manager sessions                         find the session id\n  agent-manager options --json                   list providers and profiles\n  agent-manager switch <id> --env <profile>      change account, resume conversation\n  agent-manager switch <id> --tool agy           change provider, start with handoff\n\nSame conversation, new settings (refused while busy)?\n  agent-manager switch <id> --expect-conversation <conversation> --effort high\n  agent-manager switch <id> --expect-conversation <conversation> --model <model>\n  agent-manager switch <id> --expect-conversation <conversation> --yolo=true\n\n",
    );
    for (title, cmds) in SECTIONS {
        h.push_str(&format!("\n{title}\n"));
        for c in *cmds {
            h.push_str(&format!("  agent-manager {}\n      {}\n", c.usage, c.about));
            if let Some((_, verbs)) = VERBS.iter().find(|(g, _)| *g == c.name) {
                h.push_str(&verb_lines(verbs));
            }
        }
    }
    h.push_str("\nOptions:\n  -h, --help     Show this help text\n  -v, --version  Print the installed version\n");
    h
}

fn verb_lines(verbs: &[(&str, &str, &str)]) -> String {
    verbs
        .iter()
        .map(|(_, u, a)| format!("  agent-manager {u}\n      {a}\n"))
        .collect()
}

fn usage_of(name: &str) -> &'static str {
    SECTIONS
        .iter()
        .flat_map(|(_, c)| c.iter())
        .find(|c| c.name == name)
        .map(|c| c.usage)
        .unwrap_or("")
}

/// Go's json.Encoder output: 2-space indent, HTML-escaped.
fn json_text(v: &Value) -> String {
    let s = serde_json::to_string_pretty(v).unwrap_or_else(|_| "null".into());
    s.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn emit(r: &Value, as_json: bool) {
    let mut out = std::io::stdout().lock();
    let _ = if as_json {
        writeln!(out, "{}", json_text(&r["json"]))
    } else {
        writeln!(out, "{}", r["text"].as_str().unwrap_or(""))
    };
}

fn call(paths: &Paths, method: &str, params: Value) -> Result<Value, Fail> {
    Ok(rpc::call(paths, method, params)?)
}

fn message_id(raw: &str) -> Result<i64, Fail> {
    raw.parse().map_err(|_| {
        Fail::Msg(format!(
            "message id {} is not a number; agent-manager send prints the id it queued",
            flags::quote(raw)
        ))
    })
}

/// Run a daemon method and print its answer.
fn run(paths: &Paths, p: &Parsed, method: &str, params: Value) -> Res {
    let r = call(paths, method, params)?;
    emit(&r, p.bool("json"));
    Ok(())
}

fn obj(pairs: &[(&str, Value)]) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        if !v.is_null() {
            m.insert((*k).to_string(), v.clone());
        }
    }
    Value::Object(m)
}

fn opt(v: Option<String>) -> Value {
    v.map(Value::String).unwrap_or(Value::Null)
}

const J: (&str, Kind) = ("json", Bool);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = Paths::from_env();
    match dispatch(&paths, &args) {
        Ok(()) | Err(Fail::Help) => ExitCode::SUCCESS,
        Err(Fail::Msg(m)) => {
            // The daemon's own words go to its log.
            if args.first().is_some_and(|a| a == "daemon") {
                eprint!("{} ", nandutid::rfc3339(nanduti_core::store::now_ns()));
            }
            eprintln!("agent-manager: {m}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(paths: &Paths, args: &[String]) -> Res {
    let Some(first) = args.first() else {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            eprintln!("agent-manager: no terminal attached; run it in a terminal to open the manager");
            print!("{}", help());
            return Ok(());
        }
        return nanduti_tui::run(paths).map_err(Fail::Msg);
    };
    let rest = &args[1..];
    let name = first.as_str();
    let usage = usage_of(name);
    match name {
        "help" | "--help" | "-h" => {
            print!("{}", help());
            Ok(())
        }
        "--version" | "-v" => {
            println!("agent-manager {VERSION}");
            Ok(())
        }
        "daemon" => {
            parse(usage, rest, &[], 0, 0)?;
            let exe = std::env::current_exe().map_err(|e| Fail::Msg(format!("find nanduti binary: {e}")))?;
            nandutid::run(paths.clone(), exe).map_err(|e| Fail::Msg(format!("{e:#}")))
        }
        "serve" => {
            parse(usage, rest, &[("background", Bool)], 0, 0)?;
            call(paths, "ping", json!({}))?;
            Ok(())
        }
        "restart" => {
            parse(usage, rest, &[], 0, 0)?;
            restart_daemon(paths)
        }
        "mcp" => {
            parse(usage, rest, &[], 0, 0)?;
            nanduti_mcp::run(paths).map_err(Fail::Msg)
        }
        "tui" => {
            parse(usage, rest, &[], 0, 0)?;
            nanduti_tui::run(paths).map_err(Fail::Msg)
        }
        "import-state" => {
            let p = parse(usage, rest, &[("hooks-dir", Val), J], 0, 1)?;
            let up = paths::upstream_dir();
            let source = p
                .operands
                .first()
                .map(PathBuf::from)
                .unwrap_or_else(|| up.join("state.db"));
            let hooks = p
                .opt_str("hooks-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| up.join("hooks"));
            // The daemon resolves paths against its own cwd.
            let cwd = std::env::current_dir().unwrap_or_default();
            let (source, hooks) = (cwd.join(source), cwd.join(hooks));
            let params = json!({ "source": source, "hooks_dir": if hooks.is_dir() { hooks } else { PathBuf::new() } });
            run(paths, &p, "upstream_import", params)
        }
        "__ping" => {
            println!("{}", call(paths, "ping", json!({}))?["spawned"]);
            Ok(())
        }
        "__watch" => {
            let mut c = Client::connect(paths, Caller::default())?;
            let mut line = c.call("subscribe", json!({}))?;
            loop {
                println!("{line}");
                let _ = std::io::stdout().flush();
                line = c.read_reply()?;
            }
        }
        "track-conversation" => {
            track_conversation(paths, rest);
            Ok(())
        }
        "limits" => {
            let p = parse(usage, rest, &[J], 0, 0)?;
            run(paths, &p, "limits", json!({}))
        }
        "sessions" => {
            let p = parse(usage, rest, &[("all", Bool), J], 0, 0)?;
            run(paths, &p, "sessions", json!({ "all": p.bool("all") }))
        }
        "spawn" => spawn(paths, usage, rest),
        "send" => {
            let p = parse(
                usage,
                rest,
                &[("saved", Val), ("from", Val), ("replaces", Val), J],
                1,
                2,
            )?;
            let message = p.operands.get(1).cloned().unwrap_or_default();
            if message.is_empty() && p.str("saved").is_empty() {
                return Err(Fail::Msg(format!("usage: agent-manager {usage}")));
            }
            let replaces = p.opt_str("replaces").map(|raw| message_id(&raw)).transpose()?;
            let params = obj(&[
                ("session_id", json!(p.operands[0])),
                ("message", json!(message)),
                ("saved", json!(p.str("saved"))),
                ("from", opt(p.opt_str("from"))),
                ("replaces", json!(replaces)),
            ]);
            run(paths, &p, "send", params).map_err(|e| match e {
                Fail::Msg(m) if !p.given("from") && m.starts_with("not inside an Agent Manager session") => {
                    Fail::Msg(format!("{m}; from your own shell, add --from <name>"))
                }
                e => e,
            })
        }
        "message-status" | "cancel-message" => {
            let flags: &[(&str, Kind)] = if name == "message-status" {
                &[("from", Val), J]
            } else {
                &[J]
            };
            let p = parse(usage, rest, flags, 1, 1)?;
            let id = message_id(&p.operands[0])?;
            let params = obj(&[("message_id", json!(id)), ("from", opt(p.opt_str("from")))]);
            run(paths, &p, name, params)
        }
        "read" => {
            let p = parse(usage, rest, &[("styled", Bool), J], 1, 1)?;
            run(
                paths,
                &p,
                "read",
                json!({ "session_id": p.operands[0], "styled": p.bool("styled") }),
            )
        }
        "wait" => wait(paths, usage, rest),
        "focus" | "select" | "kill" | "revive" | "delete" => {
            let p = parse(usage, rest, &[J], 1, 1)?;
            let method = if name == "select" { "focus" } else { name };
            run(
                paths,
                &p,
                method,
                json!({ "session_id": p.operands[0], "enter": name == "focus" }),
            )
        }
        "switch" => {
            let p = parse(
                usage,
                rest,
                &[
                    ("tool", Val),
                    ("env", Val),
                    ("model", Val),
                    ("effort", Val),
                    ("yolo", Bool),
                    ("expect-conversation", Val),
                    ("prompt", Val),
                    J,
                ],
                1,
                1,
            )?;
            run(
                paths,
                &p,
                "switch",
                obj(&[
                    ("session_id", json!(p.operands[0])),
                    ("tool", opt(p.opt_str("tool"))),
                    ("environment", opt(p.opt_str("env"))),
                    ("model", opt(p.opt_str("model"))),
                    ("effort", opt(p.opt_str("effort"))),
                    ("expect_conversation", opt(p.opt_str("expect-conversation"))),
                    ("yolo", p.opt_bool("yolo").map(Value::Bool).unwrap_or(Value::Null)),
                    ("prompt", json!(p.str("prompt"))),
                ]),
            )
        }
        "archive" => {
            let p = parse(usage, rest, &[("restore", Bool), ("force", Bool), J], 1, 1)?;
            run(
                paths,
                &p,
                "archive",
                json!({ "session_id": p.operands[0], "restore": p.bool("restore"), "force": p.bool("force") }),
            )
        }
        "move" => {
            let p = parse(usage, rest, &[J], 2, 2)?;
            run(
                paths,
                &p,
                "move",
                json!({ "session_id": p.operands[0], "group": p.operands[1] }),
            )
        }
        "rename" => {
            let p = parse(usage, rest, &[], 1, 1)?;
            if p.operands[0].trim().is_empty() {
                return Err(Fail::Msg(format!("usage: agent-manager {usage}")));
            }
            run(paths, &p, "rename", json!({ "name": p.operands[0] }))
        }
        "rename-session" => {
            let p = parse(usage, rest, &[J], 2, 2)?;
            run(
                paths,
                &p,
                "rename-session",
                json!({ "session_id": p.operands[0], "name": p.operands[1] }),
            )
        }
        "archive-self" | "kill-self" => {
            let p = parse(usage, rest, &[("cancel", Bool), J], 0, 0)?;
            run(paths, &p, name, json!({ "cancel": p.bool("cancel") }))
        }
        "groups" | "reservations" => {
            let p = parse(usage, rest, &[J], 0, 0)?;
            run(paths, &p, name, json!({}))
        }
        "create-group" => {
            let p = parse(usage, rest, &[("directory", Val), ("tool", Val), J], 1, 1)?;
            run(
                paths,
                &p,
                name,
                json!({ "path": p.operands[0], "directory": p.str("directory"), "tool": p.str("tool") }),
            )
        }
        "delete-group" => {
            let p = parse(usage, rest, &[("with-sessions", Val), J], 1, 1)?;
            run(
                paths,
                &p,
                name,
                obj(&[
                    ("path", json!(p.operands[0])),
                    ("with_sessions", opt(p.opt_str("with-sessions"))),
                ]),
            )
        }
        "rename-group" => {
            let p = parse(usage, rest, &[J], 2, 2)?;
            run(paths, &p, name, json!({ "path": p.operands[0], "name": p.operands[1] }))
        }
        "reserve" => {
            let p = parse(usage, rest, &[("mode", Val), ("note", Val), ("ttl", Val), J], 1, ANY)?;
            if let Some(bad) = p.operands.iter().find(|o| o.starts_with('-')) {
                return Err(Fail::Msg(format!(
                    "{} starts with a dash, so it is refused rather than leased as a pattern nothing can ever conflict with; usage: agent-manager {usage}",
                    flags::quote(bad)
                )));
            }
            let ttl = match p.opt_str("ttl") {
                None => 0,
                Some(raw) => {
                    let d = nandutid::parse_duration(&raw).ok_or_else(|| {
                        Fail::Msg(format!(
                            "invalid value {} for flag -ttl: parse error; usage: agent-manager {usage}",
                            flags::quote(&raw)
                        ))
                    })?;
                    i64::try_from(d.as_secs().div_ceil(60)).unwrap_or(i64::MAX)
                }
            };
            let params =
                json!({ "paths": p.operands, "mode": p.str("mode"), "note": p.str("note"), "ttl_minutes": ttl });
            run(paths, &p, name, params)
        }
        "release-files" => {
            let p = parse(usage, rest, &[J], 0, ANY)?;
            let params = if p.operands.is_empty() {
                json!({})
            } else {
                json!({ "paths": p.operands })
            };
            run(paths, &p, name, params)
        }
        "review-repo" => {
            let p = parse(usage, rest, &[], 1, 1)?;
            run(paths, &p, "review", json!({ "repo": p.operands[0] }))
        }
        "review-base" => {
            let p = parse(usage, rest, &[("clear", Bool)], 0, 1)?;
            let base = if p.bool("clear") {
                "auto".to_string()
            } else {
                p.operands.first().cloned().unwrap_or_default()
            };
            if base.is_empty() || (p.bool("clear") && !p.operands.is_empty()) {
                return Err(Fail::Msg(format!("usage: agent-manager {usage}")));
            }
            run(paths, &p, "review", json!({ "base": base }))
        }
        "review-mode" => {
            let p = parse(usage, rest, &[], 1, 1)?;
            run(paths, &p, "review", json!({ "mode": p.operands[0] }))
        }
        "review-comment" => {
            let p = parse(usage, rest, &[("reopen", Bool)], 1, 1)?;
            run(
                paths,
                &p,
                "review-comment",
                json!({ "comment_id": p.operands[0], "handled": !p.bool("reopen") }),
            )
        }
        "task" | "terminal" | "prompts" | "env" | "settings" => group(paths, name, rest),
        "options" | "user-terminal" => {
            let p = parse(usage, rest, &[J], 0, 0)?;
            run(paths, &p, name, json!({}))
        }
        "export" => export(paths, usage, rest),
        "import" => import(paths, usage, rest),
        "type" | "issue" | "feature" | "update" | "hooks" | "snapshot" | "follow-telemetry" => {
            Err(Fail::Msg(format!("{name} is not part of nanduti")))
        }
        _ => Err(Fail::Msg(format!(
            "unknown command {}; agent-manager help lists them",
            flags::quote(name)
        ))),
    }
}

fn spawn(paths: &Paths, usage: &str, rest: &[String]) -> Res {
    let p = parse(
        usage,
        rest,
        &[
            ("name", Val),
            ("prompt", Val),
            ("saved", Val),
            ("tool", Val),
            ("model", Val),
            ("effort", Val),
            ("yolo", Bool),
            ("profile", Val),
            ("env", Val),
            ("group", Val),
            ("directory", Val),
            ("worktree", Bool),
            ("resume", Val),
            ("args", Val),
            ("launch-env", Repeat),
            J,
        ],
        0,
        0,
    )?;
    let mut params = obj(&[
        ("environment", opt(p.opt_str("env"))),
        ("group", opt(p.opt_str("group"))),
        (
            "worktree",
            p.opt_bool("worktree").map(Value::Bool).unwrap_or(Value::Null),
        ),
    ]);
    if let Some(yolo) = p.opt_bool("yolo") {
        params["yolo"] = Value::Bool(yolo);
    }
    for k in [
        "name",
        "prompt",
        "saved",
        "tool",
        "model",
        "effort",
        "profile",
        "directory",
        "resume",
    ] {
        params[k] = json!(p.str(k));
    }
    if let Some(raw) = p.opt_str("args") {
        let words =
            shlex::split(&raw).ok_or_else(|| Fail::Msg(format!("--args {}: unbalanced quotes", flags::quote(&raw))))?;
        params["args"] = json!(words);
    }
    if p.given("launch-env") {
        let mut env = serde_json::Map::new();
        for kv in p.list("launch-env") {
            let (k, v) = kv
                .split_once('=')
                .ok_or_else(|| Fail::Msg(format!("--launch-env {}: want KEY=value", flags::quote(&kv))))?;
            env.insert(k.to_string(), json!(v));
        }
        params["launch_env"] = Value::Object(env);
    }
    run(paths, &p, "spawn", params)
}

fn wait(paths: &Paths, usage: &str, rest: &[String]) -> Res {
    let p = parse(usage, rest, &[("until", List), ("timeout", Val), J], 1, 1)?;
    let mut params = json!({ "session_id": p.operands[0] });
    if p.given("until") {
        params["until"] = json!(p.list("until"));
    }
    if let Some(raw) = p.opt_str("timeout") {
        if nandutid::parse_duration(&raw).is_none() && !raw.starts_with('-') {
            return Err(Fail::Msg(format!(
                "invalid value {} for flag -timeout: parse error; usage: agent-manager {usage}",
                flags::quote(&raw)
            )));
        }
        params["timeout"] = json!(raw);
    }
    let r = call(paths, "wait", params)?;
    let reached = r["json"]["outcome"] == "reached";
    if reached || p.bool("json") {
        emit(&r, p.bool("json"));
    }
    if reached {
        Ok(())
    } else {
        Err(Fail::Msg(r["text"].as_str().unwrap_or("").to_string()))
    }
}

fn group(paths: &Paths, group: &str, rest: &[String]) -> Res {
    let verbs = VERBS.iter().find(|(g, _)| *g == group).map(|(_, v)| *v).unwrap_or(&[]);
    let names: Vec<&str> = verbs.iter().map(|(n, _, _)| *n).collect();
    let Some(verb) = rest.first() else {
        return Err(Fail::Msg(format!("usage: agent-manager {group} <{}>", names.join("|"))));
    };
    if matches!(verb.as_str(), "-h" | "--help" | "help") {
        print!("{}", verb_lines(verbs));
        return Ok(());
    }
    let Some((_, usage, _)) = verbs.iter().find(|(n, _, _)| n == verb) else {
        return Err(Fail::Msg(format!(
            "{group} has no {} command; it takes {}",
            flags::quote(verb),
            names.join(", ")
        )));
    };
    let rest = &rest[1..];
    match (group, verb.as_str()) {
        ("task", "list") => {
            let p = parse(usage, rest, &[J], 0, 0)?;
            run(paths, &p, "task", json!({ "action": "list" }))
        }
        ("task", "create") => {
            let p = parse(usage, rest, &[("body", Val), ("depends-on", List), J], 1, 1)?;
            let deps = if p.given("depends-on") {
                json!(p.list("depends-on"))
            } else {
                Value::Null
            };
            let params = obj(&[
                ("action", json!("create")),
                ("title", json!(p.operands[0])),
                ("body", json!(p.str("body"))),
                ("depends_on", deps),
            ]);
            run(paths, &p, "task", params)
        }
        ("task", "claim") => {
            let p = parse(usage, rest, &[J], 0, 1)?;
            run(
                paths,
                &p,
                "task",
                json!({ "action": "claim", "task_id": p.operands.first().cloned().unwrap_or_default() }),
            )
        }
        ("task", v @ ("finish" | "release" | "delete")) => {
            let flags: &[(&str, Kind)] = if v == "delete" { &[] } else { &[J] };
            let p = parse(usage, rest, flags, 1, 1)?;
            run(paths, &p, "task", json!({ "action": v, "task_id": p.operands[0] }))
        }
        ("terminal", "list") => {
            let p = parse(usage, rest, &[J], 0, 0)?;
            run(paths, &p, "terminal.list", json!({}))
        }
        ("terminal", "create") => {
            let p = parse(
                usage,
                rest,
                &[("name", Val), ("group", Val), ("directory", Val), ("nest", Bool), J],
                0,
                0,
            )?;
            let params = obj(&[
                ("name", json!(p.str("name"))),
                ("group", opt(p.opt_str("group"))),
                ("directory", json!(p.str("directory"))),
                ("nest", p.opt_bool("nest").map(Value::Bool).unwrap_or(Value::Null)),
            ]);
            run(paths, &p, "terminal.create", params)
        }
        ("terminal", "send") => {
            let p = parse(usage, rest, &[("command", Val), ("keys", List), J], 1, 1)?;
            let params = obj(&[
                ("terminal_id", json!(p.operands[0])),
                ("command", json!(p.str("command"))),
                (
                    "keys",
                    if p.given("keys") {
                        json!(p.list("keys"))
                    } else {
                        Value::Null
                    },
                ),
            ]);
            run(paths, &p, "terminal.send", params)
        }
        ("terminal", "read") => {
            let p = parse(usage, rest, &[("styled", Bool), J], 1, 1)?;
            run(
                paths,
                &p,
                "terminal.read",
                json!({ "terminal_id": p.operands[0], "styled": p.bool("styled") }),
            )
        }
        ("terminal", "close") => {
            let p = parse(usage, rest, &[], 1, 1)?;
            run(paths, &p, "terminal.close", json!({ "terminal_id": p.operands[0] }))
        }
        ("prompts", "list") | ("env", "list") | ("settings", "list") => {
            let p = parse(usage, rest, &[J], 0, 0)?;
            run(paths, &p, &format!("{group}.list"), json!({}))
        }
        ("prompts", "add") => {
            let p = parse(usage, rest, &[J], 2, 2)?;
            run(
                paths,
                &p,
                "prompts.add",
                json!({ "name": p.operands[0], "text": p.operands[1] }),
            )
        }
        ("prompts", "rm") | ("env", "show") | ("env", "rm") => {
            let p = parse(usage, rest, &[J], 1, 1)?;
            run(paths, &p, &format!("{group}.{verb}"), json!({ "name": p.operands[0] }))
        }
        ("env", "set") => {
            let p = parse(usage, rest, &[J], 2, ANY)?;
            run(
                paths,
                &p,
                "env.set",
                json!({ "name": p.operands[0], "pairs": p.operands[1..] }),
            )
        }
        ("env", "unset") => {
            let p = parse(usage, rest, &[J], 2, ANY)?;
            run(
                paths,
                &p,
                "env.unset",
                json!({ "name": p.operands[0], "keys": p.operands[1..] }),
            )
        }
        ("settings", "get") => {
            let p = parse(usage, rest, &[J], 1, 1)?;
            run(paths, &p, "settings.get", json!({ "key": p.operands[0] }))
        }
        ("settings", "set") => {
            let p = parse(usage, rest, &[J], 2, 2)?;
            run(
                paths,
                &p,
                "settings.set",
                json!({ "key": p.operands[0], "value": p.operands[1] }),
            )
        }
        _ => Err(Fail::Msg(format!("usage: agent-manager {usage}"))),
    }
}

const SECTION_FLAGS: &[(&str, Kind)] = &[
    ("settings", Bool),
    ("presets", Bool),
    ("groups", Bool),
    ("connections", Bool),
    ("terminals", Bool),
    ("launch", Bool),
    ("worktrees", Bool),
];
const SCOPE: &str = "Configuration includes settings, keybindings, the editor, presets, groups and SSH connections. It excludes sessions, tasks, inbox messages, reviews, worktrees, agent history, environment profiles and SSH keys.";

fn sections(p: &Parsed) -> Value {
    json!({ "settings": p.bool("settings"), "presets": p.bool("presets"), "groups": p.bool("groups"), "connections": p.bool("connections"), "terminals": p.bool("terminals"), "launch": p.bool("launch"), "worktrees": p.bool("worktrees") })
}

fn export(paths: &Paths, usage: &str, rest: &[String]) -> Res {
    let p = parse(usage, rest, SECTION_FLAGS, 0, 1)?;
    let r = call(paths, "export", sections(&p))?;
    eprintln!("{SCOPE}");
    eprintln!(
        "Warning. Exported values are not redacted and may contain tokens, URLs or other secrets. Keep the file private."
    );
    let body = format!("{}\n", json_text(&r["json"]));
    match p.operands.first().map(String::as_str) {
        None | Some("-") => {
            print!("{body}");
            Ok(())
        }
        Some(path) => {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|e| Fail::Msg(format!("open {path}: {e}")))?;
            f.write_all(body.as_bytes())
                .map_err(|e| Fail::Msg(format!("write {path}: {e}")))?;
            println!("Exported configuration to {path}");
            Ok(())
        }
    }
}

fn import(paths: &Paths, usage: &str, rest: &[String]) -> Res {
    let p = parse(usage, rest, SECTION_FLAGS, 0, 1)?;
    let raw = match p.operands.first().map(String::as_str) {
        None | Some("-") => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .map_err(|e| Fail::Msg(format!("read configuration: {e}")))?;
            s
        }
        Some(path) => std::fs::read_to_string(path).map_err(|e| Fail::Msg(format!("read configuration: {e}")))?,
    };
    let mut stream = serde_json::Deserializer::from_str(&raw).into_iter::<Value>();
    let data = match stream.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => return Err(Fail::Msg(format!("read configuration: {e}"))),
        None => return Err(Fail::Msg("read configuration: EOF".into())),
    };
    if stream.next().is_some() || !data.is_object() {
        return Err(Fail::Msg("configuration must contain exactly one JSON object".into()));
    }
    let mut params = sections(&p);
    params["data"] = data;
    let r = call(paths, "import", params)?;
    println!("{}", r["text"].as_str().unwrap_or(""));
    Ok(())
}

/// Stops the running daemon (if any) and starts a fresh one via `ping`.
fn restart_daemon(paths: &Paths) -> Result<(), Fail> {
    let lock_path = paths.home.join("daemon.lock");
    let old_pid: Option<i32> = std::fs::read_to_string(&lock_path)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|&pid| pid > 0);
    if let Some(pid) = old_pid {
        // SAFETY: sending SIGTERM to the PID recorded by this home's daemon.lock.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        if rc == 0 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                // SAFETY: signal 0 only checks whether the process still exists.
                if unsafe { libc::kill(pid, 0) } != 0 {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    return Err(Fail::Msg(format!("daemon pid {pid} did not stop within 5s")));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
    call(paths, "ping", json!({}))?;
    if old_pid.is_some() {
        println!("restarted nanduti daemon");
    } else {
        println!("started nanduti daemon");
    }
    Ok(())
}

/// A hook reporting the agent's conversation id. It never fails the hook.
fn track_conversation(paths: &Paths, rest: &[String]) {
    let flags = [
        ("tool", Val),
        ("id", Val),
        ("key", Val),
        ("unless", Val),
        ("source", Val),
        ("spawned", Bool),
    ];
    let Ok(p) = parse("track-conversation", rest, &flags, 0, ANY) else {
        return;
    };
    let mut input = Value::Null;
    if p.given("key") || p.given("source") {
        let mut s = String::new();
        let _ = std::io::stdin().read_to_string(&mut s);
        input = serde_json::from_str(&s).unwrap_or(Value::Null);
    }
    let field = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let conversation = p.opt_str("id").unwrap_or_else(|| field(&p.str("key")));
    let source = if p.given("source") {
        field(&p.str("source"))
    } else {
        String::new()
    };
    if conversation.is_empty() || (p.given("unless") && source == p.str("unless")) {
        return;
    }
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let session_id = env("AGENT_MANAGER_SESSION_ID");
    if session_id.is_empty() {
        return;
    }
    let agent_pid: i32 = env("AGENT_MANAGER_AGENT_PID").parse().unwrap_or(0);
    let me = i32::try_from(std::process::id()).unwrap_or(0);
    let from_agent = agent_pid > 0 && nanduti_core::sysstat::ancestry(me).contains(&agent_pid);
    let params = json!({
        "session_id": session_id,
        "tool": p.str("tool"),
        "conversation": conversation,
        "source": source,
        "launch": env("AGENT_MANAGER_LAUNCH").parse::<i64>().unwrap_or(0),
        "from_agent": from_agent,
    });
    if let Ok(mut c) = Client::connect(paths, Caller::default()) {
        let _ = c.call("track-conversation", params);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_html_escaped_with_two_space_indent() {
        assert_eq!(
            json_text(&json!({ "a": "<b>&" })),
            "{\n  \"a\": \"\\u003cb\\u003e\\u0026\"\n}"
        );
    }

    #[test]
    fn every_command_has_a_usage_line() {
        for (_, cmds) in SECTIONS {
            for c in *cmds {
                assert!(c.usage.starts_with(c.name), "{}", c.name);
            }
        }
        assert!(help().contains("agent-manager task claim [<task-id>] [--json]"));
        assert!(help().contains("Token limit?"));
        assert!(help().contains("agent-manager options --json"));
    }
}
