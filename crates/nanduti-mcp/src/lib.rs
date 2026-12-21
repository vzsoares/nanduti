//! The `agent-manager` MCP server over stdio: newline-delimited JSON-RPC.
//! Tool calls go to the daemon; schemas and texts match agent-manager.

use std::io::{BufRead, Write};

use nanduti_core::paths::Paths;
use nanduti_core::rpc::{Caller, Client, RpcError};
use serde_json::{Value, json};

const TOOLS_ON_REQUEST: &str = include_str!("tools-onrequest.json");
const TOOLS_PROACTIVE: &str = include_str!("tools-proactive.json");
const INSTRUCTIONS_ON_REQUEST: &str = include_str!("instructions-onrequest.txt");
const INSTRUCTIONS_PROACTIVE: &str = include_str!("instructions-proactive.txt");
const LEGACY_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const NEWEST_LEGACY: &str = "2025-11-25";

pub struct Server {
    paths: Paths,
    client: Option<Client>,
    tools: Value,
    instructions: &'static str,
}

impl Server {
    pub fn new(paths: Paths) -> Server {
        let mut s = Server {
            paths,
            client: None,
            tools: Value::Null,
            instructions: INSTRUCTIONS_ON_REQUEST,
        };
        let reply = s.daemon("instructions", json!({})).ok();
        let proactive = reply.as_ref().and_then(|v| v["proactive"].as_bool()).unwrap_or(false);
        let (tools, text) = if proactive {
            (TOOLS_PROACTIVE, INSTRUCTIONS_PROACTIVE)
        } else {
            (TOOLS_ON_REQUEST, INSTRUCTIONS_ON_REQUEST)
        };
        // A daemon from before `limits` enforces the old cap.
        let max = reply
            .and_then(|_| s.daemon("limits", json!({})).ok())
            .and_then(|v| v["json"]["max_message_bytes"].as_u64())
            .unwrap_or(LEGACY_MAX_MESSAGE_BYTES);
        s.tools = serde_json::from_str(&with_limits(tools, max)).unwrap_or(Value::Array(Vec::new()));
        s.instructions = text.trim_end();
        s
    }

    /// One daemon call, reconnecting once if the daemon went away.
    fn daemon(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        for attempt in 0..2 {
            if self.client.is_none() {
                self.client = Some(Client::connect(&self.paths, Caller::from_env())?);
            }
            let Some(c) = self.client.as_mut() else { continue };
            match c.call(method, params.clone()) {
                Err(e)
                    if attempt == 0
                        && (e.message.starts_with("daemon socket") || e.message.contains("closed the connection")) =>
                {
                    self.client = None;
                }
                r => return r,
            }
        }
        Err(RpcError::new("nanduti daemon is unreachable"))
    }

    /// Handle one JSON-RPC message; `None` for notifications.
    pub fn handle(&mut self, msg: &Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg["method"].as_str().unwrap_or_default();
        let id = id?;
        let result = match method {
            "initialize" => {
                let asked = msg["params"]["protocolVersion"].as_str().unwrap_or_default();
                let version = if LEGACY_VERSIONS.contains(&asked) {
                    asked
                } else {
                    NEWEST_LEGACY
                };
                Ok(json!({
                    "capabilities": { "logging": {}, "tools": { "listChanged": true } },
                    "instructions": self.instructions,
                    "protocolVersion": version,
                    "serverInfo": { "name": "agent-manager", "version": env!("CARGO_PKG_VERSION") },
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": self.tools })),
            "tools/call" => self.call_tool(&msg["params"]),
            "logging/setLevel" => Ok(json!({})),
            _ => Err((
                -32601,
                format!("method {} not found", serde_json::to_string(method).unwrap_or_default()),
            )),
        };
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, message)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
            }
        })
    }

    fn call_tool(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params["name"].as_str().unwrap_or_default();
        let Some(tool) = self
            .tools
            .as_array()
            .and_then(|t| t.iter().find(|t| t["name"] == name))
            .cloned()
        else {
            return Err((
                -32602,
                format!("unknown tool {}", serde_json::to_string(name).unwrap_or_default()),
            ));
        };
        let args = match &params["arguments"] {
            Value::Null => json!({}),
            v => v.clone(),
        };
        if let Err(e) = validate(&tool["inputSchema"], &args) {
            return Ok(error_result(&format!("validating \"arguments\": {e}")));
        }
        match self.daemon("tool", json!({ "name": name, "arguments": args })) {
            Ok(r) => {
                let mut out = json!({ "content": [{ "type": "text", "text": r["text"] }] });
                if let Some(s) = r.get("structured") {
                    out["structuredContent"] = fit_schema(&tool["outputSchema"], s.clone());
                }
                Ok(out)
            }
            Err(e) => Ok(error_result(&e.message)),
        }
    }
}

const LEGACY_MAX_MESSAGE_BYTES: u64 = 8000;

fn with_limits(tools: &str, max_message_bytes: u64) -> String {
    tools.replace("{max_message_bytes}", &max_message_bytes.to_string())
}

/// Drop fields a closed output schema does not list: a daemon newer than
/// this process may add some, and clients reject unlisted ones.
fn fit_schema(schema: &Value, mut v: Value) -> Value {
    if schema["additionalProperties"] == false
        && let (Some(props), Some(obj)) = (schema["properties"].as_object(), v.as_object_mut())
    {
        obj.retain(|k, _| props.contains_key(k));
    }
    v
}

fn error_result(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_ok(want: &str, v: &Value) -> bool {
    let got = type_name(v);
    got == want || (want == "number" && got == "integer")
}

/// The subset of JSON Schema the tool schemas use.
pub fn validate(schema: &Value, v: &Value) -> Result<(), String> {
    check(schema, v, "root")
}

fn check(schema: &Value, v: &Value, at: &str) -> Result<(), String> {
    let wants: Vec<&str> = match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !wants.is_empty() && !wants.iter().any(|w| type_ok(w, v)) {
        return Err(format!(
            "validating {at}: type: {v} has type {:?}, want {:?}",
            type_name(v),
            wants.join(" or ")
        ));
    }
    if let (Some(allowed), Some(s)) = (schema["enum"].as_array(), v.as_str())
        && !allowed.iter().any(|a| a == s)
    {
        return Err(format!(
            "validating {at}: enum: {v} does not equal any of: {}",
            Value::Array(allowed.clone())
        ));
    }
    if let Value::Object(map) = v {
        let props = schema["properties"].as_object();
        if let Some(req) = schema["required"].as_array() {
            let missing: Vec<&str> = req
                .iter()
                .filter_map(Value::as_str)
                .filter(|k| !map.contains_key(*k))
                .collect();
            if !missing.is_empty() {
                return Err(format!(
                    "validating {at}: required: missing properties: {}",
                    json!(missing)
                ));
            }
        }
        if schema["additionalProperties"] == json!(false) {
            let extra: Vec<&String> = map
                .keys()
                .filter(|k| props.is_none_or(|p| !p.contains_key(*k)))
                .collect();
            if !extra.is_empty() {
                return Err(format!(
                    "validating {at}: unexpected additional properties {}",
                    json!(extra)
                ));
            }
        }
        if let Some(props) = props {
            for (k, sub) in props {
                if let Some(val) = map.get(k) {
                    check(sub, val, &format!("/properties/{k}"))?;
                }
            }
        }
    }
    if let (Value::Array(items), Some(item_schema)) = (v, schema.get("items")) {
        for (i, item) in items.iter().enumerate() {
            check(item_schema, item, &format!("{at}/items/{i}"))?;
        }
    }
    Ok(())
}

/// Serve stdin to stdout until EOF.
pub fn run(paths: &Paths) -> Result<(), String> {
    let mut server = Server::new(paths.clone());
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(batch)) => {
                let replies: Vec<Value> = batch.iter().filter_map(|m| server.handle(m)).collect();
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            Ok(msg) => server.handle(&msg),
            Err(e) => {
                Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } }))
            }
        };
        if let Some(r) = reply {
            writeln!(out, "{r}").map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Value {
        let tools: Value = serde_json::from_str(TOOLS_ON_REQUEST).expect("tools json");
        tools
            .as_array()
            .expect("array")
            .iter()
            .find(|t| t["name"] == name)
            .expect("tool")
            .clone()
    }

    #[test]
    fn validation_messages_match_upstream() {
        let task = tool("task");
        assert_eq!(
            validate(&task["inputSchema"], &json!({})).unwrap_err(),
            "validating root: required: missing properties: [\"action\"]"
        );
        assert_eq!(
            validate(&task["inputSchema"], &json!({ "action": "list", "extra": 1 })).unwrap_err(),
            "validating root: unexpected additional properties [\"extra\"]"
        );
        assert!(validate(&tool("read_session")["inputSchema"], &json!({ "session_id": 123 })).is_err());
        assert!(
            validate(
                &tool("task")["inputSchema"],
                &json!({ "action": "list", "depends_on": null })
            )
            .is_ok()
        );
    }

    #[test]
    fn send_session_names_the_daemon_limit() {
        for file in [TOOLS_ON_REQUEST, TOOLS_PROACTIVE] {
            let tools: Value = serde_json::from_str(&with_limits(file, 65536)).expect("tools json");
            let send = tools
                .as_array()
                .expect("array")
                .iter()
                .find(|t| t["name"] == "send_session")
                .expect("send_session");
            let about = send["description"].as_str().expect("description");
            assert!(about.contains("a message over 65536 bytes"), "{about}");
            assert!(!tools.to_string().contains("{max_message_bytes}"));
        }
    }

    #[test]
    fn structured_output_keeps_only_schema_fields() {
        let schema = &tool("message_status")["outputSchema"];
        let v = fit_schema(schema, json!({ "message_id": 1, "state": "queued", "newer": true }));
        assert_eq!(v, json!({ "message_id": 1, "state": "queued" }));
        let open = json!({ "type": "object" });
        assert_eq!(fit_schema(&open, json!({ "x": 1 })), json!({ "x": 1 }));
    }

    #[test]
    fn message_status_keeps_queue_position() {
        for file in [TOOLS_ON_REQUEST, TOOLS_PROACTIVE] {
            let tools: Value = serde_json::from_str(file).expect("tools json");
            let schema = tools
                .as_array()
                .expect("array")
                .iter()
                .find(|t| t["name"] == "message_status")
                .map(|t| t["outputSchema"].clone())
                .expect("message_status");
            let v = fit_schema(
                &schema,
                json!({ "message_id": 1, "state": "queued", "queue_position": 2 }),
            );
            assert_eq!(v["queue_position"], 2);
        }
    }

    #[test]
    fn initialize_echoes_legacy_versions() {
        let dir = std::env::temp_dir().join(format!("nanduti-mcp-test-{}", std::process::id()));
        let mut s = Server {
            paths: Paths {
                home: dir,
                socket_name: "unused".into(),
            },
            client: None,
            tools: serde_json::from_str(TOOLS_ON_REQUEST).expect("tools"),
            instructions: INSTRUCTIONS_ON_REQUEST.trim_end(),
        };
        let init = |s: &mut Server, v: &str| {
            s.handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": v } }))
                .expect("reply")["result"]["protocolVersion"]
                .clone()
        };
        assert_eq!(init(&mut s, "2024-11-05"), "2024-11-05");
        assert_eq!(init(&mut s, "2099-01-01"), NEWEST_LEGACY);
        assert!(
            s.handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
                .is_none()
        );
        let unknown =
            s.handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "nope" } }));
        assert_eq!(unknown.expect("reply")["error"]["code"], -32602);
        let listed = s
            .handle(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }))
            .expect("reply");
        assert_eq!(listed["result"]["tools"].as_array().map(Vec::len), Some(30));
    }
}
