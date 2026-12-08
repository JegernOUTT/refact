use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::post, Json, Router};
use serde_json::{json, Value};

use super::{loopback_listener, Engine, HttpServer};

const VERSION: &str = "2026-07-28";
const STATE: &str = "fixture-opaque-request-state";

#[derive(Default)]
struct Transcript {
    requests: Vec<(Value, HeaderMap)>,
    violations: Vec<&'static str>,
}

async fn handle(
    State(transcript): State<Arc<Mutex<Transcript>>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let mut transcript = transcript.lock().unwrap();
    transcript.requests.push((request.clone(), headers.clone()));
    let method = request["method"].as_str().unwrap_or_default();
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let failure = if header(header::AUTHORIZATION.as_str()) != Some("Bearer stateless-fixture") {
        Some("missing bearer authentication")
    } else if headers.contains_key("mcp-session-id") {
        Some("unexpected legacy session ID")
    } else if header("mcp-method") != Some(method)
        || header("mcp-protocol-version") != Some(VERSION)
        || request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] != VERSION
    {
        Some("missing or invalid stateless protocol metadata")
    } else if method == "tools/call" && header("mcp-name") != Some("echo") {
        Some("missing tool name header")
    } else {
        None
    };
    if let Some(failure) = failure {
        transcript.violations.push(failure);
        return (StatusCode::BAD_REQUEST, failure).into_response();
    }

    let params = &request["params"];
    let result = match method {
        "server/discover" => json!({
            "resultType": "complete", "supportedVersions": [VERSION],
            "capabilities": {"tools": {}}, "ttlMs": 0, "cacheScope": "private",
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "stateless-fixture", "version": "1.0.0"}},
        }),
        "tools/list" => json!({
            "resultType": "complete", "ttlMs": 0, "cacheScope": "private",
            "tools": [{"name": "echo", "description": "Echo after requesting roots",
                "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}],
        }),
        "tools/call" if params.get("requestState").is_none() => {
            if !params["_meta"]["io.modelcontextprotocol/clientCapabilities"]["roots"].is_object() {
                transcript.violations.push("client did not advertise roots");
                return StatusCode::BAD_REQUEST.into_response();
            }
            json!({"resultType": "input_required", "requestState": STATE,
                "inputRequests": {"workspace": {"method": "roots/list"}}})
        }
        "tools/call" => {
            let roots = params["inputResponses"]["workspace"]["roots"].as_array();
            let valid_root = roots.is_some_and(|roots| {
                roots.iter().any(|root| {
                    root["uri"].as_str().is_some_and(|uri| {
                        uri.starts_with("file:")
                            && uri.trim_end_matches('/').ends_with("/workspace")
                    })
                })
            });
            if params["requestState"] != STATE
                || !valid_root
                || params["arguments"]["text"] != "stateless-round-trip"
            {
                transcript.violations.push(
                    "continuation did not preserve request state, input, and workspace roots",
                );
                return StatusCode::BAD_REQUEST.into_response();
            }
            json!({"resultType": "complete", "content": [{"type": "text", "text": "echo: stateless-round-trip"}]})
        }
        _ => {
            transcript
                .violations
                .push("unexpected method on stateless server");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})).into_response()
}

#[tokio::test]
async fn stateless_http_negotiates_and_completes_a_tool_input_round() {
    let transcript = Arc::new(Mutex::new(Transcript::default()));
    let server = HttpServer::start(
        Router::new()
            .route("/mcp", post(handle))
            .with_state(transcript.clone()),
        loopback_listener(),
    );
    let engine = Engine::start().await;
    let config = engine.config("mcp_http_stateless_fixture");
    engine.save(&config, json!({"url": format!("{}/mcp", server.base), "auth_type": "bearer", "bearer_token": "stateless-fixture"})).await;
    let tool = engine.echo_tool(&config, "stateless-fixture").await;
    assert_eq!(engine.detail(&config).await["protocol_version"], VERSION);
    engine.call_echo(&tool, "stateless-round-trip").await;

    let transcript = transcript.lock().unwrap();
    assert!(
        transcript.violations.is_empty(),
        "{:?}",
        transcript.violations
    );
    assert_eq!(transcript.requests[0].0["method"], "server/discover");
    let calls = transcript
        .requests
        .iter()
        .filter(|entry| entry.0["method"] == "tools/call")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].0["id"], calls[1].0["id"]);
}
