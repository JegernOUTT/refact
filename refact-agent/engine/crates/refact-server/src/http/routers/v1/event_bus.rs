use std::convert::Infallible;
use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use hyper::body::HttpBody;
use axum::response::{sse::Event, IntoResponse, Response, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use refact_runtime_api::event_bus::{
    AckRequest, Closing, ControlEnvelope, ControlRecord, ControlRequest, ErrorCode, Scope,
    TopicKey, WireRecord, MAX_ACK_BYTES, MAX_CONTROL_BYTES, MAX_RECORD_BYTES,
};

use refact_lsp::http::multiuser::RequestIdentity;
use refact_runtime_api::caller::{Caller, MultiUserMode};

use crate::app_state::AppState;
use crate::event_bus::hub::{Connection, Limits, Partition, Principal, BROKER_MAX_CONTROL_BYTES};
use crate::event_bus::adapters::Admission;
use crate::event_bus::{self, stream_access, validate_project_key};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/event-bus", get(stream))
        .route(
            "/event-bus/control",
            post(control).layer(DefaultBodyLimit::max(BROKER_MAX_CONTROL_BYTES)),
        )
        .route(
            "/event-bus/ack",
            post(ack).layer(DefaultBodyLimit::max(MAX_ACK_BYTES)),
        )
}

fn response_with_guard(
    mut connection: Connection,
    app: AppState,
    identity: Option<RequestIdentity>,
    guard: impl Send + 'static,
) -> Response {
    let access = identity
        .map(|identity| stream_access::Guard::start(app.clone(), identity, connection.id()));
    let mut shutdown = connection.shutdown_receiver();
    let stream = async_stream::stream! {
        let _keep_alive = guard;
        loop {
            let line = tokio::select! {
                biased;
                _ = async { drop(shutdown.wait_for(|closed| *closed).await) } => {
                    let closing = WireRecord::Control(ControlEnvelope::new(ControlRecord::Closing(Closing { code: ErrorCode::Shutdown })));
                    if let Ok(line) = serde_json::to_string(&closing) {
                        yield Ok::<_, Infallible>(Event::default().data(line));
                    }
                    break;
                }
                next = async {
                    loop {
                        let (line, meta) = connection.next_line_with_cursor().await?;
                        let Some((key, cursor)) = meta else { return Some(line) };
                        let allowed = match &access {
                            Some((guard, _)) => guard.deliver(&key, &cursor).await,
                            None if event_bus::hub::scoped_list(&key) => {
                                let Some(cut) = app.gcx.event_bus.list_audience(&key, &cursor) else { continue };
                                if !cut.allows(&key) || !cut.sources_current(&app) { continue; }
                                match cut.check_authorization(&app).await {
                                    Ok(()) => cut.sources_current(&app)
                                        && app.gcx.event_bus.cursor(&Partition::Project, &key).as_ref() == Some(&cursor)
                                        && app.gcx.event_bus.subscribed(connection.id(), &key),
                                    Err(ErrorCode::Unavailable) => {
                                        if cut.sources_current(&app)
                                            && app.gcx.event_bus.cursor(&Partition::Project, &key).as_ref() == Some(&cursor)
                                        {
                                            app.gcx.event_bus.restart_connection(connection.id());
                                        }
                                        false
                                    }
                                    Err(_) => false,
                                }
                            }
                            None => true,
                        };
                        if allowed { return Some(line); }
                    }
                } => match next { Some(line) => line, None => break },
            };
            if line.len() > MAX_RECORD_BYTES { break; }
            yield Ok::<_, Infallible>(Event::default().data(line));
        }
    };
    let mut response = Sse::new(stream).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store, no-transform"),
    );
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

pub(crate) fn error(code: ErrorCode) -> Response {
    let status = match code {
        ErrorCode::Unauthorized | ErrorCode::Revoked => StatusCode::FORBIDDEN,
        ErrorCode::UnsupportedTopic | ErrorCode::InvalidScope | ErrorCode::InvalidControl => {
            StatusCode::BAD_REQUEST
        }
        ErrorCode::StaleRequest => StatusCode::CONFLICT,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::Unavailable | ErrorCode::Shutdown | ErrorCode::SlowConsumer => {
            StatusCode::SERVICE_UNAVAILABLE
        }
    };
    (status, Json(serde_json::json!({"code": code}))).into_response()
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Access {
    Operator,
    Broker,
    Observation,
}

fn request_principal(
    app: &AppState,
    parts: &axum::http::request::Parts,
) -> Result<(Principal, Access, RequestIdentity), ErrorCode> {
    let identity = parts
        .extensions
        .get::<RequestIdentity>()
        .cloned()
        .ok_or(ErrorCode::Unauthorized)?;
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0);
    let (mut principal, access) = principal(app, &parts.headers, peer, &identity)?;
    if access != Access::Broker && !crate::wiring::integrations::browser_caller_trusted(app, parts)
    {
        principal = principal.restrict_browser_topics();
    }
    Ok((principal, access, identity))
}

fn principal(
    app: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    identity: &RequestIdentity,
) -> Result<(Principal, Access), ErrorCode> {
    if let Some(observation) = headers.get("x-refact-observation") {
        if observation != "1"
            || (identity.mode == MultiUserMode::On
                && (identity.caller != Caller::Owner
                    || !peer.is_some_and(|addr| addr.ip().is_loopback())))
            || app.gcx.cmdline.daemon_auth_token.is_some()
            || !app.gcx.cmdline.project_id.is_empty()
            || headers.contains_key(header::AUTHORIZATION)
        {
            return Err(ErrorCode::Unauthorized);
        }
        return Ok((
            Principal::new(format!("observation:{}", identity.principal_id())),
            Access::Observation,
        ));
    }
    if peer.is_some_and(|a| a.ip().is_loopback())
        && crate::host::auth_tokens::bearer_token_from_headers(headers)
            .is_some_and(event_bus::broker_authorized)
    {
        return Ok((
            Principal::new("supervised-worker-broker".into()),
            Access::Broker,
        ));
    }
    super::work::authorize(app, headers).map_err(|_| ErrorCode::Unauthorized)?;
    if identity.caller == Caller::Unauthenticated
        || (stream_access::member(identity).is_some()
            && (identity.project.is_none() || identity.root.is_none()))
    {
        return Err(ErrorCode::Unauthorized);
    }
    Ok((Principal::new(identity.principal_id()), Access::Operator))
}

async fn stream(State(app): State<AppState>, request: Request<Body>) -> Response {
    let (parts, _) = request.into_parts();
    let Ok((principal, access, identity)) = request_principal(&app, &parts) else {
        return error(ErrorCode::Unauthorized);
    };
    if access == Access::Operator && stream_access::member(&identity).is_some() {
        let Some(root) = identity.root.as_deref() else {
            return error(ErrorCode::Unauthorized);
        };
        if let Err(status) =
            refact_lsp::http::resource_guard::member(&app, &identity.caller, root).await
        {
            return error(if status == StatusCode::SERVICE_UNAVAILABLE {
                ErrorCode::Unavailable
            } else {
                ErrorCode::Unauthorized
            });
        }
    }
    let limits = if access == Access::Broker {
        Limits::BROKER
    } else {
        Limits::CLIENT
    };
    match app
        .gcx
        .event_bus
        .open_with(principal, event_bus::identity(&app.gcx), limits)
    {
        Ok(conn) if access == Access::Broker => {
            let lease = crate::daemon_link::broker_lease(&app.gcx);
            response_with_guard(conn, app, None, lease)
        }
        Ok(conn) => response_with_guard(conn, app, Some(identity), ()),
        Err(code) => error(code),
    }
}

fn rejected(status: StatusCode) -> Response {
    (
        status,
        Json(serde_json::json!({"code": ErrorCode::InvalidControl})),
    )
        .into_response()
}

async fn read_control<T: serde::de::DeserializeOwned>(
    request: Request<Body>,
    limit: usize,
) -> Result<T, Response> {
    let json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err(rejected(StatusCode::UNSUPPORTED_MEDIA_TYPE));
    }
    let mut body = request.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|_| rejected(StatusCode::BAD_REQUEST))?;
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(rejected(StatusCode::PAYLOAD_TOO_LARGE));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| error(ErrorCode::InvalidControl))
}

async fn ack(State(app): State<AppState>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let Ok((principal, access, identity)) = request_principal(&app, &parts) else {
        return error(ErrorCode::Unauthorized);
    };
    let ack: AckRequest = match read_control(Request::from_parts(parts, body), MAX_ACK_BYTES).await
    {
        Ok(ack) => ack,
        Err(response) => return response,
    };
    if access != Access::Broker && !identity.revalidate().await {
        return error(ErrorCode::Revoked);
    }
    match app.gcx.event_bus.ack(&principal, &ack) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(code) => error(code),
    }
}

async fn control(State(app): State<AppState>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let Ok((principal, access, identity)) = request_principal(&app, &parts) else {
        return error(ErrorCode::Unauthorized);
    };
    let limit = if access == Access::Broker {
        BROKER_MAX_CONTROL_BYTES
    } else {
        MAX_CONTROL_BYTES
    };
    let request: ControlRequest = match read_control(Request::from_parts(parts, body), limit).await
    {
        Ok(request) => request,
        Err(response) => return response,
    };
    if !app
        .gcx
        .event_bus
        .owns_connection(&principal, &request.connection_id)
    {
        return error(ErrorCode::NotFound);
    }
    let project_id = event_bus::project_id(&app.gcx);
    let current = app.gcx.event_bus.current_keys(&request.connection_id);
    let acl = event_bus::adapters::admission(&app, &request, project_id, &current).await;
    let scoped_acl: std::collections::BTreeMap<_, _> = request
        .replace
        .iter()
        .flatten()
        .map(|interest| interest.key())
        .chain(request.reset.iter().flatten().cloned())
        .filter_map(|key| {
            validate_project_key(&key, project_id).ok()?;
            let admitted = if event_bus::task_state::owns(key.topic) {
                event_bus::task_state::authorizes(&app, &key)
            } else if key.topic == refact_runtime_api::event_bus::Topic::ProviderOauthAttempt {
                event_bus::provider_state::authorizes(&app.gcx, &key)
            } else {
                return None;
            };
            Some((key, admitted))
        })
        .collect();
    let device = event_bus::device::admission(&app, &request, project_id).await;
    let view = if access == Access::Operator {
        stream_access::load(&app, &identity).await
    } else {
        Ok(None)
    };
    if access != Access::Broker && !identity.revalidate().await {
        app.gcx.event_bus.revoke_connection(&request.connection_id);
        return error(ErrorCode::Revoked);
    }
    let view = match view {
        Ok(view) => view,
        Err(code) => return error(code),
    };
    if view
        .as_ref()
        .is_some_and(|view| !view.sources_current(&app))
    {
        return error(ErrorCode::Unavailable);
    }
    if access == Access::Operator {
        for key in &current {
            if !stream_access::permits(&identity, view.as_deref(), key) {
                app.gcx
                    .event_bus
                    .revoke_connection_key(&request.connection_id, key);
            }
        }
    }
    match app.gcx.event_bus.commit_with_fresh_snapshots(
        &principal,
        request,
        |key: &TopicKey| {
            validate_project_key(key, project_id)?;
            if access != Access::Broker && !stream_access::permits(&identity, view.as_deref(), key)
            {
                return Err(ErrorCode::Unauthorized);
            }
            if access == Access::Observation
                && !matches!(
                    key.topic,
                    refact_runtime_api::event_bus::Topic::EngineIdentity
                        | refact_runtime_api::event_bus::Topic::ChatActivity
                )
            {
                return Err(ErrorCode::Unauthorized);
            }
            if access == Access::Broker && event_bus::buddy_broker_denied(key.topic) {
                return Err(ErrorCode::Unauthorized);
            }
            if let Some(result) = device.get(key) {
                (*result)?;
            }
            if let Some(admitted) = scoped_acl.get(key) {
                (*admitted)?;
            } else if let Scope::Project {
                chat_id: Some(chat_id),
                ..
            } = &key.scope
            {
                if !current.contains(key)
                    && !matches!(
                        acl.get(chat_id),
                        Some(Admission::Visible | Admission::Pending)
                    )
                {
                    return Err(ErrorCode::NotFound);
                }
            }
            Ok(Partition::Project)
        },
        |key| {
            if event_bus::hub::scoped_list(key) {
                return true;
            }
            if event_bus::task_state::owns(key.topic)
                || matches!(
                    key.topic,
                    refact_runtime_api::event_bus::Topic::McpOauth
                        | refact_runtime_api::event_bus::Topic::AgentsStatus
                        | refact_runtime_api::event_bus::Topic::ProviderOauthAttempt
                )
            {
                return false;
            }
            // Chat lanes, including ones admitted while their lock was busy, wait for a fresh producer cut.
            matches!(
                &key.scope,
                Scope::Project {
                    chat_id: Some(_),
                    ..
                } | Scope::Project {
                    resource_id: Some(_),
                    ..
                } | Scope::Project {
                    variant: Some(_),
                    ..
                }
            )
        },
    ) {
        Ok(ack) => Json(ack).into_response(),
        Err(code) => error(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use hyper::body::HttpBody;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn route() -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        std::sync::Arc::get_mut(&mut gcx)
            .unwrap()
            .cmdline
            .daemon_auth_token = Some("worker-test-token".into());
        let app = AppState::from_gcx(gcx).await;
        (
            crate::http::routers::v1::make_v1_router(app.clone()).with_state(app),
            dir,
        )
    }

    #[tokio::test]
    async fn standalone_engine_serves_the_bus_to_any_peer_and_origin() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx).await;
        let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app);
        for (peer, origin) in [
            ([192, 168, 0, 121], Some("http://192.168.0.106:8004")),
            ([192, 168, 0, 121], Some("https://foreign.invalid")),
            ([127, 0, 0, 1], None),
        ] {
            let mut request = Request::builder()
                .uri("/event-bus")
                .header(header::HOST, "192.168.0.106:8004");
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            let mut request = request.body(Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from((peer, 62046))));
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{peer:?} {origin:?}");
        }
    }

    #[tokio::test]
    async fn authorizes_a_single_worker_subscription_without_creating_chats() {
        let (router, _dir) = route().await;
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/event-bus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/event-bus")
                    .header(header::AUTHORIZATION, "Bearer worker-test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store, no-transform"
        );
        let mut body = response.into_body();
        let first = body.data().await.unwrap().unwrap();
        let data = first.strip_prefix(b"data:").expect("SSE data frame");
        let hello: Value = serde_json::from_slice(data).unwrap();
        assert_eq!(hello["type"], "hello");
        let conn = &hello["payload"]["connection_id"];
        let project = &hello["payload"]["identity"]["project_id"];
        let ops = [
            (
                "http://localhost",
                json!({"topic":"chat.thread","scope":{"kind":"project","project_id":project,"chat_id":"never-created"}}),
                StatusCode::NOT_FOUND,
            ),
            (
                "http://localhost",
                json!({"topic":"worker.health","scope":{"kind":"project","project_id":"foreign"}}),
                StatusCode::FORBIDDEN,
            ),
            (
                "http://localhost",
                json!({"topic":"exec.list","scope":{"kind":"project","project_id":project,"resource_id":"unexpected"}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                "http://localhost",
                json!({"topic":"exec.process","scope":{"kind":"project","project_id":project,"resource_id":"missing-process","variant":"raw"}}),
                StatusCode::NOT_FOUND,
            ),
            (
                "http://localhost",
                json!({"topic":"project.logs","scope":{"kind":"project","project_id":project}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                "http://localhost",
                json!({"topic":"worker.health","scope":{"kind":"project","project_id":project}}),
                StatusCode::OK,
            ),
        ];
        for (origin, key, expected) in ops {
            let wire = json!({"connection_id":conn,"request_id":1,"replace":[key]});
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/event-bus/control")
                        .header(header::AUTHORIZATION, "Bearer worker-test-token")
                        .header(header::HOST, "localhost")
                        .header(header::ORIGIN, origin)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(wire.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    use crate::chat::types::ChatSession;
    use refact_runtime_api::event_bus::{DataEnvelope, DataType, Seq, Topic};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex as AMutex;

    struct Worker {
        app: AppState,
        router: Router,
        _dir: tempfile::TempDir,
    }

    struct Feed {
        body: axum::body::BoxBody,
        buffer: Vec<u8>,
        seen: Vec<WireRecord>,
    }

    fn thread(project: &str, chat: &str) -> Value {
        json!({"topic": "chat.thread", "scope": {"kind": "project", "project_id": project, "chat_id": chat}})
    }

    impl Worker {
        async fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                dir.path().join("cache"),
                dir.path().join("config"),
            )
            .await;
            Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token =
                Some("worker-test-token".into());
            let app = AppState::from_gcx(gcx).await;
            crate::event_bus::adapters::start(app.clone());
            let router =
                crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
            Self {
                app,
                router,
                _dir: dir,
            }
        }

        fn project(&self) -> String {
            event_bus::project_id(&self.app.gcx).to_owned()
        }

        async fn chat(&self, id: &str) -> Arc<AMutex<ChatSession>> {
            let session = Arc::new(AMutex::new(ChatSession::new(id.into())));
            self.app
                .gcx
                .chat_sessions
                .write()
                .await
                .insert(id.into(), session.clone());
            session
        }

        async fn open(&self) -> (Feed, String) {
            let response = self
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/event-bus")
                        .header(header::AUTHORIZATION, "Bearer worker-test-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let mut feed = Feed {
                body: response.into_body(),
                buffer: Vec::new(),
                seen: Vec::new(),
            };
            let WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Hello(hello),
                ..
            }) = feed.record().await
            else {
                panic!("hello first");
            };
            (feed, hello.connection_id)
        }

        async fn control(&self, request: Value) -> StatusCode {
            self.router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/event-bus/control")
                        .header(header::AUTHORIZATION, "Bearer worker-test-token")
                        .header(header::HOST, "localhost")
                        .header(header::ORIGIN, "http://localhost")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(request.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    }

    impl Feed {
        async fn record(&mut self) -> WireRecord {
            loop {
                if let Some(end) = self.buffer.windows(2).position(|w| w == b"\n\n") {
                    let frame: Vec<u8> = self.buffer.drain(..end + 2).collect();
                    let text = std::str::from_utf8(&frame).unwrap();
                    let data = text
                        .lines()
                        .find_map(|line| line.strip_prefix("data:"))
                        .unwrap();
                    let record: WireRecord = serde_json::from_str(data.trim_start()).unwrap();
                    self.seen.push(record.clone());
                    return record;
                }
                let chunk = tokio::time::timeout(Duration::from_secs(10), self.body.data())
                    .await
                    .expect("event bus frame in time")
                    .expect("open event bus")
                    .unwrap();
                self.buffer.extend_from_slice(&chunk);
            }
        }

        async fn until<T>(&mut self, mut pick: impl FnMut(&WireRecord) -> Option<T>) -> T {
            loop {
                let record = self.record().await;
                if let Some(found) = pick(&record) {
                    return found;
                }
            }
        }

        async fn data_for(&mut self, chat: &str, kind: DataType) -> DataEnvelope {
            self.until(|record| match record {
                WireRecord::Data(data)
                    if data.data_type == kind
                        && matches!(&data.scope, Scope::Project { chat_id: Some(id), .. } if id == chat) =>
                {
                    Some(data.clone())
                }
                _ => None,
            })
            .await
        }

        fn closed(&self) -> bool {
            self.seen.iter().any(|record| {
                matches!(
                    record,
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::Closing(_),
                        ..
                    })
                )
            })
        }
    }

    #[tokio::test]
    async fn oversized_inline_agent_roster_keeps_the_chat_stream_open() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use refact_runtime_api::event_bus::{SnapshotBegin, SnapshotChunk, SnapshotEnd};

        let worker = Worker::start().await;
        let chat = worker.chat("agent-heavy").await;
        {
            let mut chat = chat.lock().await;
            chat.add_message(refact_chat_api::ChatMessage::new(
                "assistant".into(),
                "Recent reply".into(),
            ));
            for i in 0..80 {
                chat.upsert_background_agent(refact_chat_api::BackgroundAgentSummary {
                    agent_id: format!("agent-{i}"),
                    change_seq: i,
                    result_summary: Some("x".repeat(4 * 1024)),
                    status: "completed".into(),
                    ..Default::default()
                });
            }
        }

        let (mut feed, id) = worker.open().await;
        let key = thread(&worker.project(), "agent-heavy");
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": [key]}))
                .await,
            StatusCode::OK,
        );
        let first = feed
            .until(|record| match record {
                WireRecord::Data(data) if data.topic == Topic::ChatThread => Some(data.clone()),
                _ => None,
            })
            .await;
        assert_eq!(first.data_type, DataType::SnapshotBegin);
        let begin: SnapshotBegin = serde_json::from_value(first.payload).unwrap();
        let mut bytes = Vec::new();
        for index in 0..begin.chunk_count {
            let frame = feed.data_for("agent-heavy", DataType::SnapshotChunk).await;
            assert_eq!((frame.epoch, frame.seq), (first.epoch.clone(), first.seq));
            let chunk: SnapshotChunk = serde_json::from_value(frame.payload).unwrap();
            assert_eq!(chunk.index, index);
            bytes.extend(STANDARD.decode(chunk.data).unwrap());
        }
        let end = feed.data_for("agent-heavy", DataType::SnapshotEnd).await;
        assert_eq!((end.epoch, end.seq), (first.epoch.clone(), first.seq));
        let end: SnapshotEnd = serde_json::from_value(end.payload).unwrap();
        assert_eq!(end.chunk_count, begin.chunk_count);
        assert_eq!(bytes.len(), begin.byte_length);
        let snapshot: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(snapshot["messages"][0]["content"], "Recent reply");
        assert_eq!(snapshot["background_agents"].as_array().unwrap().len(), 80);
        assert_eq!(snapshot["background_agents"][79]["agentId"], "agent-0");
        assert_eq!(
            snapshot["background_agents"][79]["resultSummary"],
            "x".repeat(4 * 1024)
        );

        chat.lock().await.emit_queue_update();
        let delta = feed.data_for("agent-heavy", DataType::Delta).await;
        assert_eq!(delta.epoch, first.epoch);
        assert_eq!(delta.seq, Seq(first.seq.0 + 1));
        assert_eq!(delta.payload["type"], "queue_updated");
    }

    #[tokio::test]
    async fn history_snapshot_rebuilds_after_last_subscriber_leaves() {
        let worker = Worker::start().await;
        let session = worker.chat("history-chat").await;
        session
            .lock()
            .await
            .add_message(refact_chat_api::ChatMessage::new(
                "user".into(),
                "History fixture".into(),
            ));
        let hub = &worker.app.gcx.event_bus;
        let key = event_bus::project_key(&worker.app.gcx, Topic::HistoryList);
        let interest = json!({"topic": key.topic, "scope": key.scope});
        let assert_history = |record: &WireRecord| match record {
            WireRecord::Data(data)
                if data.topic == Topic::HistoryList && data.data_type == DataType::Snapshot =>
            {
                assert_eq!(data.payload["trajectories"][0]["id"], "history-chat");
                Some(())
            }
            _ => None,
        };

        let (mut feed, id) = worker.open().await;
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": [interest]}))
                .await,
            StatusCode::OK
        );
        feed.until(assert_history).await;

        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 2, "replace": []}))
                .await,
            StatusCode::OK
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while hub.cursor(&Partition::Project, &key).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("unwatched history snapshot is forgotten");

        let (mut feed, id) = worker.open().await;
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": [interest]}))
                .await,
            StatusCode::OK
        );
        feed.until(assert_history).await;
    }

    #[tokio::test]
    async fn closing_or_hiding_one_chat_keeps_the_connection_streaming_the_others() {
        let worker = Worker::start().await;
        let project = worker.project();
        let chats = [
            worker.chat("chat-a").await,
            worker.chat("chat-b").await,
            worker.chat("chat-c").await,
        ];
        let (mut feed, id) = worker.open().await;
        let replace: Vec<_> = ["chat-a", "chat-b", "chat-c"]
            .iter()
            .map(|c| thread(&project, c))
            .collect();
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": replace}))
                .await,
            StatusCode::OK
        );
        for chat in ["chat-a", "chat-b", "chat-c"] {
            feed.data_for(chat, DataType::Snapshot).await;
        }
        chats[0].lock().await.close_event_channel();
        let gone = feed.data_for("chat-a", DataType::Unavailable).await;
        assert_eq!(gone.topic, Topic::ChatThread);
        chats[1].lock().await.emit_queue_update();
        feed.data_for("chat-b", DataType::Delta).await;
        chats[1].lock().await.work_project_root =
            Some(std::path::PathBuf::from("/outside/the/project"));
        worker.app.chat.workspace_changed_tx.send(()).unwrap();
        let revoked = feed
            .until(|record| match record {
                WireRecord::Control(ControlEnvelope {
                    record: ControlRecord::TopicError(error),
                    ..
                }) => Some(error.clone()),
                _ => None,
            })
            .await;
        assert_eq!(
            (revoked.topic, revoked.code, revoked.request_id),
            (Topic::ChatThread, ErrorCode::Revoked, None)
        );
        assert!(
            matches!(&revoked.scope, Scope::Project { chat_id: Some(chat), .. } if chat == "chat-b")
        );
        chats[2].lock().await.emit_queue_update();
        let delta = feed.data_for("chat-c", DataType::Delta).await;
        assert_eq!(delta.payload["type"], "queue_updated");
        assert!(
            !feed.closed(),
            "losing one chat must not close the connection"
        );
    }

    #[tokio::test]
    async fn a_parked_chat_reset_reports_unavailable_and_topology_reopens_it() {
        let worker = Worker::start().await;
        let project = worker.project();
        let chat = worker.chat("reopened").await;
        let (mut feed, id) = worker.open().await;
        let key = thread(&project, "reopened");
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": [key]}))
                .await,
            StatusCode::OK,
        );
        let initial = feed.data_for("reopened", DataType::Snapshot).await;
        chat.lock().await.close_event_channel();
        feed.data_for("reopened", DataType::Unavailable).await;
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 2, "reset": [key]}))
                .await,
            StatusCode::OK,
        );
        let reset = feed.data_for("reopened", DataType::Unavailable).await;
        assert_eq!(reset.subscription_revision, 2);
        let reopened = worker.chat("reopened").await;
        worker
            .app
            .chat
            .sessions
            .1
            .activity
            .publish(&*reopened.lock().await);
        let fresh = feed.data_for("reopened", DataType::Snapshot).await;
        assert_ne!(initial.epoch, fresh.epoch);
        assert_eq!(fresh.subscription_revision, 2);
    }

    #[tokio::test]
    async fn pending_admission_does_not_emit_a_hidden_chat_snapshot() {
        let worker = Worker::start().await;
        let project = worker.project();
        let hidden = worker.chat("hidden").await;
        let sibling = worker.chat("sibling").await;
        let (mut feed, id) = worker.open().await;
        let mut held = hidden.lock().await;
        held.work_project_root = Some(std::path::PathBuf::from("/outside/the/project"));
        assert_eq!(
            worker.control(json!({"connection_id": id, "request_id": 1, "replace": [thread(&project, "hidden"), thread(&project, "sibling")]})).await,
            StatusCode::OK,
        );
        feed.data_for("sibling", DataType::Snapshot).await;
        drop(held);
        feed.until(|record| match record {
            WireRecord::Control(ControlEnvelope { record: ControlRecord::TopicError(error), .. })
                if matches!(&error.scope, Scope::Project { chat_id: Some(id), .. } if id == "hidden") => {
                    assert_eq!((error.code, error.request_id), (ErrorCode::Revoked, None));
                    Some(())
                }
            _ => None,
        }).await;
        sibling.lock().await.emit_queue_update();
        feed.data_for("sibling", DataType::Delta).await;
        assert!(!feed
            .seen
            .iter()
            .any(|record| matches!(record, WireRecord::Data(data)
            if matches!(&data.scope, Scope::Project { chat_id: Some(id), .. } if id == "hidden"))));
        assert!(!feed.closed());
    }

    #[tokio::test]
    async fn adding_a_chat_does_not_resnapshot_or_lock_a_streaming_chat() {
        let worker = Worker::start().await;
        let project = worker.project();
        let streaming = worker.chat("streaming").await;
        worker.chat("added").await;
        let (mut feed, id) = worker.open().await;
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": [thread(&project, "streaming")]}))
                .await,
            StatusCode::OK
        );
        feed.data_for("streaming", DataType::Snapshot).await;
        streaming.lock().await.emit_queue_update();
        let before = feed.data_for("streaming", DataType::Delta).await;
        let held = streaming.lock().await;
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            worker.control(json!({"connection_id": id, "request_id": 2, "replace": [thread(&project, "streaming"), thread(&project, "added")]})),
        )
        .await
        .expect("a continuing chat is not re-admitted under its lock");
        assert_eq!(status, StatusCode::OK);
        feed.data_for("added", DataType::Snapshot).await;
        drop(held);
        streaming.lock().await.emit_queue_update();
        let after = feed.data_for("streaming", DataType::Delta).await;
        assert_eq!(
            (after.epoch.as_str(), after.seq),
            (before.epoch.as_str(), Seq(before.seq.0 + 1))
        );
        let resnapshots = feed.seen.iter().filter(|record| {
            matches!(record, WireRecord::Data(data)
                if data.data_type != DataType::Delta
                    && matches!(&data.scope, Scope::Project { chat_id: Some(id), .. } if id == "streaming"))
        });
        assert_eq!(
            resnapshots.count(),
            1,
            "only the initial snapshot of the streaming chat"
        );
    }

    #[tokio::test]
    async fn adding_a_lane_on_the_same_chat_keeps_the_thread_cursor() {
        let worker = Worker::start().await;
        let project = worker.project();
        let chat = worker.chat("streaming").await;
        let (mut feed, id) = worker.open().await;
        let thread_key = thread(&project, "streaming");
        let settings_key = json!({"topic": "chat.settings", "scope": thread_key["scope"]});
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": [thread_key]}))
                .await,
            StatusCode::OK
        );
        feed.data_for("streaming", DataType::Snapshot).await;
        chat.lock().await.emit_queue_update();
        let before = feed.data_for("streaming", DataType::Delta).await;
        assert_eq!(worker.control(json!({"connection_id": id, "request_id": 2, "replace": [thread_key, settings_key]})).await, StatusCode::OK);
        feed.until(|record| {
            matches!(record, WireRecord::Data(data)
            if data.topic == Topic::ChatSettings && data.data_type == DataType::Snapshot)
            .then_some(())
        })
        .await;
        chat.lock().await.emit_queue_update();
        let after = feed.data_for("streaming", DataType::Delta).await;
        assert_eq!(
            (after.epoch, after.seq),
            (before.epoch, Seq(before.seq.0 + 1))
        );
    }

    #[tokio::test]
    async fn a_subscribed_chat_survives_an_idle_cleanup_pass() {
        let worker = Worker::start().await;
        let project = worker.project();
        let session = worker.chat("viewed").await;
        let (mut feed, id) = worker.open().await;
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": [thread(&project, "viewed")]}))
                .await,
            StatusCode::OK
        );
        feed.data_for("viewed", DataType::Snapshot).await;
        let cleanup = || {
            let driver_ref = session.clone();
            let app = worker.app.clone();
            async move {
                crate::chat::session_runtime::close_idle_session_now(
                    app.clone(),
                    &app.chat.sessions,
                    "viewed",
                    driver_ref,
                    |_| true,
                )
                .await
            }
        };
        assert!(!cleanup().await, "a subscribed chat stays loaded");
        assert!(worker
            .app
            .gcx
            .chat_sessions
            .read()
            .await
            .contains_key("viewed"));
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 2, "replace": []}))
                .await,
            StatusCode::OK
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&session) > 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the forwarder releases the session once nobody watches it");
        assert!(cleanup().await, "an unwatched idle chat is unloaded");
    }

    #[tokio::test]
    async fn shutdown_ends_open_streams_and_refuses_new_ones() {
        let worker = Worker::start().await;
        let chat = worker.chat("shutdown").await;
        let (mut feed, id) = worker.open().await;
        let key = thread(&worker.project(), "shutdown");
        assert_eq!(
            worker
                .control(json!({"connection_id": id, "request_id": 1, "replace": [key]}))
                .await,
            StatusCode::OK
        );
        feed.data_for("shutdown", DataType::Snapshot).await;
        assert!(Arc::strong_count(&chat) > 2);
        worker.app.gcx.event_bus.close();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Closing(closing),
            ..
        }) = feed.record().await
        else {
            panic!("closing expected");
        };
        assert_eq!(closing.code, ErrorCode::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&chat) > 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown releases the chat forwarder");
        let response = worker
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/event-bus")
                    .header(header::AUTHORIZATION, "Bearer worker-test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    struct SignedIn {
        worker: Worker,
        accounts: refact_auth_core::AccountStore,
        grants: crate::event_bus_core::grant_store::GrantStore,
        member: refact_runtime_api::caller::AccountId,
        token: String,
        admin: String,
        root: std::path::PathBuf,
    }

    fn browser(token: &str) -> axum::http::request::Builder {
        Request::builder()
            .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 45], 4010))))
            .header(header::HOST, "workspace.test")
            .header(header::ORIGIN, "http://workspace.test")
            .header(header::COOKIE, format!("refact_session={token}"))
    }

    async fn stream_as(worker: &Worker, token: &str) -> (Feed, String) {
        let response = worker
            .router
            .clone()
            .oneshot(
                browser(token)
                    .uri("/event-bus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut feed = Feed {
            body: response.into_body(),
            buffer: vec![],
            seen: vec![],
        };
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = feed.record().await
        else {
            panic!("expected hello")
        };
        (feed, hello.connection_id)
    }

    async fn post_as(worker: &Worker, token: &str, request: Value) -> StatusCode {
        worker
            .router
            .clone()
            .oneshot(
                browser(token)
                    .method("POST")
                    .uri("/event-bus/control")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    impl Worker {
        async fn standalone() -> (Self, std::path::PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("workspace");
            std::fs::create_dir(&root).unwrap();
            let root = dunce::canonicalize(root).unwrap();
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                dir.path().join("cache"),
                dir.path().join("config"),
            )
            .await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            let app = AppState::from_gcx(gcx).await;
            let router =
                crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
            (
                Self {
                    app,
                    router,
                    _dir: dir,
                },
                root,
            )
        }
    }

    impl SignedIn {
        async fn new() -> Self {
            use crate::event_bus_core::grant_store::GrantStore;
            use refact_auth_core::AccountStore;
            let (worker, root) = Worker::standalone().await;
            let accounts =
                AccountStore::new(worker.app.gcx.config_dir.join("multiuser.json")).unwrap();
            let grants = GrantStore::new(&root).unwrap();
            let (accounts, grants, token, member, admin) = tokio::task::spawn_blocking(move || {
                let admin = accounts
                    .bootstrap_first_admin_session("Alice", "temporary password")
                    .unwrap();
                let (token, member) = Self::invite_member(&accounts, &grants, "Bob");
                (
                    accounts,
                    grants,
                    token,
                    member,
                    admin.token().as_str().to_owned(),
                )
            })
            .await
            .unwrap();
            Self {
                worker,
                accounts,
                grants,
                member,
                token,
                admin,
                root,
            }
        }

        fn invite_member(
            accounts: &refact_auth_core::AccountStore,
            grants: &crate::event_bus_core::grant_store::GrantStore,
            username: &str,
        ) -> (String, refact_runtime_api::caller::AccountId) {
            use crate::event_bus_core::project_access::ProjectAccess;
            use refact_auth_core::{InviteAccess, InviteExpiry, InviteRole, ProjectId};
            use refact_runtime_api::caller::AccountId;

            let now = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let project = ProjectId::parse("test-project").unwrap();
            let role = InviteRole::User(InviteAccess::Selected {
                keys: Default::default(),
            });
            let invite = accounts
                .issue_invite(&project, role, 1, InviteExpiry::OneDay, now)
                .unwrap();
            let accepted = ProjectAccess::new(accounts, &project, grants)
                .accept_invite(invite.code().as_str(), username, "member password", now)
                .unwrap();
            let user = accepted.session();
            (
                user.token().as_str().to_owned(),
                AccountId::new(user.account().id().as_str()).unwrap(),
            )
        }

        async fn chat(&self, id: &str, mine: bool) -> Arc<AMutex<ChatSession>> {
            self.chat_owned_by(id, mine.then_some(self.member.as_str()))
                .await
        }

        async fn chat_owned_by(&self, id: &str, owner: Option<&str>) -> Arc<AMutex<ChatSession>> {
            let mut session = ChatSession::new(id.to_owned());
            session.work_project_root = Some(self.root.clone());
            session.thread.created_by = owner.and_then(crate::chat::types::ChatOwnerId::parse);
            session.add_message(refact_chat_api::ChatMessage::new(
                "user".into(),
                format!("Content of {id}"),
            ));
            let shared = Arc::new(AMutex::new(session));
            self.worker
                .app
                .chat
                .sessions
                .write()
                .await
                .insert(id.to_owned(), shared.clone());
            shared
        }

        fn grant(&self, keys: &[&str]) {
            let keys = keys.iter().map(|key| key.parse().unwrap()).collect();
            self.grants
                .replace(
                    &self.member,
                    Some(refact_runtime_api::resource_access::Grant::Selected {
                        keys,
                    }),
                )
                .unwrap();
        }

        fn key(&self, topic: Topic) -> TopicKey {
            event_bus::keyed::scoped_key(
                &self.worker.app.gcx,
                topic,
                None,
                Some(self.member.as_str()),
                None,
            )
        }
    }

    impl Drop for SignedIn {
        fn drop(&mut self) {
            self.worker.app.gcx.event_bus.close();
        }
    }

    #[tokio::test]
    async fn scoped_history_does_not_block_late_interest_or_updates_for_another_member() {
        let f = SignedIn::new().await;
        let worker = &f.worker;
        let app = &worker.app;
        let hub = &app.gcx.event_bus;
        let (other_token, other) = SignedIn::invite_member(&f.accounts, &f.grants, "Carol");
        assert_ne!(f.member, other);
        let a_chat = f.chat("only-a", true).await;
        f.chat_owned_by("only-b", Some(other.as_str())).await;
        let a_key = f.key(Topic::HistoryList);
        let b_key = event_bus::keyed::scoped_key(
            &app.gcx,
            Topic::HistoryList,
            None,
            Some(other.as_str()),
            None,
        );
        let (_a_feed, a_id) = stream_as(worker, &f.token).await;
        let held = a_chat.lock().await;
        let idle_refs = Arc::strong_count(&a_chat);
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id": a_id, "request_id": 1, "replace": [a_key]}),
            )
            .await,
            StatusCode::OK
        );
        let _producer = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            event_bus::account_lists::run(app.clone()),
        ));
        // Only the scoped history producer is running. Its live overlay pins A's session
        // while it waits for the held lock, proving the projection is already pending.
        tokio::time::timeout(Duration::from_secs(4), async {
            while Arc::strong_count(&a_chat) <= idle_refs {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("A's history projection is waiting on A's chat lock");
        assert!(hub.needs_checkpoint(&Partition::Project, &a_key));
        assert!(hub.cursor(&Partition::Project, &a_key).is_none());

        let (mut b_feed, b_id) = stream_as(worker, &other_token).await;
        assert_eq!(
            post_as(
                worker,
                &other_token,
                json!({"connection_id": b_id, "request_id": 1, "replace": [b_key]}),
            )
            .await,
            StatusCode::OK
        );
        let mut after = None;
        for expected in [["only-b"].as_slice(), ["another-b", "only-b"].as_slice()] {
            let data = tokio::time::timeout(
                Duration::from_secs(4),
                b_feed.until(|record| match record {
                    WireRecord::Data(data)
                        if data.scope == b_key.scope
                            && data.data_type == DataType::Snapshot
                            && after.is_none_or(|seq| data.seq != seq) =>
                    {
                        Some(data.clone())
                    }
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::Closing(close),
                        ..
                    }) => panic!("B's list must stay connected: {:?}", close.code),
                    _ => None,
                }),
            )
            .await
            .expect("B's history must arrive before releasing A's chat lock");
            let rows = data.payload["trajectories"].as_array().unwrap();
            let ids: std::collections::BTreeSet<_> =
                rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
            assert_eq!(ids, expected.iter().copied().collect());
            assert_eq!(rows.len(), expected.len());
            if after.is_none() {
                f.chat_owned_by("another-b", Some(other.as_str())).await;
            }
            after = Some(data.seq);
            assert!(hub.cursor(&Partition::Project, &a_key).is_none());
        }

        // Removing A's last demand cancels the blocked projection without releasing the lock.
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id": a_id, "request_id": 2, "replace": []}),
            )
            .await,
            StatusCode::OK
        );
        tokio::time::timeout(Duration::from_secs(4), async {
            while Arc::strong_count(&a_chat) > idle_refs {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("unwatching A must cancel its projection");
        drop(held);
    }

    #[tokio::test]
    async fn unstable_member_refresh_is_retryable_in_control_and_delivery() {
        use crate::event_bus_core::grant_store::GrantStore;
        use refact_runtime_api::resource_access::Grant;

        let f = SignedIn::new().await;
        let worker = &f.worker;
        let hub = &worker.app.gcx.event_bus;
        f.chat("shared", false).await;
        let key = f.key(Topic::WorkspaceFiles);
        let (mut feed, id) = stream_as(worker, &f.token).await;
        let request = json!({"connection_id": id, "request_id": 1, "replace": [key]});
        let update_grant = |keys: &[&str]| {
            let grants = GrantStore::new(&f.root).unwrap();
            let member = f.member.clone();
            let keys = keys.iter().map(|key| key.parse().unwrap()).collect();
            move || {
                grants
                    .replace(
                        &member,
                        Some(Grant::Selected {
                            keys,
                        }),
                    )
                    .unwrap();
            }
        };
        let status = stream_access::after_next_audience_load(
            update_grant(&["chat:shared"]),
            post_as(worker, &f.token, request.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(hub.current_keys(&id).is_empty());
        assert_eq!(post_as(worker, &f.token, request).await, StatusCode::OK);

        let payload = json!({"paths": ["recoverable.txt"]});
        hub.replace(Partition::Project, key.clone(), &payload)
            .unwrap();
        let code = stream_access::after_next_audience_load(
            update_grant(&[]),
            feed.until(|record| match record {
                WireRecord::Data(data) if data.scope == key.scope => {
                    panic!("data delivered against an unstable grant")
                }
                WireRecord::Control(ControlEnvelope {
                    record: ControlRecord::Closing(close),
                    ..
                }) => Some(close.code),
                _ => None,
            }),
        )
        .await;
        assert_eq!(code, ErrorCode::Unavailable);

        let (mut recovered, next_id) = stream_as(worker, &f.token).await;
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id": next_id, "request_id": 1, "replace": [key]}),
            )
            .await,
            StatusCode::OK
        );
        hub.replace(Partition::Project, key.clone(), &payload)
            .unwrap();
        recovered
            .until(|record| match record {
                WireRecord::Data(data) if data.scope == key.scope => {
                    assert_eq!(data.payload, payload);
                    Some(())
                }
                _ => None,
            })
            .await;
    }

    #[tokio::test]
    async fn member_control_and_refresh_ignore_unrelated_busy_chat() {
        let f = SignedIn::new().await;
        let worker = &f.worker;
        let app = &worker.app;
        let hub = &app.gcx.event_bus;
        let unrelated = f.chat("unshared", false).await;
        let mine = f.chat("mine", true).await;
        let project = worker.project();
        let chat_key = event_bus::chat_key(&app.gcx, Topic::ChatThread, "mine");
        let files = f.key(Topic::WorkspaceFiles);
        let (mut feed, id) = stream_as(worker, &f.token).await;
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id": id, "request_id": 1, "replace": [files]})
            )
            .await,
            StatusCode::OK
        );
        hub.replace(
            Partition::Project,
            files.clone(),
            &json!({"paths": ["initial.txt"]}),
        )
        .unwrap();
        feed.until(|record| match record {
            WireRecord::Data(data) if data.topic == Topic::WorkspaceFiles => {
                assert_eq!(data.payload["paths"], json!(["initial.txt"]));
                Some(())
            }
            _ => None,
        })
        .await;

        let held = unrelated.lock().await;
        let held_requested = mine.lock().await;
        f.grant(&["chat:mine"]); // Invalidate the previously warmed stream audience.
        let status = tokio::time::timeout(Duration::from_secs(4), post_as(worker, &f.token,
            json!({"connection_id": id, "request_id": 2, "replace": [files, thread(&project, "mine")]})))
            .await
            .expect("control must not wait for an unrequested private chat");
        assert_eq!(status, StatusCode::OK);
        assert!(hub.needs_checkpoint(&Partition::Project, &chat_key));
        // The requested locked chat is pending, not denied; its producer cuts after unlock.
        drop(held_requested);
        crate::event_bus::adapters::start(app.clone());
        hub.replace(
            Partition::Project,
            files.clone(),
            &json!({"paths": ["refreshed.txt"]}),
        )
        .unwrap();
        feed.data_for("mine", DataType::Snapshot).await;
        if !feed.seen.iter().any(|record| matches!(record, WireRecord::Data(data)
            if data.topic == Topic::WorkspaceFiles && data.payload["paths"] == json!(["refreshed.txt"]))) {
            feed.until(|record| matches!(record, WireRecord::Data(data)
                if data.topic == Topic::WorkspaceFiles && data.payload["paths"] == json!(["refreshed.txt"])).then_some(())).await;
        }
        assert_eq!(hub.current_keys(&id), [files, chat_key].into());
        assert!(!feed.closed());
        drop(held);
    }

    #[tokio::test]
    async fn scoped_list_drops_queued_cut_after_unloaded_chat_deletion() {
        let f = SignedIn::new().await;
        let worker = &f.worker;
        let app = &worker.app;
        let hub = &app.gcx.event_bus;
        let disk = f.root.join(".refact/trajectories");
        std::fs::create_dir_all(&disk).unwrap();
        std::fs::write(
            disk.join("saved.json"),
            json!({
                "id":"saved", "title":"Saved member chat", "created_by":f.member.as_str(),
                "model":"test", "mode":"agent", "tool_use":"agent", "messages":[],
                "created_at":"2025-01-01T00:00:00Z", "updated_at":"2025-01-01T00:00:00Z"
            })
            .to_string(),
        )
        .unwrap();
        let key = f.key(Topic::ChatActivity);
        let (mut feed, id) = stream_as(worker, &f.token).await;
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id": id, "request_id": 1, "replace": [key]})
            )
            .await,
            StatusCode::OK
        );
        let audience = || crate::event_bus_core::admission::Audience::load(app, &f.member, &f.root);
        let before = Arc::new(audience().await.unwrap());
        assert!(before.access.allows_chat("saved"));
        let demand = hub.demand(&Partition::Project, &key).unwrap();
        let empty = json!({"chats": []});
        assert!(hub.complete_list_snapshot(key.clone(), demand, before, Some(&empty)));
        let first = hub.cursor(&Partition::Project, &key).unwrap();
        feed.until(|record| matches!(record, WireRecord::Data(data) if data.topic == Topic::ChatActivity && data.seq == first.seq).then_some(())).await;

        let row = |title: &str| json!({"chats": [{"id":"saved", "title":title}]});
        assert!(hub.complete_list_snapshot(
            key.clone(),
            demand,
            Arc::new(audience().await.unwrap()),
            Some(&row("visible"))
        ));
        feed.until(|record| matches!(record, WireRecord::Data(data) if data.topic == Topic::ChatActivity && data.payload == row("visible")).then_some(())).await;
        let previous_cut = hub.cursor(&Partition::Project, &key).unwrap();
        f.chat("unshared", false).await;
        let refreshed = Arc::new(audience().await.unwrap());
        assert!(!refreshed.access.allows_chat("unshared"));
        assert!(hub.complete_list_snapshot(key.clone(), demand, refreshed, Some(&row("visible"))));
        let refreshed_cut = hub.cursor(&Partition::Project, &key).unwrap();
        assert_ne!(
            refreshed_cut, previous_cut,
            "even identical bytes need a fresh cursor after invalidation"
        );
        assert!(hub.complete_list_snapshot(
            key.clone(),
            demand,
            Arc::new(audience().await.unwrap()),
            Some(&row("queued before delete"))
        ));
        let old = hub.cursor(&Partition::Project, &key).unwrap();
        assert!(app.chat.sessions.committed_session("saved").is_none());
        assert!(!crate::chat::trajectories::delete_trajectory(app, "saved")
            .await
            .unwrap());
        assert!(!disk.join("saved.json").exists());

        // Keep the scoped producer paused; a subsequently queued workspace frame is a positive
        // delivery barrier proving the old list was inspected, not superseded at the hub.
        let files = f.key(Topic::WorkspaceFiles);
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id": id, "request_id": 2, "replace": [key, files]})
            )
            .await,
            StatusCode::OK
        );
        hub.replace(Partition::Project, files, &json!({"paths":["barrier.txt"]}))
            .unwrap();
        feed.until(|record| match record {
            WireRecord::Data(data) if data.topic == Topic::ChatActivity && data.seq == old.seq => {
                panic!("stale list sent after deletion: {:?}", data.payload)
            }
            WireRecord::Data(data) if data.topic == Topic::WorkspaceFiles => Some(()),
            _ => None,
        })
        .await;
        let fresh = Arc::new(audience().await.unwrap());
        assert!(!fresh.access.allows_chat("saved"));
        assert!(hub.complete_list_snapshot(key.clone(), demand, fresh, Some(&empty)));
        feed.until(|record| matches!(record, WireRecord::Data(data) if data.topic == Topic::ChatActivity && data.payload == empty).then_some(())).await;
        assert!(!feed.closed());
    }

    #[tokio::test]
    async fn project_browser_events_require_a_current_admin_session() {
        let f = SignedIn::new().await;
        let subscribe = |token: &str| {
            f.worker.router.clone().oneshot(
                browser(token)
                    .method("POST")
                    .uri("/browser/project/events/subscribe")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
        };
        assert_eq!(
            subscribe(&f.token).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let live = subscribe(&f.admin).await.unwrap();
        assert_eq!(live.status(), StatusCode::OK);
        let first = tokio::time::timeout(Duration::from_secs(5), live.into_body().data())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let (_, data) = std::str::from_utf8(&first)
            .unwrap()
            .split_once("data: ")
            .unwrap();
        let snapshot: Value = serde_json::from_str(data).unwrap();
        assert_eq!(snapshot["type"], "snapshot");

        let queued = subscribe(&f.admin).await.unwrap();
        assert_eq!(queued.status(), StatusCode::OK);
        f.accounts.sign_out(&f.admin).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), queued.into_body().data())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            subscribe(&f.admin).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn user_controls_require_project_membership_exact_account_keys_and_session() {
        let f = SignedIn::new().await;
        let worker = &f.worker;
        let hub = &worker.app.gcx.event_bus;
        let (mut feed, id) = stream_as(worker, &f.token).await;
        let control =
            |key: &TopicKey| json!({"connection_id": id, "request_id": 1, "replace": [key]});
        let mut allowed = vec![];
        for topic in [
            Topic::ChatActivity,
            Topic::HistoryList,
            Topic::Notifications,
            Topic::TasksList,
            Topic::AgentsStatus,
            Topic::WorkspaceFiles,
            Topic::WorkspaceGit,
            Topic::CodeintelStatus,
            Topic::AppsCatalog,
        ] {
            let variant = match topic {
                Topic::HistoryList => Some("aGlzdG9yeQ"),
                Topic::CodeintelStatus => Some("knowledge-graph-e30"),
                _ => None,
            };
            let key = |account: Option<&str>| {
                event_bus::keyed::scoped_key(&worker.app.gcx, topic, None, account, variant)
            };
            for denied in [key(None), key(Some("11111111111111111111111111111111"))] {
                assert_eq!(
                    post_as(worker, &f.token, control(&denied)).await,
                    StatusCode::FORBIDDEN,
                    "{denied:?}"
                );
                assert!(
                    matches!(feed.record().await, WireRecord::Control(ControlEnvelope { record: ControlRecord::TopicError(err), .. }) if err.code == ErrorCode::Unauthorized && err.request_id == Some(1) && err.scope == denied.scope)
                );
            }
            allowed.push(key(Some(f.member.as_str())));
        }
        for topic in [
            Topic::ProviderCatalog,
            Topic::WorkerHealth,
            Topic::ExecList,
            Topic::BrowserStatus,
            Topic::AppsViews,
        ] {
            assert_eq!(
                post_as(
                    worker,
                    &f.token,
                    control(&event_bus::project_key(&worker.app.gcx, topic))
                )
                .await,
                StatusCode::FORBIDDEN,
                "{topic:?}"
            );
        }
        assert!(hub.current_keys(&id).is_empty());
        let request = json!({"connection_id": id, "request_id": 1, "replace": allowed});
        assert_eq!(
            post_as(worker, &f.admin, request.clone()).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(post_as(worker, &f.token, request).await, StatusCode::OK);
        assert_eq!(hub.current_keys(&id), allowed.into_iter().collect());
        f.grants.replace(&f.member, None).unwrap();
        let open = event_bus::project_key(&worker.app.gcx, Topic::CatalogTools);
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id": id, "request_id": 2, "replace": [open]})
            )
            .await,
            StatusCode::FORBIDDEN
        );
        assert!(hub.current_keys(&id).is_empty());
        let (_stream, admin_id) = stream_as(worker, &f.admin).await;
        for denied in [f.key(Topic::BrowserSelection), f.key(Topic::HistoryList)] {
            assert_eq!(
                post_as(
                    worker,
                    &f.admin,
                    json!({"connection_id":admin_id,"request_id":1,"replace":[denied]})
                )
                .await,
                StatusCode::FORBIDDEN
            );
        }
        let shared = event_bus::project_key(&worker.app.gcx, Topic::HistoryList);
        let terminals = event_bus::project_key(&worker.app.gcx, Topic::ExecList);
        let browser = event_bus::project_key(&worker.app.gcx, Topic::BrowserStatus);
        assert_eq!(
            post_as(
                worker,
                &f.admin,
                json!({"connection_id":admin_id,"request_id":1,"replace":[shared, terminals, browser]})
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            hub.current_keys(&admin_id),
            [shared, terminals, browser].into()
        );
    }

    #[tokio::test]
    async fn revocation_blocks_queued_frames_and_rechecks_reset_without_disrupting_other_viewers() {
        let f = SignedIn::new().await;
        let worker = &f.worker;
        let chat = f.chat("shared", false).await;
        f.chat("private", false).await;
        f.chat("own", true).await;
        crate::event_bus::adapters::start(worker.app.clone());
        f.grant(&["chat:shared"]);
        let (mut feed, id) = stream_as(worker, &f.token).await;
        let (mut admin, admin_id) = stream_as(worker, &f.admin).await;
        let project = worker.project();
        let key = thread(&project, "shared");
        let roster = event_bus::keyed::scoped_key(
            &worker.app.gcx,
            Topic::AgentsStatus,
            Some("private"),
            Some(f.member.as_str()),
            None,
        );
        for denied in [thread(&project, "private"), json!(roster)] {
            assert_eq!(
                post_as(
                    worker,
                    &f.token,
                    json!({"connection_id":id,"request_id":1,"replace":[denied]})
                )
                .await,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            post_as(
                worker,
                &f.admin,
                json!({"connection_id":admin_id,"request_id":1,"replace":[key]})
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id":id,"request_id":1,"replace":[key,thread(&project,"own")]})
            )
            .await,
            StatusCode::OK
        );
        feed.data_for("shared", DataType::Snapshot).await;
        admin.data_for("shared", DataType::Snapshot).await;
        chat.lock().await.emit_queue_update();
        admin.data_for("shared", DataType::Delta).await;
        f.grant(&[]);
        feed.until(|record| match record {
            WireRecord::Data(data)
                if data.scope
                    == event_bus::chat_key(&worker.app.gcx, Topic::ChatThread, "shared").scope =>
            {
                panic!("grant removed before polling, got {:?}", data.data_type)
            }
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::TopicError(error),
                ..
            }) if error.code == ErrorCode::Revoked => {
                assert_eq!(serde_json::to_value(&error.scope).unwrap(), key["scope"]);
                assert_eq!(error.request_id, None);
                Some(())
            }
            _ => None,
        })
        .await;
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id":id,"request_id":2,"reset":[key]})
            )
            .await,
            StatusCode::FORBIDDEN
        );
        let hub = &worker.app.gcx.event_bus;
        assert_eq!(
            hub.current_keys(&id),
            [event_bus::chat_key(
                &worker.app.gcx,
                Topic::ChatThread,
                "own"
            )]
            .into()
        );
        chat.lock().await.emit_queue_update();
        admin.data_for("shared", DataType::Delta).await;
        f.accounts.sign_out(&f.token).unwrap();
        let own = worker.app.chat.sessions.read().await["own"].clone();
        own.lock().await.emit_queue_update();
        feed.until(|record| match record {
            WireRecord::Data(_) => panic!("data delivered after sign-out"),
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Closing(close),
                ..
            }) => Some(assert_eq!(close.code, ErrorCode::Revoked)),
            _ => None,
        })
        .await;
        assert!(hub.current_keys(&id).is_empty());
        assert!(admin.seen.iter().all(|record| !matches!(
            record,
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Closing(_),
                ..
            })
        )));
    }

    #[tokio::test]
    async fn enabling_mode_retires_off_stream_before_queued_data_and_disallows_remote_observation()
    {
        let (worker, _root) = Worker::standalone().await;
        let (mut stream, id) = stream_as(&worker, "off").await;
        let key = event_bus::project_key(&worker.app.gcx, Topic::WorkerHealth);
        let hub = &worker.app.gcx.event_bus;
        assert_eq!(
            post_as(
                &worker,
                "off",
                json!({"connection_id":id,"request_id":1,"replace":[key]})
            )
            .await,
            StatusCode::OK
        );
        assert!(matches!(
            stream.record().await,
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::SubscriptionAck(_),
                ..
            })
        ));
        hub.replace(Partition::Project, key, &json!({"private": true}))
            .unwrap();
        let path = worker.app.gcx.config_dir.join("multiuser.json");
        let admin = tokio::task::spawn_blocking(move || {
            refact_auth_core::AccountStore::new(path)
                .unwrap()
                .bootstrap_first_admin_session("Alice", "temporary password")
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            matches!(stream.record().await, WireRecord::Control(ControlEnvelope {record: ControlRecord::Closing(close), ..}) if close.code == ErrorCode::Revoked)
        );
        let observed = worker
            .router
            .clone()
            .oneshot(
                browser(admin.token().as_str())
                    .uri("/event-bus")
                    .header("x-refact-observation", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(observed.status(), StatusCode::FORBIDDEN);
        let host = worker
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/event-bus")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))))
                    .header("x-refact-observation", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(host.status(), StatusCode::OK);
        hub.close();
    }

    #[tokio::test]
    async fn own_lists_filter_before_delivery_and_refresh_after_a_grant_and_a_new_chat() {
        use std::collections::BTreeMap;
        use crate::tasks::storage;
        let f = SignedIn::new().await;
        let worker = &f.worker;
        f.chat("visible", true).await;
        f.chat("unshared", false).await;
        let app = &worker.app;
        let gcx = &app.gcx;
        let hub = &gcx.event_bus;
        let mine = storage::create_task_with_owner(
            gcx.clone(),
            "My work",
            crate::tasks::types::TaskOwnerId::parse(f.member.as_str()),
        )
        .await
        .unwrap();
        let hidden = storage::create_task(gcx.clone(), "Unshared work")
            .await
            .unwrap();
        event_bus::task_state::start(app.clone());
        let source = event_bus::project_key(gcx, Topic::TasksList);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !hub
                .list_source::<Value>(&source)
                .is_some_and(|s| s["tasks"].as_array().is_some_and(|rows| rows.len() == 2))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both real tasks listed before filtering");
        hub.keep_producer(tokio::spawn(event_bus::account_lists::run(app.clone())));
        let activity = |id: &str| json!({"id":id, "title":id, "updated_at_ms":1,"session_state":null,"recovery_state":null,"schedule_count":0,"paused_schedule_count":0});
        let note =
            |id: &str| json!({"type":"task_done","chat_id":id,"tool_call_id":"call","summary":id});
        hub.replace(
            Partition::Project,
            event_bus::project_key(gcx, Topic::ChatActivity),
            &json!({"chats":[activity("visible"),activity("unshared")]}),
        )
        .unwrap();
        let notifications = event_bus::project_key(gcx, Topic::Notifications);
        hub.replace(
            Partition::Project,
            notifications.clone(),
            &json!({"notifications":[note("visible"),note("unshared")]}),
        )
        .unwrap();
        let roster = event_bus::chat_key(gcx, Topic::AgentsStatus, "visible");
        let row = |child: &str| refact_chat_api::BackgroundAgentSummary {
            agent_id: child.to_owned(),
            parent_chat_id: "visible".to_owned(),
            child_chat_id: Some(child.to_owned()),
            ..Default::default()
        };
        hub.replace(
            Partition::Project,
            roster,
            &[row("visible"), row("unshared")],
        )
        .unwrap();
        let scoped_roster = event_bus::keyed::scoped_key(
            gcx,
            Topic::AgentsStatus,
            Some("visible"),
            Some(f.member.as_str()),
            None,
        );
        let lists = [
            f.key(Topic::HistoryList),
            f.key(Topic::ChatActivity),
            f.key(Topic::Notifications),
            f.key(Topic::TasksList),
            scoped_roster,
        ];
        let (mut feed, id) = stream_as(worker, &f.token).await;
        let thread_key = event_bus::task_state::resource_key(gcx, Topic::TaskDetail, &hidden.id);
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id":id,"request_id":1,"replace":[thread_key]})
            )
            .await,
            StatusCode::FORBIDDEN
        );
        let own_task_key = event_bus::task_state::resource_key(gcx, Topic::TaskDetail, &mine.id);
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id":id,"request_id":1,"replace":[own_task_key]})
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id":id,"request_id":2,"replace":lists})
            )
            .await,
            StatusCode::OK
        );
        let mut first = BTreeMap::new();
        while first.len() < lists.len() {
            if let WireRecord::Data(data) = feed.record().await {
                assert_eq!(data.data_type, DataType::Snapshot);
                assert!(lists
                    .iter()
                    .any(|key| key.topic == data.topic && key.scope == data.scope));
                first.insert(data.topic, data.payload);
            }
        }
        let history = &first[&Topic::HistoryList];
        assert_eq!(history["pagination"]["total_count"], 1);
        assert_eq!(history["trajectories"].as_array().unwrap().len(), 1);
        assert_eq!(history["trajectories"][0]["id"], "visible");
        assert_eq!(
            first[&Topic::ChatActivity]["chats"],
            json!([activity("visible")])
        );
        assert_eq!(
            first[&Topic::Notifications]["notifications"],
            json!([note("visible")])
        );
        assert_eq!(first[&Topic::AgentsStatus], json!([row("visible")]));
        let tasks = first[&Topic::TasksList]["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["id"], mine.id);

        f.grant(&["chat:unshared", &format!("task:{}", hidden.id)]);
        let mut gained = BTreeMap::new();
        while gained.len() < lists.len() {
            if let WireRecord::Data(data) = feed.record().await {
                assert_eq!(data.data_type, DataType::Snapshot);
                gained.insert(data.topic, data.payload);
            }
        }
        for (topic, field) in [
            (Topic::HistoryList, "trajectories"),
            (Topic::TasksList, "tasks"),
            (Topic::Notifications, "notifications"),
            (Topic::ChatActivity, "chats"),
        ] {
            assert_eq!(
                gained[&topic][field].as_array().unwrap().len(),
                2,
                "{topic:?}"
            );
        }
        assert_eq!(
            gained[&Topic::AgentsStatus],
            json!([row("visible"), row("unshared")])
        );
        let old = hub.cursor(&Partition::Project, &f.key(Topic::Notifications));
        let removed = json!({"type":"task_done","chat_id":"unshared","tool_call_id":"other","summary":"must not replay"});
        hub.publish(
            Partition::Project,
            notifications,
            &json!({"notifications":[note("visible"), removed]}),
            Some(&removed),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while hub.cursor(&Partition::Project, &f.key(Topic::Notifications)) == old {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending user snapshot built with old grant");
        f.grant(&[]);
        f.chat("new-chat", true).await;
        let mut seen = std::collections::BTreeSet::new();
        while seen.len() < lists.len() {
            if let WireRecord::Data(data) = feed.record().await {
                assert_eq!(data.data_type, DataType::Snapshot);
                match data.topic {
                    Topic::HistoryList => {
                        let mut ids = data.payload["trajectories"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|row| row["id"].as_str().unwrap())
                            .collect::<Vec<_>>();
                        ids.sort();
                        assert_eq!(ids, ["new-chat", "visible"]);
                    }
                    Topic::TasksList => {
                        assert_eq!(data.payload["tasks"], first[&Topic::TasksList]["tasks"])
                    }
                    _ => assert_eq!(data.payload, first[&data.topic]),
                }
                seen.insert(data.topic);
            }
        }
        assert_eq!(
            post_as(
                worker,
                &f.token,
                json!({"connection_id":id,"request_id":3,"reset":[lists[0]]})
            )
            .await,
            StatusCode::OK
        );
        let reset = feed
            .until(|record| match record {
                WireRecord::Data(data) if data.topic == Topic::HistoryList => Some(data.clone()),
                _ => None,
            })
            .await;
        assert_eq!(
            (reset.data_type, reset.subscription_revision),
            (DataType::Snapshot, 3)
        );
        assert_eq!(reset.payload["pagination"]["total_count"], 2);
    }

    #[tokio::test]
    async fn only_the_launch_broker_secret_grants_broker_access() {
        let worker = Worker::start().await;
        let open = |bearer: &str| {
            let mut request = Request::builder()
                .uri("/event-bus")
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .body(Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41000))));
            worker.router.clone().oneshot(request)
        };
        assert_eq!(
            open(event_bus::TEST_BROKER_SECRET).await.unwrap().status(),
            StatusCode::OK
        );
        let derived = {
            use sha2::{Digest, Sha256};
            let mut hash = Sha256::new();
            hash.update(b"refact.event-bus.broker.v1\0");
            hash.update(worker.app.gcx.cmdline.ping_message.as_bytes());
            hex::encode(hash.finalize())
        };
        for bearer in [derived.as_str(), &"0".repeat(64), "broker"] {
            assert_eq!(
                open(bearer).await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "{bearer}"
            );
        }
    }
}
