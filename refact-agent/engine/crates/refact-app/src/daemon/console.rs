use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Weak},
    time::Duration,
};

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, HeaderMap, Method, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    sync::{broadcast, RwLock},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use super::chat_client::{unpack, SubscriptionEvent, SubscriptionFence};
use super::event_bus::{read_ack, SseRecords};
use super::{state::DaemonState, supervisor::WorkerState};
use refact_runtime_api::event_bus::{
    ControlEnvelope, ControlRecord, ControlRequest, Cursor, DataType, Identity, Interest, Scope,
    Topic, WireRecord, HEARTBEAT_DEADLINE_MS,
};
use refact_runtime_api::event_bus::payload::{ChatActivityPayload, ChatActivityRow};

const OBSERVATION_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Console {
    attachments: RwLock<HashMap<String, Attachment>>,
    client: reqwest::Client,
    admission: tokio::sync::Mutex<()>,
}

struct Attachment {
    id: String,
    host: String,
    port: u16,
    label: String,
    cancel: CancellationToken,
    follower: JoinHandle<()>,
    observation: Arc<parking_lot::RwLock<Observation>>,
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Attachment {
    fn stop(&self) {
        self.cancel.cancel();
        self.follower.abort();
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WorkerIdentity {
    instance_id: String,
    scope: Scope,
}

struct Observation {
    identity: WorkerIdentity,
    online: bool,
    checkpoint: Option<(Cursor, Vec<ActivityChat>)>,
}

struct ObservationSession {
    identity: WorkerIdentity,
    feed: SseRecords,
    fence: SubscriptionFence,
}

impl Console {
    pub fn new() -> Self {
        Self {
            attachments: RwLock::new(HashMap::new()),
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(1))
                .build()
                .expect("observation client"),
            admission: tokio::sync::Mutex::new(()),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct EngineRow {
    id: String,
    kind: String,
    label: String,
    project_id: Option<String>,
    root: Option<String>,
    state: String,
    instance_id: Option<String>,
    http_port: Option<u16>,
    observe_only: bool,
    log_stream: bool,
    logs_unavailable_reason: Option<String>,
    observed_at_ms: Option<u64>,
    error: Option<String>,
}

#[derive(Serialize)]
pub struct ChatObservation {
    engine_id: String,
    status: String,
    coverage: &'static str,
    observed_at_ms: Option<u64>,
    error: Option<String>,
    chats: Vec<ActivityChat>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachRequest {
    host: String,
    port: u16,
    label: Option<String>,
}

fn endpoint(host: &str, port: u16) -> Result<String, &'static str> {
    if port == 0 {
        return Err("port must be between 1 and 65535");
    }
    match host {
        "127.0.0.1" => Ok(format!("http://127.0.0.1:{port}")),
        "::1" => Ok(format!("http://[::1]:{port}")),
        _ => Err("only exact numeric loopback hosts 127.0.0.1 and ::1 are supported"),
    }
}

fn trusted_headers(headers: &HeaderMap, method: &Method, configured_auth: bool) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let Ok(authority) = host.parse::<hyper::http::uri::Authority>() else {
        return false;
    };
    if !configured_auth
        && !(authority.host() == "localhost"
            || authority
                .host()
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()))
    {
        return false;
    }
    if let Some(origin) = headers.get(header::ORIGIN) {
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        let Ok(url) = url::Url::parse(origin) else {
            return false;
        };
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return false;
        }
        let expected = format!("{}://{host}", url.scheme());
        if url.origin().ascii_serialization() != expected {
            return false;
        }
    }
    if headers
        .get("sec-fetch-site")
        .is_some_and(|v| v != "same-origin" && v != "none")
    {
        return false;
    }
    if method == Method::POST
        && !headers
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .is_some_and(|v| v.split(';').next() == Some("application/json"))
    {
        return false;
    }
    true
}

pub async fn guard<B: Send + 'static>(
    State(state): State<Arc<DaemonState>>,
    req: Request<B>,
    next: Next<B>,
) -> Response {
    let configured_auth =
        state.config.auth.enabled && super::auth::daemon_lan_auth_ok(&state.config);
    if configured_auth
        && !super::auth::remote_authorized(
            &req,
            &super::auth::DaemonAuthPolicy {
                token: state.auth_token.clone(),
                username: state.config.auth.username.clone(),
                password: state.config.auth.password.clone(),
                ..Default::default()
            },
        )
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"daemon authentication required"})),
        )
            .into_response();
    }
    let local_peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(addr)| addr.ip().is_loopback());
    if (!configured_auth && !local_peer)
        || !trusted_headers(req.headers(), req.method(), configured_auth)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"same-origin local console request required"})),
        )
            .into_response();
    }
    next.run(req).await
}

pub(super) type ActivityChat = ChatActivityRow;

pub(super) fn activity_chats(value: &serde_json::Value) -> Option<Vec<ActivityChat>> {
    let mut rows = serde_json::from_value::<ChatActivityPayload>(value.clone())
        .ok()?
        .chats;
    rows.retain(|row| row.session_state.is_some());
    if rows.len() > 500
        || rows.iter().any(|row| {
            row.id.len() > 1024
                || row.title.len() > 2048
                || row
                    .session_state
                    .as_ref()
                    .is_some_and(|value| value.len() > 64)
        })
    {
        return None;
    }
    Some(rows)
}

async fn open_observation(
    client: &reqwest::Client,
    base: &str,
    resume: Option<&parking_lot::RwLock<Observation>>,
) -> Result<ObservationSession, String> {
    let url = format!("{base}/v1/event-bus");
    let response = client
        .get(&url)
        .header("x-refact-observation", "1")
        .header("accept", "text/event-stream")
        .send()
        .await
        .map_err(|_| "engine observation connection failed")?;
    let mut feed = SseRecords::from_response(response)
        .map_err(|_| "unsupported or unauthorized engine observation")?;
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::Hello(hello),
        ..
    }) = feed.next().await.map_err(|_| "invalid engine hello")?
    else {
        return Err("invalid engine hello".into());
    };
    let Identity::Worker {
        instance_id,
        project_id,
    } = hello.identity
    else {
        return Err("unsupported engine identity".into());
    };
    if !refact_lsp::event_bus::hub::wire_id(&instance_id, 128)
        || !refact_lsp::event_bus::hub::wire_id(&project_id, 128)
        || hello.heartbeat_deadline_ms != HEARTBEAT_DEADLINE_MS
    {
        return Err("unsupported engine identity".into());
    }
    let identity = WorkerIdentity {
        instance_id,
        scope: Scope::project(project_id),
    };
    let cursor = resume.and_then(|resume| {
        let mut observation = resume.write();
        if observation.identity != identity {
            observation.checkpoint = None;
        }
        observation
            .checkpoint
            .as_ref()
            .map(|(cursor, _)| cursor.clone())
    });
    let request = ControlRequest {
        connection_id: hello.connection_id,
        request_id: 1,
        replace: Some(vec![Interest {
            topic: Topic::ChatActivity,
            scope: identity.scope.clone(),
            cursor,
            credits: None,
        }]),
        reset: None,
    };
    let response = client
        .post(format!("{url}/control"))
        .header("x-refact-observation", "1")
        .json(&request)
        .send()
        .await
        .map_err(|_| "engine subscription failed")?
        .error_for_status()
        .map_err(|_| "engine subscription refused")?;
    let ack = read_ack(response)
        .await
        .map_err(|_| "invalid engine subscription acknowledgement")?;
    let mut fence = SubscriptionFence::new(ack, request.request_id)
        .map_err(|_| "invalid engine subscription acknowledgement")?;
    loop {
        let record = feed
            .next()
            .await
            .map_err(|_| "engine subscription ended before acknowledgement")?;
        if matches!(
            fence
                .accept(record)
                .map_err(|_| "engine subscription refused")?,
            Some(SubscriptionEvent::Acknowledged)
        ) {
            return Ok(ObservationSession {
                identity,
                feed,
                fence,
            });
        }
    }
}

async fn follow_observation(
    state: Weak<DaemonState>,
    client: reqwest::Client,
    base: String,
    cancel: CancellationToken,
    mut shutdown: broadcast::Receiver<String>,
    observation: Arc<parking_lot::RwLock<Observation>>,
    mut session: ObservationSession,
) {
    let changed = || {
        if let Some(state) = state.upgrade() {
            state.event_bus.changed();
        }
    };
    'follow: loop {
        let mut chunks = None;
        loop {
            let record = tokio::select! {
                biased;
                _ = shutdown.recv() => break 'follow,
                _ = cancel.cancelled() => break 'follow,
                result = timeout(Duration::from_millis(HEARTBEAT_DEADLINE_MS), session.feed.next()) => match result {
                    Ok(Ok(record)) => record,
                    _ => break,
                },
            };
            let record = match session.fence.accept(record) {
                Ok(Some(SubscriptionEvent::Data(record))) => record,
                Ok(_) => continue,
                Err(_) => break,
            };
            if record.scope != session.identity.scope
                || record.topic != Topic::ChatActivity
                || record.data_type == DataType::Delta
            {
                continue;
            }
            let data_type = record.data_type;
            let cursor = Cursor {
                epoch: record.epoch.clone(),
                seq: record.seq,
            };
            if !refact_lsp::event_bus::hub::wire_id(&cursor.epoch, 128) {
                observation.write().checkpoint = None;
                break;
            }
            let checkpoint = match unpack(&mut chunks, record) {
                Ok(Some(payload)) => activity_chats(&payload).map(|chats| (cursor, chats)),
                Ok(None) if matches!(data_type, DataType::Gap | DataType::Unavailable) => None,
                Ok(None) => continue,
                Err(_) => {
                    observation.write().checkpoint = None;
                    break;
                }
            };
            observation.write().checkpoint = checkpoint;
            changed();
        }
        drop(chunks);
        drop(session);
        observation.write().online = false;
        changed();

        let mut attempt = 0u32;
        session = loop {
            let delay_ms = 150u64 * (1u64 << attempt.min(5));
            let jitter_ms = u64::from(rand::random::<u8>()) * delay_ms / 1024;
            let result = tokio::select! {
                biased;
                _ = shutdown.recv() => return,
                _ = cancel.cancelled() => return,
                result = async {
                    sleep(Duration::from_millis(delay_ms + jitter_ms)).await;
                    timeout(OBSERVATION_CONNECT_TIMEOUT, open_observation(&client, &base, Some(&observation))).await
                } => result,
            };
            if let Ok(Ok(session)) = result {
                break session;
            }
            attempt = attempt.saturating_add(1);
        };
        {
            let mut observation = observation.write();
            observation.identity = session.identity.clone();
            observation.online = true;
        }
        changed();
    }
    observation.write().online = false;
    changed();
}

fn attached_row(a: &Attachment, observation: &Observation) -> EngineRow {
    EngineRow {
        id: a.id.clone(),
        kind: "attached".into(),
        label: a.label.clone(),
        project_id: None,
        root: None,
        state: if observation.online {
            "attached"
        } else {
            "offline"
        }
        .into(),
        instance_id: Some(observation.identity.instance_id.clone()),
        http_port: Some(a.port),
        observe_only: true,
        log_stream: false,
        logs_unavailable_reason: Some(
            "External engines do not provide a supported live log stream".into(),
        ),
        observed_at_ms: None,
        error: None,
    }
}

pub async fn attach(
    State(state): State<Arc<DaemonState>>,
    Json(request): Json<AttachRequest>,
) -> Result<Json<EngineRow>, (StatusCode, Json<serde_json::Value>)> {
    let run = async {
        let base = endpoint(&request.host, request.port).map_err(str::to_string)?;
        let label = request
            .label
            .unwrap_or_else(|| format!("{}:{}", request.host, request.port));
        if label.len() > 256 || label.chars().any(char::is_control) {
            return Err("label must contain at most 256 bytes without control characters".into());
        }
        let _admission = state.console.admission.lock().await;
        let mut shutdown = state.shutdown_receiver();
        if state.is_shutting_down() {
            return Err("daemon is shutting down".into());
        }
        {
            let attachments = state.console.attachments.read().await;
            if let Some(existing) = attachments
                .values()
                .find(|a| a.host == request.host && a.port == request.port)
            {
                return Ok(attached_row(existing, &existing.observation.read()));
            }
            if attachments.len() >= 32 {
                return Err("attachment limit reached".into());
            }
        }
        let session = tokio::select! {
            biased;
            _ = shutdown.recv() => return Err("daemon is shutting down".into()),
            result = timeout(OBSERVATION_CONNECT_TIMEOUT, open_observation(&state.console.client, &base, None)) => {
                result.map_err(|_| "attachment observation timed out".to_string())??
            }
        };
        let mut attachments = state.console.attachments.write().await;
        let observation = Arc::new(parking_lot::RwLock::new(Observation {
            identity: session.identity.clone(),
            online: true,
            checkpoint: None,
        }));
        let cancel = CancellationToken::new();
        let follower = tokio::spawn(follow_observation(
            Arc::downgrade(&state),
            state.console.client.clone(),
            base,
            cancel.clone(),
            shutdown,
            observation.clone(),
            session,
        ));
        let attachment = Attachment {
            id: format!("attached:{}", uuid::Uuid::new_v4()),
            host: request.host,
            port: request.port,
            label,
            cancel,
            follower,
            observation,
        };
        let row = attached_row(&attachment, &attachment.observation.read());
        attachments.insert(attachment.id.clone(), attachment);
        state.event_bus.changed();
        Ok(row)
    };
    run.await
        .map(Json)
        .map_err(|error: String| (StatusCode::BAD_REQUEST, Json(json!({"error":error}))))
}

pub async fn detach(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if !id.starts_with("attached:") {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut attachments = state.console.attachments.write().await;
    let mut removed = attachments.remove(&id);
    if let Some(a) = &mut removed {
        a.stop();
        state.event_bus.changed();
        let _ = (&mut a.follower).await;
    }
    Ok(Json(json!({"detached":removed.is_some()})))
}

async fn collect(state: &DaemonState) -> Vec<(EngineRow, ChatObservation)> {
    let mut rows = Vec::new();
    let projects = state.projects.read().await.list();
    for entry in projects {
        let info = state.supervisor.worker_info(&entry.id).await;
        let active = state.supervisor.bus_live(&entry.id).await;
        let identity = if active {
            state.supervisor.observed_worker_identity(&entry.id).await
        } else {
            None
        };
        let state_label = match info.as_ref().map(|i| &i.state) {
            Some(WorkerState::Starting) => "starting",
            Some(WorkerState::Ready) if active => "ready",
            Some(WorkerState::Ready) => "offline",
            Some(WorkerState::Stopping) => "stopping",
            Some(WorkerState::Crashed) => "crashed",
            Some(WorkerState::Failed {
                ..
            }) => "failed",
            _ => "stopped",
        };
        let chats = state.event_bus.managed_chats.read().get(&entry.id).cloned();
        let row = EngineRow {
            id: format!("managed:{}", entry.id),
            kind: "managed".into(),
            label: entry.slug,
            project_id: Some(entry.id),
            root: Some(entry.root.to_string_lossy().into()),
            state: state_label.into(),
            instance_id: identity.map(|id| id.instance_digest),
            http_port: info.as_ref().map(|i| i.http_port).filter(|port| *port > 0),
            observe_only: false,
            log_stream: false,
            logs_unavailable_reason: Some("explicit download only".into()),
            observed_at_ms: None,
            error: None,
        };
        let observation = observation_row(&row, chats);
        rows.push((row, observation));
    }
    for attachment in state.console.attachments.read().await.values() {
        let observation = attachment.observation.read();
        let row = attached_row(attachment, &observation);
        let chats = if observation.online {
            observation
                .checkpoint
                .as_ref()
                .map(|(_, chats)| chats.clone())
        } else {
            None
        };
        rows.push((row.clone(), observation_row(&row, chats)));
    }
    rows.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    rows
}

fn observation_row(row: &EngineRow, chats: Option<Vec<ActivityChat>>) -> ChatObservation {
    ChatObservation {
        engine_id: row.id.clone(),
        coverage: "loaded_sessions",
        observed_at_ms: None,
        status: if chats.is_some() {
            "available"
        } else if row.state == "stopped" {
            "stopped"
        } else {
            "unavailable"
        }
        .into(),
        error: None,
        chats: chats.unwrap_or_default(),
    }
}

pub(super) async fn bus_observations(state: &DaemonState) -> serde_json::Value {
    let (engines, observations): (Vec<_>, Vec<_>) = collect(state).await.into_iter().unzip();
    json!({"schema_version": 1, "engines": engines, "observations": observations})
}

pub fn routes(state: Arc<DaemonState>) -> axum::Router<(Arc<DaemonState>, u16)> {
    axum::Router::new()
        .route("/daemon/v1/engines/attach", axum::routing::post(attach))
        .route("/daemon/v1/engines/:id", axum::routing::delete(detach))
        .layer(axum::extract::DefaultBodyLimit::max(4096))
        .layer(axum::middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::sse::{Event, Sse};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use refact_runtime_api::event_bus::{
        DataEnvelope, Hello, Seq, SnapshotBegin, SnapshotChunk, SnapshotEncoding, SnapshotEnd,
        SubscriptionAck, HEARTBEAT_INTERVAL_MS, MAX_RECORD_BYTES, VERSION,
    };
    use std::convert::Infallible;
    use tokio::sync::{mpsc, oneshot};

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn fixture_state(dir: &std::path::Path) -> Arc<DaemonState> {
        let mut config = super::super::config::DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.token = Some("fixture-daemon-secret".into());
        DaemonState::new_with_daemon_dir(
            config,
            super::super::events::EventBus::new(dir.join("events.jsonl")),
            Some("fixture-daemon-secret".into()),
            dir.to_path_buf(),
            0,
        )
    }

    async fn fixture_server(app: axum::Router) -> (u16, JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = axum::Server::from_tcp(listener)
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(async move {
            server.await.unwrap();
        });
        (port, task)
    }

    struct FixtureSubscription {
        interest: Interest,
        frames: mpsc::UnboundedSender<WireRecord>,
        closed: oneshot::Receiver<()>,
    }

    impl FixtureSubscription {
        fn send(&self, record: WireRecord) {
            self.frames.send(record).unwrap();
        }

        fn ack(&self) {
            self.send(ack_record(1, 1));
        }

        fn data(
            &self,
            seq: u64,
            revision: u64,
            data_type: DataType,
            payload: serde_json::Value,
        ) -> WireRecord {
            WireRecord::Data(DataEnvelope {
                v: VERSION,
                topic: Topic::ChatActivity,
                scope: self.interest.scope.clone(),
                epoch: "fixture-epoch".into(),
                seq: Seq(seq),
                subscription_revision: revision,
                data_type,
                payload,
            })
        }

        fn snapshot(&self, seq: u64, title: &str) {
            self.send(self.data(
                seq,
                1,
                DataType::Snapshot,
                json!({"chats": [chat("same-chat", title)]}),
            ));
        }
    }

    fn chat(id: &str, title: &str) -> ChatActivityRow {
        ChatActivityRow {
            id: id.into(),
            title: title.into(),
            session_state: Some("paused".into()),
            recovery_state: None,
            updated_at_ms: 100,
            schedule_count: 2,
            paused_schedule_count: 1,
        }
    }

    fn ack_record(request_id: u64, subscription_revision: u64) -> WireRecord {
        WireRecord::Control(ControlEnvelope::new(ControlRecord::SubscriptionAck(
            SubscriptionAck {
                request_id,
                subscription_revision,
            },
        )))
    }

    fn fixture_headers(headers: &HeaderMap) {
        assert!(!headers.contains_key(header::AUTHORIZATION));
        assert!(!headers.contains_key(header::COOKIE));
        assert_eq!(headers["x-refact-observation"], "1");
    }

    fn fixture_app(
        identities: Vec<(&'static str, &'static str)>,
    ) -> (axum::Router, mpsc::UnboundedReceiver<FixtureSubscription>) {
        let identities = Arc::new(parking_lot::Mutex::new(identities.into_iter().enumerate()));
        let pending = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let get_pending = pending.clone();
        let (subscribed, subscriptions) = mpsc::unbounded_channel();
        let app = axum::Router::new()
            .route(
                "/v1/event-bus",
                axum::routing::get(move |headers: HeaderMap| {
                    fixture_headers(&headers);
                    let identity = identities.lock().next();
                    let pending = get_pending.clone();
                    async move {
                        let (n, (instance_id, project_id)) =
                            identity.expect("unexpected second feed or reconnect");
                        let connection_id = format!("fixture-{n}");
                        let hello = WireRecord::Control(ControlEnvelope::new(
                            ControlRecord::Hello(Hello {
                                connection_id: connection_id.clone(),
                                identity: Identity::Worker {
                                    instance_id: instance_id.into(),
                                    project_id: project_id.into(),
                                },
                                heartbeat_interval_ms: HEARTBEAT_INTERVAL_MS,
                                heartbeat_deadline_ms: HEARTBEAT_DEADLINE_MS,
                            }),
                        ));
                        let (frames, mut incoming) = mpsc::unbounded_channel();
                        let (on_drop, closed) = oneshot::channel();
                        pending
                            .lock()
                            .insert(connection_id, (frames, closed, project_id));
                        let sse = |record: WireRecord| {
                            let data = serde_json::to_string(&record).unwrap();
                            assert!(data.len() <= MAX_RECORD_BYTES);
                            Ok::<_, Infallible>(Event::default().data(data))
                        };
                        Sse::new(async_stream::stream! {
                            let _on_drop = on_drop;
                            yield sse(hello);
                            while let Some(record) = incoming.recv().await {
                                yield sse(record);
                            }
                        })
                    }
                }),
            )
            .route(
                "/v1/event-bus/control",
                axum::routing::post(
                    move |headers: HeaderMap, Json(request): Json<ControlRequest>| {
                        fixture_headers(&headers);
                        let (frames, closed, project_id) = pending
                            .lock()
                            .remove(&request.connection_id)
                            .expect("unknown subscription connection");
                        let [interest]: [Interest; 1] =
                            request.replace.unwrap().try_into().unwrap();
                        assert_eq!(request.request_id, 1);
                        assert!(request.reset.is_none());
                        assert_eq!(interest.topic, Topic::ChatActivity);
                        assert_eq!(interest.scope, Scope::project(project_id));
                        assert!(subscribed
                            .send(FixtureSubscription {
                                interest,
                                frames,
                                closed
                            })
                            .is_ok());
                        async {
                            Json(SubscriptionAck {
                                request_id: 1,
                                subscription_revision: 1,
                            })
                        }
                    },
                ),
            )
            .route(
                "/fixture-alive",
                axum::routing::get(|| async { StatusCode::NO_CONTENT }),
            );
        (app, subscriptions)
    }

    async fn next_subscription(
        subscriptions: &mut mpsc::UnboundedReceiver<FixtureSubscription>,
    ) -> FixtureSubscription {
        timeout(TEST_TIMEOUT, subscriptions.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn attach_request(port: u16) -> Json<AttachRequest> {
        Json(AttachRequest {
            host: "127.0.0.1".into(),
            port,
            label: Some("local".into()),
        })
    }

    fn start_attach(state: &Arc<DaemonState>, port: u16) -> JoinHandle<EngineRow> {
        let state = state.clone();
        tokio::spawn(async move { attach(State(state), attach_request(port)).await.unwrap().0 })
    }

    async fn observed(
        state: &DaemonState,
        ready: impl Fn(&EngineRow, &ChatObservation) -> bool,
    ) -> (EngineRow, ChatObservation) {
        timeout(TEST_TIMEOUT, async {
            loop {
                let mut rows = collect(state).await;
                assert_eq!(rows.len(), 1);
                let (engine, observation) = rows.pop().unwrap();
                if ready(&engine, &observation) {
                    return (engine, observation);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn attached_observation_is_isolated_fenced_and_detach_never_manages_process() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture_state(dir.path());
        let (app, mut subscriptions) = fixture_app(vec![("instance", "local"); 2]);
        let (port, task) = fixture_server(app).await;
        let attached = start_attach(&state, port);
        let first = next_subscription(&mut subscriptions).await;
        assert_eq!(first.interest.cursor, None);
        first.ack();
        let a = attached.await.unwrap();
        assert!(!a.log_stream);
        assert!(a.observe_only);
        first.snapshot(1, "<script>secret</script>");
        let (_, before) = observed(&state, |_, obs| obs.status == "available").await;
        assert_eq!(
            before.chats,
            vec![chat("same-chat", "<script>secret</script>")]
        );
        assert!(state.supervisor.worker_infos().await.is_empty());
        assert!(state.proxy_activity.read().is_empty());
        let duplicate = attach(State(state.clone()), attach_request(port))
            .await
            .unwrap()
            .0;
        assert_eq!(duplicate.id, a.id);
        assert_eq!(duplicate.state, "attached");
        assert!(subscriptions.try_recv().is_err());

        drop(first);
        let resumed = next_subscription(&mut subscriptions).await;
        assert_eq!(
            resumed.interest.cursor,
            Some(Cursor {
                epoch: "fixture-epoch".into(),
                seq: Seq(1)
            })
        );
        let duplicate = attach(State(state.clone()), attach_request(port))
            .await
            .unwrap()
            .0;
        assert_eq!(duplicate.id, a.id);
        assert_eq!(duplicate.state, "offline");
        let (_, offline) = observed(&state, |engine, _| engine.state == "offline").await;
        assert_eq!(offline.status, "unavailable");
        assert!(offline.chats.is_empty());
        resumed.ack();
        let (_, after) = observed(&state, |engine, _| engine.state == "attached").await;
        assert_eq!(after.status, "available");
        assert_eq!(after.chats, before.chats);

        let follower = state.console.attachments.read().await[&a.id]
            .follower
            .abort_handle();
        assert_eq!(
            detach(State(state.clone()), Path(a.id)).await.unwrap().0["detached"],
            true
        );
        assert!(follower.is_finished());
        assert!(collect(&state).await.is_empty());
        assert!(timeout(TEST_TIMEOUT, resumed.closed)
            .await
            .unwrap()
            .is_err());
        assert!(subscriptions.try_recv().is_err());
        assert!(state
            .console
            .client
            .get(format!("http://127.0.0.1:{port}/fixture-alive"))
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn attached_observation_ignores_data_until_exact_ack_and_only_current_revision() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture_state(dir.path());
        let (app, mut subscriptions) = fixture_app(vec![("instance", "local"); 3]);
        let (port, task) = fixture_server(app).await;
        let untethered = {
            let state = state.clone();
            tokio::spawn(async move { attach(State(state), attach_request(port)).await })
        };
        let no_ack = next_subscription(&mut subscriptions).await;
        no_ack.send(ack_record(2, 1));
        no_ack.snapshot(1, "wrong request id");
        no_ack.send(ack_record(1, 2));
        no_ack.snapshot(2, "wrong revision ack");
        drop(no_ack);
        assert!(untethered.await.unwrap().is_err());
        assert!(collect(&state).await.is_empty());

        let attached = start_attach(&state, port);
        let first = next_subscription(&mut subscriptions).await;
        first.send(ack_record(2, 1));
        first.snapshot(1, "pre-ACK");
        first.ack();
        let a = attached.await.unwrap();
        first.send(first.data(
            2,
            2,
            DataType::Snapshot,
            json!({"chats": [chat("wrong", "wrong revision")]}),
        ));
        drop(first);
        let resumed = next_subscription(&mut subscriptions).await;
        assert_eq!(
            resumed.interest.cursor, None,
            "rejected frame must not become the resume cursor"
        );
        let stopped = state.console.attachments.read().await[&a.id]
            .follower
            .abort_handle();
        assert_eq!(
            detach(State(state.clone()), Path(a.id)).await.unwrap().0["detached"],
            true
        );
        assert!(stopped.is_finished());
        assert!(timeout(TEST_TIMEOUT, resumed.closed)
            .await
            .unwrap()
            .is_err());
        assert!(collect(&state).await.is_empty());
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn attached_observation_resets_cursor_for_different_worker_or_project_scope() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture_state(dir.path());
        let (app, mut subscriptions) = fixture_app(vec![
            ("old-instance", "local"),
            ("new-instance", "local"),
            ("new-instance", "new-scope"),
        ]);
        let (port, task) = fixture_server(app).await;
        let attached = start_attach(&state, port);
        let old = next_subscription(&mut subscriptions).await;
        old.ack();
        let a = attached.await.unwrap();
        assert_eq!(a.instance_id.as_deref(), Some("old-instance"));
        old.snapshot(1, "old worker");
        observed(&state, |_, obs| obs.status == "available").await;
        drop(old);

        let new = next_subscription(&mut subscriptions).await;
        assert_eq!(new.interest.cursor, None);
        new.ack();
        let (engine, empty) = observed(&state, |engine, _| engine.state == "attached").await;
        assert_eq!(engine.id, a.id);
        assert_eq!(engine.instance_id.as_deref(), Some("new-instance"));
        assert_eq!(empty.status, "unavailable");
        assert!(empty.chats.is_empty());
        new.snapshot(1, "new worker");
        let (_, projection) = observed(&state, |_, obs| obs.status == "available").await;
        assert_eq!(projection.chats[0].title, "new worker");
        drop(new);

        let scope_changed = next_subscription(&mut subscriptions).await;
        assert_eq!(scope_changed.interest.cursor, None);
        assert_eq!(scope_changed.interest.scope, Scope::project("new-scope"));
        scope_changed.ack();
        let (_, empty) = observed(&state, |engine, _| engine.state == "attached").await;
        assert_eq!(empty.status, "unavailable");
        assert!(empty.chats.is_empty());
        scope_changed.snapshot(1, "new project");
        let (_, projection) = observed(&state, |_, obs| obs.status == "available").await;
        assert_eq!(projection.chats[0].title, "new project");
        assert_eq!(
            detach(State(state.clone()), Path(a.id)).await.unwrap().0["detached"],
            true
        );
        task.abort();
        let _ = task.await;
    }

    fn chunked_projection(
        subscription: &FixtureSubscription,
        seq: u64,
        title: &str,
    ) -> (Vec<ActivityChat>, Vec<WireRecord>) {
        let chats = (0..150)
            .map(|n| chat(&format!("chat-{n}"), title))
            .collect::<Vec<_>>();
        let bytes = serde_json::to_vec(&json!({"chats": &chats})).unwrap();
        assert!(bytes.len() > MAX_RECORD_BYTES);
        let chunks = bytes.chunks(180 * 1024);
        let chunk_count = chunks.len();
        let mut records = vec![subscription.data(
            seq,
            1,
            DataType::SnapshotBegin,
            json!(SnapshotBegin {
                encoding: SnapshotEncoding::Base64Json,
                byte_length: bytes.len(),
                chunk_count,
            }),
        )];
        for (index, bytes) in chunks.enumerate() {
            records.push(subscription.data(
                seq,
                1,
                DataType::SnapshotChunk,
                json!(SnapshotChunk {
                    index,
                    data: STANDARD.encode(bytes),
                }),
            ));
        }
        records.push(subscription.data(
            seq,
            1,
            DataType::SnapshotEnd,
            json!(SnapshotEnd {
                chunk_count
            }),
        ));
        (chats, records)
    }

    #[tokio::test]
    async fn attached_observation_commits_only_complete_valid_chunked_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture_state(dir.path());
        let (app, mut subscriptions) = fixture_app(vec![("instance", "local"); 4]);
        let (port, task) = fixture_server(app).await;
        let attached = start_attach(&state, port);
        let first = next_subscription(&mut subscriptions).await;
        first.ack();
        let a = attached.await.unwrap();
        first.snapshot(1, "previous complete projection");
        observed(&state, |_, obs| obs.status == "available").await;
        let title = "long title".repeat(200);
        let (_, partial) = chunked_projection(&first, 2, &title);
        for record in partial.into_iter().take(2) {
            first.send(record);
        }
        drop(first);

        let recovered = next_subscription(&mut subscriptions).await;
        assert_eq!(
            recovered.interest.cursor.as_ref().map(|c| c.seq),
            Some(Seq(1))
        );
        recovered.ack();
        let (expected, complete) = chunked_projection(&recovered, 2, &title);
        for record in complete {
            recovered.send(record);
        }
        let (_, projection) = observed(&state, |_, obs| obs.chats.len() == 150).await;
        assert_eq!(projection.chats, expected);
        drop(recovered);

        let resumed = next_subscription(&mut subscriptions).await;
        assert_eq!(
            resumed.interest.cursor.as_ref().map(|c| c.seq),
            Some(Seq(2))
        );
        resumed.ack();
        observed(&state, |_, obs| obs.status == "available").await;
        let (_, invalid) = chunked_projection(&resumed, 3, &"x".repeat(2049));
        for record in invalid {
            resumed.send(record);
        }
        let (_, projection) = observed(&state, |engine, obs| {
            engine.state == "attached" && obs.status == "unavailable"
        })
        .await;
        assert!(projection.chats.is_empty());
        drop(resumed);
        let fresh = next_subscription(&mut subscriptions).await;
        assert_eq!(fresh.interest.cursor, None);
        fresh.ack();
        fresh.snapshot(4, "fresh projection");
        let (_, projection) = observed(&state, |_, obs| obs.status == "available").await;
        assert_eq!(
            projection.chats,
            vec![chat("same-chat", "fresh projection")]
        );
        assert_eq!(
            detach(State(state.clone()), Path(a.id)).await.unwrap().0["detached"],
            true
        );
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn unsupported_auth_redirect_and_body_limits_fail_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture_state(dir.path());
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::UNAUTHORIZED,
            StatusCode::FOUND,
        ] {
            let app = axum::Router::new().route(
                "/v1/event-bus",
                axum::routing::get(move || async move {
                    (status, [(header::LOCATION, "http://192.0.2.1/")], "")
                }),
            );
            let (port, task) = fixture_server(app).await;
            let result = open_observation(
                &state.console.client,
                &endpoint("127.0.0.1", port).unwrap(),
                None,
            )
            .await;
            assert_eq!(
                result.err().as_deref(),
                Some("unsupported or unauthorized engine observation")
            );
            task.abort();
            let _ = task.await;
        }
        let app = axum::Router::new().route(
            "/v1/event-bus",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!(
                        "data: {}\n\n",
                        "x".repeat(refact_runtime_api::event_bus::MAX_RECORD_BYTES + 64)
                    ),
                )
            }),
        );
        let (port, task) = fixture_server(app).await;
        let result = open_observation(
            &state.console.client,
            &endpoint("127.0.0.1", port).unwrap(),
            None,
        )
        .await;
        assert_eq!(result.err().as_deref(), Some("invalid engine hello"));
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn stopped_project_overview_does_not_wake_or_touch_activity() {
        let dir = tempfile::tempdir().unwrap();
        let state = fixture_state(dir.path());
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let project = state.projects.write().await.open(root).await.unwrap();
        let rows = collect(&state).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.id, format!("managed:{}", project.id));
        assert_eq!(rows[0].1.status, "stopped");
        assert!(state.supervisor.worker_infos().await.is_empty());
        assert!(state.proxy_activity.read().is_empty());
        assert_eq!(
            state
                .projects
                .read()
                .await
                .get(&project.id)
                .unwrap()
                .last_active_ms,
            project.last_active_ms
        );
    }

    #[tokio::test]
    async fn named_host_console_requires_existing_daemon_auth_and_same_origin() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let mut config = super::super::config::DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.token = Some("daemon-secret".into());
        let state = DaemonState::new_with_daemon_dir(
            config,
            super::super::events::EventBus::new(dir.path().join("events")),
            Some("daemon-secret".into()),
            dir.path().to_path_buf(),
            0,
        );
        let app = super::super::server::make_router(state, 8488);
        for (token, origin, expected) in [
            (
                false,
                "http://svakhreev-work.local:8488",
                StatusCode::UNAUTHORIZED,
            ),
            (true, "http://svakhreev-work.local:8488", StatusCode::OK),
            (true, "http://evil.example", StatusCode::FORBIDDEN),
        ] {
            let mut req = Request::builder()
                .method("DELETE")
                .uri("/daemon/v1/engines/attached:missing")
                .header(header::HOST, "svakhreev-work.local:8488")
                .header(header::ORIGIN, origin);
            if token {
                req = req.header(header::AUTHORIZATION, "Bearer daemon-secret");
            }
            let mut req = req.body(axum::body::Body::empty()).unwrap();
            req.extensions_mut()
                .insert(ConnectInfo("192.0.2.2:5000".parse::<SocketAddr>().unwrap()));
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
        }
        let mut local = Request::builder()
            .method("DELETE")
            .uri("/daemon/v1/engines/attached:missing")
            .header(header::HOST, "127.0.0.1:8488")
            .body(axum::body::Body::empty())
            .unwrap();
        local
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:5000".parse::<SocketAddr>().unwrap()));
        assert_eq!(
            app.clone().oneshot(local).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let mut local = Request::builder()
            .method("DELETE")
            .uri("/daemon/v1/engines/attached:missing")
            .header(header::HOST, "127.0.0.1:8488")
            .header(header::COOKIE, "refact_daemon_auth=daemon-secret")
            .body(axum::body::Body::empty())
            .unwrap();
        local
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:5000".parse::<SocketAddr>().unwrap()));
        assert_eq!(app.oneshot(local).await.unwrap().status(), StatusCode::OK);
    }

    #[test]
    fn exact_loopback_only() {
        for host in [
            "localhost",
            "127.1",
            "127.0.0.2",
            "example.com",
            "http://127.0.0.1",
            "::ffff:127.0.0.1",
        ] {
            assert!(endpoint(host, 8001).is_err());
        }
        assert!(endpoint("127.0.0.1", 0).is_err());
        assert_eq!(endpoint("::1", 8001).unwrap(), "http://[::1]:8001");
        assert!(serde_json::from_value::<AttachRequest>(
            json!({"host":"127.0.0.1","port":8001,"token":"secret"})
        )
        .is_err());
    }
    #[test]
    fn console_rejects_cross_origin_and_simple_mutation() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:8488".parse().unwrap());
        assert!(trusted_headers(&headers, &Method::GET, false));
        assert!(!trusted_headers(&headers, &Method::POST, false));
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        headers.insert(header::ORIGIN, "http://127.0.0.1:8488".parse().unwrap());
        assert!(trusted_headers(&headers, &Method::POST, false));
        headers.insert(header::HOST, "svakhreev-work.local:8488".parse().unwrap());
        headers.insert(
            header::ORIGIN,
            "http://svakhreev-work.local:8488".parse().unwrap(),
        );
        assert!(trusted_headers(&headers, &Method::POST, true));
        assert!(!trusted_headers(&headers, &Method::POST, false));
        headers.insert(header::ORIGIN, "http://127.0.0.1:9999".parse().unwrap());
        assert!(!trusted_headers(&headers, &Method::POST, false));
    }
}
