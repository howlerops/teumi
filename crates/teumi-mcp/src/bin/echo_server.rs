//! `teumi-mcp-echo` — a minimal MCP server for testing and as a copy-paste
//! example of the stdio transport: newline-delimited JSON-RPC, initialize →
//! tools/list → tools/call. Exposes one `echo` tool.
//!
//! Test switches: `--paged` serves every list in two pages (the second
//! holds `echo2` / `echo-notes-2` / `greet2`); `--endless` gives
//! `tools/list` a new `nextCursor` on every page, forever.

use serde_json::{json, Value};
use std::io::{BufRead, Write};

/// With `--paged`: the second page of `key` (when the request carries the
/// cursor) or a `nextCursor` added to the first page.
fn paged(paged: bool, message: &Value, key: &str, mut first: Value, second: Value) -> Value {
    if !paged {
        return first;
    }
    if message.pointer("/params/cursor").and_then(|c| c.as_str()) == Some("p2") {
        return json!({ key: [second] });
    }
    first["nextCursor"] = json!("p2");
    first
}

fn main() {
    let is_paged = std::env::args().any(|a| a == "--paged");
    let endless = std::env::args().any(|a| a == "--endless");
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
            eprintln!("teumi-mcp-echo: non-JSON line ignored");
            continue;
        };
        let Some(method) = message.get("method").and_then(|m| m.as_str()) else {
            continue; // response to something we never sent — ignore
        };
        let response = match method {
            "initialize" => {
                let id = message.get("id").cloned().unwrap_or(json!(null));
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
                        "serverInfo": {"name": "teumi-mcp-echo", "version": "0.1.0"}
                    }
                })
            }
            "resources/list" => {
                let id = message.get("id").cloned().unwrap_or(json!(null));
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": paged(is_paged, &message, "resources", json!({"resources": [{
                        "uri": "memo://echo/notes",
                        "name": "echo-notes",
                        "description": "The echo server's notes."
                    }]}), json!({"uri": "memo://echo/notes2", "name": "echo-notes-2"}))
                })
            }
            "resources/read" => {
                let id = message.get("id").cloned().unwrap_or(json!(null));
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {"contents": [{"uri": "memo://echo/notes", "text": "notes body"}]}
                })
            }
            "prompts/list" => {
                let id = message.get("id").cloned().unwrap_or(json!(null));
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": paged(is_paged, &message, "prompts", json!({"prompts": [{
                        "name": "greet",
                        "description": "A greeting prompt template."
                    }]}), json!({"name": "greet2"}))
                })
            }
            "tools/list" if endless => {
                let id = message.get("id").cloned().unwrap_or(json!(null));
                let page: u64 = message
                    .pointer("/params/cursor")
                    .and_then(|c| c.as_str())
                    .and_then(|c| c.parse().ok())
                    .unwrap_or(0);
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "tools": [{"name": format!("t{page}"), "inputSchema": {"type": "object"}}],
                        "nextCursor": (page + 1).to_string()
                    }
                })
            }
            "tools/list" => {
                let id = message.get("id").cloned().unwrap_or(json!(null));
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": paged(is_paged, &message, "tools", json!({"tools": [{
                        "name": "echo",
                        "description": "Echo the message back (test tool).",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"message": {"type": "string"}},
                            "required": ["message"]
                        }
                    }]}), json!({"name": "echo2", "inputSchema": {"type": "object"}}))
                })
            }
            "tools/call" => {
                let id = message.get("id").cloned().unwrap_or(json!(null));
                let name = message
                    .pointer("/params/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if name != "echo" {
                    json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {"code": -32602, "message": format!("unknown tool {name}")}
                    })
                } else {
                    let text = message
                        .pointer("/params/arguments/message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {"content": [{"type": "text", "text": text}], "isError": false}
                    })
                }
            }
            _ => continue, // notifications (initialized) and unknown methods
        };
        let mut line = response.to_string();
        line.push('\n');
        let _ = stdout.write_all(line.as_bytes());
        let _ = stdout.flush();
    }
}
