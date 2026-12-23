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
