//! Minimal stdio MCP server used by the e2e test suite (`tests/mcp_stdio_e2e.rs`).
//!
//! Speaks newline-delimited JSON-RPC over stdin/stdout and implements just
//! enough of the modern and legacy MCP revisions to exercise the client stack:
//! `server/discover`, `initialize`, `tools/list`, `tools/call` (echo), `prompts/list`,
//! `resources/list`, `resources/read`, and `ping`. Not shipped to users.
use std::io::{BufRead, Write};

use serde_json::{json, Value};

fn response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn handle_request(method: &str, params: &Value, id: Value, legacy: bool) -> Value {
    let modern = !legacy;
    if modern && params["_meta"]["io.modelcontextprotocol/protocolVersion"] != "2026-07-28" {
        return error_response(id, -32602, "missing modern protocol metadata");
    }
    match method {
        "server/discover" if modern => response(
            id,
            json!({
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}, "prompts": {}, "resources": {}},
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "refact-mcp-echo-server", "version": "1.0.0"}},
            }),
        ),
        "initialize" if legacy => response(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {},
                    "prompts": {},
                    "resources": {}
                },
                "serverInfo": { "name": "refact-mcp-echo-server", "version": "1.0.0" }
            }),
        ),
        "ping" => response(id, json!({})),
        "tools/list" => response(
            id,
            json!({
                "tools": [{
                    "name": "echo",
                    "description": "Echoes the input text back",
                    "inputSchema": {
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "required": ["text"]
                    }
                }]
            }),
        ),
        "tools/call" => {
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if tool_name != "echo" {
                return error_response(id, -32602, "unknown tool");
            }
            let text = params
                .get("arguments")
                .and_then(|a| a.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            response(
                id,
                json!({
                    "content": [{ "type": "text", "text": format!("echo: {}", text) }],
                    "isError": false
                }),
            )
        }
        "prompts/list" => response(
            id,
            json!({
                "prompts": [{
                    "name": "greet",
                    "description": "A test prompt",
                    "arguments": [{ "name": "name", "required": true }]
                }]
            }),
        ),
        "resources/list" => response(
            id,
            json!({
                "resources": [{
                    "uri": "echo://readme",
                    "name": "readme",
                    "mimeType": "text/plain"
                }]
            }),
        ),
        "resources/read" => response(
            id,
            json!({
                "contents": [{
                    "uri": "echo://readme",
                    "mimeType": "text/plain",
                    "text": "echo server readme"
                }]
            }),
        ),
        _ => error_response(id, -32601, "method not found"),
    }
}

fn main() {
    let mode = std::env::args().nth(1);
    let legacy = matches!(mode.as_deref(), Some("--legacy" | "--legacy-silent"));
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(_) => continue,
        };
        let method = message.get("method").and_then(|m| m.as_str()).unwrap_or("");
        match message.get("id") {
            Some(id) if !id.is_null() => {
                let params = message.get("params").cloned().unwrap_or(json!({}));
                if mode.as_deref() == Some("--legacy-silent") && method == "server/discover" {
                    continue;
                }
                let mut reply = handle_request(method, &params, id.clone(), legacy);
                if !legacy {
                    if let Some(result) = reply.get_mut("result").and_then(Value::as_object_mut) {
                        result.entry("resultType").or_insert(json!("complete"));
                    }
                }
                let mut out = stdout.lock();
                if serde_json::to_writer(&mut out, &reply).is_ok() {
                    let _ = out.write_all(b"\n");
                    let _ = out.flush();
                }
            }
            _ => {
                // Notifications (e.g. notifications/initialized) need no reply.
            }
        }
    }
}
