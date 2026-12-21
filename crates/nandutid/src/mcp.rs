//! MCP tools as daemon calls. The bridge validates arguments against the
//! tool schemas; this maps each tool to its op and shapes the result.

use std::sync::Arc;

use nanduti_core::rpc::{RpcError, RpcResult};
use serde_json::{Value, json};

use crate::Daemon;
use crate::ops::{self, Ctx, go_quote};

struct Route {
    tool: &'static str,
    op: &'static str,
    /// Key the op's array result is wrapped under.
    wrap: Option<&'static str>,
    structured: bool,
}

const ROUTES: &[Route] = &[
    Route {
        tool: "archive_self",
        op: "archive-self",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "archive_session",
        op: "archive",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "cancel_message",
        op: "cancel-message",
        wrap: None,
        structured: false,
    },
    Route {
        tool: "close_terminal",
        op: "terminal.close",
        wrap: None,
        structured: false,
    },
    Route {
        tool: "create_group",
        op: "create-group",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "create_session",
        op: "spawn",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "create_terminal",
        op: "terminal.create",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "delete_group",
        op: "delete-group",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "delete_session",
        op: "delete",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "focus_session",
        op: "focus",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "interrupt_session",
        op: "interrupt",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "kill_self",
        op: "kill-self",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "kill_session",
        op: "kill",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "list_groups",
        op: "groups",
        wrap: Some("groups"),
        structured: true,
    },
    Route {
        tool: "list_reservations",
        op: "reservations",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "list_sessions",
        op: "sessions",
        wrap: Some("sessions"),
        structured: true,
    },
    Route {
        tool: "list_terminals",
        op: "terminal.list",
        wrap: Some("terminals"),
        structured: true,
    },
    Route {
        tool: "message_status",
        op: "message-status",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "move_session",
        op: "move",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "read_session",
        op: "read",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "read_terminal",
        op: "terminal.read",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "release_files",
        op: "release-files",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "rename",
        op: "rename",
        wrap: None,
        structured: false,
    },
    Route {
        tool: "reserve_files",
        op: "reserve",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "review",
        op: "review",
        wrap: None,
        structured: false,
    },
    Route {
        tool: "review_comment",
        op: "review-comment",
        wrap: None,
        structured: false,
    },
    Route {
        tool: "revive_session",
        op: "revive",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "send_session",
        op: "send",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "send_terminal",
        op: "terminal.send",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "task",
        op: "task",
        wrap: None,
        structured: true,
    },
    Route {
        tool: "wait_for_session",
        op: "wait",
        wrap: None,
        structured: true,
    },
];

/// `{name, arguments}` → `{text, structured?}`; a refused call is an RPC error
/// the bridge turns into an `isError` result.
pub fn call(d: &Arc<Daemon>, ctx: &Ctx, p: &Value) -> RpcResult {
    let name = p["name"].as_str().unwrap_or_default();
    let route = ROUTES
        .iter()
        .find(|r| r.tool == name)
        .ok_or_else(|| RpcError::new(format!("unknown tool {}", go_quote(name))))?;
    ctx.require_caller(d)?;
    let args = match &p["arguments"] {
        Value::Null => json!({}),
        v => v.clone(),
    };
    let r = ops::cli(d, ctx, route.op, &args)?;
    let text = r["text"].as_str().unwrap_or_default().to_string();
    let mut reply = json!({ "text": text });
    if route.structured {
        let body = r["json"].clone();
        reply["structured"] = match route.wrap {
            Some(k) => json!({ k: body }),
            None if body.is_null() => json!({}),
            None => body,
        };
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_tool_has_a_route() {
        for file in [
            include_str!("../../nanduti-mcp/src/tools-onrequest.json"),
            include_str!("../../nanduti-mcp/src/tools-proactive.json"),
        ] {
            let tools: Value = serde_json::from_str(file).expect("tools json");
            let names: Vec<&str> = tools
                .as_array()
                .expect("array")
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect();
            assert_eq!(names.len(), ROUTES.len());
            for n in names {
                let r = ROUTES
                    .iter()
                    .find(|r| r.tool == n)
                    .unwrap_or_else(|| panic!("no route for {n}"));
                let tool = tools
                    .as_array()
                    .expect("array")
                    .iter()
                    .find(|t| t["name"] == n)
                    .expect("tool");
                assert_eq!(tool.get("outputSchema").is_some(), r.structured, "{n}");
            }
        }
    }
}
