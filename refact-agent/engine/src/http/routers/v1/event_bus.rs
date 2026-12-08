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

use crate::app_state::AppState;
use crate::event_bus::hub::{Connection, Limits, Partition, Principal, BROKER_MAX_CONTROL_BYTES};
use crate::event_bus::adapters::Admission;
use crate::event_bus::{self, validate_project_key};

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

pub(crate) fn response_for(connection: Connection) -> Response {
    response_with_guard(connection, ())
}

fn response_with_guard(mut connection: Connection, guard: impl Send + 'static) -> Response {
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
                line = connection.next_line() => match line { Some(line) => line, None => break },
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
) -> Result<(Principal, Access), ErrorCode> {
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0);
    let (mut principal, access) = principal(app, &parts.headers, peer)?;
    if access != Access::Broker
        && super::v1_browser_project::shell::guard::check_request(app, parts).is_err()
    {
        principal = principal.restrict_browser_topics();
    }
    Ok((principal, access))
}

fn principal(
    app: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Result<(Principal, Access), ErrorCode> {
    if let Some(observation) = headers.get("x-refact-observation") {
        if observation != "1"
            || app.gcx.cmdline.daemon_auth_token.is_some()
            || !app.gcx.cmdline.project_id.is_empty()
            || headers.contains_key(header::AUTHORIZATION)
        {
            return Err(ErrorCode::Unauthorized);
        }
        return Ok((Principal::new("observation".into()), Access::Observation));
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
    Ok((Principal::new("engine-operator".into()), Access::Operator))
}

async fn stream(State(app): State<AppState>, request: Request<Body>) -> Response {
    let (parts, _) = request.into_parts();
    let Ok((principal, access)) = request_principal(&app, &parts) else {
        return error(ErrorCode::Unauthorized);
    };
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
            response_with_guard(conn, crate::daemon_link::broker_lease(&app.gcx))
        }
        Ok(conn) => response_for(conn),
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
    let Ok((principal, _)) = request_principal(&app, &parts) else {
        return error(ErrorCode::Unauthorized);
    };
    let ack: AckRequest = match read_control(Request::from_parts(parts, body), MAX_ACK_BYTES).await
    {
        Ok(ack) => ack,
        Err(response) => return response,
    };
    match app.gcx.event_bus.ack(&principal, &ack) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(code) => error(code),
    }
}

async fn control(State(app): State<AppState>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let Ok((principal, access)) = request_principal(&app, &parts) else {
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
    match app.gcx.event_bus.commit_with_fresh_snapshots(
        &principal,
        request,
        |key: &TopicKey| {
            validate_project_key(key, project_id)?;
            if access == Access::Observation
                && !matches!(
                    key.topic,
                    refact_runtime_api::event_bus::Topic::EngineIdentity
                        | refact_runtime_api::event_bus::Topic::ChatActivity
                )
            {
                return Err(ErrorCode::Unauthorized);
            }
            if access == Access::Broker && event_bus::buddy::broker_denied(key.topic) {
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
                json!({"topic":"voice.status","scope":{"kind":"project","project_id":project,"resource_id":"unexpected"}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                "http://localhost",
                json!({"topic":"voice.transcript","scope":{"kind":"project","project_id":project,"resource_id":"missing-session"}}),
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

    async fn loopback_worker() -> (Router, AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmdline.http_host = Some("127.0.0.1".into());
        assert!(cmdline.daemon_auth_token.is_none());
        let app = AppState::from_gcx(gcx).await;
        let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
        (router, app, dir)
    }

    fn loopback_request(
        method: &str,
        uri: &str,
        host: &str,
        origin: Option<&str>,
        site: Option<&str>,
        body: Option<Value>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, host);
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        if let Some(site) = site {
            builder = builder.header("sec-fetch-site", site);
        }
        let body = match body {
            Some(body) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let mut request = builder.body(body).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41000))));
        request
    }

    fn browser_keys(project: &str) -> (Value, Value) {
        (
            json!({"topic": "browser.frame", "scope": {"kind": "project", "project_id": project, "resource_id": "tab-a"}}),
            json!({"topic": "browser.status", "scope": {"kind": "project", "project_id": project}}),
        )
    }

    async fn open_feed(router: &Router, request: Request<Body>) -> (Feed, String) {
        let response = router.clone().oneshot(request).await.unwrap();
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

    impl Feed {
        async fn frame(&mut self) -> DataEnvelope {
            self.until(|record| match record {
                WireRecord::Data(data)
                    if data.topic == Topic::BrowserFrame
                        && data.data_type == DataType::Snapshot =>
                {
                    Some(data.clone())
                }
                _ => None,
            })
            .await
        }
    }

    #[tokio::test]
    async fn browser_frames_on_the_worker_bus_are_credited_until_acked() {
        let (router, app, _dir) = loopback_worker().await;
        let project = event_bus::project_id(&app.gcx).to_owned();
        let local = "127.0.0.1:8001";
        let origin = Some("http://127.0.0.1:8001");
        let (mut feed, id) = open_feed(
            &router,
            loopback_request("GET", "/event-bus", local, None, None, None),
        )
        .await;
        let (_, mut status) = browser_keys(&project);
        status["credits"] = json!(1);
        let control = json!({"connection_id": id, "request_id": 1, "replace": [status]});
        let response = router
            .clone()
            .oneshot(loopback_request(
                "POST",
                "/event-bus/control",
                local,
                origin,
                Some("same-origin"),
                Some(control),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "credits are refused on a topic without flow control"
        );
        let key = TopicKey {
            topic: Topic::BrowserFrame,
            scope: Scope::Project {
                project_id: project.clone(),
                chat_id: None,
                resource_id: Some("tab-a".into()),
                variant: None,
            },
        };
        let operator = Principal::new("engine-operator".into());
        let credited = ControlRequest {
            connection_id: id.clone(),
            request_id: 2,
            replace: Some(vec![refact_runtime_api::event_bus::Interest {
                topic: key.topic,
                scope: key.scope.clone(),
                cursor: None,
                credits: Some(1),
            }]),
            reset: None,
        };
        app.gcx
            .event_bus
            .commit(&operator, credited, |_| Ok(Partition::Project))
            .unwrap();
        let hub = app.gcx.event_bus.clone();
        hub.replace(Partition::Project, key.clone(), &json!({"n": 0}))
            .unwrap();
        let first = feed.frame().await;
        for n in 1..=3 {
            hub.replace(Partition::Project, key.clone(), &json!({"n": n}))
                .unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(300), feed.frame())
                .await
                .is_err(),
            "an unacked frame holds the lane"
        );
        let ack = |seq: &str| {
            loopback_request(
                "POST",
                "/event-bus/ack",
                local,
                origin,
                None,
                Some(
                    json!({"connection_id": id, "topic": "browser.frame", "scope": key.scope, "seq": seq}),
                ),
            )
        };
        let seq = first.seq.to_string();
        for (host, origin, site) in [
            (local, Some("https://evil.example"), Some("cross-site")),
            ("evil.example:8001", Some("http://evil.example:8001"), None),
        ] {
            let wire = json!({"connection_id": id, "topic": "browser.frame", "scope": key.scope, "seq": seq});
            let response = router
                .clone()
                .oneshot(loopback_request(
                    "POST",
                    "/event-bus/ack",
                    host,
                    origin,
                    site,
                    Some(wire),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        assert_eq!(
            router.clone().oneshot(ack(&seq)).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        let response = router.clone().oneshot(ack(&seq)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"code": "not_found"})
        );
        let newest = feed.frame().await;
        assert_eq!(newest.payload, json!({"n": 3}));
        let mut oversized = ack(&seq);
        *oversized.body_mut() = Body::from(format!(
            r#"{{"connection_id":"{id}","topic":"browser.frame","scope":{},"seq":"1","pad":"{}"}}"#,
            serde_json::to_string(&key.scope).unwrap(),
            "x".repeat(MAX_ACK_BYTES)
        ));
        assert_ne!(
            router.clone().oneshot(oversized).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn cross_site_and_rebinding_callers_cannot_read_worker_browser_topics() {
        let (router, app, _dir) = loopback_worker().await;
        let project = event_bus::project_id(&app.gcx);
        let (frame, status) = browser_keys(project);
        let selection = json!({"topic": "browser.selection", "scope": frame["scope"]});
        let health = event_bus::project_key(&app.gcx, Topic::WorkerHealth);
        let status_key: TopicKey = serde_json::from_value(status.clone()).unwrap();
        let local = "127.0.0.1:8001";
        let trusted = (local, Some("http://127.0.0.1:8001"), Some("same-origin"));
        let cross_site = (local, Some("https://evil.example"), Some("cross-site"));
        let cross_site_originless = (local, None, Some("cross-site"));
        let rebinding_get = ("evil.example:8001", None, None);
        let rebinding_post = ("evil.example:8001", Some("http://evil.example:8001"), None);
        let cases = [
            ("cross-site stream", cross_site, trusted),
            ("cross-site control", trusted, cross_site),
            ("cross-site stream and control", cross_site, cross_site),
            (
                "originless cross-site",
                cross_site_originless,
                cross_site_originless,
            ),
            ("rebinding stream", rebinding_get, trusted),
            ("rebinding control", trusted, rebinding_post),
            (
                "rebinding stream and control",
                rebinding_get,
                rebinding_post,
            ),
        ];
        let hub = &app.gcx.event_bus;
        for (case, (get_host, get_origin, get_site), (post_host, post_origin, post_site)) in cases {
            let (mut feed, id) = open_feed(
                &router,
                loopback_request("GET", "/event-bus", get_host, get_origin, get_site, None),
            )
            .await;
            let post = |wire| {
                router.clone().oneshot(loopback_request(
                    "POST",
                    "/event-bus/control",
                    post_host,
                    post_origin,
                    post_site,
                    Some(wire),
                ))
            };
            let wire = json!({"connection_id": id, "request_id": 1, "replace": [health]});
            assert_eq!(post(wire).await.unwrap().status(), StatusCode::OK, "{case}");
            hub.replace(Partition::Project, health.clone(), &json!({"case": case}))
                .unwrap();
            let WireRecord::Control(ControlEnvelope {
                record: ControlRecord::SubscriptionAck(_),
                ..
            }) = feed.record().await
            else {
                panic!("{case}: expected a subscription ack");
            };
            let WireRecord::Data(data) = feed.record().await else {
                panic!("{case}: expected the health snapshot");
            };
            assert_eq!(data.topic, Topic::WorkerHealth, "{case}");
            assert_eq!(data.payload, json!({"case": case}));

            for (key, topic) in [
                (&frame, Topic::BrowserFrame),
                (&status, Topic::BrowserStatus),
                (&selection, Topic::BrowserSelection),
            ] {
                let wire = json!({"connection_id": id, "request_id": 2, "replace": [health, key]});
                assert_eq!(
                    post(wire).await.unwrap().status(),
                    StatusCode::FORBIDDEN,
                    "{case} {topic:?}"
                );
                let WireRecord::Control(ControlEnvelope {
                    record: ControlRecord::TopicError(error),
                    ..
                }) = feed.record().await
                else {
                    panic!("{case}: expected a per-topic refusal for {topic:?}");
                };
                assert_eq!(error.code, ErrorCode::Unauthorized);
                assert_eq!(error.topic, topic);
                assert_eq!(error.request_id, Some(2));
            }
            assert_eq!(
                hub.current_keys(&id),
                std::collections::BTreeSet::from([health.clone()])
            );
        }

        let (mut feed, id) = open_feed(
            &router,
            loopback_request("GET", "/event-bus", local, trusted.1, trusted.2, None),
        )
        .await;
        let wire = json!({"connection_id": id, "request_id": 1, "replace": [status]});
        let post = |(host, origin, site)| {
            router.clone().oneshot(loopback_request(
                "POST",
                "/event-bus/control",
                host,
                origin,
                site,
                Some(wire.clone()),
            ))
        };
        assert_eq!(post(trusted).await.unwrap().status(), StatusCode::OK);
        hub.replace(Partition::Project, status_key, &json!({"running": true}))
            .unwrap();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::SubscriptionAck(_),
            ..
        }) = feed.record().await
        else {
            panic!("expected a browser status subscription ack");
        };
        let WireRecord::Data(data) = feed.record().await else {
            panic!("expected the browser status snapshot");
        };
        assert_eq!(data.topic, Topic::BrowserStatus);
        assert_eq!(data.payload, json!({"running": true}));
        assert_eq!(
            post(cross_site).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let wire = json!({"connection_id": id, "request_id": 2, "reset": [status]});
        let response = router
            .oneshot(loopback_request(
                "POST",
                "/event-bus/control",
                cross_site.0,
                cross_site.1,
                cross_site.2,
                Some(wire),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_supervised_broker_keeps_browser_access() {
        let (router, app, _dir) = loopback_worker().await;
        let request = |method, uri, body| {
            let mut request =
                loopback_request(method, uri, "daemon.example:8001", None, None, body);
            request.headers_mut().insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {}", event_bus::TEST_BROKER_SECRET))
                    .unwrap(),
            );
            request
        };
        let (_feed, id) = open_feed(&router, request("GET", "/event-bus", None)).await;
        let (_, status) = browser_keys(event_bus::project_id(&app.gcx));
        let wire = json!({"connection_id": id, "request_id": 1, "replace": [status]});
        let response = router
            .oneshot(request("POST", "/event-bus/control", Some(wire)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
