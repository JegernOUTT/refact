use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::Event;
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use futures::stream;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::{loopback_listener, HttpServer};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Transport {
    Http,
    Sse,
}

impl Transport {
    pub(super) fn config_name(self) -> &'static str {
        match self {
            Self::Http => "mcp_http_auth_fixture",
            Self::Sse => "mcp_sse_auth_fixture",
        }
    }

    pub(super) fn path(self) -> &'static str {
        match self {
            Self::Http => "/mcp",
            Self::Sse => "/sse",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Auth {
    None,
    Header,
    Bearer,
    Machine,
}

impl Auth {
    pub(super) fn settings(self) -> Value {
        match self {
            Self::None => json!({"auth_type": "none"}),
            Self::Header => {
                json!({"auth_type": "none", "headers": {"X-MCP-Fixture-Key": "fixture-header-value"}})
            }
            Self::Bearer => json!({"auth_type": "bearer", "bearer_token": "fixture-bearer-token"}),
            Self::Machine => unreachable!("machine settings include the fixture's token endpoint"),
        }
    }

    pub(super) fn credential(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Header => Some("fixture-header-value"),
            Self::Bearer => Some("Bearer fixture-bearer-token"),
            Self::Machine => unreachable!("machine credentials change with each grant"),
        }
    }
}

struct Observation {
    method: String,
    credential: Option<String>,
    accepted: bool,
}

#[derive(Default)]
struct Transcript {
    observations: Vec<Observation>,
    grants: Vec<BTreeMap<String, String>>,
    issued: BTreeMap<String, Instant>,
    streams: SseStreams,
}

#[derive(Clone)]
struct FixtureState {
    auth: Auth,
    resource: String,
    transcript: Arc<Mutex<Transcript>>,
}

pub(super) struct McpFixture {
    server: HttpServer,
    state: FixtureState,
}

impl McpFixture {
    pub(super) fn start(transport: Transport, auth: Auth) -> Self {
        let listener = loopback_listener();
        let state = FixtureState {
            auth,
            resource: format!(
                "http://{}{}",
                listener.local_addr().unwrap(),
                transport.path()
            ),
            transcript: Arc::default(),
        };
        let router = match transport {
            Transport::Http => Router::new().route(transport.path(), post(http_message)),
            Transport::Sse => Router::new()
                .route(transport.path(), get(open_sse))
                .route("/messages/:stream_id", post(sse_message)),
        };
        let router = router
            .route("/token", post(machine_token))
            .with_state(state.clone());
        Self {
            server: HttpServer::start(router, listener),
            state,
        }
    }

    pub(super) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.server.base)
    }

    pub(super) fn resource(&self) -> &str {
        &self.state.resource
    }

    pub(super) fn assert_accepted(&self, method: &str, credential: Option<&str>) {
        let transcript = self.state.transcript.lock().unwrap();
        assert!(
            transcript.observations.iter().any(|request| {
                request.accepted
                    && request.method == method
                    && request.credential.as_deref() == credential
            }),
            "fixture never accepted {method} with {credential:?}"
        );
    }

    pub(super) fn accepted_count(&self, method: &str) -> usize {
        self.state
            .transcript
            .lock()
            .unwrap()
            .observations
            .iter()
            .filter(|request| request.accepted && request.method == method)
            .count()
    }

    pub(super) fn assert_no_denials(&self) {
        let transcript = self.state.transcript.lock().unwrap();
        let denials: Vec<_> = transcript
            .observations
            .iter()
            .filter(|request| !request.accepted)
            .map(|request| (&request.method, &request.credential))
            .collect();
        assert!(
            denials.is_empty(),
            "unexpected authentication failures: {denials:?}"
        );
    }

    pub(super) fn assert_machine_grants(&self, count: usize) -> Instant {
        let transcript = self.state.transcript.lock().unwrap();
        let expected = machine_grant(&self.state.resource);
        assert_eq!(
            transcript.grants,
            vec![expected; count],
            "unexpected machine token exchanges"
        );
        transcript.issued[&format!("Bearer machine-{count}")]
    }
}

fn machine_grant(resource: &str) -> BTreeMap<String, String> {
    [
        ("grant_type", "client_credentials"),
        ("client_id", "machine-client"),
        ("client_secret", "machine-secret"),
        ("scope", "read write"),
        ("resource", resource),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

async fn machine_token(
    State(state): State<FixtureState>,
    Form(form): Form<BTreeMap<String, String>>,
) -> Response {
    let mut transcript = state.transcript.lock().unwrap();
    let accepted = state.auth == Auth::Machine && form == machine_grant(&state.resource);
    transcript.grants.push(form);
    if !accepted {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_request"})),
        )
            .into_response();
    }
    let generation = transcript.grants.len();
    let access_token = format!("machine-{generation}");
    let expires_in = if generation == 1 { 4 } else { 3600 };
    transcript.issued.insert(
        format!("Bearer {access_token}"),
        Instant::now() + Duration::from_secs(expires_in),
    );
    Json(json!({"access_token": access_token, "token_type": "Bearer", "expires_in": expires_in}))
        .into_response()
}

fn authorize(state: &FixtureState, headers: &HeaderMap, method: &str) -> bool {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let custom = headers
        .get("x-mcp-fixture-key")
        .and_then(|value| value.to_str().ok());
    let mut transcript = state.transcript.lock().unwrap();
    let (credential, accepted) = match state.auth {
        Auth::None => (
            authorization.or(custom),
            authorization.is_none() && custom.is_none(),
        ),
        Auth::Header => (
            custom,
            authorization.is_none() && custom == Auth::Header.credential(),
        ),
        Auth::Bearer => (
            authorization,
            custom.is_none() && authorization == Auth::Bearer.credential(),
        ),
        Auth::Machine => (
            authorization,
            custom.is_none()
                && authorization.is_some_and(|token| {
                    transcript
                        .issued
                        .get(token)
                        .is_some_and(|expiry| Instant::now() < *expiry)
                }),
        ),
    };
    transcript.observations.push(Observation {
        method: method.to_owned(),
        credential: credential.map(str::to_owned),
        accepted,
    });
    accepted
}

fn denied() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer error=\"invalid_token\"")],
    )
        .into_response()
}

async fn http_message(
    State(state): State<FixtureState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorize(&state, &headers, method(&body)) {
        return denied();
    }
    rpc_reply(&body).map_or_else(
        || StatusCode::ACCEPTED.into_response(),
        |value| Json(value).into_response(),
    )
}

async fn open_sse(State(state): State<FixtureState>, headers: HeaderMap) -> Response {
    if !authorize(&state, &headers, "sse/get") {
        return denied();
    }
    state.transcript.lock().unwrap().streams.open()
}

async fn sse_message(
    State(state): State<FixtureState>,
    Path(id): Path<usize>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorize(&state, &headers, method(&body)) {
        return denied();
    }
    state.transcript.lock().unwrap().streams.reply(id, &body)
}

#[derive(Default)]
pub(super) struct SseStreams(Vec<mpsc::UnboundedSender<Event>>);

impl SseStreams {
    pub(super) fn open(&mut self) -> Response {
        let (tx, rx) = mpsc::unbounded_channel();
        let stream_id = self.0.len();
        tx.send(
            Event::default()
                .event("endpoint")
                .data(format!("/messages/{stream_id}")),
        )
        .unwrap();
        self.0.push(tx);
        Sse::new(stream::unfold(rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|event| (Ok::<_, Infallible>(event), rx))
        }))
        .into_response()
    }

    pub(super) fn reply(&self, id: usize, body: &Value) -> Response {
        let Some(tx) = self.0.get(id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if let Some(value) = rpc_reply(body) {
            if tx
                .send(Event::default().event("message").data(value.to_string()))
                .is_err()
            {
                return StatusCode::GONE.into_response();
            }
        }
        StatusCode::ACCEPTED.into_response()
    }
}

pub(super) fn method(request: &Value) -> &str {
    request["method"].as_str().unwrap_or("")
}

pub(super) fn rpc_reply(request: &Value) -> Option<Value> {
    let id = request.get("id")?;
    let result = match method(request) {
        "initialize" => json!({
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "auth-fixture", "version": "1.0.0"},
        }),
        "tools/list" => json!({"tools": [{
            "name": "echo", "description": "Echo the provided text",
            "inputSchema": {"type":"object", "properties":{"text":{"type":"string"}}, "required":["text"]},
        }]}),
        "tools/call" if request["params"]["name"] == "echo" => {
            let input = request["params"]["arguments"]["text"].as_str()?;
            json!({"content":[{"type":"text", "text":format!("echo: {input}")}], "isError":false})
        }
        "ping" => json!({}),
        _ => {
            return Some(
                json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not found"}}),
            )
        }
    };
    Some(json!({"jsonrpc":"2.0", "id":id, "result":result}))
}
