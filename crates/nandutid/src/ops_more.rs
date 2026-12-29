//! Groups, terminals, saved prompts, env profiles, settings, transfer,
//! tasks, reservations, review, and the TUI's own calls.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use nanduti_core::launch::{self, LaunchOptions, Plan};
use nanduti_core::rpc::{RpcError, RpcResult};
use nanduti_core::store::{Group, Reservation, Session, SessionColumn, SessionIntColumn, Store, Task, now_ns};
use nanduti_core::{git, sysstat, tmux};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::ops::{
    self, AGENT_TOOLS, Ctx, check_env, check_group, expand_dir, go_duration, go_quote, inherit, new_id, out,
    params as args, rand_hex, start_pane, trim_group, view,
};
use crate::{Daemon, delivery, lock};

pub fn cli(d: &Arc<Daemon>, ctx: &Ctx, method: &str, p: &Value) -> RpcResult {
    match method {
        "groups" => groups(d, p),
        "create-group" => create_group(d, ctx, p),
        "delete-group" => delete_group(d, ctx, p),
        "rename-group" => rename_group(d, ctx, p),
        "terminal.list" => terminal_list(d, ctx),
        "terminal.create" => terminal_create(d, ctx, p),
        "terminal.send" => terminal_send(d, ctx, p),
        "terminal.read" => terminal_read(d, ctx, p),
        "terminal.close" => terminal_close(d, ctx, p),
        "prompts.list" => prompts_list(d),
        "prompts.add" => prompts_add(d, p),
        "prompts.rm" => prompts_rm(d, p),
        "env.list" => env_list(d),
        "options" => switch_options(d),
        "env.show" => env_show(d, p),
        "env.set" => env_set(d, p),
        "env.unset" => env_unset(d, p),
        "env.rm" => env_rm(d, p),
        "settings.list" => settings_list(d),
        "settings.get" => settings_get(d, p),
        "settings.set" => settings_set(d, p),
        "export" => export(d, p),
        "import" => import(d, p),
        "task" => task(d, ctx, p),
        "reserve" => reserve(d, ctx, p),
        "release-files" => release(d, ctx, p),
        "reservations" => reservations(d, ctx),
        "review" => review(d, ctx, p),
        "review-comment" => review_comment(d, ctx, p),
        m if m.starts_with("tui.") => tui(d, ctx, &m[4..], p),
        m => Err(RpcError::new(format!("unknown command {}", go_quote(m)))),
    }
}

// ---- groups ----

fn group_json(st: &Store, g: &Group) -> RpcResult<Value> {
    let n: i64 = st.conn.query_row(
        "SELECT COUNT(*) FROM sessions WHERE group_name = ?1 AND archived = 0 AND tool != 'terminal' AND kind != 'terminal'",
        [&g.name],
        |r| r.get(0),
    )?;
    let mut v = json!({ "path": g.name });
    let m = v.as_object_mut().expect("object literal");
    for (k, val) in [
        ("directory", &g.path),
        ("worktree", &g.worktree),
        ("base", &g.base),
        ("environment", &g.environment),
        ("tool", &g.tool),
    ] {
        if !val.is_empty() {
            m.insert(k.into(), json!(val));
        }
    }
    m.insert("archived".into(), json!(g.archived));
    m.insert("sessions".into(), json!(n));
    Ok(v)
}

fn groups(d: &Daemon, _p: &Value) -> RpcResult {
    let st = d.store();
    let list: Vec<Value> = st
        .groups()?
        .iter()
        .map(|g| group_json(&st, g))
        .collect::<RpcResult<_>>()?;
    let text = if list.is_empty() {
        "no groups; sessions live in the root".to_string()
    } else {
        list.iter()
            .map(|g| {
                let mut l = format!("- {}; sessions={}", g["path"].as_str().unwrap_or(""), g["sessions"]);
                for k in ["directory", "worktree", "base", "tool"] {
                    if let Some(v) = g.get(k).and_then(Value::as_str) {
                        l.push_str(&format!("; {k}={v}"));
                    }
                }
                if g["archived"].as_bool().unwrap_or(false) {
                    l.push_str("; archived");
                }
                l
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    out(Value::Array(list), text)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GroupArgs {
    path: String,
    directory: String,
    tool: String,
    with_sessions: Option<String>,
    name: String,
}

fn create_group(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: GroupArgs = args(p)?;
    let path = trim_group(&a.path);
    if path.is_empty() {
        return Err(RpcError::new("group path is empty"));
    }
    let dir = if a.directory.trim().is_empty() {
        String::new()
    } else {
        expand_dir(a.directory.trim(), ctx.cwd.as_deref())?
            .to_string_lossy()
            .into_owned()
    };
    let st = d.store();
    if let Some(g) = st.group(&path)? {
        if g.archived {
            return Err(RpcError::new(format!(
                "group {} is archived; restore it in Agent Manager first",
                go_quote(&path)
            )));
        }
        return Err(RpcError::new(format!("group {} already exists", go_quote(&path))));
    }
    if let Some((parent, _)) = path.rsplit_once('/')
        && st.group(parent)?.is_none()
    {
        return Err(RpcError::new(format!(
            "parent group {} does not exist; create it first",
            go_quote(parent)
        )));
    }
    let tool = a.tool.trim().to_string();
    if !tool.is_empty() && !AGENT_TOOLS.contains(&tool.as_str()) {
        return Err(RpcError::new(format!(
            "invalid tool {}; tools are {}",
            go_quote(&tool),
            AGENT_TOOLS.join(", ")
        )));
    }
    st.ensure_group(&path)?;
    st.upsert_group(&Group {
        name: path.clone(),
        path: dir.clone(),
        tool: tool.clone(),
        ..Default::default()
    })?;
    drop(st);
    d.emit(json!({ "event": "sessions" }));
    let mut v = json!({ "path": path });
    if !dir.is_empty() {
        v["directory"] = json!(dir);
    }
    if !tool.is_empty() {
        v["tool"] = json!(tool);
    }
    v["archived"] = json!(false);
    v["sessions"] = json!(0);
    out(v, format!("created group {path}"))
}

fn delete_group(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: GroupArgs = args(p)?;
    let path = trim_group(&a.path);
    if path.is_empty() {
        return Err(RpcError::new("group path is empty; the root group cannot be deleted"));
    }
    if d.store().group(&path)?.is_none() {
        return Err(RpcError::new(format!(
            "group {} does not exist; call {} for current paths",
            go_quote(&path),
            ctx.t("list_groups")
        )));
    }
    let Some(confirmed) = a.with_sessions else {
        let (removed, moved) = d.store().delete_group(&path)?;
        d.emit(json!({ "event": "sessions" }));
        let mut text = format!("deleted {}", removed.join(", "));
        let mut v = json!({ "removed": removed });
        if !moved.is_empty() {
            text.push_str(&format!(
                "; {} session(s) moved to the root group: {}",
                moved.len(),
                moved.join(", ")
            ));
            v["moved"] = json!(moved);
        }
        return out(v, text);
    };
    if let Some(me) = ctx.optional(d)? {
        return Err(RpcError::new(format!(
            "deleting a group with its sessions is for the user; from session {}, delete-group without --with-sessions moves them to the root",
            me.id
        )));
    }
    let inside: Vec<Session> = d
        .store()
        .sessions(true)?
        .into_iter()
        .filter(|s| s.parent_id.is_empty() && (s.group == path || s.group.starts_with(&format!("{path}/"))))
        .collect();
    let want: HashSet<String> = confirmed
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let have: HashSet<String> = inside.iter().map(|s| s.id.clone()).collect();
    if want != have {
        return Err(RpcError::new(format!(
            "sessions in {path} changed since confirmation; review them and try again"
        )));
    }
    let mut notices = Vec::new();
    for s in &inside {
        let n = ops::delete_session(d, s)?;
        if !n.is_empty() {
            notices.push(n);
        }
    }
    let (removed, _) = d.store().delete_group(&path)?;
    let deleted: Vec<String> = inside.iter().map(|s| s.id.clone()).collect();
    let mut text = format!(
        "deleted {} and the {} session(s) in them",
        removed.join(", "),
        deleted.len()
    );
    let mut v = json!({ "removed": removed, "deleted": deleted });
    if !notices.is_empty() {
        let n = notices.join("\n");
        text.push('\n');
        text.push_str(&n);
        v["notice"] = json!(n);
    }
    out(v, text)
}

fn rename_group(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: GroupArgs = args(p)?;
    let path = trim_group(&a.path);
    let name = a.name.trim();
    if name.is_empty() {
        return Err(RpcError::new("group name cannot be empty"));
    }
    if name.contains('/') {
        return Err(RpcError::new(
            "group name cannot contain /; it names the group where it stands",
        ));
    }
    let st = d.store();
    if st.group(&path)?.is_none() {
        return Err(RpcError::new(format!(
            "group {} does not exist; call {} for the existing ones",
            go_quote(&path),
            ctx.t("list_groups")
        )));
    }
    let to = match path.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{name}"),
        None => name.to_string(),
    };
    if to != path && st.group(&to)?.is_some() {
        return Err(RpcError::new(format!("group {} already exists", go_quote(&to))));
    }
    st.rename_group(&path, &to)?;
    let g = st
        .group(&to)?
        .ok_or_else(|| RpcError::new("group vanished during rename"))?;
    let v = group_json(&st, &g)?;
    drop(st);
    d.emit(json!({ "event": "sessions" }));
    out(v, format!("renamed group {path} to {to}"))
}

// ---- terminals ----

fn terminal_json(d: &Daemon, t: &Session) -> RpcResult<Value> {
    let parent_name = if t.parent_id.is_empty() {
        String::new()
    } else {
        d.store().session(&t.parent_id)?.map(|p| p.name).unwrap_or_default()
    };
    let v = view(d, t, false);
    let mut out = json!({
        "id": t.id, "name": t.name, "group": t.group, "directory": v["directory"], "status": t.status,
        "running": v["running"], "parent_id": t.parent_id, "parent_name": parent_name,
    });
    if t.archived {
        out["archived"] = json!(true);
    }
    Ok(out)
}

fn format_terminal(v: &Value) -> String {
    let g = v["group"].as_str().filter(|g| !g.is_empty()).unwrap_or("root");
    format!(
        "{} (id {}) in {g} at {}",
        v["name"].as_str().unwrap_or(""),
        v["id"].as_str().unwrap_or(""),
        v["directory"].as_str().unwrap_or("")
    )
}

fn terminal_list(d: &Daemon, ctx: &Ctx) -> RpcResult {
    ctx.require(d)?;
    let rows: Vec<Session> = d
        .store()
        .sessions(false)?
        .into_iter()
        .filter(Session::is_terminal)
        .collect();
    let list: Vec<Value> = rows.iter().map(|t| terminal_json(d, t)).collect::<RpcResult<_>>()?;
    let text = if list.is_empty() {
        "no managed terminals".to_string()
    } else {
        list.iter()
            .map(|v| {
                format!(
                    "- {}; status={}; running={}",
                    format_terminal(v),
                    v["status"].as_str().unwrap_or(""),
                    v["running"]
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    out(Value::Array(list), text)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TerminalArgs {
    terminal_id: String,
    name: String,
    group: Option<String>,
    directory: String,
    nest: Option<bool>,
    command: String,
    keys: Option<Vec<String>>,
    styled: bool,
}

fn terminal_create(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: TerminalArgs = args(p)?;
    let caller = ctx.optional(d)?;
    let nest = a.nest.unwrap_or(caller.is_some());
    if nest && caller.is_none() {
        return Err(RpcError::new(
            "there is no calling session to nest the terminal under; leave nest unset or false",
        ));
    }
    if a.name.chars().any(char::is_control) {
        return Err(RpcError::new("a terminal name cannot contain control characters"));
    }
    let parent = match (&caller, nest) {
        (Some(c), true) if c.is_terminal() => d.store().session(&c.parent_id)?,
        (Some(c), true) => Some(c.clone()),
        _ => None,
    };
    let group = match (&a.group, &parent, &caller) {
        (Some(g), Some(par), _) => {
            let g = trim_group(g);
            if g != par.group {
                return Err(RpcError::new("set nest false to place in another group"));
            }
            g
        }
        (Some(g), None, _) => trim_group(g),
        (None, Some(par), _) => par.group.clone(),
        (None, None, Some(c)) => c.group.clone(),
        (None, None, None) => String::new(),
    };
    let st = d.store();
    check_group(&st, ctx, &group)?;
    let dir = if !a.directory.is_empty() {
        expand_dir(&a.directory, ctx.cwd.as_deref())?
    } else {
        let gp = if a.group.is_some() {
            inherit(&st, &group, |g| g.path.clone())?
        } else {
            String::new()
        };
        if !gp.is_empty() {
            PathBuf::from(gp)
        } else {
            let pane = caller
                .as_ref()
                .and_then(|c| d.panes().get(&c.id).map(|p| p.path.clone()));
            PathBuf::from(
                pane.filter(|p| !p.is_empty())
                    .or_else(|| ctx.cwd.clone())
                    .unwrap_or_else(|| ".".into()),
            )
        }
    };
    if !dir.is_dir() {
        return Err(RpcError::new(format!(
            "no usable directory for terminal: {} is not a directory",
            dir.display()
        )));
    }
    let env_name = {
        let g = inherit(&st, &group, |g| g.environment.clone())?;
        if g.is_empty() {
            caller.as_ref().map(|c| c.environment.clone()).unwrap_or_default()
        } else {
            g
        }
    };
    let profile = check_env(&st, &env_name)?;
    drop(st);
    let id = new_id(d)?;
    let name = if !a.name.trim().is_empty() {
        a.name.trim().to_string()
    } else {
        shell_name(d, parent.as_ref())?
    };
    let row = Session {
        id: id.clone(),
        name,
        tool: launch::TERMINAL.name.into(),
        cwd: dir.to_string_lossy().into_owned(),
        group,
        status: "idle".into(),
        created_at: now_ns(),
        parent_id: parent.as_ref().map(|p| p.id.clone()).unwrap_or_default(),
        tmux_socket: d.socket_name().into(),
        environment: env_name,
        kind: nanduti_core::store::KIND_TERMINAL.into(),
        opened_without_session: caller.is_none(),
        created_by: caller.as_ref().map(creator_id).unwrap_or_default().to_string(),
        ..Default::default()
    };
    d.store().insert_session(&row)?;
    let plan = Plan {
        fork_from: String::new(),
        id: id.clone(),
        tool: launch::TERMINAL,
        prompt: String::new(),
        conversation: String::new(),
        resume: false,
        model: String::new(),
        effort: String::new(),
        launch: now_ns(),
    };
    if let Err(e) = start_pane(d, &row, &plan, &profile, false) {
        let _ = d.store().delete_session(&id);
        return Err(e);
    }
    let _ = d.refresh_panes();
    d.emit(json!({ "event": "sessions" }));
    let v = terminal_json(d, &row)?;
    let text = format!("created {}", format_terminal(&v));
    out(v, text)
}

fn shell_name(d: &Daemon, parent: Option<&Session>) -> RpcResult<String> {
    let Some(p) = parent else {
        return Ok(format!("terminal-{}", rand_hex(4)));
    };
    let taken: HashSet<String> = d.store().sessions(true)?.into_iter().map(|s| s.name).collect();
    let base = format!("terminal-{}", p.name);
    if !taken.contains(&base) {
        return Ok(base);
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|n| !taken.contains(n))
        .ok_or_else(|| RpcError::new("no free name"))
}

fn creator_id(caller: &Session) -> &str {
    if caller.is_terminal() && !caller.parent_id.is_empty() {
        &caller.parent_id
    } else {
        &caller.id
    }
}

fn may_drive(caller: &Session, t: &Session) -> bool {
    let owner = if caller.is_terminal() {
        &caller.parent_id
    } else {
        &caller.id
    };
    t.id == caller.id
        || (!owner.is_empty() && t.parent_id == *owner)
        || (!t.created_by.is_empty() && t.created_by == creator_id(caller))
}

/// The terminal a caller may use; `drive` is send or close.
fn terminal_for(d: &Daemon, ctx: &Ctx, id: &str, drive: bool) -> RpcResult<Session> {
    let id = id.trim();
    if id.is_empty() {
        return Err(RpcError::new(format!(
            "terminal_id is empty; call {} to get one",
            ctx.t("list_terminals")
        )));
    }
    let t = d.store().session(id)?.ok_or_else(|| {
        RpcError::new(format!(
            "terminal {id} does not exist; call {} for current ids",
            ctx.t("list_terminals")
        ))
    })?;
    if !t.is_terminal() {
        return Err(RpcError::new(format!("session {id} is an agent, not a terminal")));
    }
    if t.archived {
        return Err(RpcError::new(format!(
            "terminal {id} is archived; restore it in Agent Manager first"
        )));
    }
    match ctx.optional(d)? {
        Some(c) => {
            if drive && !may_drive(&c, &t) {
                if t.parent_id.is_empty() {
                    return Err(RpcError::new(format!("terminal {id} is not nested under this session")));
                }
                return Err(RpcError::new(format!(
                    "terminal {id} belongs to session {}; only it can drive it",
                    t.parent_id
                )));
            }
        }
        None => {
            if !(t.opened_without_session && t.parent_id.is_empty()) {
                return Err(RpcError::new(format!(
                    "terminal {id} was opened in Agent Manager, not by a caller with no session; only Agent Manager and its sessions can drive it"
                )));
            }
        }
    }
    Ok(t)
}

fn terminal_send(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: TerminalArgs = args(p)?;
    let has_keys = a.keys.as_ref().is_some_and(|k| !k.is_empty());
    if a.command.is_empty() == !has_keys {
        return Err(RpcError::new("provide exactly one of command or keys"));
    }
    let t = terminal_for(d, ctx, &a.terminal_id, true)?;
    if !d.running(&t.id) {
        return Err(RpcError::new(format!(
            "terminal {} is not running; revive it in Agent Manager first",
            t.id
        )));
    }
    let sent = if has_keys {
        let keys = a.keys.unwrap_or_default();
        if keys.iter().any(String::is_empty) {
            return Err(RpcError::new("keys cannot contain an empty value"));
        }
        let target = Daemon::target(&t.id);
        let mut words: Vec<&str> = vec!["send-keys", "-t", &target, "--"];
        words.extend(keys.iter().map(String::as_str));
        d.tmux(&words)?;
        "keys"
    } else {
        delivery::paste_and_enter(d, &t.id, &a.command)?;
        "command"
    };
    out(
        json!({ "terminal_id": t.id, "sent": sent }),
        format!("sent {sent} to terminal {}", t.id),
    )
}

fn terminal_read(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: TerminalArgs = args(p)?;
    let t = terminal_for(d, ctx, &a.terminal_id, false)?;
    let raw = ops::screen(d, &t.id, a.styled)?.ok_or_else(|| {
        RpcError::new(format!(
            "terminal {} is not running; revive it in Agent Manager first",
            t.id
        ))
    })?;
    let text = if a.styled { raw } else { ops::strip_ansi(&raw) };
    let text = text.trim_end_matches(['\r', '\n']).to_string();
    let shown = if text.is_empty() {
        "terminal screen is empty".to_string()
    } else {
        text.clone()
    };
    out(json!({ "terminal": terminal_json(d, &t)?, "output": text }), shown)
}

fn terminal_close(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: TerminalArgs = args(p)?;
    let t = terminal_for(d, ctx, &a.terminal_id, true)?;
    ops::delete_session(d, &t)?;
    out(Value::Null, format!("closed terminal {}", t.id))
}

// ---- saved prompts ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct NamedArgs {
    name: String,
    text: String,
    pairs: Vec<String>,
    keys: Vec<String>,
    key: String,
    value: String,
}

fn prompts_list(d: &Daemon) -> RpcResult {
    let list = d.store().presets()?;
    let v: Vec<Value> = list.iter().map(|(n, t)| json!({ "name": n, "text": t })).collect();
    let text = list.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join("\n");
    out(Value::Array(v), text)
}

fn prompts_add(d: &Daemon, p: &Value) -> RpcResult {
    let a: NamedArgs = args(p)?;
    let name = a.name.trim();
    let n = name.chars().count();
    if n == 0 || n > 60 {
        return Err(RpcError::new("name needs 1 to 60 characters"));
    }
    if name.chars().any(char::is_control) {
        return Err(RpcError::new("that name cannot be saved"));
    }
    if name.contains(['[', ']']) {
        return Err(RpcError::new("name cannot contain brackets"));
    }
    if a.text.trim().is_empty() || a.text.len() > 64 * 1024 {
        return Err(RpcError::new("text is empty or too long"));
    }
    d.store().save_preset(name, &a.text)?;
    out(json!({ "name": name, "text": a.text }), format!("saved {name}"))
}

fn prompts_rm(d: &Daemon, p: &Value) -> RpcResult {
    let a: NamedArgs = args(p)?;
    if !d.store().delete_preset(&a.name)? {
        return Err(RpcError::new(format!(
            "saved prompt {} does not exist",
            go_quote(&a.name)
        )));
    }
    out(json!({ "name": a.name, "text": "" }), format!("removed {}", a.name))
}

// ---- env profiles ----

fn env_record(name: &str, vars: &BTreeMap<String, String>, with_vars: bool) -> Value {
    let mut v = json!({ "name": name, "keys": vars.keys().collect::<Vec<_>>() });
    if with_vars {
        v["vars"] = json!(vars);
    }
    v
}

fn env_list(d: &Daemon) -> RpcResult {
    let list = d.store().env_profiles()?;
    let v: Vec<Value> = list.iter().map(|(n, vars)| env_record(n, vars, false)).collect();
    let text = list
        .iter()
        .map(|(n, vars)| {
            format!("{n}  {}", vars.keys().cloned().collect::<Vec<_>>().join(" "))
                .trim()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    out(Value::Array(v), text)
}

/// The effort levels a tool takes on launch.
pub(crate) fn efforts(tool: &str) -> &'static [&'static str] {
    match tool {
        "claude" | "codex" => &["low", "medium", "high"],
        "pi" => &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
        "agy" => &["none", "low", "medium", "high", "xhigh", "max"],
        _ => &[],
    }
}

fn switch_options(d: &Daemon) -> RpcResult {
    let profiles: Vec<String> = d.store().env_profiles()?.into_iter().map(|(name, _)| name).collect();
    let tools: Vec<Value> = ops::AGENT_TOOLS
        .iter()
        .filter_map(|name| {
            let tool = nanduti_core::launch::tool(name)?;
            Some(json!({
                "name": name,
                "model": *name != "opencode",
                "effort": efforts(name),
                "yolo": !nanduti_core::launch::yolo_flag(&tool).is_empty(),
            }))
        })
        .collect();
    let value = json!({ "tools": tools, "profiles": profiles });
    out(value, "")
}

fn env_missing(name: &str) -> RpcError {
    RpcError::new(format!("environment {} does not exist", go_quote(name)))
}

fn env_show(d: &Daemon, p: &Value) -> RpcResult {
    let a: NamedArgs = args(p)?;
    let vars = d.store().env_profile(&a.name)?.ok_or_else(|| env_missing(&a.name))?;
    let text = vars
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");
    out(env_record(&a.name, &vars, true), text)
}

fn env_set(d: &Daemon, p: &Value) -> RpcResult {
    let a: NamedArgs = args(p)?;
    let mut set = BTreeMap::new();
    for pair in &a.pairs {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| RpcError::new(format!("{} is not KEY=VALUE", go_quote(pair))))?;
        set.insert(k.to_string(), v.to_string());
    }
    let n = a.name.chars().count();
    if a.name.chars().any(char::is_control) {
        return Err(RpcError::new("that name cannot be saved"));
    }
    if n == 0 || n > 60 || a.name.trim() != a.name {
        return Err(RpcError::new(
            "name needs 1 to 60 characters, without leading or trailing space",
        ));
    }
    for (k, v) in &set {
        if k.is_empty() {
            return Err(RpcError::new("variable name is empty"));
        }
        if k.to_ascii_uppercase().starts_with("AGENT_MANAGER_") {
            return Err(RpcError::new(format!("variable {k} is set by agent-manager itself")));
        }
        if !launch::valid_env_key(k) {
            return Err(RpcError::new(format!(
                "variable name {} takes letters, digits and _, and cannot start with a digit",
                go_quote(k)
            )));
        }
        if v.contains('\0') {
            return Err(RpcError::new(format!("value of {k} holds a NUL byte")));
        }
    }
    let st = d.store();
    let mut vars = st.env_profile(&a.name)?.unwrap_or_default();
    vars.extend(set.clone());
    st.put_env_profile(&a.name, &vars)?;
    let keys: Vec<&String> = set.keys().collect();
    let text = format!(
        "set {} on {}",
        keys.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(" "),
        a.name
    );
    out(env_record(&a.name, &vars, false), text)
}

fn env_unset(d: &Daemon, p: &Value) -> RpcResult {
    let a: NamedArgs = args(p)?;
    let st = d.store();
    let mut vars = st.env_profile(&a.name)?.ok_or_else(|| env_missing(&a.name))?;
    for k in &a.keys {
        vars.remove(k);
    }
    st.put_env_profile(&a.name, &vars)?;
    out(
        env_record(&a.name, &vars, false),
        format!("unset {} on {}", a.keys.join(" "), a.name),
    )
}

fn env_rm(d: &Daemon, p: &Value) -> RpcResult {
    let a: NamedArgs = args(p)?;
    if !d.store().delete_env_profile(&a.name)? {
        return Err(env_missing(&a.name));
    }
    out(json!({ "name": a.name, "keys": [] }), format!("removed {}", a.name))
}

// ---- settings ----

pub struct Spec {
    pub key: &'static str,
    pub values: &'static [&'static str],
    pub default: &'static str,
    pub row: &'static str,
    pub list: bool,
}

const THEMES: &[&str] = &[
    "classic",
    "solarized dark",
    "catppuccin mocha",
    "tokyo night",
    "gruvbox dark",
    "nord",
    "dracula",
    "rosé pine",
    "monochrome",
    "kanagawa wave",
    "onedark",
    "solarized light",
    "catppuccin latte",
    "tokyo night day",
    "gruvbox light",
    "rosé pine dawn",
    "paper",
    "kanagawa lotus",
];
const ON_OFF: &[&str] = &["on", "off"];

pub const SPECS: &[Spec] = &[
    Spec {
        key: "default_tool",
        values: AGENT_TOOLS,
        default: "",
        row: "default tool",
        list: false,
    },
    Spec {
        key: "theme",
        values: THEMES,
        default: "classic",
        row: "theme",
        list: false,
    },
    Spec {
        key: "theme_auto",
        values: ON_OFF,
        default: "off",
        row: "theme follows OS",
        list: false,
    },
    Spec {
        key: "glyph_mode",
        values: &["basic", "advanced", "nerd"],
        default: "advanced",
        row: "symbols",
        list: false,
    },
    Spec {
        key: "agent_icons",
        values: ON_OFF,
        default: "off",
        row: "agent icons",
        list: false,
    },
    Spec {
        key: "background",
        values: &["theme", "terminal"],
        default: "theme",
        row: "background",
        list: false,
    },
    Spec {
        key: "list_density",
        values: &["compact", "comfortable"],
        default: "compact",
        row: "list density",
        list: false,
    },
    Spec {
        key: "layout",
        values: &["split", "full"],
        default: "split",
        row: "sessions layout",
        list: false,
    },
    Spec {
        key: "hide_header",
        values: ON_OFF,
        default: "off",
        row: "header",
        list: false,
    },
    Spec {
        key: "hide_stats",
        values: ON_OFF,
        default: "off",
        row: "computer stats",
        list: false,
    },
    Spec {
        key: "diff_layout",
        values: &["split", "unified"],
        default: "split",
        row: "review layout",
        list: false,
    },
    Spec {
        key: "review_scope",
        values: &["uncommitted", "branch", "commit", "staged"],
        default: "uncommitted",
        row: "review scope",
        list: false,
    },
    Spec {
        key: "focus_key",
        values: &["focus", "attach"],
        default: "focus",
        row: "session keys",
        list: false,
    },
    Spec {
        key: "arrow_step_keys",
        values: &["on", "attach", "off"],
        default: "on",
        row: "←→ step in/out",
        list: false,
    },
    Spec {
        key: "scroll_step",
        values: &["1", "3", "5", "10"],
        default: "3",
        row: "scroll step",
        list: false,
    },
    Spec {
        key: "mouse_mode",
        values: ON_OFF,
        default: "on",
        row: "mouse",
        list: false,
    },
    Spec {
        key: "worktree_default",
        values: ON_OFF,
        default: "off",
        row: "spawn in worktree",
        list: false,
    },
    Spec {
        key: "agent_priority",
        values: launch::PRIORITIES,
        default: "nice",
        row: "agent priority",
        list: false,
    },
    Spec {
        key: "sleep_after",
        values: &["off", "15m", "30m", "60m", "120m"],
        default: "off",
        row: "sleep idle agents",
        list: false,
    },
    Spec {
        key: "sleep_exempt",
        values: &[],
        default: "",
        row: "groups that never sleep",
        list: false,
    },
    Spec {
        key: "worktree_fetch",
        values: ON_OFF,
        default: "on",
        row: "fetch on spawn",
        list: false,
    },
    Spec {
        key: "coordination",
        values: &["on-request", "proactive"],
        default: "on-request",
        row: "coordination",
        list: false,
    },
    Spec {
        key: "notifications",
        values: ON_OFF,
        default: "on",
        row: "notifications",
        list: false,
    },
    Spec {
        key: "notify_finished",
        values: ON_OFF,
        default: "off",
        row: "notify on finish",
        list: false,
    },
    Spec {
        key: "crash_reports",
        values: ON_OFF,
        default: "off",
        row: "crash reports",
        list: false,
    },
    Spec {
        key: "notify_command",
        values: &[],
        default: "",
        row: "",
        list: false,
    },
    Spec {
        key: "editor",
        values: &[],
        default: "",
        row: "editor",
        list: false,
    },
    Spec {
        key: "hidden_tools",
        values: AGENT_TOOLS,
        default: "",
        row: "CLIs",
        list: true,
    },
];

pub fn spec(key: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.key == key)
}

pub fn check_setting(s: &Spec, value: &str) -> RpcResult<()> {
    if value.is_empty() || s.values.is_empty() {
        return Ok(());
    }
    let ok = if s.list {
        value.split(',').map(str::trim).all(|v| s.values.contains(&v))
    } else {
        s.values.contains(&value)
    };
    if ok {
        Ok(())
    } else {
        Err(RpcError::new(format!(
            "{} does not take {}; it takes {}",
            s.key,
            go_quote(value),
            s.values.join(", ")
        )))
    }
}

fn settings_list(d: &Daemon) -> RpcResult {
    let stored = d.store().settings()?;
    let mut rows = Vec::new();
    let mut table = Vec::new();
    for s in SPECS {
        let value = stored
            .get(s.key)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| s.default.to_string());
        let mut r = Map::new();
        r.insert("key".into(), json!(s.key));
        r.insert("value".into(), json!(value));
        if !s.default.is_empty() {
            r.insert("default".into(), json!(s.default));
        }
        if !s.values.is_empty() {
            r.insert("values".into(), json!(s.values));
        }
        if s.list {
            r.insert("list".into(), json!(true));
        }
        if !s.row.is_empty() {
            r.insert("row".into(), json!(s.row));
        }
        rows.push(Value::Object(r));
        let takes = if s.values.is_empty() {
            "any text".to_string()
        } else if s.list {
            format!("any of {}", s.values.join(", "))
        } else {
            format!("one of {}", s.values.join(", "))
        };
        table.push([s.key.to_string(), value, s.row.to_string(), takes]);
    }
    out(Value::Array(rows), tabwrite(&table))
}

/// Go tabwriter with padding 2: every column but the last padded.
pub fn tabwrite<const N: usize>(rows: &[[String; N]]) -> String {
    let mut width = [0usize; N];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            width[i] = width[i].max(c.chars().count());
        }
    }
    rows.iter()
        .map(|r| {
            let mut l = String::new();
            for (i, c) in r.iter().enumerate() {
                l.push_str(c);
                if i + 1 < N {
                    l.push_str(&" ".repeat(width[i] - c.chars().count() + 2));
                }
            }
            l.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn unknown_setting(key: &str) -> RpcError {
    RpcError::new(format!(
        "no setting is called {}; agent-manager settings list names them",
        go_quote(key)
    ))
}

fn settings_get(d: &Daemon, p: &Value) -> RpcResult {
    let a: NamedArgs = args(p)?;
    let s = spec(&a.key).ok_or_else(|| unknown_setting(&a.key))?;
    let v = d
        .store()
        .setting(s.key)?
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| s.default.to_string());
    out(json!({ "key": s.key, "value": v }), v)
}

fn settings_set(d: &Daemon, p: &Value) -> RpcResult {
    let a: NamedArgs = args(p)?;
    let s = spec(&a.key).ok_or_else(|| unknown_setting(&a.key))?;
    if s.key == "notify_command" && !a.value.is_empty() {
        return Err(RpcError::new(
            "notify_command is set in hooks.toml; run agent-manager hooks",
        ));
    }
    check_setting(s, &a.value)?;
    d.store().set_setting(s.key, &a.value)?;
    d.emit(json!({ "event": "settings" }));
    let text = if a.value.is_empty() {
        format!("{} cleared", s.key)
    } else {
        format!("{} set to {}", s.key, a.value)
    };
    out(json!({ "key": s.key, "value": a.value }), text)
}

// ---- export / import ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct Sections {
    settings: bool,
    presets: bool,
    groups: bool,
    connections: bool,
    terminals: bool,
    launch: bool,
    worktrees: bool,
    data: Value,
}

impl Sections {
    fn normalized(mut self) -> Sections {
        if !(self.settings
            || self.presets
            || self.groups
            || self.connections
            || self.terminals
            || self.launch
            || self.worktrees)
        {
            self.settings = true;
            self.presets = true;
            self.groups = true;
            self.connections = true;
            self.terminals = true;
            self.launch = true;
            self.worktrees = true;
        }
        self
    }
}

const KEYBINDING_KEYS: &[&str] = &["keybindings.session", "keybindings.list"];

/// Setting holding the `launch` section as JSON: tool name to its default `LaunchOptions`.
const LAUNCH_OPTIONS_KEY: &str = "launch_options";

pub fn launch_defaults(st: &Store) -> RpcResult<BTreeMap<String, LaunchOptions>> {
    match st.setting(LAUNCH_OPTIONS_KEY)?.filter(|v| !v.is_empty()) {
        None => Ok(BTreeMap::new()),
        Some(raw) => {
            serde_json::from_str(&raw).map_err(|e| RpcError::new(format!("setting {LAUNCH_OPTIONS_KEY}: {e}")))
        }
    }
}

fn check_launch_defaults(m: &BTreeMap<String, LaunchOptions>) -> RpcResult<()> {
    for (name, o) in m {
        let t = launch::tool(name).filter(|t| !t.command.is_empty()).ok_or_else(|| {
            RpcError::new(format!(
                "launch options name tool {}, which nanduti does not launch; tools are {}",
                go_quote(name),
                ops::AGENT_TOOLS.join(", ")
            ))
        })?;
        o.check(&t)
            .map_err(|e| RpcError::new(format!("launch options for {name}: {e}")))?;
    }
    Ok(())
}

/// Setting holding the `worktrees` section as JSON: main checkout path to its `WorktreeConfig`.
const WORKTREES_KEY: &str = "worktree_config";

fn expand_home(raw: &str) -> PathBuf {
    match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(format!("{}{rest}", std::env::var("HOME").unwrap_or_default()))
        }
        _ => PathBuf::from(raw),
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn stored_worktrees(st: &Store) -> RpcResult<BTreeMap<String, git::WorktreeConfig>> {
    match st.setting(WORKTREES_KEY)?.filter(|v| !v.is_empty()) {
        None => Ok(BTreeMap::new()),
        Some(raw) => serde_json::from_str(&raw).map_err(|e| RpcError::new(format!("setting {WORKTREES_KEY}: {e}"))),
    }
}

/// The configuration for the repo whose main checkout is `root`, if any.
pub fn worktree_config(st: &Store, root: &Path) -> RpcResult<Option<git::WorktreeConfig>> {
    Ok(stored_worktrees(st)?
        .into_iter()
        .find(|(k, _)| same_dir(&expand_home(k), root))
        .map(|(_, c)| c))
}

fn check_worktrees(m: &BTreeMap<String, git::WorktreeConfig>) -> RpcResult<()> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for (key, cfg) in m {
        let path = expand_home(key);
        if !path.is_absolute() {
            return Err(RpcError::new(format!(
                "worktrees key {} must be an absolute path or start with ~",
                go_quote(key)
            )));
        }
        if seen.iter().any(|p| same_dir(p, &path)) {
            return Err(RpcError::new(format!("worktrees names {} twice", go_quote(key))));
        }
        seen.push(path);
        cfg.check()
            .map_err(|e| RpcError::new(format!("worktrees {}: {e}", go_quote(key))))?;
    }
    Ok(())
}

/// Setting holding the `terminals` section as JSON.
const STARTUP_TERMINALS_KEY: &str = "startup_terminals";

/// A terminal the daemon opens when it starts or reconnects to tmux, unless
/// a live terminal with this name and group runs; `command` is typed into it.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StartupTerminal {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub directory: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
}

pub(crate) fn startup_terminals(st: &Store) -> RpcResult<Vec<StartupTerminal>> {
    match st.setting(STARTUP_TERMINALS_KEY)?.filter(|v| !v.is_empty()) {
        None => Ok(Vec::new()),
        Some(raw) => {
            serde_json::from_str(&raw).map_err(|e| RpcError::new(format!("setting {STARTUP_TERMINALS_KEY}: {e}")))
        }
    }
}

fn check_startup_terminals(list: &[StartupTerminal]) -> RpcResult<()> {
    let mut seen = HashSet::new();
    for t in list {
        if t.name.trim() != t.name || t.name.is_empty() || t.name.chars().any(char::is_control) {
            return Err(RpcError::new(format!("invalid terminal name {}", go_quote(&t.name))));
        }
        if trim_group(&t.group) != t.group || (!t.group.is_empty() && t.group.split('/').any(str::is_empty)) {
            return Err(RpcError::new(format!(
                "invalid group {} for terminal {}",
                go_quote(&t.group),
                go_quote(&t.name)
            )));
        }
        if !seen.insert((t.group.clone(), t.name.clone())) {
            return Err(RpcError::new(format!(
                "duplicate terminal {} in group {}",
                go_quote(&t.name),
                go_quote(&t.group)
            )));
        }
    }
    Ok(())
}

/// Serializes startup passes: the first start and a tmux reconnect can overlap.
static STARTUP_PASS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Open every configured startup terminal that is not running. Failures are
/// logged per terminal so one bad entry does not keep the others closed.
pub fn open_startup_terminals(d: &Daemon) {
    let _pass = lock(&STARTUP_PASS);
    let list = match startup_terminals(&d.store()) {
        Ok(l) => l,
        Err(e) => {
            crate::log(format_args!("startup terminals: {}", e.message));
            return;
        }
    };
    for t in &list {
        if let Err(e) = open_startup_terminal(d, t) {
            crate::log(format_args!("startup terminal {}: {}", t.name, e.message));
        }
    }
}

fn open_startup_terminal(d: &Daemon, t: &StartupTerminal) -> RpcResult<()> {
    let matches: Vec<Session> = d
        .store()
        .sessions(false)?
        .into_iter()
        .filter(|s| s.is_terminal() && s.name == t.name && s.group == t.group)
        .collect();
    if matches.iter().any(|s| d.running(&s.id)) {
        return Ok(());
    }
    let id = match matches.into_iter().next() {
        Some(s) => {
            reopen_terminal(d, &s)?;
            s.id
        }
        None => {
            let ctx = Ctx {
                caller: None,
                peer: None,
                cwd: None,
                vocab: ops::Vocab::Cli,
            };
            let r = terminal_create(
                d,
                &ctx,
                &json!({ "name": t.name, "group": t.group, "directory": t.directory, "nest": false }),
            )?;
            r["json"]["id"]
                .as_str()
                .ok_or_else(|| RpcError::new("terminal create returned no id"))?
                .to_string()
        }
    };
    if !t.command.is_empty() {
        delivery::paste_and_enter(d, &id, &t.command)?;
    }
    Ok(())
}

/// A fresh shell in a terminal whose pane is gone.
fn reopen_terminal(d: &Daemon, s: &Session) -> RpcResult<()> {
    let profile = check_env(&d.store(), &s.environment)?;
    let plan = Plan {
        fork_from: String::new(),
        id: s.id.clone(),
        tool: launch::TERMINAL,
        prompt: String::new(),
        conversation: String::new(),
        resume: false,
        model: String::new(),
        effort: String::new(),
        launch: now_ns(),
    };
    start_pane(d, s, &plan, &profile, false)?;
    let _ = d.refresh_panes();
    let row = d.store().require_session(&s.id)?;
    d.reconcile(&row);
    d.changed(&s.id);
    Ok(())
}

fn export(d: &Daemon, p: &Value) -> RpcResult {
    let a: Sections = args::<Sections>(p)?.normalized();
    let st = d.store();
    let mut v = Map::new();
    v.insert("version".into(), json!(1));
    if a.settings {
        let stored = st.settings()?;
        let m: Map<String, Value> = stored
            .into_iter()
            .filter(|(k, _)| spec(k).is_some() || KEYBINDING_KEYS.contains(&k.as_str()))
            .map(|(k, v)| (k, json!(v)))
            .collect();
        if !m.is_empty() {
            v.insert("settings".into(), Value::Object(m));
        }
    }
    if a.presets {
        let list: Vec<Value> = st
            .presets()?
            .into_iter()
            .map(|(n, t)| json!({ "name": n, "instructions": t }))
            .collect();
        if !list.is_empty() {
            v.insert("presets".into(), Value::Array(list));
        }
    }
    if a.groups {
        let list: Vec<Value> = st
            .groups()?
            .into_iter()
            .map(|g| json!({ "name": g.name, "path": g.path, "worktree": g.worktree, "base": g.base, "environment": g.environment, "tool": g.tool }))
            .collect();
        if !list.is_empty() {
            v.insert("groups".into(), Value::Array(list));
        }
    }
    if a.connections {
        let mut q = st
            .conn
            .prepare("SELECT name, destination, binary FROM connections ORDER BY position, name")?;
        let list: Vec<Value> = q
            .query_map([], |r| {
                Ok(json!({ "name": r.get::<_, String>(0)?, "destination": r.get::<_, String>(1)?, "binary": r.get::<_, String>(2)? }))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if !list.is_empty() {
            v.insert("connections".into(), Value::Array(list));
        }
    }
    if a.launch {
        let m = launch_defaults(&st)?;
        if !m.is_empty() {
            v.insert(
                "launch".into(),
                serde_json::to_value(m).map_err(|e| RpcError::new(e.to_string()))?,
            );
        }
    }
    if a.worktrees {
        let m = stored_worktrees(&st)?;
        if !m.is_empty() {
            v.insert(
                "worktrees".into(),
                serde_json::to_value(m).map_err(|e| RpcError::new(e.to_string()))?,
            );
        }
    }
    if a.terminals {
        let list = startup_terminals(&st)?;
        if !list.is_empty() {
            v.insert(
                "terminals".into(),
                serde_json::to_value(list).map_err(|e| RpcError::new(e.to_string()))?,
            );
        }
    }
    out(Value::Object(v), String::new())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: i64,
    #[serde(default)]
    settings: BTreeMap<String, String>,
    #[serde(default)]
    presets: Vec<PresetIn>,
    #[serde(default)]
    groups: Vec<GroupIn>,
    #[serde(default)]
    connections: Vec<ConnIn>,
    /// Replaces the stored list when present; absent keeps it.
    terminals: Option<Vec<StartupTerminal>>,
    /// Replaces every tool's defaults when present; absent keeps them.
    launch: Option<BTreeMap<String, LaunchOptions>>,
    /// Replaces every repo's worktree setup when present; absent keeps them.
    worktrees: Option<BTreeMap<String, git::WorktreeConfig>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetIn {
    name: String,
    instructions: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupIn {
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    worktree: String,
    #[serde(default)]
    base: String,
    #[serde(default)]
    environment: String,
    #[serde(default)]
    tool: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnIn {
    name: String,
    destination: String,
    #[serde(default)]
    binary: String,
}

fn import(d: &Arc<Daemon>, p: &Value) -> RpcResult {
    let a: Sections = args::<Sections>(p)?;
    // Commands run on import only when the caller named the section.
    let open_now = a.terminals;
    let a = a.normalized();
    let mut c: Config =
        serde_json::from_value(a.data.clone()).map_err(|e| RpcError::new(format!("read configuration: {e}")))?;
    if c.version != 1 {
        return Err(RpcError::new(format!(
            "unsupported configuration version {}",
            c.version
        )));
    }
    if !a.settings {
        c.settings.clear();
    }
    if !a.presets {
        c.presets.clear();
    }
    if !a.groups {
        c.groups.clear();
    }
    if !a.connections {
        c.connections.clear();
    }
    if !a.terminals {
        c.terminals = None;
    }
    if let Some(list) = &c.terminals {
        check_startup_terminals(list)?;
    }
    if !a.launch {
        c.launch = None;
    }
    if let Some(m) = &c.launch {
        check_launch_defaults(m)?;
    }
    if !a.worktrees {
        c.worktrees = None;
    }
    if let Some(m) = &c.worktrees {
        check_worktrees(m)?;
    }
    for (k, v) in &c.settings {
        if KEYBINDING_KEYS.contains(&k.as_str()) {
            serde_json::from_str::<BTreeMap<String, Vec<String>>>(v).map_err(|e| RpcError::new(format!("{k}: {e}")))?;
            continue;
        }
        let s = spec(k).ok_or_else(|| RpcError::new(format!("unknown configuration setting {}", go_quote(k))))?;
        check_setting(s, v)?;
    }
    let mut seen = HashSet::new();
    for pr in &c.presets {
        if pr.name.trim() != pr.name {
            return Err(RpcError::new(format!(
                "preset name {} has surrounding whitespace",
                go_quote(&pr.name)
            )));
        }
        if !seen.insert(pr.name.clone()) {
            return Err(RpcError::new(format!("duplicate preset {}", go_quote(&pr.name))));
        }
    }
    let mut seen = HashSet::new();
    for g in &c.groups {
        if trim_group(&g.name) != g.name || g.name.is_empty() || g.name.split('/').any(str::is_empty) {
            return Err(RpcError::new(format!("invalid group name {}", go_quote(&g.name))));
        }
        if !["", "on", "off"].contains(&g.worktree.as_str()) {
            return Err(RpcError::new(format!(
                "invalid worktree choice for group {}",
                go_quote(&g.name)
            )));
        }
        if !g.tool.is_empty() && !AGENT_TOOLS.contains(&g.tool.as_str()) {
            return Err(RpcError::new(format!(
                "invalid tool {} for group {}; tools are {}",
                go_quote(&g.tool),
                go_quote(&g.name),
                AGENT_TOOLS.join(", ")
            )));
        }
        if !seen.insert(g.name.clone()) {
            return Err(RpcError::new(format!("duplicate group {}", go_quote(&g.name))));
        }
    }
    let st = d.store();
    for t in c.terminals.iter().flatten() {
        if t.group.is_empty() || seen.contains(&t.group) {
            continue;
        }
        match st.group(&t.group)? {
            Some(g) if !g.archived => {}
            _ => {
                return Err(RpcError::new(format!(
                    "terminal {} needs group {}, which is neither stored nor imported",
                    go_quote(&t.name),
                    go_quote(&t.group)
                )));
            }
        }
    }
    let tx = st.conn.unchecked_transaction()?;
    for (k, v) in &c.settings {
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![k, v],
        )?;
    }
    for pr in &c.presets {
        tx.execute(
            "INSERT INTO session_presets (name, instructions) VALUES (?1, ?2) ON CONFLICT(name) DO UPDATE SET instructions = excluded.instructions",
            params![pr.name, pr.instructions],
        )?;
    }
    for (i, g) in c.groups.iter().enumerate() {
        tx.execute(
            "INSERT INTO groups (name, sort_order, path, worktree, base, environment, tool) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(name) DO UPDATE SET sort_order = excluded.sort_order, path = excluded.path, worktree = excluded.worktree, \
             base = excluded.base, environment = excluded.environment, tool = excluded.tool",
            params![
                g.name,
                i64::try_from(i).unwrap_or(0),
                g.path,
                g.worktree,
                g.base,
                g.environment,
                g.tool
            ],
        )?;
    }
    for (i, cn) in c.connections.iter().enumerate() {
        tx.execute(
            "INSERT INTO connections (name, destination, position, created_at, binary) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(name) DO UPDATE SET destination = excluded.destination, position = excluded.position, binary = excluded.binary",
            params![cn.name, cn.destination, i64::try_from(i).unwrap_or(0), now_ns(), cn.binary],
        )?;
    }
    if let Some(list) = &c.terminals {
        let raw = serde_json::to_string(list).map_err(|e| RpcError::new(e.to_string()))?;
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![STARTUP_TERMINALS_KEY, raw],
        )?;
    }
    if let Some(m) = &c.launch {
        let raw = serde_json::to_string(m).map_err(|e| RpcError::new(e.to_string()))?;
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![LAUNCH_OPTIONS_KEY, raw],
        )?;
    }
    if let Some(m) = &c.worktrees {
        let raw = serde_json::to_string(m).map_err(|e| RpcError::new(e.to_string()))?;
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![WORKTREES_KEY, raw],
        )?;
    }
    tx.commit()?;
    drop(st);
    d.emit(json!({ "event": "sessions" }));
    let mut text = format!(
        "Imported {} settings, {} presets, {} groups and {} SSH connections. Matching keys and names were updated. Other entries were kept.\n\
         Configuration includes settings, keybindings, the editor, presets, groups and SSH connections. It excludes sessions, tasks, inbox messages, reviews, worktrees, agent history, environment profiles and SSH keys.\n\
         Restart running managers to load the imported configuration. Review paths and commands before using them on this machine.",
        c.settings.len(),
        c.presets.len(),
        c.groups.len(),
        c.connections.len()
    );
    if let Some(m) = &c.launch {
        let tools: Vec<&str> = m.keys().map(String::as_str).collect();
        text.push_str(&format!(
            "\nLaunch options set for {}; new launches and revives use them.",
            if tools.is_empty() {
                "no tool".to_string()
            } else {
                tools.join(", ")
            }
        ));
    }
    if let Some(m) = &c.worktrees {
        text.push_str(&format!(
            "\nWorktree setup set for {} repo(s); new worktrees copy, set up and tear down by it. Review its commands with export --worktrees.",
            m.len()
        ));
    }
    if let Some(list) = &c.terminals {
        if open_now {
            text.push_str(&format!(
                "\nStartup terminals set to {}; any not running opens now and whenever the daemon starts.",
                list.len()
            ));
            crate::spawn_startup_terminals(d);
        } else {
            text.push_str(&format!(
                "\nStartup terminals set to {}; they open when the daemon next starts. Review their commands with export --terminals.",
                list.len()
            ));
        }
    }
    out(Value::Null, text)
}

// ---- tasks ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct TaskArgs {
    action: String,
    task_id: String,
    title: String,
    body: String,
    depends_on: Option<Vec<String>>,
}

fn task_view(t: &Task, all: &[Task], names: &BTreeMap<String, String>, me: &str) -> Value {
    let blocked_by: Vec<String> = t
        .depends_on
        .iter()
        .filter(|dep| all.iter().find(|x| &x.id == *dep).is_none_or(|x| x.state != "done"))
        .cloned()
        .collect();
    let mut v = json!({
        "id": t.id, "title": t.title, "state": t.state, "owner_session_id": t.owner_session_id,
        "created_at": ops::rfc3339(t.created_at), "updated_at": ops::rfc3339(t.updated_at),
        "blocked": t.state == "pending" && !blocked_by.is_empty(), "mine": !me.is_empty() && t.owner_session_id == me,
    });
    if !t.body.is_empty() {
        v["body"] = json!(t.body);
    }
    if let Some(n) = names.get(&t.owner_session_id) {
        v["owner_name"] = json!(n);
    }
    if !t.depends_on.is_empty() {
        v["depends_on"] = json!(t.depends_on);
    }
    if !blocked_by.is_empty() {
        v["blocked_by"] = json!(blocked_by);
    }
    v
}

fn format_task(v: &Value) -> String {
    let mut s = format!(
        "{} ({}) [{}]",
        v["title"].as_str().unwrap_or(""),
        v["id"].as_str().unwrap_or(""),
        v["state"].as_str().unwrap_or("")
    );
    if let Some(n) = v.get("owner_name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
        s.push_str(&format!(" held by {n}"));
    }
    if v["blocked"].as_bool().unwrap_or(false) {
        let ids: Vec<&str> = v["blocked_by"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        s.push_str(&format!(" blocked on {}", ids.join(", ")));
    }
    s
}

fn task(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: TaskArgs = args(p)?;
    let me = ctx.require(d)?;
    let refs = std::iter::once(a.task_id.as_str()).chain(a.depends_on.iter().flatten().map(String::as_str));
    if refs.into_iter().any(|r| r.contains("::")) {
        return Err(RpcError::new("task works on this host's sessions only"));
    }
    let names: BTreeMap<String, String> = d.store().sessions(true)?.into_iter().map(|s| (s.id, s.name)).collect();
    let missing = |id: &str| {
        RpcError::new(format!(
            "task {id} does not exist; call task with action \"list\" for current ids"
        ))
    };
    let now = now_ns();
    match a.action.as_str() {
        "list" => {
            let all = d.store().tasks()?;
            let list: Vec<Value> = all.iter().map(|t| task_view(t, &all, &names, &me.id)).collect();
            let text = if list.is_empty() {
                "no tasks on the shared list".to_string()
            } else {
                list.iter()
                    .map(|v| format!("- {}", format_task(v)))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            out(json!({ "tasks": list }), text)
        }
        "create" => {
            let title = a.title.trim();
            if title.is_empty() {
                return Err(RpcError::new("title is empty"));
            }
            let st = d.store();
            let all = st.tasks()?;
            let deps = a.depends_on.unwrap_or_default();
            for dep in &deps {
                if !all.iter().any(|t| &t.id == dep) {
                    return Err(RpcError::new(format!(
                        "dependency {dep} does not exist; create it first, or call task with action \"list\" for current ids"
                    )));
                }
            }
            let t = Task {
                id: rand_hex(8),
                title: title.to_string(),
                body: a.body.trim().to_string(),
                state: "pending".into(),
                created_at: now,
                updated_at: now,
                depends_on: deps,
                ..Default::default()
            };
            st.put_task(&t)?;
            let all = st.tasks()?;
            let v = task_view(&t, &all, &names, &me.id);
            let text = format!("created {}", format_task(&v));
            out(json!({ "task": v }), text)
        }
        "claim" => {
            let st = d.store();
            let all = st.tasks()?;
            let ready = |t: &Task| {
                t.state == "pending"
                    && t.depends_on
                        .iter()
                        .all(|dep| all.iter().any(|x| &x.id == dep && x.state == "done"))
            };
            let id = if a.task_id.is_empty() {
                let mut pending: Vec<&Task> = all.iter().filter(|t| ready(t)).collect();
                pending.sort_by(|x, y| (x.created_at, &x.id).cmp(&(y.created_at, &y.id)));
                pending.first().map(|t| t.id.clone()).ok_or_else(|| {
                    RpcError::new("no task is ready to claim; every pending task is blocked, or the list is empty")
                })?
            } else {
                let t = all
                    .iter()
                    .find(|t| t.id == a.task_id)
                    .ok_or_else(|| missing(&a.task_id))?;
                if t.state == "in_progress" {
                    let holder = names
                        .get(&t.owner_session_id)
                        .cloned()
                        .unwrap_or_else(|| t.owner_session_id.clone());
                    return Err(RpcError::new(format!("task {} is already claimed by {holder}", t.id)));
                }
                if t.state == "done" {
                    return Err(RpcError::new(format!("task {} is already done", t.id)));
                }
                if !ready(t) {
                    let v = task_view(t, &all, &names, &me.id);
                    let b: Vec<&str> = v["blocked_by"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect();
                    return Err(RpcError::new(format!("task {} is blocked on {}", t.id, b.join(", "))));
                }
                t.id.clone()
            };
            if !st.claim_task(&id, &me.id, now)? {
                return Err(RpcError::new(format!("task {id} could not be claimed")));
            }
            let all = st.tasks()?;
            let t = all.iter().find(|t| t.id == id).ok_or_else(|| missing(&id))?;
            let v = task_view(t, &all, &names, &me.id);
            let text = format!("claimed {}", format_task(&v));
            out(json!({ "task": v }), text)
        }
        "finish" | "release" => {
            if a.task_id.is_empty() {
                return Err(RpcError::new(
                    "task_id is empty; call task with action \"list\" to get one",
                ));
            }
            let st = d.store();
            let all = st.tasks()?;
            let t = all
                .iter()
                .find(|t| t.id == a.task_id)
                .ok_or_else(|| missing(&a.task_id))?;
            if t.state != "in_progress" {
                return Err(RpcError::new(format!("task {} is {}, not in progress", t.id, t.state)));
            }
            if t.owner_session_id != me.id {
                let holder = names
                    .get(&t.owner_session_id)
                    .cloned()
                    .unwrap_or_else(|| t.owner_session_id.clone());
                return Err(RpcError::new(format!(
                    "task {} is not yours to settle; {holder} holds it",
                    t.id
                )));
            }
            let mut nt = t.clone();
            if a.action == "finish" {
                nt.state = "done".into();
            } else {
                nt.state = "pending".into();
                nt.owner_session_id.clear();
            }
            nt.updated_at = now;
            st.put_task(&nt)?;
            let all = st.tasks()?;
            let v = task_view(&nt, &all, &names, &me.id);
            let verb = if a.action == "finish" { "finished" } else { "released" };
            let text = format!("{verb} {}", format_task(&v));
            out(json!({ "task": v }), text)
        }
        "delete" => {
            let st = d.store();
            let tx = st.conn.unchecked_transaction()?;
            let n = tx.execute("DELETE FROM tasks WHERE id = ?1", [&a.task_id])?;
            if n == 0 {
                return Err(missing(&a.task_id));
            }
            tx.execute(
                "DELETE FROM task_deps WHERE task_id = ?1 OR depends_on_id = ?1",
                [&a.task_id],
            )?;
            tx.commit()?;
            out(json!({}), format!("deleted task {}", a.task_id))
        }
        other => Err(RpcError::new(format!(
            "unknown action {} (list, create, claim, finish, release, delete)",
            go_quote(other)
        ))),
    }
}

// ---- reservations ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReserveArgs {
    paths: Option<Vec<String>>,
    mode: String,
    note: String,
    ttl_minutes: i64,
}

fn absolute_pattern(cwd: &str, p: &str) -> String {
    if p.starts_with('/') {
        p.to_string()
    } else {
        Path::new(cwd).join(p).to_string_lossy().into_owned()
    }
}

/// The pattern with its existing on-disk prefix escaped for GLOB.
fn glob_of(pattern: &str) -> String {
    let path = Path::new(pattern);
    let mut prefix = PathBuf::new();
    for c in path.components() {
        let next = prefix.join(c);
        if next.exists() {
            prefix = next;
        } else {
            break;
        }
    }
    let pre = prefix.to_string_lossy();
    let rest = pattern.strip_prefix(pre.as_ref()).unwrap_or(pattern);
    let escaped: String = pre
        .chars()
        .map(|c| match c {
            '[' => "[[]".to_string(),
            '*' => "[*]".to_string(),
            '?' => "[?]".to_string(),
            c => c.to_string(),
        })
        .collect();
    format!("{escaped}{rest}")
}

fn reservation_view(r: &Reservation, names: &BTreeMap<String, String>, me: &str, now: i64) -> Value {
    let left = std::time::Duration::from_nanos(u64::try_from((r.expires_at - now).max(0)).unwrap_or(0));
    let mins = std::time::Duration::from_secs((left.as_secs() + 30) / 60 * 60);
    let mut v = json!({
        "id": r.id, "session_id": r.session_id, "holder": names.get(&r.session_id).cloned().unwrap_or_default(),
        "pattern": r.pattern, "mode": r.mode, "expires_at": ops::rfc3339(r.expires_at),
        "expires_in": go_duration(mins), "mine": r.session_id == me,
    });
    if !r.note.is_empty() {
        v["note"] = json!(r.note);
    }
    v
}

fn format_reservation(v: &Value) -> String {
    let mut s = format!(
        "{} ({}) held by {} for {}",
        v["pattern"].as_str().unwrap_or(""),
        v["mode"].as_str().unwrap_or(""),
        v["holder"].as_str().unwrap_or(""),
        v["expires_in"].as_str().unwrap_or("")
    );
    if let Some(n) = v.get("note").and_then(Value::as_str) {
        s.push_str(&format!(": {n}"));
    }
    if v["mine"].as_bool().unwrap_or(false) {
        s.push_str("; yours");
    }
    s
}

fn reserve(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: ReserveArgs = args(p)?;
    let me = ctx.require(d)?;
    let mode = match a.mode.as_str() {
        "" | "exclusive" => "exclusive",
        "shared" => "shared",
        m => {
            return Err(RpcError::new(format!(
                "unknown mode {}; use exclusive or shared",
                go_quote(m)
            )));
        }
    };
    let paths: Vec<String> = a
        .paths
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if paths.is_empty() {
        return Err(RpcError::new(
            "no paths given; pass the files or globs you are about to edit",
        ));
    }
    let ttl = if a.ttl_minutes == 0 { 30 } else { a.ttl_minutes };
    if !(0..=240).contains(&ttl) {
        return Err(RpcError::new(format!(
            "ttl {} is outside 0 to 4h0m0s; reserve again when the lease lapses",
            go_duration(std::time::Duration::from_secs(ttl.unsigned_abs() * 60))
        )));
    }
    let cwd = d
        .panes()
        .get(&me.id)
        .map(|p| p.path.clone())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| me.cwd.clone());
    let now = now_ns();
    let expires = now + ttl * 60 * 1_000_000_000;
    let names: BTreeMap<String, String> = d.store().sessions(true)?.into_iter().map(|s| (s.id, s.name)).collect();
    let st = d.store();
    let tx = st.conn.unchecked_transaction()?;
    let mut reserved = Vec::new();
    let mut conflicts: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    for raw in &paths {
        let pattern = absolute_pattern(&cwd, raw);
        let glob = glob_of(&pattern);
        let mut q = tx.prepare(
            "SELECT id, session_id, pattern, mode, note, acquired_at, expires_at FROM file_reservations \
             WHERE session_id != ?1 AND expires_at > ?2 AND (mode = 'exclusive' OR ?3 = 'exclusive') \
             AND (pattern = ?4 OR pattern GLOB ?5 OR ?4 GLOB COALESCE(NULLIF(glob, ''), pattern))",
        )?;
        let rows: Vec<Reservation> = q
            .query_map(params![me.id, now, mode, pattern, glob], |r| {
                Ok(Reservation {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    pattern: r.get(2)?,
                    mode: r.get(3)?,
                    note: r.get(4)?,
                    acquired_at: r.get(5)?,
                    expires_at: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        for r in rows {
            if seen.insert(r.id.clone()) {
                conflicts.push(reservation_view(&r, &names, &me.id, now));
            }
        }
        let id: String = tx
            .query_row(
                "SELECT id FROM file_reservations WHERE session_id = ?1 AND pattern = ?2",
                params![me.id, pattern],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| rand_hex(8));
        tx.execute(
            "INSERT INTO file_reservations (id, session_id, pattern, mode, note, acquired_at, expires_at, glob) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT(session_id, pattern) DO UPDATE SET \
             glob = excluded.glob, mode = excluded.mode, note = excluded.note, expires_at = excluded.expires_at",
            params![id, me.id, pattern, mode, a.note, now, expires, glob],
        )?;
        let r = Reservation {
            id,
            session_id: me.id.clone(),
            pattern,
            mode: mode.into(),
            note: a.note.clone(),
            acquired_at: now,
            expires_at: expires,
        };
        reserved.push(reservation_view(&r, &names, &me.id, now));
    }
    tx.commit()?;
    let mut text: Vec<String> = reserved
        .iter()
        .map(|r| format!("reserved {}", r["pattern"].as_str().unwrap_or("")))
        .collect();
    let mut v = json!({ "reserved": reserved });
    if !conflicts.is_empty() {
        text.push("conflicts with leases already held; message the holder before editing:".into());
        text.extend(conflicts.iter().map(|c| format!("- {}", format_reservation(c))));
        v["conflicts"] = json!(conflicts);
    }
    out(v, text.join("\n"))
}

fn release(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: ReserveArgs = args(p)?;
    let me = ctx.require(d)?;
    let cwd = d
        .panes()
        .get(&me.id)
        .map(|p| p.path.clone())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| me.cwd.clone());
    let n = match a.paths {
        None => d.store().release(&me.id, None)?,
        Some(list) if list.is_empty() => d.store().release(&me.id, None)?,
        Some(list) => {
            let usable: Vec<String> = list
                .iter()
                .map(|p| p.trim())
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect();
            if usable.is_empty() {
                return Err(RpcError::new(
                    "no usable paths given; omit paths entirely to release every lease this session holds",
                ));
            }
            let st = d.store();
            let mut n = 0;
            for p in usable {
                n += st.release(&me.id, Some(&absolute_pattern(&cwd, &p)))?;
            }
            n
        }
    };
    out(json!({ "released": n }), format!("released {n} reservation(s)"))
}

fn reservations(d: &Daemon, ctx: &Ctx) -> RpcResult {
    let me = ctx.require(d)?;
    let now = now_ns();
    let names: BTreeMap<String, String> = d.store().sessions(true)?.into_iter().map(|s| (s.id, s.name)).collect();
    let st = d.store();
    st.conn
        .execute("DELETE FROM file_reservations WHERE expires_at <= ?1", [now])?;
    let mut list = st.reservations(now)?;
    list.sort_by(|a, b| (a.acquired_at, &a.pattern).cmp(&(b.acquired_at, &b.pattern)));
    let v: Vec<Value> = list.iter().map(|r| reservation_view(r, &names, &me.id, now)).collect();
    let text = if v.is_empty() {
        "no files are reserved".to_string()
    } else {
        v.iter()
            .map(|r| format!("- {}", format_reservation(r)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    out(json!({ "reservations": v }), text)
}

// ---- review ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReviewArgs {
    repo: String,
    base: String,
    mode: String,
    comment_id: String,
    handled: Option<bool>,
}

pub fn review_repo(d: &Daemon, s: &Session) -> RpcResult<PathBuf> {
    if let Some(r) = d
        .store()
        .conn
        .query_row(
            "SELECT repo_root FROM review_targets WHERE session_id = ?1",
            [&s.id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(PathBuf::from(r));
    }
    let cwd = d
        .panes()
        .get(&s.id)
        .map(|p| p.path.clone())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| s.cwd.clone());
    git::repo_root(Path::new(&cwd)).map_err(|_| RpcError::new("not inside a git repository"))
}

pub fn review_base(d: &Daemon, id: &str, repo: &Path) -> RpcResult<String> {
    Ok(d.store()
        .conn
        .query_row(
            "SELECT base_ref FROM review_bases WHERE session_id = ?1 AND repo_root = ?2",
            params![id, repo.to_string_lossy()],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

fn scope_of(mode: &str) -> RpcResult<&str> {
    let m = if mode == "last_commit" { "commit" } else { mode };
    if ["uncommitted", "branch", "commit", "staged"].contains(&m) {
        Ok(m)
    } else {
        Err(RpcError::new(format!(
            "unknown scope {} (uncommitted, branch, commit, staged)",
            go_quote(mode)
        )))
    }
}

fn review(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: ReviewArgs = args(p)?;
    if a.repo.is_empty() && a.base.is_empty() {
        if a.mode.is_empty() {
            return Err(RpcError::new("set repo, base or mode"));
        }
        scope_of(&a.mode)?;
    }
    let me = ctx.require(d)?;
    let mut done: Vec<String> = Vec::new();
    let fail = |e: RpcError, done: &[String]| {
        if done.is_empty() {
            e
        } else {
            RpcError::new(format!("{} (already applied: {})", e.message, done.join("; ")))
        }
    };
    if !a.repo.is_empty() {
        let path = a.repo.trim();
        if path.is_empty() {
            return Err(RpcError::new("path is empty"));
        }
        let abs = expand_dir(path, ctx.cwd.as_deref()).map_err(|e| fail(e, &done))?;
        let root = git::repo_root(&abs)
            .map_err(|_| fail(RpcError::new(format!("{path} is not inside a git repository")), &done))?;
        d.store().conn.execute(
            "INSERT INTO review_targets (session_id, repo_root) VALUES (?1, ?2) ON CONFLICT(session_id) DO UPDATE SET repo_root = excluded.repo_root",
            params![me.id, root.to_string_lossy()],
        )?;
        done.push(format!("review repo set to {}", root.display()));
    }
    if !a.base.is_empty() {
        let root = review_repo(d, &me).map_err(|e| fail(e, &done))?;
        let st = d.store();
        if a.base == "auto" {
            st.conn.execute(
                "DELETE FROM review_bases WHERE session_id = ?1 AND repo_root = ?2",
                params![me.id, root.to_string_lossy()],
            )?;
            done.push(format!("review base cleared for {}", root.display()));
        } else {
            git::git(
                &root,
                &["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", a.base)],
            )
            .map_err(|_| fail(RpcError::new(format!("unknown base {}", go_quote(&a.base))), &done))?;
            st.conn.execute(
                "INSERT INTO review_bases (session_id, repo_root, base_ref) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(session_id, repo_root) DO UPDATE SET base_ref = excluded.base_ref",
                params![me.id, root.to_string_lossy(), a.base],
            )?;
            done.push(format!("review base set to {}", a.base));
        }
    }
    if !a.mode.is_empty() {
        let mode = scope_of(&a.mode).map_err(|e| fail(e, &done))?;
        d.store().conn.execute(
            "INSERT INTO review_scopes (session_id, scope) VALUES (?1, ?2) ON CONFLICT(session_id) DO UPDATE SET scope = excluded.scope",
            params![me.id, mode],
        )?;
        done.push(format!("review scope set to {mode}"));
    }
    out(Value::Null, done.join("; "))
}

fn review_comment(d: &Daemon, ctx: &Ctx, p: &Value) -> RpcResult {
    let a: ReviewArgs = args(p)?;
    if a.comment_id.contains("::") {
        return Err(RpcError::new("review_comment works on this host's sessions only"));
    }
    if a.comment_id.len() != 16
        || !a
            .comment_id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(RpcError::new(format!(
            "invalid review comment id {}",
            go_quote(&a.comment_id)
        )));
    }
    let me = ctx.require(d)?;
    let handled = a.handled.unwrap_or(true);
    let st = d.store();
    let tx = st.conn.unchecked_transaction()?;
    let rows: Vec<(String, String)> = {
        let mut q = tx.prepare("SELECT repo_root, state FROM review_states WHERE session_id = ?1")?;
        q.query_map([&me.id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut matches = 0;
    for (root, raw) in rows {
        let mut state: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        let mut changed = false;
        if let Some(list) = state.get_mut("comments").and_then(Value::as_array_mut) {
            for c in list {
                if c["id"] == json!(a.comment_id) && c["round"].as_i64().unwrap_or(0) > 0 {
                    c["resolved"] = json!(handled);
                    changed = true;
                    matches += 1;
                }
            }
        }
        if changed {
            tx.execute(
                "UPDATE review_states SET state = ?3 WHERE session_id = ?1 AND repo_root = ?2",
                params![me.id, root, state.to_string()],
            )?;
        }
    }
    if matches > 1 {
        return Err(RpcError::new(format!("review comment {} is ambiguous", a.comment_id)));
    }
    if matches == 0 {
        return Err(RpcError::new(format!(
            "review comment {} was not found for this session",
            a.comment_id
        )));
    }
    tx.commit()?;
    drop(st);
    d.changed(&me.id);
    let verb = if handled { "marked handled" } else { "reopened" };
    out(Value::Null, format!("review comment {} {verb}", a.comment_id))
}

// ---- TUI ----

#[derive(Deserialize, Default)]
#[serde(default)]
struct TuiArgs {
    id: String,
    lines: i64,
    limit: i64,
    offset: i64,
    delta: i64,
    text: String,
    name: String,
    field: String,
    value: String,
    comments: Vec<ReviewNote>,
    subject: String,
    repo: String,
    tool: String,
    group: String,
    /// The preview's text area; 0 when the caller sends none.
    cols: u16,
    rows: u16,
}

/// The terminal named so is sized to the preview while no client shows it.
const COCKPIT: &str = "cockpit";

fn is_cockpit(s: &Session) -> bool {
    s.is_terminal() && s.name == COCKPIT
}

const PANE_STATE: &str = "#{alternate_on} #{session_attached} #{window_width} #{window_height} #{window-size}";

#[derive(Debug, Default, PartialEq)]
struct PaneState {
    alternate: bool,
    attached: bool,
    size: (u16, u16),
    manual: bool,
}

impl PaneState {
    /// One `PANE_STATE` line; unreadable fields stay at their default.
    fn parse(line: &str) -> PaneState {
        let f: Vec<&str> = line.split_whitespace().collect();
        let num = |i: usize| f.get(i).and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
        PaneState {
            alternate: f.first() == Some(&"1"),
            attached: num(1) > 0,
            size: (num(2), num(3)),
            manual: f.get(4) == Some(&"manual"),
        }
    }
}

#[derive(Debug, PartialEq)]
enum Fit {
    Keep,
    Resize(u16, u16),
    /// Hand the size back to the attached client.
    Latest,
}

/// A shown window takes its client's size; a hidden one takes the preview's.
fn fit(p: &PaneState, want: (u16, u16)) -> Fit {
    if p.attached {
        return if p.manual { Fit::Latest } else { Fit::Keep };
    }
    if want.0 == 0 || want.1 == 0 || p.size == want {
        return Fit::Keep;
    }
    Fit::Resize(want.0, want.1)
}

fn fit_window(d: &Daemon, id: &str, p: &PaneState, want: (u16, u16)) -> RpcResult<()> {
    let window = format!("{}:^", tmux::session_name(id));
    match fit(p, want) {
        Fit::Keep => {}
        Fit::Resize(w, h) => {
            // Any attach, not only the TUI's, hands the window back to its client.
            let latest = format!("set-option -w -t {window} window-size latest");
            d.tmux(&["set-hook", "-t", &tmux::session_name(id), "client-attached", &latest])?;
            d.tmux(&[
                "resize-window",
                "-t",
                &window,
                "-x",
                &w.to_string(),
                "-y",
                &h.to_string(),
            ])?;
        }
        Fit::Latest => {
            d.tmux(&["set-option", "-w", "-t", &window, "window-size", "latest"])?;
        }
    }
    Ok(())
}

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
struct ReviewNote {
    file: String,
    line: i64,
    text: String,
    excerpt: String,
}

fn tui(d: &Arc<Daemon>, ctx: &Ctx, op: &str, p: &Value) -> RpcResult {
    let a: TuiArgs = args(p)?;
    match op {
        "snapshot" => {
            let rows = d.reader().sessions(false)?;
            let panes = d.panes();
            let queued = d.reader().queued_counts()?;
            let archived: i64 =
                d.reader()
                    .conn
                    .query_row("SELECT COUNT(*) FROM sessions WHERE archived = 1", [], |r| r.get(0))?;
            let list: Vec<Value> = rows
                .iter()
                .map(|s| {
                    let mut v = ops::session_json(d, s, false, &panes);
                    v["parent_id"] = json!(s.parent_id);
                    v["terminal"] = json!(s.is_terminal());
                    v["acked"] = json!(s.acked);
                    v["last_prompt"] = json!(s.last_prompt);
                    v["after_turn"] = json!(s.pending_end());
                    v["last_status_at"] = json!(s.last_status_at);
                    v["agent_alive"] = json!(!s.is_terminal() && panes.contains_key(&s.id) && d.agent_alive(s));
                    v["queued"] = json!(queued.get(&s.id).copied().unwrap_or(0));
                    v["model"] = json!(s.model);
                    v["sleeping"] = json!(s.sleeping);
                    v
                })
                .collect();
            let groups: Vec<Value> = {
                let st = d.reader();
                st.groups()?
                    .iter()
                    .map(|g| group_json(&st, g))
                    .collect::<RpcResult<_>>()?
            };
            out(
                json!({ "sessions": list, "groups": groups, "archived_count": archived, "socket": d.socket_name() }),
                "",
            )
        }
        "archived" => {
            let rows = d.store().archived_sessions(a.limit.max(1), a.offset.max(0))?;
            let panes = d.panes();
            let list: Vec<Value> = rows.iter().map(|s| ops::session_json(d, s, false, &panes)).collect();
            out(Value::Array(list), "")
        }
        "stats" => {
            let h = sysstat::host();
            let panes = d.panes();
            let procs: Map<String, Value> = panes
                .iter()
                .map(|(id, p)| {
                    let t = sysstat::tree(p.pid);
                    (id.clone(), json!({ "cpu_ns": t.cpu_ns, "rss": t.rss }))
                })
                .collect();
            out(
                json!({ "load1": h.load1, "cpus": h.cpus, "mem_total": h.mem_total, "mem_used": h.mem_used, "procs": procs }),
                "",
            )
        }
        "preview" => {
            lock(&d.looked).insert(a.id.clone(), Instant::now());
            let sess = d.store().session(&a.id)?;
            // A full-screen app draws from the top row; an agent's latest output is at the bottom.
            let (text, top) = if d.running(&a.id) {
                let target = Daemon::target(&a.id);
                let line = d.tmux(&["display-message", "-p", "-t", &target, PANE_STATE])?;
                let pane = PaneState::parse(line.first().map_or("", String::as_str));
                // A failed resize still leaves a preview to show.
                if sess.as_ref().is_some_and(is_cockpit)
                    && let Err(e) = fit_window(d, &a.id, &pane, (a.cols, a.rows))
                {
                    crate::log(format_args!("fit the cockpit {}: {}", a.id, e.message));
                }
                let top = pane.alternate;
                let start = format!("-{}", a.lines.max(1));
                let mut words = vec!["capture-pane", "-p", "-e", "-t", &target];
                if !top {
                    words.extend(["-S", &start]);
                }
                (d.tmux(&words)?.join("\n"), top)
            } else {
                (d.store().snapshot(&a.id)?, false)
            };
            let prompt = sess
                .map(|s| {
                    if s.last_prompt.is_empty() {
                        s.launch_prompt
                    } else {
                        s.last_prompt
                    }
                })
                .unwrap_or_default();
            out(json!({ "text": text, "prompt": prompt, "top": top }), "")
        }
        "ack" => {
            let st = d.store();
            st.set_int(&a.id, SessionIntColumn::Acked, 1)?;
            st.conn.execute(
                "UPDATE sessions SET status = 'idle' WHERE id = ?1 AND status = 'finished'",
                [&a.id],
            )?;
            drop(st);
            d.changed(&a.id);
            out(Value::Null, "")
        }
        "reorder" => {
            let s = d.store().require_session(&a.id)?;
            let st = d.store();
            let siblings: Vec<Session> = st
                .sessions(false)?
                .into_iter()
                .filter(|x| x.group == s.group && x.parent_id == s.parent_id)
                .collect();
            let Some(i) = siblings.iter().position(|x| x.id == s.id) else {
                return out(Value::Null, "");
            };
            let j = i64::try_from(i).unwrap_or(0) + a.delta;
            if let Ok(j) = usize::try_from(j)
                && j < siblings.len()
            {
                let mut order: Vec<String> = siblings.iter().map(|x| x.id.clone()).collect();
                order.swap(i, j);
                for (n, id) in order.iter().enumerate() {
                    st.set_int(id, SessionIntColumn::SortOrder, i64::try_from(n).unwrap_or(0))?;
                }
            }
            drop(st);
            d.emit(json!({ "event": "sessions" }));
            out(Value::Null, "")
        }
        "group-set" => {
            let st = d.store();
            let col = match a.field.as_str() {
                "path" | "worktree" | "base" | "environment" => a.field.as_str(),
                "tool" => {
                    if !a.value.is_empty() && !AGENT_TOOLS.contains(&a.value.as_str()) {
                        return Err(RpcError::new(format!(
                            "invalid tool {}; tools are {}",
                            go_quote(&a.value),
                            AGENT_TOOLS.join(", ")
                        )));
                    }
                    "tool"
                }
                "archived" => {
                    st.set_group_archived(&a.name, a.value == "true")?;
                    drop(st);
                    d.emit(json!({ "event": "sessions" }));
                    return out(Value::Null, "");
                }
                f => return Err(RpcError::new(format!("unknown group field {}", go_quote(f)))),
            };
            st.conn.execute(
                &format!("UPDATE groups SET {col} = ?2 WHERE name = ?1"),
                params![a.name, a.value],
            )?;
            drop(st);
            d.emit(json!({ "event": "sessions" }));
            out(Value::Null, "")
        }
        "type" => {
            if a.text.trim().is_empty() {
                return Err(RpcError::new("prompt cannot be empty"));
            }
            delivery::open_to_type(d, &a.id)?;
            if !d.running(&a.id) {
                return Err(RpcError::new(format!(
                    "session {} is not running; revive it with agent-manager revive first",
                    a.id
                )));
            }
            delivery::paste_and_enter(d, &a.id, &a.text)?;
            let st = d.store();
            st.set_field(&a.id, SessionColumn::LastPrompt, &a.text)?;
            drop(st);
            out(Value::Null, "")
        }
        "restart" => {
            let gate = ops::relaunch_lock(d, &a.id);
            let held = ops::Relaunch::begin(d, &a.id, &gate)?;
            let s = d.store().require_session(&a.id)?;
            if s.archived {
                return Err(RpcError::new(format!(
                    "session {} is archived; restore it before restarting",
                    s.id
                )));
            }
            let open = d.pane_now(&s.id)?.is_some();
            ops::stop_setup(d, &s.id);
            if open {
                let _ = d.tmux(&["kill-session", "-t", &tmux::session_name(&s.id)]);
                lock(&d.panes).remove(&s.id);
            }
            let fresh = ops::uuid_v4();
            {
                let st = d.store();
                st.conn.execute(
                    "UPDATE sessions SET retired_agent_session_id = agent_session_id, agent_session_id = ?2 WHERE id = ?1",
                    params![s.id, fresh],
                )?;
            }
            let (conversation, retired) = (s.agent_session_id.clone(), s.retired_agent_session_id.clone());
            let row = Session {
                agent_session_id: String::new(),
                ..s
            };
            if let Err(e) = ops::revive_locked(d, &row, &held) {
                // Nothing started, so the next revive resumes what there was.
                d.store().conn.execute(
                    "UPDATE sessions SET agent_session_id = ?2, retired_agent_session_id = ?3 WHERE id = ?1 AND agent_session_id = ?4",
                    params![row.id, conversation, retired, fresh],
                )?;
                return Err(e);
            }
            d.store().set_field(&row.id, SessionColumn::Name, &row.name)?;
            out(Value::Null, "")
        }
        "review-send" => {
            let s = d.store().require_session(&a.id)?;
            if a.comments.is_empty() {
                return Err(RpcError::new(
                    "no comments to send - add a `file:line: comment` line first",
                ));
            }
            let repo = if a.repo.is_empty() {
                review_repo(d, &s)?
            } else {
                PathBuf::from(&a.repo)
            };
            delivery::open_to_type(d, &s.id)?;
            if !d.running(&s.id) {
                return Err(RpcError::new(format!(
                    "session {} is not running; revive it first",
                    s.id
                )));
            }
            let prompt = review_prompt(d, &s, &repo, &a.subject, &a.comments)?;
            delivery::paste_and_enter(d, &s.id, &prompt)?;
            d.store().set_field(&s.id, SessionColumn::LastPrompt, &prompt)?;
            out(json!({ "prompt": prompt }), "")
        }
        "review-info" => {
            let s = d.store().require_session(&a.id)?;
            let repo = review_repo(d, &s)?;
            let base = review_base(d, &s.id, &repo)?;
            let base = if base.is_empty() {
                git::default_base(&repo)
            } else {
                base
            };
            let scope = {
                let st = d.store();
                let own: Option<String> = st
                    .conn
                    .query_row("SELECT scope FROM review_scopes WHERE session_id = ?1", [&s.id], |r| {
                        r.get(0)
                    })
                    .optional()?;
                match own.filter(|v| !v.is_empty()) {
                    Some(v) => v,
                    None => st
                        .setting("review_scope")?
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "uncommitted".into()),
                }
            };
            let cwd = d
                .panes()
                .get(&s.id)
                .map(|p| p.path.clone())
                .filter(|p| !p.is_empty())
                .unwrap_or(s.cwd.clone());
            out(
                json!({ "repo": repo, "base": base, "scope": scope, "cwd": cwd, "branch": git::branch(&repo) }),
                "",
            )
        }
        "cancel-end" => {
            let s = d.store().require_session(&a.id)?;
            if s.pending_end().is_empty() {
                return out(Value::Null, "no archive or kill was pending");
            }
            let st = d.store();
            st.set_field(&s.id, SessionColumn::AfterTurn, "")?;
            st.set_int(&s.id, SessionIntColumn::AfterTurnAt, 0)?;
            drop(st);
            d.changed(&s.id);
            out(Value::Null, format!("canceled the pending {}", s.after_turn))
        }
        "messages" => {
            let st = d.store();
            let mut q = st.conn.prepare(
                "SELECT i.id, i.session_id, COALESCE(s.name, ''), i.sender_name, i.body, i.sent_at, \
                 i.delivered_at, i.dropped_at, i.submitted_at, i.unsubmitted_at, i.cancelled_at \
                 FROM session_inbox i LEFT JOIN sessions s ON s.id = i.session_id \
                 ORDER BY i.id DESC LIMIT ?1",
            )?;
            let rows = q
                .query_map([a.limit.clamp(1, 500)], |r| {
                    let state = if r.get::<_, i64>(10)? != 0 {
                        "cancelled"
                    } else if r.get::<_, i64>(9)? != 0 {
                        "unsubmitted"
                    } else if r.get::<_, i64>(7)? != 0 {
                        "dropped"
                    } else if r.get::<_, i64>(8)? != 0 || r.get::<_, i64>(6)? != 0 {
                        "delivered"
                    } else {
                        "queued"
                    };
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "session_id": r.get::<_, String>(1)?,
                        "session_name": r.get::<_, String>(2)?,
                        "from": r.get::<_, String>(3)?,
                        "body": r.get::<_, String>(4)?,
                        "sent_at": r.get::<_, i64>(5)?,
                        "state": state,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            out(Value::Array(rows), "")
        }
        "attach-target" => {
            delivery::open(d, &a.id)?;
            let s = d.store().require_session(&a.id)?;
            let running = d.running(&s.id);
            if running {
                // A window pinned to manual (resize-window) shows cut in a larger client.
                // Every window: the client lands on the session's current one, not always `^`.
                let name = tmux::session_name(&s.id);
                for w in d.tmux(&["list-windows", "-t", &name, "-F", "#{window_id}"])? {
                    d.tmux(&["set-option", "-w", "-t", &w, "window-size", "latest"])?;
                }
            }
            out(json!({ "target": tmux::session_name(&s.id), "running": running }), "")
        }
        "rename" => {
            let s = d.store().require_session(&a.id)?;
            let name = ops::rename(d, &s, &a.name)?;
            out(json!({ "name": name }), "")
        }
        "archive" | "restore" => {
            let gate = ops::relaunch_lock(d, &a.id);
            let _gate = lock(&gate);
            let s = d.store().require_session(&a.id)?;
            let archiving = op == "archive";
            if archiving && !matches!(d.pane_now(&s.id), Ok(None)) {
                ops::kill_session(d, &s)?;
            }
            ops::set_archived(d, &s, archiving)?;
            d.emit(json!({ "event": "sessions" }));
            out(Value::Null, "")
        }
        "kill" => {
            let s = d.store().require_session(&a.id)?;
            ops::kill_after_relaunch(d, &s)?;
            out(Value::Null, "")
        }
        "delete" => {
            let s = d.store().require_session(&a.id)?;
            let notice = ops::delete_session(d, &s)?;
            out(json!({ "notice": notice }), notice)
        }
        "revive" => {
            let s = d.store().require_session(&a.id)?;
            if s.is_terminal() {
                reopen_terminal(d, &s)?;
            } else if s.sleeping {
                delivery::wake(d, &s.id)?;
            } else {
                ops::revive_session(d, &s)?;
            }
            out(Value::Null, "")
        }
        "launch-defaults" => {
            let tool = if !a.tool.is_empty() {
                a.tool.clone()
            } else {
                let from_group = if a.group.is_empty() {
                    String::new()
                } else {
                    inherit(&d.store(), &a.group, |g| g.tool.clone())?
                };
                if !from_group.is_empty() {
                    from_group
                } else {
                    ops::default_tool(d)?
                }
            };
            let all = launch_defaults(&d.store())?;
            let o = all.get(&tool).cloned().unwrap_or_default();
            out(
                json!({
                    "tool": tool,
                    "args": o.args.unwrap_or_default(),
                    "env": o.env.unwrap_or_default(),
                    "yolo": o.yolo.unwrap_or(false),
                    "options": {
                        "model": !matches!(tool.as_str(), "opencode"),
                        "effort": match tool.as_str() {
                            "claude" | "codex" => vec!["low", "medium", "high"],
                            "pi" => vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                            "agy" => vec!["none", "low", "medium", "high", "xhigh", "max"],
                            _ => vec![],
                        },
                        "yolo": !launch::yolo_flag(&launch::tool(&tool).expect("configured tool")).is_empty(),
                        "custom_args": true,
                        "environment": true,
                    },
                    "tools": ops::AGENT_TOOLS,
                }),
                "",
            )
        }
        "presets" => {
            let list: Vec<Value> = d
                .store()
                .presets()?
                .into_iter()
                .map(|(n, t)| json!({ "name": n, "text": t }))
                .collect();
            out(Value::Array(list), "")
        }
        "settings-set" => {
            let s = spec(&a.field).ok_or_else(|| unknown_setting(&a.field))?;
            check_setting(s, &a.value)?;
            d.store().set_setting(s.key, &a.value)?;
            d.emit(json!({ "event": "settings" }));
            out(Value::Null, "")
        }
        "pane-size" => {
            let valid = a
                .value
                .split_once('x')
                .is_some_and(|(w, h)| w.parse::<u16>().is_ok_and(|w| w > 0) && h.parse::<u16>().is_ok_and(|h| h > 0));
            if !valid {
                return Err(RpcError::new(format!(
                    "pane size {} is not <columns>x<rows>",
                    go_quote(&a.value)
                )));
            }
            d.store().set_setting("pane_size", &a.value)?;
            out(Value::Null, "")
        }
        _ => {
            let _ = ctx;
            Err(RpcError::new(format!("unknown tui call {}", go_quote(op))))
        }
    }
}

fn review_prompt(d: &Daemon, s: &Session, repo: &Path, subject: &str, notes: &[ReviewNote]) -> RpcResult<String> {
    let mut parts = Vec::new();
    let mut comments = Vec::new();
    let st = d.store();
    let key = repo.to_string_lossy().into_owned();
    let mut state: Value = st
        .conn
        .query_row(
            "SELECT state FROM review_states WHERE session_id = ?1 AND repo_root = ?2",
            params![s.id, key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let round = state["round"]["number"].as_i64().unwrap_or(0) + 1;
    for (i, n) in notes.iter().enumerate() {
        let id = rand_hex(16);
        let body = n.text.replace('\n', " / ");
        let point = i + 1;
        if n.excerpt.is_empty() {
            parts.push(format!("({point}) [comment {id}] {}:{}: {body}", n.file, n.line));
        } else {
            parts.push(format!(
                "({point}) [comment {id}] {}:{} (code: `{}`): {body}",
                n.file,
                n.line,
                n.excerpt.trim()
            ));
        }
        comments.push(json!({ "id": id, "file": n.file, "line": n.line, "text": n.text, "excerpt": n.excerpt, "round": round, "point": point }));
    }
    let existing = state
        .get("comments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    state["comments"] = json!(existing.into_iter().chain(comments).collect::<Vec<_>>());
    state["round"] = json!({ "number": round });
    st.conn.execute(
        "INSERT INTO review_states (session_id, repo_root, state) VALUES (?1, ?2, ?3) \
         ON CONFLICT(session_id, repo_root) DO UPDATE SET state = excluded.state",
        params![s.id, key, state.to_string()],
    )?;
    let subject = if subject.is_empty() {
        format!("the changes in `{}`", repo.display())
    } else {
        subject.to_string()
    };
    Ok(format!(
        "Code review of {subject}. Address each numbered point, then mark its comment handled with the review_comment tool (or `agent-manager review-comment <comment-id>`), and summarize what you changed per point: {}",
        parts.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_drive_permissions() {
        let agent = Session {
            id: "agent".into(),
            ..Default::default()
        };
        let other = Session {
            id: "other".into(),
            ..Default::default()
        };
        let mut terminal = Session {
            id: "shell".into(),
            kind: nanduti_core::store::KIND_TERMINAL.into(),
            created_by: agent.id.clone(),
            ..Default::default()
        };
        let nested = Session {
            id: "nested".into(),
            parent_id: agent.id.clone(),
            ..terminal.clone()
        };
        assert!(may_drive(&agent, &terminal));
        assert!(!may_drive(&other, &terminal));
        assert!(may_drive(&nested, &terminal));
        assert!(may_drive(&terminal, &terminal));
        terminal.created_by.clear();
        assert!(!may_drive(&agent, &terminal));
        assert!(!may_drive(&nested, &terminal));
        terminal.parent_id = agent.id.clone();
        assert!(may_drive(&agent, &terminal));
        assert!(may_drive(&nested, &terminal));
        assert!(!may_drive(&other, &terminal));
    }

    fn pane(attached: bool, size: (u16, u16), manual: bool) -> PaneState {
        PaneState {
            alternate: true,
            attached,
            size,
            manual,
        }
    }

    #[test]
    fn pane_state_reads_the_format_line() {
        assert_eq!(PaneState::parse("1 0 134 38 latest"), pane(false, (134, 38), false));
        assert_eq!(
            PaneState::parse("0 2 80 24 manual"),
            PaneState {
                alternate: false,
                ..pane(true, (80, 24), true)
            }
        );
        assert_eq!(PaneState::parse(""), PaneState::default());
    }

    #[test]
    fn a_hidden_cockpit_follows_the_preview() {
        assert_eq!(fit(&pane(false, (134, 38), false), (92, 29)), Fit::Resize(92, 29));
        assert_eq!(
            fit(&pane(false, (60, 20), true), (92, 29)),
            Fit::Resize(92, 29),
            "grows too"
        );
        assert_eq!(fit(&pane(false, (92, 29), true), (92, 29)), Fit::Keep);
        assert_eq!(fit(&pane(false, (134, 38), false), (0, 29)), Fit::Keep, "no box sent");
        assert_eq!(fit(&pane(false, (134, 38), false), (92, 0)), Fit::Keep);
    }

    #[test]
    fn an_attached_cockpit_is_never_left_manual() {
        assert_eq!(fit(&pane(true, (92, 29), true), (92, 29)), Fit::Latest);
        assert_eq!(fit(&pane(true, (200, 50), true), (92, 29)), Fit::Latest);
        assert_eq!(fit(&pane(true, (200, 50), false), (92, 29)), Fit::Keep);
    }

    #[test]
    fn only_the_cockpit_terminal_is_sized() {
        let s = Session {
            name: COCKPIT.into(),
            kind: nanduti_core::store::KIND_TERMINAL.into(),
            ..Session::default()
        };
        assert!(is_cockpit(&s));
        assert!(!is_cockpit(&Session {
            name: "shell".into(),
            ..s.clone()
        }));
        assert!(!is_cockpit(&Session {
            kind: String::new(),
            tool: "claude".into(),
            ..s
        }));
    }
}
