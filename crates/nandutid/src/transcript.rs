//! Reads a Claude conversation file: the last thing the agent wrote and the
//! background runs it still waits for.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

const RUN_STARTED: &str = "Command running in background with ID: ";
const RUN_STOPPED: &str = "{\"message\":\"Successfully stopped task: ";
const NOTIFICATION: &str = "<task-notification>";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transcript {
    /// Empty when the agent has written no text.
    pub last_text: String,
    /// Bash background runs neither notified nor stopped, oldest first.
    pub pending: Vec<String>,
}

/// Transcripts by session, reused while the file is unchanged.
pub type Cache = HashMap<String, (SystemTime, u64, Transcript)>;

/// Claude's config dir for a session that launches with `env`. The daemon's
/// own `CLAUDE_*` variables are stripped when it starts.
pub fn config_dir(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    match env.get("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => Some(PathBuf::from(std::env::var_os("HOME")?).join(".claude")),
    }
}

/// The conversation's file, whatever directory the agent was started in.
pub fn find(config: &Path, conversation: &str) -> Option<PathBuf> {
    if conversation.is_empty() || !conversation.chars().all(id_char) {
        return None;
    }
    let file = format!("{conversation}.jsonl");
    fs::read_dir(config.join("projects"))
        .ok()?
        .flatten()
        .map(|dir| dir.path().join(&file))
        .find(|p| p.is_file())
}

pub fn read(path: &Path, session: &str, cache: &mut Cache) -> Option<Transcript> {
    let meta = fs::metadata(path).ok()?;
    let stamp = (meta.modified().ok()?, meta.len());
    if let Some((mtime, len, t)) = cache.get(session)
        && (*mtime, *len) == stamp
    {
        return Some(t.clone());
    }
    let t = parse(&String::from_utf8_lossy(&fs::read(path).ok()?));
    cache.insert(session.to_string(), (stamp.0, stamp.1, t.clone()));
    Some(t)
}

pub fn parse(text: &str) -> Transcript {
    Transcript {
        last_text: last_text(text),
        pending: pending(text),
    }
}

fn id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// The id `s` opens with, or "".
fn leading_id(s: &str) -> &str {
    &s[..s.find(|c| !id_char(c)).unwrap_or(s.len())]
}

fn record(line: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(line).ok()?;
    (v["isSidechain"] != true).then_some(v)
}

fn block_text(block: &Value) -> Option<&str> {
    (block["type"] == "text").then(|| block["text"].as_str()).flatten()
}

/// A string, or the text blocks of a list.
fn texts(content: &Value) -> Vec<&str> {
    match content {
        Value::String(s) => vec![s],
        Value::Array(blocks) => blocks.iter().filter_map(block_text).collect(),
        _ => Vec::new(),
    }
}

/// One message can span several records, one per content block.
fn last_text(text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut id = Value::Null;
    for rec in text
        .lines()
        .rev()
        .filter(|l| l.contains("\"assistant\""))
        .filter_map(record)
    {
        if rec["type"] != "assistant" {
            continue;
        }
        let msg = &rec["message"];
        if !parts.is_empty() && (id.is_null() || msg["id"] != id) {
            break;
        }
        let part = texts(&msg["content"]).join("\n");
        if !part.trim().is_empty() {
            parts.push(part);
            id = msg["id"].clone();
        }
    }
    parts.reverse();
    parts.join("\n").trim().to_string()
}

fn pending(text: &str) -> Vec<String> {
    const MARKS: [&str; 3] = [RUN_STARTED, "Successfully stopped task: ", NOTIFICATION];
    let mut runs: Vec<String> = Vec::new();
    for rec in text
        .lines()
        .filter(|l| MARKS.iter().any(|m| l.contains(m)))
        .filter_map(record)
    {
        let mut said: Vec<&str> = Vec::new();
        if rec["type"] == "user" {
            let content = &rec["message"]["content"];
            said = texts(content);
            for block in content.as_array().into_iter().flatten() {
                if block["type"] != "tool_result" {
                    continue;
                }
                for result in texts(&block["content"]) {
                    if let Some(rest) = result.strip_prefix(RUN_STARTED) {
                        let id = leading_id(rest);
                        if !id.is_empty() && !runs.iter().any(|r| r == id) {
                            runs.push(id.to_string());
                        }
                    } else if let Some(rest) = result.strip_prefix(RUN_STOPPED) {
                        runs.retain(|r| r != leading_id(rest));
                    }
                }
            }
        } else if rec["type"] == "attachment" && rec["attachment"]["type"] == "queued_command" {
            // A notification that arrived while the agent was mid-turn.
            said.extend(rec["attachment"]["prompt"].as_str());
        }
        for note in said.into_iter().filter(|t| t.contains(NOTIFICATION)) {
            for (at, tag) in note.match_indices("<task-id>") {
                let tail = &note[at + tag.len()..];
                let id = leading_id(tail);
                if tail[id.len()..].starts_with("</task-id>") {
                    runs.retain(|r| r != id);
                }
            }
        }
    }
    runs
}

/// Something the agent started that can still wake it.
struct Open {
    tool: String,
    call: String,
    /// The task's id, and for a cron job what the tool said about it.
    task: String,
    /// What a timer types when it fires; empty when it fires more than once.
    prompt: String,
}

/// The tools that started something not yet seen to end: background commands,
/// subagents, monitors, workflows, timers and watches. A form this does not
/// know counts as still open.
pub fn unfinished(text: &str) -> Vec<String> {
    const TIMER: &str = "ScheduleWakeup";
    const CRON: &str = "CronCreate";
    let mut calls: HashMap<String, (String, Value)> = HashMap::new();
    let mut open: Vec<Open> = Vec::new();
    for rec in text.lines().filter_map(record) {
        let content = &rec["message"]["content"];
        let blocks = || content.as_array().into_iter().flatten();
        if rec["type"] == "assistant" {
            for b in blocks().filter(|b| b["type"] == "tool_use") {
                if let (Some(id), Some(name)) = (b["id"].as_str(), b["name"].as_str()) {
                    calls.insert(id.to_string(), (name.to_string(), b["input"].clone()));
                }
            }
            continue;
        }
        let mut said: Vec<&str> = Vec::new();
        if rec["type"] == "user" {
            said = texts(content);
            for b in blocks().filter(|b| b["type"] == "tool_result" && b["is_error"] != true) {
                let Some((name, input)) = b["tool_use_id"].as_str().and_then(|id| calls.remove(id)) else {
                    continue;
                };
                let result = &rec["toolUseResult"];
                let words = texts(&b["content"]).join("\n");
                let field = |k: &str| result[k].as_str().unwrap_or_default().to_string();
                let arg = |k: &str| input[k].as_str().unwrap_or_default().to_string();
                let ids = [
                    "backgroundTaskId",
                    "taskId",
                    "resumedAgentId",
                    "revivedAgentId",
                    "agentId",
                ]
                .map(field);
                let task = ids.iter().find(|i| !i.is_empty()).cloned().unwrap_or_default();
                let once = |p: String, once: bool| if once { p } else { String::new() };
                let (starts, task, prompt) = match name.as_str() {
                    "TaskStop" | "KillShell" | "KillBash" => {
                        let ids = [arg("task_id"), arg("shell_id")];
                        open.retain(|o| o.task.is_empty() || !ids.contains(&o.task));
                        continue;
                    }
                    "CronDelete" => {
                        let id = arg("id");
                        open.retain(|o| {
                            o.tool != CRON || id.is_empty() || !o.task.split(|c| !id_char(c)).any(|w| w == id)
                        });
                        continue;
                    }
                    TIMER => {
                        open.retain(|o| o.tool != TIMER);
                        (input["stop"] != true, task, arg("prompt"))
                    }
                    CRON => (true, words, once(arg("prompt"), input["recurring"] == false)),
                    "Agent" | "Task" => (result["status"] != "completed", task, String::new()),
                    "Monitor" | "Workflow" => (true, task, String::new()),
                    _ => (
                        started_work(&name, result, &words),
                        or_leading_id(task, &words),
                        String::new(),
                    ),
                };
                if starts {
                    open.push(Open {
                        tool: name,
                        call: b["tool_use_id"].as_str().unwrap_or_default().to_string(),
                        task,
                        prompt,
                    });
                }
            }
        } else if rec["type"] == "attachment" && rec["attachment"]["type"] == "queued_command" {
            said.extend(rec["attachment"]["prompt"].as_str());
        }
        for words in said {
            open.retain(|o| o.prompt.trim().is_empty() || words.trim() != o.prompt.trim());
            let notes = words.split_once(NOTIFICATION).map(|(_, notes)| notes);
            for note in notes.iter().flat_map(|n| n.split(NOTIFICATION)) {
                // A monitor's event has no status: it goes on.
                if !["completed", "failed", "killed", "stopped"].contains(&tag(note, "status")) {
                    continue;
                }
                let (task, call) = (tag(note, "task-id"), tag(note, "tool-use-id"));
                open.retain(|o| (task.is_empty() || o.task != task) && (call.is_empty() || o.call != call));
            }
        }
    }
    open.into_iter().map(|o| o.tool).collect()
}

/// Whether the result of a tool that usually ends by itself left something running.
fn started_work(name: &str, result: &Value, words: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let watches = ["watch", "subscribe"]
        .iter()
        .any(|w| lower.contains(w) && !lower.contains(&format!("un{w}")));
    let has = |k: &str| result[k].as_str().is_some_and(|v| !v.is_empty());
    watches
        || ["backgroundTaskId", "resumedAgentId", "revivedAgentId"]
            .into_iter()
            .any(has)
        || matches!(result["status"].as_str(), Some("async_launched" | "remote_launched"))
        || words.contains("do not start its task again")
        || (matches!(name, "Bash" | "PowerShell")
            && (words.starts_with(RUN_STARTED) || words.contains("moved to the background (ID: ")))
}

fn or_leading_id(task: String, words: &str) -> String {
    if !task.is_empty() {
        return task;
    }
    [RUN_STARTED, "moved to the background (ID: "]
        .iter()
        .find_map(|m| words.split_once(m))
        .map(|(_, rest)| leading_id(rest).to_string())
        .unwrap_or_default()
}

/// The text of `<name>` in a notification, or "".
fn tag<'a>(note: &'a str, name: &str) -> &'a str {
    note.split_once(&format!("<{name}>"))
        .and_then(|(_, rest)| rest.split_once(&format!("</{name}>")))
        .map_or("", |(value, _)| value.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(content: Value) -> Value {
        json!({ "type": "user", "isSidechain": false, "message": { "role": "user", "content": content } })
    }

    fn result(text: &str) -> Value {
        user(json!([{ "type": "tool_result", "tool_use_id": "t", "content": text }]))
    }

    fn started(id: &str) -> Value {
        result(&format!(
            "{RUN_STARTED}{id}. Output is being written to: /tmp/{id}.output"
        ))
    }

    fn note(id: &str) -> String {
        format!("{NOTIFICATION}\n<task-id>{id}</task-id>\n<status>completed</status>\n</task-notification>")
    }

    fn said(id: &str, text: &str) -> Value {
        json!({ "type": "assistant", "message": { "id": id, "content": [{ "type": "text", "text": text }] } })
    }

    fn parsed(records: &[Value]) -> Transcript {
        parse(&records.iter().map(|r| format!("{r}\n")).collect::<String>())
    }

    #[test]
    fn a_run_is_pending_until_it_is_notified_or_stopped() {
        let two = [started("aaa"), started("b-1")];
        let after = |last: Value| parsed(&[two[0].clone(), two[1].clone(), last]).pending;
        assert_eq!(parsed(&two).pending, ["aaa", "b-1"]);
        assert_eq!(after(user(json!(note("aaa")))), ["b-1"]);
        assert_eq!(after(user(json!([{ "type": "text", "text": note("b-1") }]))), ["aaa"]);
        assert_eq!(
            after(json!({ "type": "attachment", "attachment": { "type": "queued_command", "prompt": note("aaa") } })),
            ["b-1"]
        );
        assert_eq!(after(result(&format!("{RUN_STOPPED}aaa (dev server)\"}}"))), ["b-1"]);
        assert_eq!(after(user(json!(note("agent-x")))), ["aaa", "b-1"]);
        let blocks = user(
            json!([{ "type": "tool_result", "content": [{ "type": "text", "text": format!("{RUN_STARTED}ccc.") }] }]),
        );
        assert_eq!(parsed(&[blocks]).pending, ["ccc"]);
    }

    /// A call of `tool` and its result.
    fn call(id: &str, tool: &str, input: Value, result: Value, text: &str) -> Vec<Value> {
        let ask = json!({ "type": "assistant", "message": { "id": id, "content": [
            { "type": "tool_use", "id": id, "name": tool, "input": input }] } });
        let mut answer = user(json!([{ "type": "tool_result", "tool_use_id": id, "content": text }]));
        answer["toolUseResult"] = result;
        vec![ask, answer]
    }

    fn left(records: &[Vec<Value>]) -> Vec<String> {
        unfinished(&records.concat().iter().map(|r| format!("{r}\n")).collect::<String>())
    }

    fn ended(task: &str, call: &str) -> Vec<Value> {
        vec![user(json!(format!(
            "{NOTIFICATION}\n<task-id>{task}</task-id>\n<tool-use-id>{call}</tool-use-id>\n<status>completed</status>\n</task-notification>"
        )))]
    }

    #[test]
    fn background_commands_and_subagents_are_open_until_they_end() {
        let none: [&str; 0] = [];
        let bash = call(
            "c1",
            "Bash",
            json!({}),
            json!({ "backgroundTaskId": "b1" }),
            &format!("{RUN_STARTED}b1. Output"),
        );
        assert_eq!(left(std::slice::from_ref(&bash)), ["Bash"]);
        assert_eq!(left(&[bash.clone(), ended("b1", "")]), none);
        assert_eq!(left(&[bash.clone(), ended("other", "c9")]), ["Bash"]);
        let stop = call("c2", "TaskStop", json!({ "task_id": "b1" }), json!({}), "{}");
        assert_eq!(left(&[bash, stop]), none);
        let slow = "Command exceeded its timeout and was moved to the background (ID: b2). Output";
        let slow = call("c3", "Bash", json!({}), json!("text"), slow);
        assert_eq!(left(std::slice::from_ref(&slow)), ["Bash"]);
        assert_eq!(left(&[slow, ended("b2", "")]), none);
        assert_eq!(
            left(&[call("c4", "Bash", json!({}), json!({ "stdout": "ok" }), "ok")]),
            none
        );

        let agent = |status: &str| {
            call(
                "a1",
                "Agent",
                json!({}),
                json!({ "status": status, "agentId": "g1" }),
                "x",
            )
        };
        assert_eq!(left(&[agent("completed")]), none);
        assert_eq!(left(&[agent("async_launched")]), ["Agent"]);
        assert_eq!(left(&[agent("a status of a later version")]), ["Agent"]);
        assert_eq!(left(&[agent("async_launched"), ended("", "a1")]), none);
        let more = call(
            "s1",
            "SendMessage",
            json!({ "to": "g1" }),
            json!({ "resumedAgentId": "g1" }),
            "ok",
        );
        assert_eq!(
            left(&[agent("async_launched"), ended("g1", "a1"), more.clone()]),
            ["SendMessage"]
        );
        assert_eq!(left(&[more, ended("g1", "")]), none);
    }

    #[test]
    fn monitors_timers_and_watches_are_open_until_they_fire_or_stop() {
        let none: [&str; 0] = [];
        let monitor = call(
            "m1",
            "Monitor",
            json!({}),
            json!({ "taskId": "t1" }),
            "Monitor started (task t1)",
        );
        let event = vec![user(json!(format!(
            "{NOTIFICATION}\n<task-id>t1</task-id>\n<summary>Monitor event: \"x\"</summary>\n<event>hit</event>\n</task-notification>"
        )))];
        assert_eq!(left(&[monitor.clone(), event]), ["Monitor"]);
        assert_eq!(left(&[monitor, ended("t1", "")]), none);

        let wake = |id: &str, input: Value| call(id, "ScheduleWakeup", input, json!({}), "Next wakeup scheduled");
        let armed = wake("w1", json!({ "delaySeconds": 60, "prompt": "check the build" }));
        assert_eq!(left(std::slice::from_ref(&armed)), ["ScheduleWakeup"]);
        assert_eq!(left(&[armed.clone(), armed.clone()]), ["ScheduleWakeup"]);
        assert_eq!(left(&[armed.clone(), wake("w2", json!({ "stop": true }))]), none);
        assert_eq!(left(&[armed.clone(), vec![user(json!("check the build"))]]), none);
        // Only the prompt itself, not a message that has its words in it.
        let near = vec![user(json!("check the build again later"))];
        assert_eq!(left(&[armed, near]), ["ScheduleWakeup"]);

        let cron = |recurring: bool| {
            let input = json!({ "cron": "0 9 * * *", "prompt": "say hi", "recurring": recurring });
            call(
                "k1",
                "CronCreate",
                input,
                json!({}),
                "Scheduled job 1a2b3c. Next run: 9:00",
            )
        };
        let fired = vec![user(json!("say hi"))];
        assert_eq!(left(&[cron(true), fired.clone()]), ["CronCreate"]);
        assert_eq!(left(&[cron(false), fired]), none);
        let delete = |id: &str| call("k2", "CronDelete", json!({ "id": id }), json!({}), "Cancelled");
        assert_eq!(left(&[cron(true), delete("1a2b3c")]), none);
        assert_eq!(left(&[cron(true), delete("1a2b")]), ["CronCreate"]);

        let tool = |name: &str| left(&[call("x1", name, json!({}), json!({}), "ok")]);
        assert_eq!(tool("mcp__pages__watch"), ["mcp__pages__watch"]);
        assert_eq!(tool("mcp__pages__unwatch"), none);
        assert_eq!(tool("Read"), none);
    }

    #[test]
    fn a_call_that_failed_or_a_subagents_own_call_opens_nothing() {
        let none: [&str; 0] = [];
        let mut failed = call("m1", "Monitor", json!({}), json!("Error"), "no");
        failed[1]["message"]["content"][0]["is_error"] = json!(true);
        assert_eq!(left(&[failed]), none);
        let mut side = call("m2", "Monitor", json!({}), json!({}), "ok");
        side.iter_mut().for_each(|r| r["isSidechain"] = json!(true));
        assert_eq!(left(&[side]), none);
    }

    /// `unfinished` reads the same records; what notices use must not move with it.
    #[test]
    fn the_notice_reading_of_a_mixed_transcript_is_unchanged() {
        let records = [
            vec![started("aaa"), started("bbb"), user(json!(note("aaa")))],
            call(
                "a1",
                "Agent",
                json!({}),
                json!({ "status": "async_launched", "agentId": "g1" }),
                "Async agent launched",
            ),
            call(
                "m1",
                "Monitor",
                json!({}),
                json!({ "taskId": "t1" }),
                "Monitor started (task t1)",
            ),
            call(
                "w1",
                "ScheduleWakeup",
                json!({ "prompt": "p" }),
                json!({}),
                "Next wakeup scheduled",
            ),
            vec![said("m9", "waiting")],
        ]
        .concat();
        let expected = Transcript {
            last_text: "waiting".into(),
            pending: vec!["bbb".into()],
        };
        assert_eq!(parsed(&records), expected);
    }

    #[test]
    fn quoted_and_sidechain_text_moves_no_run() {
        let mut side = user(json!(note("aaa")));
        side["isSidechain"] = json!(true);
        let quoted = result(&format!("grep hit: {RUN_STARTED}zzz"));
        assert_eq!(parsed(&[started("aaa"), quoted, side]).pending, ["aaa"]);
    }

    #[test]
    fn the_last_text_spans_the_records_of_one_message() {
        let tool =
            json!({ "type": "assistant", "message": { "id": "m3", "content": [{ "type": "tool_use", "name": "x" }] } });
        let mut side = said("m4", "a helper's words");
        side["isSidechain"] = json!(true);
        let t = parsed(&[
            said("m1", "early"),
            said("m2", "I could not"),
            said("m2", "finish"),
            tool,
            side,
        ]);
        assert_eq!(t.last_text, "I could not\nfinish");
        assert_eq!(parse("not json\n{\"half\": \"assistant\"").last_text, "");
    }

    #[test]
    fn a_changed_file_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects/-made-up");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("c1.jsonl"), format!("{}\n", said("m1", "one"))).unwrap();
        let path = find(dir.path(), "c1").expect("found");
        assert_eq!(find(dir.path(), "../-made-up/c1"), None);
        assert_eq!(find(dir.path(), ""), None);
        let mut cache = Cache::new();
        assert_eq!(read(&path, "s", &mut cache).unwrap().last_text, "one");
        fs::write(&path, format!("{}\n", said("m2", "two words"))).unwrap();
        assert_eq!(read(&path, "s", &mut cache).unwrap().last_text, "two words");
    }
}
