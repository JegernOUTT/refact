use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use refact_runtime_api::event_bus::payload::{WorkerHealthPayload, WorkerState as Health};
use refact_runtime_api::event_bus::*;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::{sleep, timeout, Instant};
use tokio_util::sync::CancellationToken;

use super::auth::BusAccess;
use super::state::DaemonState;
use refact_lsp::event_bus::hub::{
    is_log, scoped_list, Hub, LogSnapshot, Partition, PublishError, BROKER_MAX_CONTROL_BYTES,
    BROKER_MAX_TOPICS,
};
use refact_lsp::http::multiuser::RequestIdentity;

mod access;
#[cfg(test)]
mod access_tests;

const BUS_PATH: &str = "/v1/event-bus";
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOCAL_EVENTS: usize = 128;

type RouteState = (Arc<DaemonState>, u16);

pub(super) type ManagedChats =
    Arc<parking_lot::RwLock<BTreeMap<String, Vec<super::console::ActivityChat>>>>;

pub(crate) struct DaemonBus {
    pub(super) hub: Arc<Hub>,
    instance_id: String,
    updates: watch::Sender<u64>,
    access: watch::Sender<u64>,
    pub(super) managed_chats: ManagedChats,
}

impl DaemonBus {
    pub(super) fn new(
        hub: Arc<Hub>,
        managed_chats: ManagedChats,
        updates: watch::Sender<u64>,
        access: watch::Sender<u64>,
    ) -> Self {
        Self {
            hub,
            instance_id: uuid::Uuid::new_v4().to_string(),
            updates,
            access,
            managed_chats,
        }
    }

    pub(super) fn changed(&self) {
        self.updates.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub(super) fn access_changed(&self) {
        self.access.send_modify(|revision| {
            *revision = revision.wrapping_add(1);
            for (partition, key) in self.hub.interests() {
                if scoped_list(&key) {
                    self.hub.forget(partition, &key);
                }
            }
        });
    }

    fn identity(&self, project_id: Option<String>) -> Identity {
        Identity::Daemon {
            instance_id: self.instance_id.clone(),
            launch_nonce: launch_nonce(),
            project_id,
        }
    }
}

pub(crate) fn launch_nonce() -> Option<String> {
    std::env::var("REFACT_DAEMON_LAUNCH_NONCE")
        .ok()
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

pub(super) fn routes() -> Router<RouteState> {
    Router::new()
        .route("/daemon/v1/event-bus", get(stream))
        .route("/daemon/v1/event-bus/control", post(control))
        .route("/daemon/v1/event-bus/ack", post(ack))
        .route("/p/:project_id/v1/event-bus", get(stream))
        .route("/p/:project_id/v1/event-bus/control", post(control))
        .route("/p/:project_id/v1/event-bus/ack", post(ack))
}

async fn stream(
    State((state, _)): State<RouteState>,
    Extension(access): Extension<BusAccess>,
    Extension(identity): Extension<RequestIdentity>,
    headers: HeaderMap,
) -> Response {
    let mut shutdown = state.shutdown_receiver();
    if state.is_shutting_down() {
        return error(ErrorCode::Shutdown);
    }
    if let Some(project) = &access.route_project {
        if state.projects.read().await.get(project).is_none() {
            return error(ErrorCode::NotFound);
        }
    }
    let client = match access::Client::bind(access, identity, &headers) {
        Ok(client) => client,
        Err(code) => return error(code),
    };
    let live_project = client.route.route_project.clone();
    let mut connection = match state.event_bus.hub.open(
        client.route.principal.clone(),
        state.event_bus.identity(live_project.clone()),
    ) {
        Ok(connection) => connection,
        Err(code) => return error(code),
    };
    let live_stream = match live_project {
        Some(project) => {
            state
                .supervisor
                .with_existing_project_op_lock(&project, || {
                    state.increment_live_proxy_stream(&project)
                })
                .await;
            Some(super::proxy::ProxyStreamGuard::new(state.clone(), project))
        }
        None => None,
    };
    let mut checks = access::Checks::start(client, state.clone(), connection.id(), live_stream);
    let records = async_stream::stream! {
        loop {
            let next = tokio::select! {
                biased;
                _ = shutdown.recv() => Err(ErrorCode::Shutdown),
                next = checks.next(&state, &mut connection) => next,
            };
            let record = match next {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(code) => {
                    drop(checks);
                    drop(connection);
                    let closing = WireRecord::Control(ControlEnvelope::new(ControlRecord::Closing(Closing { code })));
                    yield Ok::<_, Infallible>(Event::default().data(serde_json::to_string(&closing).expect("wire closing")));
                    break;
                }
            };
            yield Ok::<_, Infallible>(Event::default().data(record));
        }
    };
    let mut response = Sse::new(records).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store, no-transform"),
    );
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

async fn control(
    State((state, _)): State<RouteState>,
    Extension(access): Extension<BusAccess>,
    Extension(identity): Extension<RequestIdentity>,
    request: Request<Body>,
) -> Response {
    if state.is_shutting_down() {
        return error(ErrorCode::Shutdown);
    }
    let client = match access::Client::bind(access, identity, request.headers()) {
        Ok(client) => client,
        Err(code) => return error(code),
    };
    let request: ControlRequest = match read_json(request, MAX_CONTROL_BYTES).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    if !state
        .event_bus
        .hub
        .owns_connection(&client.route.principal, &request.connection_id)
    {
        return error(ErrorCode::NotFound);
    }
    if request
        .replace
        .as_ref()
        .is_some_and(|keys| keys.len() > MAX_TOPICS)
        || request
            .reset
            .as_ref()
            .is_some_and(|keys| keys.len() > MAX_TOPICS)
    {
        return error(ErrorCode::InvalidControl);
    }
    let revision = *state.event_bus.access.borrow();
    let subscribed = state.event_bus.hub.current_keys(&request.connection_id);
    let grants = match client.control_grants(&state, &request, &subscribed).await {
        Ok(grants) => grants,
        Err(code) => return error(code),
    };
    if !client.valid().await {
        state
            .event_bus
            .hub
            .revoke_connection(&request.connection_id);
        return error(ErrorCode::Revoked);
    }
    let projects = state.projects.read().await;
    let current = state.event_bus.access.borrow();
    if *current != revision {
        return error(ErrorCode::Unavailable);
    }
    // Dropping lost keys also invalidates a cached acknowledgement for the same request.
    client.retire_denied(&state, &request.connection_id, &subscribed, grants.as_ref());
    match state.event_bus.hub.commit_with_fresh_snapshots(
        &client.route.principal,
        request,
        |key| {
            client.authorize(key, grants.as_ref())?;
            authorize(&client.route, key, |project| {
                if key.topic == Topic::ProjectLogs {
                    projects.project_log_owner(project).is_some()
                } else {
                    projects.get(project).is_some()
                }
            })
        },
        fresh_snapshot,
    ) {
        Ok(ack) => Json(ack).into_response(),
        Err(code) => error(code),
    }
}

async fn ack(
    State((state, _)): State<RouteState>,
    Extension(access): Extension<BusAccess>,
    Extension(identity): Extension<RequestIdentity>,
    request: Request<Body>,
) -> Response {
    if state.is_shutting_down() {
        return error(ErrorCode::Shutdown);
    }
    let client = match access::Client::bind(access, identity, request.headers()) {
        Ok(client) => client,
        Err(code) => return error(code),
    };
    let ack: AckRequest = match read_json(request, MAX_ACK_BYTES).await {
        Ok(ack) => ack,
        Err(response) => return response,
    };
    if !client.valid().await {
        return error(ErrorCode::Revoked);
    }
    match state.event_bus.hub.ack(&client.route.principal, &ack) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(code) => error(code),
    }
}

async fn read_json<T: serde::de::DeserializeOwned>(
    request: Request<Body>,
    limit: usize,
) -> Result<T, Response> {
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| {
            !v.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        })
    {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(serde_json::json!({"code": ErrorCode::InvalidControl})),
        )
            .into_response());
    }
    let input = timeout(CONTROL_TIMEOUT, async {
        let mut body = request.into_body();
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    })
    .await;
    let bytes = match input {
        Ok(Ok(bytes)) => bytes,
        other => {
            let status = other
                .ok()
                .and_then(Result::err)
                .unwrap_or(StatusCode::REQUEST_TIMEOUT);
            return Err((
                status,
                Json(serde_json::json!({"code": ErrorCode::InvalidControl})),
            )
                .into_response());
        }
    };
    serde_json::from_slice(&bytes).map_err(|_| error(ErrorCode::InvalidControl))
}

fn fresh_snapshot(key: &TopicKey) -> bool {
    is_log(key) || object_key(key)
}

fn object_key(key: &TopicKey) -> bool {
    matches!(
        key.topic,
        Topic::McpStatus | Topic::McpInteractions | Topic::IntegrationsCatalog | Topic::TasksList
    ) || matches!(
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
}

fn authorize(
    access: &BusAccess,
    key: &TopicKey,
    registered: impl Fn(&str) -> bool,
) -> Result<Partition, ErrorCode> {
    match &key.scope {
        Scope::Daemon => {
            if access.route_project.is_some() {
                return Err(ErrorCode::Unauthorized);
            }
            if key.topic.scope_kind() != ScopeKind::Daemon {
                return Err(ErrorCode::InvalidScope);
            }
            Ok(Partition::Daemon)
        }
        Scope::Project {
            project_id, ..
        } => {
            if access
                .route_project
                .as_ref()
                .is_some_and(|project| project_id != project)
            {
                return Err(ErrorCode::Unauthorized);
            }
            if !registered(project_id) {
                return Err(ErrorCode::NotFound);
            }
            if key.topic == Topic::ProjectLogs {
                return match &key.scope {
                    _ if access.route_project.is_some() => Err(ErrorCode::Unauthorized),
                    Scope::Project {
                        chat_id: None,
                        resource_id: None,
                        variant: None,
                        ..
                    } => Ok(Partition::Project),
                    _ => Err(ErrorCode::InvalidScope),
                };
            }
            refact_lsp::event_bus::validate_project_key(key, project_id)?;
            if !matches!(
                key.topic,
                Topic::EngineIdentity
                    | Topic::WorkerHealth
                    | Topic::WorkspaceRoots
                    | Topic::WorkspaceIndexing
                    | Topic::CatalogCaps
                    | Topic::CatalogModes
                    | Topic::CatalogModels
                    | Topic::CatalogTools
                    | Topic::CatalogCommands
                    | Topic::CatalogHooks
                    | Topic::CatalogCustomization
                    | Topic::SettingsDefaults
                    | Topic::SettingsProjectDefaults
                    | Topic::SettingsProjectConfigs
                    | Topic::SettingsProjectInformation
                    | Topic::SettingsIndexing
                    | Topic::SettingsSkills
                    | Topic::SettingsCoordination
                    | Topic::SettingsBrowser
                    | Topic::SettingsWebSearch
                    | Topic::SettingsPrivacyPolicy
                    | Topic::SettingsPrivacyStatus
                    | Topic::SettingsTrajectory
                    | Topic::SetupStatus
                    | Topic::ProviderCatalog
                    | Topic::ProviderReadiness
                    | Topic::ProviderQuota
                    | Topic::ProviderAccount
                    | Topic::ChatThread
                    | Topic::ChatSettings
                    | Topic::ChatSubmission
                    | Topic::ChatPersistence
                    | Topic::ChatSkills
                    | Topic::ChatCollaboration
                    | Topic::ChatActivity
                    | Topic::HistoryList
                    | Topic::Notifications
                    | Topic::AgentsStatus
                    | Topic::TasksList
                    | Topic::TaskDetail
                    | Topic::TaskBoard
                    | Topic::ProviderOauth
                    | Topic::McpStatus
                    | Topic::McpOauth
                    | Topic::McpInteractions
                    | Topic::IntegrationsCatalog
                    | Topic::TaskDocuments
                    | Topic::TaskMemories
                    | Topic::TaskGoal
                    | Topic::JobsStatus
                    | Topic::PythonWorkspace
                    | Topic::ProviderOauthAttempt
                    | Topic::AppsCatalog
                    | Topic::AppsViews
                    | Topic::WorkOverview
                    | Topic::WorkCausal
                    | Topic::Attention
                    | Topic::WorkspaceFiles
                    | Topic::WorkspaceGit
                    | Topic::WorkspaceWorktrees
                    | Topic::WorkspaceOrganization
                    | Topic::CodeintelStatus
                    | Topic::SchedulerAutomation
                    | Topic::SchedulerCron
                    | Topic::MetricsOverview
                    | Topic::ReviewStatus
                    | Topic::ReviewDeliveries
                    | Topic::BuddyState
                    | Topic::BuddyWork
                    | Topic::BuddyAttention
                    | Topic::BuddyDecisions
                    | Topic::BuddyApprovals
                    | Topic::BuddyOperator
                    | Topic::ExecList
                    | Topic::ExecProcess
                    | Topic::VoiceStatus
                    | Topic::VoiceTranscript
                    | Topic::BrowserStatus
                    | Topic::BrowserFrame
                    | Topic::BrowserSelection
            ) {
                return Err(ErrorCode::UnsupportedTopic);
            }
            Ok(Partition::Project)
        }
    }
}

fn error(code: ErrorCode) -> Response {
    let status = match code {
        ErrorCode::Unauthorized | ErrorCode::Revoked => StatusCode::FORBIDDEN,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::StaleRequest => StatusCode::CONFLICT,
        ErrorCode::Shutdown | ErrorCode::Unavailable | ErrorCode::SlowConsumer => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::BAD_REQUEST,
    };
    (status, Json(serde_json::json!({"code": code}))).into_response()
}

fn local_key(topic: Topic) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::Daemon,
    }
}
fn worker_key(topic: Topic, project: &str) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::project(project),
    }
}

pub(super) fn worker_instance(nonce: &str) -> String {
    hex::encode(Sha256::digest(nonce.as_bytes()))
}

pub(super) const BROKER_SECRET_ENV: &str = refact_lsp::event_bus::BROKER_SECRET_ENV;

/// An independent random broker secret for one worker launch. The worker receives it only through
/// `BROKER_SECRET_ENV`; the feed presents it as the broker bearer.
pub(super) fn new_broker_secret() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

pub(super) fn invalidate_worker(hub: &Hub, project: &str) {
    hub.invalidate_project_sources(project, GapReason::EpochChanged);
}

pub(super) fn publish_health(hub: &Hub, project: &str, state: Health, instance_id: Option<String>) {
    let _ = hub.replace(
        Partition::Project,
        worker_key(Topic::WorkerHealth, project),
        &WorkerHealthPayload {
            state,
            instance_id,
        },
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FeedStatus {
    Connecting,
    Live,
    Foreign,
}

pub(super) struct WorkerFeed {
    cancel: CancellationToken,
    ready: Arc<AtomicBool>,
    pub(super) status: watch::Receiver<FeedStatus>,
    _task: tokio::task::JoinHandle<()>,
}

impl Drop for WorkerFeed {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl WorkerFeed {
    pub(super) fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    pub(super) fn start(
        hub: Arc<Hub>,
        guard: Arc<parking_lot::Mutex<()>>,
        client: reqwest::Client,
        project_id: String,
        origin: String,
        nonce: &str,
        broker_secret: &str,
        managed_chats: ManagedChats,
        updates: watch::Sender<u64>,
        access: watch::Receiver<u64>,
    ) -> Self {
        let (status_tx, status) = watch::channel(FeedStatus::Connecting);
        let cancel = CancellationToken::new();
        let instance = worker_instance(nonce);
        let ready = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(worker_feed(
            hub,
            guard,
            client,
            project_id,
            origin,
            instance,
            broker_secret.to_owned(),
            cancel.clone(),
            status_tx,
            ready.clone(),
            managed_chats,
            updates,
            access,
        ));
        Self {
            cancel,
            ready,
            status,
            _task: task,
        }
    }
}

async fn worker_feed(
    hub: Arc<Hub>,
    guard: Arc<parking_lot::Mutex<()>>,
    client: reqwest::Client,
    project: String,
    origin: String,
    instance: String,
    token: String,
    cancel: CancellationToken,
    status: watch::Sender<FeedStatus>,
    ready: Arc<AtomicBool>,
    managed_chats: ManagedChats,
    updates: watch::Sender<u64>,
    access: watch::Receiver<u64>,
) {
    let url = format!("{origin}{BUS_PATH}");
    let mut attempt = 0u32;
    loop {
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            outcome = worker_connection(&hub, &guard, &client, &url, &project, &instance, &token, &cancel, &status, &ready, &managed_chats, &updates, access.clone()) => outcome,
        };
        let was_live = *status.borrow() == FeedStatus::Live;
        {
            let _guard = guard.lock();
            if cancel.is_cancelled() {
                return;
            }
            if was_live {
                hub.invalidate_project_sources(&project, GapReason::SourceLag);
                managed_chats.write().remove(&project);
                signal_change(&updates);
                publish_health(&hub, &project, Health::Offline, None);
            }
            status.send_replace(if result == Err(FeedStatus::Foreign) {
                FeedStatus::Foreign
            } else {
                FeedStatus::Connecting
            });
        }
        if result == Err(FeedStatus::Foreign) {
            return;
        }
        attempt = if was_live {
            0
        } else {
            attempt.saturating_add(1)
        };
        let cap = 150u64 * (1u64 << attempt.min(5));
        let jitter = u64::from(rand::random::<u8>()) * cap / 1024;
        tokio::select! { _ = cancel.cancelled() => return, _ = sleep(Duration::from_millis(cap + jitter)) => {} }
    }
}

struct Link<'a> {
    hub: &'a Hub,
    guard: &'a parking_lot::Mutex<()>,
    cancel: &'a CancellationToken,
    project: &'a str,
    managed_chats: &'a ManagedChats,
    updates: &'a watch::Sender<u64>,
    revision: u64,
    applied: BTreeSet<TopicKey>,
    rejected: BTreeMap<TopicKey, Option<u64>>,
    reset: BTreeSet<TopicKey>,
    checkpoints_in_flight: BTreeSet<TopicKey>,
    overflowed: BTreeMap<TopicKey, Option<u64>>,
}

enum Upstream {
    Ack(SubscriptionAck),
    Rejected(TopicError),
}

impl Link<'_> {
    fn demand(&self, key: &TopicKey) -> Option<u64> {
        self.hub.demand(&Partition::Project, key)
    }

    /// Fails one key without touching other keys or worker health; it is retried once a
    /// downstream client subscribes to it again or resets it.
    fn reject(&mut self, key: TopicKey, code: ErrorCode, reason: GapReason) {
        let demand = self.demand(&key);
        self.hub.invalidate(Partition::Project, key.clone(), reason);
        self.hub.topic_error(&key, code);
        self.hub.finish_remote_checkpoint(&Partition::Project, &key);
        self.checkpoints_in_flight.remove(&key);
        self.reset.remove(&key);
        self.rejected.insert(key, demand);
    }

    fn report_overflow(&mut self, desired: &BTreeSet<TopicKey>, next: &BTreeSet<TopicKey>) {
        let mut current = BTreeMap::new();
        for key in desired
            .difference(next)
            .filter(|key| !self.rejected.contains_key(*key))
        {
            let demand = self.demand(key);
            if self.overflowed.get(key) != Some(&demand) {
                self.hub
                    .invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
                self.hub.topic_error(key, ErrorCode::Unavailable);
                self.hub.finish_remote_checkpoint(&Partition::Project, key);
            }
            current.insert(key.clone(), demand);
        }
        self.overflowed = current;
    }

    fn apply_current(
        &mut self,
        record: WireRecord,
        access: &watch::Receiver<u64>,
        cut: u64,
    ) -> Result<Option<Upstream>, FeedStatus> {
        let revision = access.borrow();
        if *revision != cut
            && matches!(&record, WireRecord::Data(data)
            if data.topic.access_class() == topic_access::AccessClass::OwnList
                && matches!(data.scope, Scope::Project { resource_id: Some(_), .. }))
        {
            return Ok(None);
        }
        self.apply(record)
    }

    fn apply(&mut self, record: WireRecord) -> Result<Option<Upstream>, FeedStatus> {
        match record {
            WireRecord::Data(record) if record.subscription_revision == self.revision => {
                let key = TopicKey {
                    topic: record.topic,
                    scope: record.scope.clone(),
                };
                if !self.applied.contains(&key) || self.rejected.contains_key(&key) {
                    return Ok(None);
                }
                let _guard = self.guard.lock();
                if self.cancel.is_cancelled() {
                    return Ok(None);
                }
                observe_managed_chat(&record, self.project, self.managed_chats, self.updates);
                let checkpoint = matches!(
                    record.data_type,
                    DataType::Snapshot | DataType::SnapshotEnd | DataType::Unavailable
                );
                match self.hub.ingest(Partition::Project, record) {
                    Ok(()) => {
                        if checkpoint {
                            self.checkpoints_in_flight.remove(&key);
                            self.hub.finish_remote_checkpoint(&Partition::Project, &key);
                        }
                    }
                    Err(PublishError::Gap) => {
                        self.checkpoints_in_flight.remove(&key);
                        self.reset.insert(key);
                    }
                    Err(PublishError::Capacity) => {
                        self.reject(key, ErrorCode::Unavailable, GapReason::RetentionBoundary);
                    }
                    Err(_) => return Err(FeedStatus::Connecting),
                }
                Ok(None)
            }
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::TopicError(problem),
                ..
            }) if problem.request_id.is_some() => Ok(Some(Upstream::Rejected(problem))),
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::TopicError(problem),
                ..
            }) => {
                let key = TopicKey {
                    topic: problem.topic,
                    scope: problem.scope,
                };
                if !self.applied.contains(&key) {
                    return Ok(None);
                }
                let _guard = self.guard.lock();
                if self.cancel.is_cancelled() {
                    return Ok(None);
                }
                if matches!(problem.code, ErrorCode::Revoked | ErrorCode::Unauthorized) {
                    // The worker already dropped this key; fence it downstream as well.
                    self.applied.remove(&key);
                    self.checkpoints_in_flight.remove(&key);
                    self.reset.remove(&key);
                    self.hub.revoke_key(&key);
                } else {
                    self.reject(key, problem.code, GapReason::SourceLag);
                }
                Ok(None)
            }
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::SubscriptionAck(ack),
                ..
            }) => Ok(Some(Upstream::Ack(ack))),
            WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Closing(_),
                ..
            }) => Err(FeedStatus::Connecting),
            _ => Ok(None),
        }
    }
}

async fn worker_connection(
    hub: &Hub,
    guard: &parking_lot::Mutex<()>,
    client: &reqwest::Client,
    url: &str,
    project: &str,
    instance: &str,
    token: &str,
    cancel: &CancellationToken,
    status: &watch::Sender<FeedStatus>,
    ready: &AtomicBool,
    managed_chats: &ManagedChats,
    updates: &watch::Sender<u64>,
    mut access: watch::Receiver<u64>,
) -> Result<(), FeedStatus> {
    let response = timeout(
        CONTROL_TIMEOUT,
        client
            .get(url)
            .bearer_auth(token)
            .header("accept", "text/event-stream")
            .send(),
    )
    .await
    .map_err(|_| FeedStatus::Connecting)?
    .map_err(|_| FeedStatus::Connecting)?;
    if response.status().is_server_error()
        || response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return Err(FeedStatus::Connecting);
    }
    let mut feed = SseRecords::from_response(response).map_err(|_| FeedStatus::Foreign)?;
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::Hello(hello),
        ..
    }) = timeout(CONTROL_TIMEOUT, feed.next())
        .await
        .map_err(|_| FeedStatus::Connecting)?
        .map_err(|_| FeedStatus::Foreign)?
    else {
        return Err(FeedStatus::Foreign);
    };
    if !matches!(&hello.identity, Identity::Worker { project_id, instance_id } if project_id == project && instance_id == instance)
        || hello.heartbeat_deadline_ms != HEARTBEAT_DEADLINE_MS
    {
        return Err(FeedStatus::Foreign);
    }
    {
        let _guard = guard.lock();
        if cancel.is_cancelled() {
            return Ok(());
        }
        status.send_replace(FeedStatus::Live);
        if ready.load(Ordering::Acquire) {
            publish_health(hub, project, Health::Ready, Some(instance.to_owned()));
        }
        signal_change(updates);
    }
    let mut interests = hub.interest_changes();
    let mut applied_access = *access.borrow_and_update();
    let mut link = Link {
        hub,
        guard,
        cancel,
        project,
        managed_chats,
        updates,
        revision: 0,
        applied: BTreeSet::new(),
        rejected: BTreeMap::new(),
        reset: BTreeSet::new(),
        checkpoints_in_flight: BTreeSet::new(),
        overflowed: BTreeMap::new(),
    };
    let mut request_id = 0;
    let mut deadline = Instant::now() + Duration::from_millis(HEARTBEAT_DEADLINE_MS);
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let all = hub.interests();
        let wants_chats = all
            .iter()
            .any(|(part, key)| *part == Partition::Daemon && key.topic == Topic::DaemonLiveChats);
        let mut desired = all.into_iter().filter_map(|(part, key)| {
            (part == Partition::Project && !matches!(key.topic, Topic::WorkerHealth | Topic::ProjectLogs) && matches!(&key.scope, Scope::Project { project_id, .. } if project_id == project)).then_some(key)
        }).collect::<BTreeSet<_>>();
        if wants_chats {
            desired.insert(worker_key(Topic::ChatActivity, project));
        }
        link.rejected.retain(|key, demand| {
            link.applied.contains(key)
                || (desired.contains(key) && hub.demand(&Partition::Project, key) == *demand)
        });
        let candidates = link
            .applied
            .iter()
            .filter(|key| desired.contains(*key))
            .chain(&desired)
            .filter(|key| !link.rejected.contains_key(*key));
        let mut next = BTreeSet::new();
        let mut size = 1024;
        for key in candidates {
            if next.contains(key) {
                continue;
            }
            let bytes = broker_key_budget(key);
            if next.len() >= BROKER_MAX_TOPICS || size + bytes > BROKER_MAX_CONTROL_BYTES {
                break;
            }
            size += bytes;
            next.insert(key.clone());
        }
        {
            let _guard = guard.lock();
            if cancel.is_cancelled() {
                return Ok(());
            }
            link.report_overflow(&desired, &next);
        }
        link.reset.retain(|key| next.contains(key));
        link.checkpoints_in_flight.retain(|key| next.contains(key));
        let requested_access = *access.borrow_and_update();
        if requested_access != applied_access {
            // The old broker revision may still have list frames queued before the grant changed.
            link.reset
                .extend(next.iter().filter(|key| scoped_list(key)).cloned());
        }
        for key in &next {
            if !link.checkpoints_in_flight.contains(key)
                && hub.needs_upstream_checkpoint(&Partition::Project, key)
                && (link.applied.contains(key) || object_key(key))
            {
                link.reset.insert(key.clone());
            }
        }
        if next != link.applied || !link.reset.is_empty() {
            request_id += 1;
            let replace = Some({
                next.iter()
                    .map(|key| Interest {
                        topic: key.topic,
                        scope: key.scope.clone(),
                        cursor: if link.reset.contains(key) {
                            None
                        } else {
                            hub.cursor(&Partition::Project, key)
                        },
                        credits: None,
                    })
                    .collect()
            });
            let sent_reset = link.reset.clone();
            let request = ControlRequest {
                connection_id: hello.connection_id.clone(),
                request_id,
                replace,
                reset: (!sent_reset.is_empty()).then(|| sent_reset.iter().cloned().collect()),
            };
            let response = timeout(
                CONTROL_TIMEOUT,
                client
                    .post(format!("{url}/control"))
                    .bearer_auth(token)
                    .json(&request)
                    .send(),
            )
            .await
            .map_err(|_| FeedStatus::Connecting)?
            .map_err(|_| FeedStatus::Connecting)?;
            if response.status().is_success() {
                let ack = timeout(CONTROL_TIMEOUT, read_ack(response))
                    .await
                    .map_err(|_| FeedStatus::Connecting)?
                    .map_err(|_| FeedStatus::Connecting)?;
                if ack.request_id != request_id || ack.subscription_revision <= link.revision {
                    return Err(FeedStatus::Connecting);
                }
                let ack_deadline = Instant::now() + CONTROL_TIMEOUT;
                loop {
                    let item = tokio::time::timeout_at(ack_deadline, feed.next())
                        .await
                        .map_err(|_| FeedStatus::Connecting)?
                        .map_err(|_| FeedStatus::Connecting)?;
                    match link.apply_current(item, &access, applied_access)? {
                        Some(Upstream::Ack(got)) if got == ack => break,
                        Some(Upstream::Ack(_)) => return Err(FeedStatus::Connecting),
                        _ => {}
                    }
                }
                deadline = Instant::now() + Duration::from_millis(HEARTBEAT_DEADLINE_MS);
                {
                    let _guard = guard.lock();
                    if cancel.is_cancelled() {
                        return Ok(());
                    }
                    for key in link.applied.difference(&next) {
                        if !desired.contains(key) {
                            hub.forget(Partition::Project, key);
                        }
                    }
                }
                link.revision = ack.subscription_revision;
                applied_access = requested_access;
                link.applied = next;
                link.reset.retain(|key| !sent_reset.contains(key));
                link.checkpoints_in_flight.extend(sent_reset);
                continue;
            } else if matches!(response.status().as_u16(), 400 | 403 | 404) && !next.is_empty() {
                let rejection_deadline = Instant::now() + CONTROL_TIMEOUT;
                let failed = loop {
                    let item = tokio::time::timeout_at(rejection_deadline, feed.next())
                        .await
                        .map_err(|_| FeedStatus::Connecting)?
                        .map_err(|_| FeedStatus::Connecting)?;
                    match link.apply_current(item, &access, applied_access)? {
                        Some(Upstream::Rejected(problem))
                            if problem.request_id == Some(request_id) =>
                        {
                            break problem
                        }
                        Some(Upstream::Ack(_)) => return Err(FeedStatus::Connecting),
                        _ => {}
                    }
                };
                deadline = Instant::now() + Duration::from_millis(HEARTBEAT_DEADLINE_MS);
                let key = TopicKey {
                    topic: failed.topic,
                    scope: failed.scope,
                };
                if !next.contains(&key) {
                    return Err(FeedStatus::Connecting);
                }
                let _guard = guard.lock();
                if cancel.is_cancelled() {
                    return Ok(());
                }
                link.reject(key, failed.code, GapReason::SourceLag);
                continue;
            } else {
                return Err(FeedStatus::Connecting);
            }
        }
        let record = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return Err(FeedStatus::Connecting),
            _ = cancel.cancelled() => return Ok(()),
            changed = interests.changed() => { if changed.is_err() { return Ok(()); } continue; }
            Ok(()) = access.changed() => continue,
            record = feed.next() => record.map_err(|_| FeedStatus::Connecting)?,
        };
        deadline = Instant::now() + Duration::from_millis(HEARTBEAT_DEADLINE_MS);
        if let Some(Upstream::Ack(_)) = link.apply_current(record, &access, applied_access)? {
            return Err(FeedStatus::Connecting);
        }
    }
}

fn broker_key_budget(key: &TopicKey) -> usize {
    // A key may appear in both replace and reset; reserve space for a maximum cursor too.
    serde_json::to_vec(key).map_or(BROKER_MAX_CONTROL_BYTES, |v| 2 * v.len() + 200)
}

pub(super) fn signal_change(changes: &watch::Sender<u64>) {
    changes.send_modify(|n| *n = n.wrapping_add(1));
}

fn observe_managed_chat(
    record: &DataEnvelope,
    project: &str,
    managed: &ManagedChats,
    updates: &watch::Sender<u64>,
) {
    if record.topic != Topic::ChatActivity || record.scope != Scope::project(project) {
        return;
    }
    if record.data_type == DataType::Snapshot {
        if let Some(chats) = super::console::activity_chats(&record.payload) {
            managed.write().insert(project.to_owned(), chats);
            signal_change(updates);
        }
    } else if matches!(record.data_type, DataType::Unavailable | DataType::Gap) {
        managed.write().remove(project);
        signal_change(updates);
    }
}

pub(super) async fn read_ack(mut response: reqwest::Response) -> Result<SubscriptionAck, ()> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if bytes.len().saturating_add(chunk.len()) > 1024 {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| ())
}

pub(super) struct SseRecords {
    bytes:
        std::pin::Pin<Box<dyn futures::Stream<Item = reqwest::Result<hyper::body::Bytes>> + Send>>,
    chunk: hyper::body::Bytes,
    frame: Vec<u8>,
}

impl SseRecords {
    pub(super) fn from_response(response: reqwest::Response) -> Result<Self, ()> {
        if !response.status().is_success()
            || !response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.split(';').next() == Some("text/event-stream"))
        {
            return Err(());
        }
        Ok(Self {
            bytes: Box::pin(response.bytes_stream()),
            chunk: hyper::body::Bytes::new(),
            frame: Vec::new(),
        })
    }

    pub(super) async fn next(&mut self) -> Result<WireRecord, ()> {
        loop {
            if self.chunk.is_empty() {
                self.chunk = self.bytes.next().await.ok_or(())?.map_err(|_| ())?;
            }
            let Some(i) = self.chunk.iter().position(|b| *b == b'\n') else {
                if self.frame.len().saturating_add(self.chunk.len()) > MAX_RECORD_BYTES + 32 {
                    return Err(());
                }
                self.frame
                    .extend_from_slice(&std::mem::take(&mut self.chunk));
                continue;
            };
            if self.frame.len().saturating_add(i) > MAX_RECORD_BYTES + 32 {
                return Err(());
            }
            self.frame
                .extend_from_slice(&self.chunk.split_to(i + 1)[..i]);
            if self.frame.last() == Some(&b'\r') {
                self.frame.pop();
            }
            if self.frame.is_empty() {
                continue;
            }
            let result = self
                .frame
                .strip_prefix(b"data:")
                .map(|data| serde_json::from_slice(data).map_err(|_| ()));
            self.frame.clear();
            if let Some(result) = result {
                return result;
            }
        }
    }
}

pub(super) fn start_local_sources(state: Arc<DaemonState>, port: u16) {
    let logs = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(log_sources(state.clone())));
    let mut updates = state.events.subscribe();
    let mut mutations = state.event_bus.updates.subscribe();
    let mut shutdown = state.shutdown_receiver();
    let mut interests = state.event_bus.hub.interest_changes();
    let hub = &state.event_bus.hub;
    let Identity::Daemon {
        instance_id,
        launch_nonce,
        ..
    } = state.event_bus.identity(None)
    else {
        unreachable!()
    };
    let mut identity = serde_json::json!({
        "kind": "daemon", "instance_id": instance_id,
        "pid": std::process::id(), "port": port, "version": state.version, "started_at_ms": state.started_at_ms,
        "executable_sha256": super::state::current_executable_sha256_if_computed(),
    });
    if let Some(nonce) = launch_nonce {
        identity["launch_nonce"] = serde_json::Value::String(nonce);
    }
    let _ = hub.replace(
        Partition::Daemon,
        local_key(Topic::DaemonIdentity),
        &identity,
    );
    tokio::spawn(async move {
        let _logs = logs;
        let hub = &state.event_bus.hub;
        let mut cached = BTreeMap::new();
        loop {
            let keys = hub.interests();
            for (part, key) in &keys {
                if *part != Partition::Project
                    || key.topic != Topic::WorkerHealth
                    || hub.cursor(part, key).is_some()
                {
                    continue;
                }
                if let Scope::Project {
                    project_id, ..
                } = &key.scope
                {
                    state.supervisor.seed_offline_health(project_id).await;
                }
            }
            let topics: BTreeSet<_> = keys
                .iter()
                .filter_map(|(part, key)| (*part == Partition::Daemon).then_some(key.topic))
                .collect();
            let unwatched: Vec<_> = cached
                .keys()
                .filter(|topic| !topics.contains(*topic))
                .copied()
                .collect();
            for topic in unwatched {
                cached.remove(&topic);
                hub.forget(Partition::Daemon, &local_key(topic));
            }
            for topic in topics {
                let value = match topic {
                    Topic::DaemonIdentity => continue,
                    Topic::DaemonProjects => {
                        serde_json::to_value(super::server::bus_projects(&state).await)
                    }
                    Topic::DaemonWorkers => serde_json::to_value(state.bus_worker_rows().await),
                    Topic::DaemonEvents => serde_json::to_value(
                        super::events::bus_snapshot(&state.events, MAX_LOCAL_EVENTS).await,
                    ),
                    Topic::DaemonUpdate => {
                        serde_json::to_value(super::server::bus_update(&state).await)
                    }
                    Topic::DaemonSettings => {
                        serde_json::to_value(super::server::bus_settings(&state, port))
                    }
                    Topic::DaemonScheduler => {
                        serde_json::to_value(super::cron_clock::status(&state).await)
                    }
                    Topic::DaemonRuntime => serde_json::to_value(
                        super::server::runtime_routes::bus_runtime(&state).await,
                    ),
                    Topic::DaemonLiveChats => {
                        serde_json::to_value(super::console::bus_observations(&state).await)
                    }
                    Topic::DaemonLogs => continue,
                    _ => continue,
                };
                if let Ok(value) = value {
                    if cached.get(&topic) != Some(&value)
                        && hub
                            .replace(Partition::Daemon, local_key(topic), &value)
                            .is_ok()
                    {
                        cached.insert(topic, value);
                    }
                }
            }
            tokio::select! {
                _ = shutdown.recv() => return,
                _ = interests.changed() => {},
                _ = mutations.changed() => {},
                event = updates.recv() => match event {
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    _ => {}
                }
            }
        }
    });
}

async fn log_sources(state: Arc<DaemonState>) {
    use notify::{EventKind, RecursiveMode, Watcher};
    let directory = state.daemon_dir.join("logs");
    let (changed, mut changes) = watch::channel(());
    let pending = Arc::new(parking_lot::Mutex::new((false, BTreeSet::new())));
    let notify_pending = pending.clone();
    let watched = directory.clone();
    let watcher =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
            Ok(event)
                if matches!(
                    event.kind,
                    EventKind::Create(_)
                        | EventKind::Remove(_)
                        | EventKind::Modify(_)
                        | EventKind::Any
                ) =>
            {
                note_log_event(&mut notify_pending.lock(), &watched, event.paths);
                changed.send_replace(());
            }
            Err(_) => {
                *notify_pending.lock() = (true, BTreeSet::new());
                changed.send_replace(());
            }
            _ => {}
        })
        .and_then(|mut watcher| {
            std::fs::create_dir_all(&directory)?;
            watcher.watch(&directory, RecursiveMode::NonRecursive)?;
            Ok(watcher)
        });
    let mut shutdown = state.shutdown_receiver();
    let mut updates = state.events.subscribe();
    let mut mutations = state.event_bus.updates.subscribe();
    let hub = &state.event_bus.hub;
    let mut interests = hub.interest_changes();
    let mut capacity = hub.capacity_changes();
    let watcher_available = watcher.is_ok();
    let mut prior = BTreeMap::new();
    let mut rescan = false;
    let mut paths = BTreeSet::new();
    while !state.is_shutting_down() {
        interests.borrow_and_update();
        let generation = *capacity.borrow_and_update();
        let state_ref = &*state;
        refresh_logs(
            state_ref,
            &mut prior,
            rescan,
            &paths,
            generation,
            |path| async move {
                if watcher_available {
                    bounded_log_projection(state_ref, &path).await.ok()
                } else {
                    None
                }
            },
        )
        .await;
        (rescan, paths) = (false, BTreeSet::new());
        tokio::select! {
            _ = shutdown.recv() => return,
            result = interests.changed() => if result.is_err() { return; },
            result = capacity.changed(), if prior.values().any(|cut| cut.retry_after.is_some()) => {
                if result.is_err() { return; }
            },
            result = changes.changed(), if watcher_available => {
                if result.is_err() { return; }
                tokio::select! { _ = shutdown.recv() => return, _ = sleep(Duration::from_millis(50)) => {} }
                (rescan, paths) = std::mem::take(&mut *pending.lock());
            },
            result = mutations.changed() => if result.is_err() { return; },
            event = updates.recv() => if matches!(event, Err(tokio::sync::broadcast::error::RecvError::Closed)) { return; },
        }
    }
}

/// Record the paths of one event of the non-recursive watch on the logs `directory` for the
/// next `refresh_logs` pass, or fall back to a rescan. Each path is spelled the way
/// `refresh_logs` names log files, as an entry of `directory` as configured: every event path
/// is that directory or one of its entries, and FSEvents (macOS) reports canonical paths,
/// `/private/var/...` for a daemon directory under `/var/...`, which never equal the
/// configured log paths.
fn note_log_event(
    (rescan, paths): &mut (bool, BTreeSet<PathBuf>),
    directory: &Path,
    event_paths: Vec<PathBuf>,
) {
    if *rescan {
        return;
    }
    paths.extend(event_paths.into_iter().map(|path| match path.file_name() {
        Some(name) => directory.join(name),
        None => path,
    }));
    if paths.is_empty() || paths.len() > 256 {
        *rescan = true;
        paths.clear();
    }
}

struct LogCut {
    demand: u64,
    path: PathBuf,
    retry_after: Option<u64>,
}

async fn refresh_logs<Fut: Future<Output = Option<LogProjection>>>(
    state: &DaemonState,
    prior: &mut BTreeMap<(Partition, TopicKey), LogCut>,
    rescan: bool,
    paths: &BTreeSet<PathBuf>,
    generation: u64,
    read: impl Fn(PathBuf) -> Fut,
) {
    let hub = &state.event_bus.hub;
    let demands = hub.log_demands();
    prior.retain(|lane, _| demands.binary_search_by(|(key, _)| key.cmp(lane)).is_ok());
    for ((part, key), demand) in demands {
        let lane = (part, key);
        if !rescan
            && prior.get(&lane).is_some_and(|cut| {
                cut.demand == demand
                    && !paths.contains(&cut.path)
                    && cut
                        .retry_after
                        .is_none_or(|after| generation.wrapping_sub(after) as i64 <= 0)
            })
        {
            continue;
        }
        let (part, key) = &lane;
        let (path, project_owner) = match (part, key.topic, &key.scope) {
            (Partition::Daemon, Topic::DaemonLogs, Scope::Daemon) => {
                (state.daemon_dir.join("logs").join("daemon.log"), None)
            }
            (
                Partition::Project,
                Topic::ProjectLogs,
                Scope::Project {
                    project_id,
                    chat_id: None,
                    resource_id: None,
                    variant: None,
                },
            ) => {
                let registry = state.projects.read().await;
                let Some(owner) = registry.project_log_owner(project_id) else {
                    continue;
                };
                let path = super::paths::project_worker_log_path(
                    &state.daemon_dir,
                    project_id,
                    &owner.root,
                );
                (path, Some((project_id, owner.root.clone())))
            }
            _ => continue,
        };
        if state.is_shutting_down() || hub.demand(part, key) != Some(demand) {
            continue;
        }
        let projection = read(path.clone()).await;
        let _registry = if let Some((project_id, root)) = project_owner {
            let registry = state.projects.read().await;
            if registry
                .project_log_owner(project_id)
                .is_none_or(|owner| owner.root != root)
            {
                continue;
            }
            Some(registry)
        } else {
            None
        };
        if state.is_shutting_down() {
            return;
        }
        let retry_after =
            match hub.complete_log_snapshot(part.clone(), key.clone(), demand, projection.as_ref())
            {
                LogSnapshot::Stale => continue,
                LogSnapshot::Ready => None,
                LogSnapshot::Unavailable {
                    retry_after,
                } => retry_after,
            };
        prior.insert(
            lane,
            LogCut {
                demand,
                path,
                retry_after,
            },
        );
    }
}

#[derive(PartialEq, serde::Serialize)]
struct LogProjection {
    lines: Vec<String>,
    retention_boundary: bool,
}

async fn bounded_log_projection(
    state: &DaemonState,
    path: &Path,
) -> std::io::Result<LogProjection> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    const LIMIT: u64 = 48 * 1024;
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LogProjection {
                lines: Vec::new(),
                retention_boundary: true,
            })
        }
        Err(error) => return Err(error),
    };
    let length = file.metadata().await?.len();
    let start = length.saturating_sub(LIMIT);
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let mut bytes = Vec::new();
    file.take(LIMIT).read_to_end(&mut bytes).await?;
    let body = String::from_utf8_lossy(&bytes);
    let lines = body
        .lines()
        .skip(usize::from(start > 0))
        .map(|line| {
            if super::multiuser::sensitive_log_line(state, line) {
                "[redacted]".into()
            } else if line.len() > 4096 {
                "[oversized log line omitted]".into()
            } else {
                super::auth::redact_daemon_query_token(line)
            }
        })
        .collect();
    Ok(LogProjection {
        lines,
        retention_boundary: start != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_lsp::event_bus::hub::Principal;
    use axum::extract::ConnectInfo;
    use tower::ServiceExt;

    pub(super) async fn fixture() -> (tempfile::TempDir, Arc<DaemonState>, String) {
        let dir = refact_lsp::test_paths::tempdir();
        let mut config = super::super::config::DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.token = Some("fixture-auth".into());
        let state = DaemonState::new_with_daemon_dir(
            config,
            super::super::events::EventBus::new(dir.path().join("events.jsonl")),
            Some("fixture-auth".into()),
            dir.path().to_path_buf(),
            0,
        );
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let project = state.projects.write().await.open(root).await.unwrap();
        (dir, state, project.id)
    }

    pub(super) fn remote(
        uri: &str,
        method: &str,
        body: Body,
        cookie: Option<&str>,
        origin: Option<&str>,
    ) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "refact.local:8488")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        let mut request = request.body(body).unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "192.0.2.12:38000".parse::<std::net::SocketAddr>().unwrap(),
        ));
        request
    }

    async fn subscribe_project_logs(
        state: &DaemonState,
        key: &TopicKey,
    ) -> refact_lsp::event_bus::hub::Connection {
        subscribe_logs(state, key, None).await
    }

    async fn subscribe_logs(
        state: &DaemonState,
        key: &TopicKey,
        cursor: Option<Cursor>,
    ) -> refact_lsp::event_bus::hub::Connection {
        let hub = &state.event_bus.hub;
        let principal = Principal::new("root-logs".into());
        let mut connection = hub
            .open(principal.clone(), state.event_bus.identity(None))
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = connection.next().await
        else {
            panic!("missing hello")
        };
        let request = ControlRequest {
            connection_id: hello.connection_id,
            request_id: 1,
            replace: Some(vec![Interest {
                topic: key.topic,
                scope: key.scope.clone(),
                cursor,
                credits: None,
            }]),
            reset: None,
        };
        let registry = state.projects.read().await;
        hub.commit_with_fresh_snapshots(
            &principal,
            request,
            |key| {
                authorize(
                    &BusAccess {
                        route_project: None,
                        principal: principal.clone(),
                    },
                    key,
                    |id| registry.project_log_owner(id).is_some(),
                )
            },
            fresh_snapshot,
        )
        .unwrap();
        connection
    }

    async fn next_log_lines(
        connection: &mut refact_lsp::event_bus::hub::Connection,
    ) -> serde_json::Value {
        timeout(Duration::from_secs(5), async {
            loop {
                if let WireRecord::Data(frame) = connection.next().await.unwrap() {
                    match frame.data_type {
                        DataType::Snapshot => return frame.payload["lines"].clone(),
                        DataType::Unavailable => continue,
                        other => panic!("unexpected log record: {other:?}"),
                    }
                }
            }
        })
        .await
        .unwrap()
    }

    async fn log_ack(connection: &mut refact_lsp::event_bus::hub::Connection) {
        let record = timeout(Duration::from_secs(2), connection.next())
            .await
            .unwrap();
        assert!(matches!(
            record,
            Some(WireRecord::Control(ControlEnvelope {
                record: ControlRecord::SubscriptionAck(SubscriptionAck {
                    subscription_revision: 1,
                    ..
                }),
                ..
            }))
        ));
    }

    async fn log_frame(connection: &mut refact_lsp::event_bus::hub::Connection) -> DataEnvelope {
        let Some(WireRecord::Data(frame)) = timeout(Duration::from_secs(2), connection.next())
            .await
            .unwrap()
        else {
            panic!("expected a log data frame")
        };
        frame
    }

    fn log_payload(line: &str) -> Option<LogProjection> {
        Some(LogProjection {
            lines: vec![line.into()],
            retention_boundary: false,
        })
    }

    #[tokio::test]
    async fn only_demanded_logs_are_read_and_last_disconnect_discards_their_lane() {
        let (_dir, state, project) = fixture().await;
        let hub = &state.event_bus.hub;
        let daemon = local_key(Topic::DaemonLogs);
        let project = worker_key(Topic::ProjectLogs, &project);
        let mut prior = BTreeMap::new();
        let paths = BTreeSet::new();
        refresh_logs(&state, &mut prior, true, &paths, 0, |_| async {
            panic!("idle log read")
        })
        .await;
        assert!(prior.is_empty());
        assert!(hub.cursor(&Partition::Daemon, &daemon).is_none());
        assert!(hub.cursor(&Partition::Project, &project).is_none());

        let mut first = subscribe_logs(&state, &daemon, None).await;
        log_ack(&mut first).await;
        assert!(futures::poll!(std::pin::pin!(first.next())).is_pending());
        refresh_logs(&state, &mut prior, false, &paths, 0, |path| async move {
            assert_eq!(
                path.file_name().and_then(|name| name.to_str()),
                Some("daemon.log")
            );
            log_payload("first cut")
        })
        .await;
        let frame = log_frame(&mut first).await;
        assert_eq!(frame.data_type, DataType::Snapshot);
        assert_eq!(frame.payload["lines"], serde_json::json!(["first cut"]));
        let cursor = Cursor {
            epoch: frame.epoch,
            seq: frame.seq,
        };
        let mut overlapping = subscribe_logs(&state, &daemon, Some(cursor.clone())).await;
        log_ack(&mut overlapping).await;
        drop(first);
        assert_eq!(
            hub.cursor(&Partition::Daemon, &daemon),
            Some(cursor.clone())
        );
        refresh_logs(&state, &mut prior, false, &paths, 0, |_| async {
            log_payload("update while watched")
        })
        .await;
        let update = log_frame(&mut overlapping).await;
        assert_eq!(
            (update.data_type, &update.epoch, update.seq),
            (DataType::Snapshot, &cursor.epoch, Seq(1))
        );
        drop(overlapping);
        assert!(hub.cursor(&Partition::Daemon, &daemon).is_none());

        let mut readded = subscribe_logs(&state, &daemon, Some(cursor)).await;
        log_ack(&mut readded).await;
        assert!(futures::poll!(std::pin::pin!(readded.next())).is_pending());
        refresh_logs(&state, &mut prior, false, &paths, 0, |_| async {
            log_payload("fresh cut")
        })
        .await;
        let gap = log_frame(&mut readded).await;
        assert_eq!(gap.data_type, DataType::Gap);
        assert_eq!(gap.payload["reason"], "epoch_changed");
        let frame = log_frame(&mut readded).await;
        assert_eq!(frame.data_type, DataType::Snapshot);
        assert_ne!(frame.epoch, update.epoch);
        assert_eq!(frame.payload["lines"], serde_json::json!(["fresh cut"]));
    }

    #[tokio::test]
    async fn an_in_flight_log_read_cannot_satisfy_a_replaced_demand_for_the_same_owner() {
        let (_dir, state, project) = fixture().await;
        let key = worker_key(Topic::ProjectLogs, &project);
        let hub = &state.event_bus.hub;
        let first = subscribe_project_logs(&state, &key).await;
        let old_demand = hub.demand(&Partition::Project, &key);
        let mut prior = BTreeMap::new();
        let paths = BTreeSet::new();
        let started = std::cell::Cell::new(false);
        let mut pending = std::pin::pin!(refresh_logs(
            &state,
            &mut prior,
            false,
            &paths,
            0,
            |_| async {
                started.set(true);
                tokio::task::yield_now().await;
                log_payload("old cut")
            }
        ));
        assert!(futures::poll!(&mut pending).is_pending());
        assert!(started.get());
        drop(first);
        let mut readded = subscribe_project_logs(&state, &key).await;
        assert_ne!(hub.demand(&Partition::Project, &key), old_demand);
        pending.await;
        log_ack(&mut readded).await;
        assert!(hub.cursor(&Partition::Project, &key).is_none());
        assert!(futures::poll!(std::pin::pin!(readded.next())).is_pending());
    }

    #[tokio::test]
    async fn log_snapshot_recovers_after_capacity_release_without_new_demand_or_file_event() {
        let (_dir, state, _project) = fixture().await;
        let hub = &state.event_bus.hub;
        let capacity = hub.capacity_changes();
        let slots = (0..8192)
            .find(|n| {
                match hub.replace(
                    Partition::Project,
                    worker_key(Topic::CatalogCaps, &n.to_string()),
                    &true,
                ) {
                    Ok(()) => false,
                    Err(PublishError::Capacity) => true,
                    Err(error) => panic!("unexpected Hub error: {error:?}"),
                }
            })
            .expect("tiny snapshots exhaust the key limit");
        assert!(slots > 0);
        let logs = state.daemon_dir.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("daemon.log"), "after release\n").unwrap();
        let key = local_key(Topic::DaemonLogs);
        let mut connection = subscribe_logs(&state, &key, None).await;
        let demand = hub.demand(&Partition::Daemon, &key);
        let task =
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(log_sources(state.clone())));
        log_ack(&mut connection).await;
        assert_eq!(
            log_frame(&mut connection).await.data_type,
            DataType::Unavailable
        );
        assert!(!hub.needs_checkpoint(&Partition::Daemon, &key));
        assert!(!capacity.has_changed().unwrap());
        assert!(futures::poll!(std::pin::pin!(connection.next())).is_pending());

        hub.forget(Partition::Project, &worker_key(Topic::CatalogCaps, "0"));
        assert!(capacity.has_changed().unwrap());
        let frame = log_frame(&mut connection).await;
        assert_eq!(frame.data_type, DataType::Snapshot);
        assert_eq!(frame.payload["lines"], serde_json::json!(["after release"]));
        assert_eq!(hub.demand(&Partition::Daemon, &key), demand);
        state.request_shutdown("test".into());
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_change_reported_under_the_canonical_directory_refreshes_its_log() {
        let (_dir, state, _project) = fixture().await;
        let daemon = local_key(Topic::DaemonLogs);
        let mut prior = BTreeMap::new();
        let mut connection = subscribe_logs(&state, &daemon, None).await;
        log_ack(&mut connection).await;
        refresh_logs(&state, &mut prior, false, &BTreeSet::new(), 0, |_| async {
            log_payload("before the change")
        })
        .await;
        let frame = log_frame(&mut connection).await;
        assert_eq!(
            frame.payload["lines"],
            serde_json::json!(["before the change"])
        );

        // FSEvents (macOS) names entries under the canonical spelling of a daemon directory
        // reached through a symlink (`/private/var/...` for `/var/...`), not the configured one.
        let canonical = PathBuf::from("/private/canonical/daemon/logs");
        let directory = state.daemon_dir.join("logs");
        let mut pending = (false, BTreeSet::new());
        note_log_event(
            &mut pending,
            &directory,
            vec![canonical.join("worker-other.log")],
        );
        refresh_logs(&state, &mut prior, pending.0, &pending.1, 0, |_| async {
            panic!("an unrelated log change must not reread this log")
        })
        .await;
        assert!(futures::poll!(std::pin::pin!(connection.next())).is_pending());

        let mut pending = (false, BTreeSet::new());
        note_log_event(&mut pending, &directory, vec![canonical.join("daemon.log")]);
        refresh_logs(&state, &mut prior, pending.0, &pending.1, 0, |_| async {
            log_payload("after the change")
        })
        .await;
        let frame = log_frame(&mut connection).await;
        assert_eq!(
            frame.payload["lines"],
            serde_json::json!(["after the change"])
        );
    }

    #[tokio::test]
    async fn project_logs_are_root_only_and_survive_worker_restart() {
        let (_dir, state, project) = fixture().await;
        let hub = &state.event_bus.hub;
        let access = BusAccess {
            route_project: None,
            principal: Principal::new("root-logs-test".to_owned()),
        };
        let key = worker_key(Topic::ProjectLogs, &project);
        assert_eq!(
            authorize(&access, &key, |id| id == project),
            Ok(Partition::Project)
        );
        let project_access = BusAccess {
            route_project: Some(project.clone()),
            ..access
        };
        assert_eq!(
            authorize(&project_access, &key, |_| true),
            Err(ErrorCode::Unauthorized)
        );
        let directory = state.daemon_dir.join("logs");
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let log_path = state
            .projects
            .read()
            .await
            .project_log_path(&state.daemon_dir, &project)
            .unwrap();
        let sample = format!(
            "first line\nfixture-auth\nGET /v1/shared/fixture\nGET /v1/auth/invite/fixture\n{}\n",
            "a".repeat(64)
        );
        tokio::fs::write(&log_path, sample).await.unwrap();
        let mut connection = subscribe_project_logs(&state, &key).await;
        let task = tokio::spawn(log_sources(state.clone()));
        assert_eq!(
            next_log_lines(&mut connection).await,
            serde_json::json!([
                "first line",
                "[redacted]",
                "[redacted]",
                "[redacted]",
                "[redacted]"
            ])
        );
        let remote = worker_key(Topic::BrowserStatus, &project);
        hub.replace(
            Partition::Project,
            remote.clone(),
            &serde_json::json!({"running":true}),
        )
        .unwrap();
        let prior_cursor = hub.cursor(&Partition::Project, &key);
        invalidate_worker(hub, &project);
        assert_eq!(hub.cursor(&Partition::Project, &key), prior_cursor);
        assert!(hub.cursor(&Partition::Project, &remote).is_none());
        let rotated = directory.join("rotated.log");
        tokio::fs::write(&rotated, "after rotation\n")
            .await
            .unwrap();
        tokio::fs::rename(rotated, log_path).await.unwrap();
        assert_eq!(
            next_log_lines(&mut connection).await,
            serde_json::json!(["after rotation"])
        );
        state.request_shutdown("test".into());
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn project_logs_do_not_adopt_a_forgotten_projects_slug() {
        let (dir, state, id) = fixture().await;
        let hub = &state.event_bus.hub;
        let root = dir.path().join("project");
        let project = state.projects.read().await.get(&id).unwrap().clone();
        let old_path = super::super::paths::project_worker_log_path(&state.daemon_dir, &id, &root);
        let logs = state.daemon_dir.join("logs");
        let legacy = logs.join(format!("worker-{}.log", project.slug));
        let legacy_rotation = logs.join(format!("worker-{}.log.1", project.slug));
        std::fs::create_dir(&logs).unwrap();
        let retained = [
            (&old_path, "first project"),
            (&legacy, "unattributed active"),
            (&legacy_rotation, "unattributed rotation"),
        ];
        for (path, text) in retained {
            std::fs::write(path, text).unwrap();
        }
        let key = worker_key(Topic::ProjectLogs, &id);
        let mut original = subscribe_project_logs(&state, &key).await;
        let task = tokio::spawn(log_sources(state.clone()));
        assert_eq!(
            next_log_lines(&mut original).await,
            serde_json::json!(["first project"])
        );

        let other_root = dir.path().join("other").join("project");
        std::fs::create_dir_all(&other_root).unwrap();
        assert!(state.forget_registered_project(id.clone()).await.unwrap());
        let replacement = state.projects.write().await.open(other_root).await.unwrap();
        assert_eq!(replacement.slug, project.slug);
        assert_ne!(replacement.id, id);
        let replacement_key = worker_key(Topic::ProjectLogs, &replacement.id);
        let mut replacement_connection = subscribe_project_logs(&state, &replacement_key).await;
        state.event_bus.changed();
        assert_eq!(
            next_log_lines(&mut replacement_connection).await,
            serde_json::json!([])
        );
        assert!(hub.cursor(&Partition::Project, &key).is_none());

        let reopened = state.projects.write().await.open(root).await.unwrap();
        assert_eq!(reopened.id, id);
        assert_ne!(reopened.slug, project.slug);
        let mut returned = subscribe_project_logs(&state, &key).await;
        state.event_bus.changed();
        assert_eq!(
            next_log_lines(&mut returned).await,
            serde_json::json!(["first project"])
        );
        for (path, text) in retained {
            assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        }
        state.request_shutdown("test".into());
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn project_cookie_is_scoped_on_both_routes_and_stopped_project_is_not_woken() {
        use hyper::body::HttpBody;
        let (_dir, state, project) = fixture().await;
        let router = super::super::server::make_router(state.clone(), 8488);
        let path = format!("/p/{project}/v1/event-bus");
        let cookie = format!(
            "{}={}",
            super::super::auth::DAEMON_AUTH_COOKIE,
            super::super::auth::project_cookie_value(&project, "fixture-auth")
        );
        let mut response = router
            .clone()
            .oneshot(remote(&path, "GET", Body::empty(), Some(&cookie), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store, no-transform"
        );
        let hello = timeout(Duration::from_secs(2), response.body_mut().data())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let body = std::str::from_utf8(&hello).unwrap();
        let hello = body
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .unwrap();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = serde_json::from_str(hello).unwrap()
        else {
            panic!("expected hello");
        };
        assert!(
            matches!(hello.identity, Identity::Daemon { project_id: Some(id), .. } if id == project)
        );
        let control = format!("{path}/control");
        for (topic, scope, origin, expected) in [
            (
                Topic::DaemonLogs,
                Scope::Daemon,
                Some("http://refact.local:8488"),
                StatusCode::FORBIDDEN,
            ),
            (
                Topic::WorkerHealth,
                Scope::project("different"),
                Some("http://refact.local:8488"),
                StatusCode::FORBIDDEN,
            ),
            (
                Topic::WorkerHealth,
                Scope::project(&project),
                Some("http://untrusted.invalid"),
                StatusCode::FORBIDDEN,
            ),
            (
                Topic::WorkerHealth,
                Scope::project(&project),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                Topic::WorkerHealth,
                Scope::project(&project),
                Some("http://refact.local:8488"),
                StatusCode::OK,
            ),
        ] {
            let request = ControlRequest {
                connection_id: hello.connection_id.clone(),
                request_id: 1,
                replace: Some(vec![Interest {
                    topic,
                    scope,
                    cursor: None,
                    credits: None,
                }]),
                reset: None,
            };
            let result = router
                .clone()
                .oneshot(remote(
                    &control,
                    "POST",
                    Body::from(serde_json::to_vec(&request).unwrap()),
                    Some(&cookie),
                    origin,
                ))
                .await
                .unwrap();
            assert_eq!(result.status(), expected);
        }
        for path in ["/daemon/v1/event-bus", "/p/other/v1/event-bus"] {
            let result = router
                .clone()
                .oneshot(remote(path, "GET", Body::empty(), Some(&cookie), None))
                .await
                .unwrap();
            assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
        }
        assert!(state.supervisor.worker_infos().await.is_empty());
        let activity = state.proxy_activity.read().clone();
        assert_eq!(activity.len(), 1);
        assert_eq!(
            activity
                .get(&project)
                .map(|activity| activity.live_proxy_streams),
            Some(1)
        );
        drop(response);
        assert_eq!(
            state
                .proxy_activity
                .read()
                .get(&project)
                .map(|activity| activity.live_proxy_streams),
            Some(0)
        );
        assert!(state.supervisor.worker_infos().await.is_empty());
    }

    #[tokio::test]
    async fn a_project_feed_keeps_its_worker_live_until_the_client_leaves() {
        use hyper::body::HttpBody;
        let (_dir, state, project) = fixture().await;
        let router = super::super::server::make_router(state.clone(), 8488);
        let cookie = format!(
            "{}={}",
            super::super::auth::DAEMON_AUTH_COOKIE,
            super::super::auth::project_cookie_value(&project, "fixture-auth")
        );
        let activity = || {
            state
                .proxy_activity
                .read()
                .get(&project)
                .map(|activity| (activity.live_proxy_streams, activity.last_proxy_activity_ms))
                .unwrap_or_default()
        };
        assert_eq!(activity().0, 0);

        let path = format!("/p/{project}/v1/event-bus");
        let mut response = router
            .clone()
            .oneshot(remote(&path, "GET", Body::empty(), Some(&cookie), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        timeout(Duration::from_secs(2), response.body_mut().data())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let (live, opened_at) = activity();
        assert_eq!(live, 1);
        assert!(opened_at > 0);

        drop(response);
        let (live, closed_at) = activity();
        assert_eq!(live, 0);
        assert!(closed_at >= opened_at);
    }

    #[tokio::test]
    async fn retired_legacy_daemon_routes_do_not_stream() {
        let (_dir, state, _) = fixture().await;
        let router = super::super::server::make_router(state, 8488);
        for (path, status) in [
            ("/daemon/v1/events", StatusCode::NOT_FOUND),
            ("/daemon/v1/logs/stream", StatusCode::NOT_FOUND),
            ("/daemon/v1/status", StatusCode::NOT_FOUND),
            ("/daemon/v1/workers", StatusCode::NOT_FOUND),
            ("/daemon/v1/projects", StatusCode::NOT_FOUND),
            ("/daemon/v1/settings", StatusCode::METHOD_NOT_ALLOWED),
            ("/daemon/v1/update/status", StatusCode::NOT_FOUND),
            ("/daemon/v1/engines", StatusCode::NOT_FOUND),
            ("/daemon/v1/chats/live", StatusCode::NOT_FOUND),
            ("/cron/status", StatusCode::NOT_FOUND),
        ] {
            let mut request = remote(path, "GET", Body::empty(), None, None);
            request.headers_mut().insert(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer fixture-auth"),
            );
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{path}");
        }
    }

    use refact_lsp::app_state::AppState;
    use refact_lsp::chat::types::ChatSession;

    struct Broker {
        worker: AppState,
        hub: Arc<Hub>,
        feed: WorkerFeed,
        server: tokio::task::JoinHandle<()>,
        _dir: tempfile::TempDir,
    }

    impl Drop for Broker {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    const PROJECT: &str = "broker-project";

    #[test]
    fn broker_budget_covers_long_keys_in_both_replace_and_reset() {
        let mut replace = Vec::new();
        let mut reset = Vec::new();
        let mut budget = 1024;
        for i in 0..BROKER_MAX_TOPICS {
            let key = TopicKey {
                topic: Topic::HistoryList,
                scope: Scope::Project {
                    project_id: PROJECT.into(),
                    chat_id: None,
                    resource_id: None,
                    variant: Some(format!("{i:04}{}", "x".repeat(508))),
                },
            };
            let bytes = broker_key_budget(&key);
            if budget + bytes > BROKER_MAX_CONTROL_BYTES {
                break;
            }
            budget += bytes;
            replace.push(Interest {
                topic: key.topic,
                scope: key.scope.clone(),
                cursor: None,
                credits: None,
            });
            reset.push(key);
        }
        assert!(replace.len() < BROKER_MAX_TOPICS);
        let body = serde_json::to_vec(&ControlRequest {
            connection_id: "connection".into(),
            request_id: u64::MAX,
            replace: Some(replace),
            reset: Some(reset),
        })
        .unwrap();
        assert!(body.len() <= BROKER_MAX_CONTROL_BYTES);
    }

    async fn broker() -> Broker {
        refact_lsp::event_bus::install_test_broker_secret();
        // A worker context with every install a binary makes. The context is a test one:
        // `make_test_gcx_with_dirs` turns test mode on.
        crate::install_runtimes();
        let dir = tempfile::tempdir().unwrap();
        let nonce = "broker-test-nonce";
        let mut gcx = refact_lsp::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        {
            let gcx = Arc::get_mut(&mut gcx).unwrap();
            gcx.cmdline.project_id = PROJECT.into();
            gcx.cmdline.ping_message = nonce.into();
            gcx.cmdline.daemon_auth_token = Some("worker-operator-token".into());
            gcx.event_bus_instance_id = worker_instance(nonce);
        }
        let worker = AppState::from_gcx(gcx).await;
        refact_server::event_bus::adapters::start(worker.clone());
        let router = Router::new()
            .nest(
                "/v1",
                refact_lsp::http::routers::v1::make_v1_router(worker.clone()),
            )
            .with_state(worker.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service_with_connect_info::<std::net::SocketAddr>())
                .await;
        });
        let hub = Arc::new(Hub::new());
        let feed = WorkerFeed::start(
            hub.clone(),
            Arc::new(parking_lot::Mutex::new(())),
            reqwest::Client::new(),
            PROJECT.into(),
            format!("http://127.0.0.1:{port}"),
            nonce,
            refact_lsp::event_bus::TEST_BROKER_SECRET,
            ManagedChats::default(),
            watch::channel(0).0,
            watch::channel(0).1,
        );
        let mut status = feed.status.clone();
        timeout(
            Duration::from_secs(10),
            status.wait_for(|s| *s == FeedStatus::Live),
        )
        .await
        .expect("broker connects to the worker")
        .unwrap();
        Broker {
            worker,
            hub,
            feed,
            server,
            _dir: dir,
        }
    }

    fn chat_thread(chat: &str) -> TopicKey {
        TopicKey {
            topic: Topic::ChatThread,
            scope: Scope::Project {
                project_id: PROJECT.into(),
                chat_id: Some(chat.into()),
                resource_id: None,
                variant: None,
            },
        }
    }

    async fn load_chat(worker: &AppState, chat: &str) -> Arc<tokio::sync::Mutex<ChatSession>> {
        let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(chat.into())));
        worker
            .gcx
            .chat_sessions
            .write()
            .await
            .insert(chat.into(), session.clone());
        session
    }

    struct Client {
        connection: refact_lsp::event_bus::hub::Connection,
        id: String,
        principal: Principal,
        request: u64,
        seen: Vec<WireRecord>,
    }

    impl Client {
        async fn open(hub: &Arc<Hub>) -> Self {
            let principal = Principal::new("dashboard".into());
            let mut connection = hub
                .open(
                    principal.clone(),
                    Identity::Daemon {
                        instance_id: "daemon".into(),
                        launch_nonce: None,
                        project_id: None,
                    },
                )
                .unwrap();
            let Some(WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Hello(hello),
                ..
            })) = connection.next().await
            else {
                panic!("hello first");
            };
            Self {
                connection,
                id: hello.connection_id,
                principal,
                request: 0,
                seen: Vec::new(),
            }
        }

        fn commit(
            &mut self,
            hub: &Hub,
            replace: Option<Vec<TopicKey>>,
            reset: Option<Vec<TopicKey>>,
        ) {
            self.request += 1;
            let request = ControlRequest {
                connection_id: self.id.clone(),
                request_id: self.request,
                replace: replace.map(|keys| {
                    keys.into_iter()
                        .map(|key| Interest {
                            topic: key.topic,
                            scope: key.scope,
                            cursor: None,
                            credits: None,
                        })
                        .collect()
                }),
                reset,
            };
            hub.commit_with_fresh_snapshots(
                &self.principal,
                request,
                |_| Ok(Partition::Project),
                object_key,
            )
            .unwrap();
        }

        async fn until<T>(&mut self, mut pick: impl FnMut(&WireRecord) -> Option<T>) -> T {
            loop {
                let record = timeout(Duration::from_secs(10), self.connection.next())
                    .await
                    .expect("daemon bus frame in time")
                    .expect("daemon bus stays open");
                self.seen.push(record.clone());
                if let Some(found) = pick(&record) {
                    return found;
                }
            }
        }

        async fn data(&mut self, key: &TopicKey, kind: DataType) -> DataEnvelope {
            self.until(|record| match record {
                WireRecord::Data(data)
                    if data.data_type == kind
                        && data.topic == key.topic
                        && data.scope == key.scope =>
                {
                    Some(data.clone())
                }
                _ => None,
            })
            .await
        }

        async fn topic_error(&mut self) -> TopicError {
            self.until(|record| match record {
                WireRecord::Control(ControlEnvelope {
                    record: ControlRecord::TopicError(error),
                    ..
                }) => Some(error.clone()),
                _ => None,
            })
            .await
        }
    }

    #[tokio::test]
    async fn capacity_rejection_discards_remaining_chunks_and_preserves_sibling_data() {
        let hub = Hub::new();
        let mut link = Link {
            hub: &hub,
            guard: &parking_lot::Mutex::new(()),
            cancel: &CancellationToken::new(),
            project: PROJECT,
            managed_chats: &ManagedChats::default(),
            updates: &watch::channel(0).0,
            revision: 1,
            applied: BTreeSet::new(),
            rejected: BTreeMap::new(),
            reset: BTreeSet::new(),
            checkpoints_in_flight: BTreeSet::new(),
            overflowed: BTreeMap::new(),
        };
        let record = |key: &TopicKey, data_type, seq, payload| DataEnvelope {
            v: VERSION,
            topic: key.topic,
            scope: key.scope.clone(),
            epoch: "epoch".into(),
            seq: Seq(seq),
            subscription_revision: 1,
            data_type,
            payload,
        };
        let begin = serde_json::to_value(SnapshotBegin {
            encoding: SnapshotEncoding::Base64Json,
            byte_length: 64 * 1024 * 1024,
            chunk_count: 365,
        })
        .unwrap();
        for i in 0..4 {
            hub.ingest(
                Partition::Project,
                record(
                    &chat_thread(&format!("reservation-{i}")),
                    DataType::SnapshotBegin,
                    0,
                    begin.clone(),
                ),
            )
            .unwrap();
        }
        let rejected = chat_thread("rejected");
        let kept = chat_thread("kept");
        link.applied = BTreeSet::from([rejected.clone(), kept.clone()]);
        for frame in [
            record(&kept, DataType::Snapshot, 0, serde_json::json!({})),
            record(&rejected, DataType::SnapshotBegin, 0, begin),
            record(
                &rejected,
                DataType::SnapshotChunk,
                0,
                serde_json::json!({"index": 0, "data": "e30="}),
            ),
            record(
                &rejected,
                DataType::SnapshotEnd,
                0,
                serde_json::json!({"chunk_count": 365}),
            ),
            record(&kept, DataType::Delta, 1, serde_json::json!({"ok": true})),
        ] {
            assert!(link.apply(WireRecord::Data(frame)).unwrap().is_none());
        }
        assert!(link.rejected.contains_key(&rejected));
        assert_eq!(hub.cursor(&Partition::Project, &kept).unwrap().seq, Seq(1));
    }

    #[tokio::test]
    async fn persistent_overflow_reports_unavailable_again_after_reset() {
        let hub = Arc::new(Hub::new());
        let mut client = Client::open(&hub).await;
        let key = chat_thread("overflow");
        let desired = BTreeSet::from([key.clone()]);
        let next = BTreeSet::new();
        let mut link = Link {
            hub: &hub,
            guard: &parking_lot::Mutex::new(()),
            cancel: &CancellationToken::new(),
            project: PROJECT,
            managed_chats: &ManagedChats::default(),
            updates: &watch::channel(0).0,
            revision: 0,
            applied: BTreeSet::new(),
            rejected: BTreeMap::new(),
            reset: BTreeSet::new(),
            checkpoints_in_flight: BTreeSet::new(),
            overflowed: BTreeMap::new(),
        };
        client.commit(&hub, Some(vec![key.clone()]), None);
        link.report_overflow(&desired, &next);
        assert_eq!(client.topic_error().await.code, ErrorCode::Unavailable);
        client.data(&key, DataType::Unavailable).await;
        client.commit(&hub, None, Some(vec![key.clone()]));
        link.report_overflow(&desired, &next);
        assert_eq!(client.topic_error().await.code, ErrorCode::Unavailable);
        assert_eq!(
            client
                .data(&key, DataType::Unavailable)
                .await
                .subscription_revision,
            2
        );
    }

    #[tokio::test]
    async fn a_chat_rejected_before_it_loads_recovers_after_open_and_reset_without_reconnecting() {
        let fixture = broker().await;
        let mut status = fixture.feed.status.clone();
        status.borrow_and_update();
        let mut client = Client::open(&fixture.hub).await;
        let later = chat_thread("later");
        client.commit(&fixture.hub, Some(vec![later.clone()]), None);
        let rejected = client.topic_error().await;
        assert_eq!(
            (rejected.topic, rejected.scope.clone(), rejected.code),
            (later.topic, later.scope.clone(), ErrorCode::NotFound)
        );
        client.data(&later, DataType::Unavailable).await;
        load_chat(&fixture.worker, "later").await;
        client.commit(&fixture.hub, None, Some(vec![later.clone()]));
        let snapshot = client.data(&later, DataType::Snapshot).await;
        assert_eq!(snapshot.payload["chat_id"], "later");
        assert!(
            !status.has_changed().unwrap(),
            "recovery must not reconnect the upstream feed"
        );
    }

    #[tokio::test]
    async fn relay_preserves_chat_acks_across_replay_rollover() {
        let fixture = broker().await;
        let key = chat_thread("rollover");
        let session = load_chat(&fixture.worker, "rollover").await;
        let mut client = Client::open(&fixture.hub).await;
        client.commit(&fixture.hub, Some(vec![key.clone()]), None);
        let first = client.data(&key, DataType::Snapshot).await;
        let emit = |session: &mut ChatSession, index: usize| {
            session.emit(refact_chat_api::ChatEvent::Ack {
                client_request_id: format!("receipt-{index}"),
                accepted: true,
                result: None,
            });
        };
        for index in 0..MAX_REPLAY_RECORDS {
            emit(&mut *session.lock().await, index);
            let frame = client.data(&key, DataType::Delta).await;
            assert_eq!(
                frame.payload["client_request_id"],
                format!("receipt-{index}")
            );
        }
        let end = MAX_REPLAY_RECORDS + 4;
        {
            let mut locked = session.lock().await;
            for index in MAX_REPLAY_RECORDS..end {
                emit(&mut locked, index);
            }
        }
        for index in MAX_REPLAY_RECORDS..end {
            let frame = client.data(&key, DataType::Delta).await;
            assert_eq!(frame.epoch, first.epoch);
            assert_eq!(frame.seq.0, first.seq.0 + index as u64 + 1);
            assert_eq!(
                frame.payload["client_request_id"],
                format!("receipt-{index}")
            );
        }
        let cut = client.data(&key, DataType::Snapshot).await;
        assert_eq!(cut.payload["seq"], end.to_string());
        assert!(!client.seen.iter().any(|record| matches!(record,
            WireRecord::Data(data) if data.data_type == DataType::Gap)));
    }

    #[tokio::test]
    async fn an_upstream_key_revocation_leaves_other_keys_and_worker_health_untouched() {
        let fixture = broker().await;
        let mut status = fixture.feed.status.clone();
        status.borrow_and_update();
        publish_health(&fixture.hub, PROJECT, Health::Ready, Some("worker".into()));
        let health = worker_key(Topic::WorkerHealth, PROJECT);
        let hidden = load_chat(&fixture.worker, "hidden").await;
        let kept = load_chat(&fixture.worker, "kept").await;
        let mut client = Client::open(&fixture.hub).await;
        client.commit(
            &fixture.hub,
            Some(vec![
                health.clone(),
                chat_thread("hidden"),
                chat_thread("kept"),
            ]),
            None,
        );
        client.data(&health, DataType::Snapshot).await;
        client
            .data(&chat_thread("hidden"), DataType::Snapshot)
            .await;
        client.data(&chat_thread("kept"), DataType::Snapshot).await;
        let health_cursor = fixture.hub.cursor(&Partition::Project, &health);
        hidden.lock().await.work_project_root =
            Some(std::path::PathBuf::from("/outside/the/project"));
        fixture.worker.chat.workspace_changed_tx.send(()).unwrap();
        let revoked = client.topic_error().await;
        assert_eq!(
            (revoked.scope, revoked.code),
            (chat_thread("hidden").scope, ErrorCode::Revoked)
        );
        kept.lock().await.emit_queue_update();
        let delta = client.data(&chat_thread("kept"), DataType::Delta).await;
        assert_eq!(delta.payload["type"], "queue_updated");
        assert_eq!(
            fixture.hub.cursor(&Partition::Project, &health),
            health_cursor
        );
        assert!(!client.seen.iter().any(|record| matches!(record,
            WireRecord::Data(data) if data.scope == health.scope && data.data_type != DataType::Snapshot)));
        assert!(
            !status.has_changed().unwrap(),
            "a key-scoped error must not reconnect the upstream feed"
        );
        assert_eq!(
            fixture
                .hub
                .interests()
                .into_iter()
                .filter(|(_, key)| key.topic == Topic::ChatThread)
                .count(),
            1
        );
    }

    fn loopback(
        uri: &str,
        method: &str,
        host: &str,
        origin: Option<&str>,
        site: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, host)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        if let Some(site) = site {
            request = request.header("sec-fetch-site", site);
        }
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        let mut request = request.body(body).unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:38000".parse::<std::net::SocketAddr>().unwrap(),
        ));
        request
    }

    pub(super) struct SseFeed {
        pub(super) body: axum::body::BoxBody,
        pub(super) buffer: Vec<u8>,
    }

    impl SseFeed {
        pub(super) async fn record(&mut self) -> WireRecord {
            use hyper::body::HttpBody;
            loop {
                if let Some(end) = self.buffer.windows(2).position(|w| w == b"\n\n") {
                    let frame: Vec<u8> = self.buffer.drain(..end + 2).collect();
                    let text = std::str::from_utf8(&frame).unwrap();
                    let data = text
                        .lines()
                        .find_map(|line| line.strip_prefix("data:"))
                        .unwrap();
                    return serde_json::from_str(data.trim_start()).unwrap();
                }
                let chunk = timeout(Duration::from_secs(10), self.body.data())
                    .await
                    .expect("bus record in time")
                    .expect("open bus")
                    .unwrap();
                self.buffer.extend_from_slice(&chunk);
            }
        }

        async fn frame(&mut self) -> DataEnvelope {
            loop {
                if let WireRecord::Data(data) = self.record().await {
                    if data.topic == Topic::BrowserFrame && data.data_type == DataType::Snapshot {
                        return data;
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn browser_frames_on_the_daemon_bus_are_credited_and_guarded() {
        let (_dir, state, project) = fixture().await;
        let router = super::super::server::make_router(state.clone(), 8488);
        let path = format!("/p/{project}/v1/event-bus");
        let local = "127.0.0.1:8488";
        let same_origin = Some("http://127.0.0.1:8488");
        let response = router
            .clone()
            .oneshot(loopback(&path, "GET", local, None, None, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut feed = SseFeed {
            body: response.into_body(),
            buffer: Vec::new(),
        };
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = feed.record().await
        else {
            panic!("expected hello");
        };
        let id = hello.connection_id;
        let key = TopicKey {
            topic: Topic::BrowserFrame,
            scope: Scope::Project {
                project_id: project.clone(),
                chat_id: None,
                resource_id: Some("tab-a".into()),
                variant: None,
            },
        };
        let status = worker_key(Topic::BrowserStatus, &project);
        let control = |credits: u32| {
            serde_json::json!({"connection_id": id, "request_id": credits + 1, "replace": [
                {"topic": "browser.frame", "scope": key.scope, "credits": credits},
                {"topic": "browser.status", "scope": status.scope},
            ]})
        };
        let ack = |seq: Seq| serde_json::json!({"connection_id": id, "topic": "browser.frame", "scope": key.scope, "seq": seq});
        let ack_path = format!("{path}/ack");
        let control_path = format!("{path}/control");

        let evil = "evil.example:8488";
        for (case, uri, method, host, origin, site, body) in [
            ("rebinding stream", &path, "GET", evil, None, None, None),
            (
                "rebinding control",
                &control_path,
                "POST",
                evil,
                Some("http://evil.example:8488"),
                None,
                Some(control(1)),
            ),
            (
                "rebinding ack",
                &ack_path,
                "POST",
                evil,
                Some("http://evil.example:8488"),
                None,
                Some(ack(Seq(0))),
            ),
            (
                "cross-site stream",
                &path,
                "GET",
                local,
                Some("https://evil.example"),
                Some("cross-site"),
                None,
            ),
            (
                "cross-site control",
                &control_path,
                "POST",
                local,
                Some("https://evil.example"),
                Some("cross-site"),
                Some(control(1)),
            ),
            (
                "cross-site ack",
                &ack_path,
                "POST",
                local,
                Some("https://evil.example"),
                Some("cross-site"),
                Some(ack(Seq(0))),
            ),
        ] {
            let status = router
                .clone()
                .oneshot(loopback(uri, method, host, origin, site, body))
                .await
                .unwrap()
                .status();
            assert!(
                matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                "{case}: {status}"
            );
        }
        assert!(
            state.event_bus.hub.interests().is_empty(),
            "nothing was subscribed"
        );

        for (credits, expected) in [(0, StatusCode::BAD_REQUEST), (1, StatusCode::OK)] {
            let response = router
                .clone()
                .oneshot(loopback(
                    &control_path,
                    "POST",
                    local,
                    same_origin,
                    Some("same-origin"),
                    Some(control(credits)),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "credits {credits}");
        }
        let hub = &state.event_bus.hub;
        hub.replace(
            Partition::Project,
            key.clone(),
            &serde_json::json!({"n": 0}),
        )
        .unwrap();
        let first = feed.frame().await;
        for n in 1..=3 {
            hub.replace(
                Partition::Project,
                key.clone(),
                &serde_json::json!({"n": n}),
            )
            .unwrap();
        }
        assert!(timeout(Duration::from_millis(300), feed.frame())
            .await
            .is_err());
        for (body, expected) in [
            (ack(Seq(first.seq.0 + 1)), StatusCode::NOT_FOUND),
            (ack(first.seq), StatusCode::NO_CONTENT),
            (ack(first.seq), StatusCode::NOT_FOUND),
        ] {
            let response = router
                .clone()
                .oneshot(loopback(
                    &ack_path,
                    "POST",
                    local,
                    same_origin,
                    None,
                    Some(body),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        assert_eq!(feed.frame().await.payload, serde_json::json!({"n": 3}));
        let other_route = router
            .clone()
            .oneshot(loopback(
                "/daemon/v1/event-bus/ack",
                "POST",
                local,
                same_origin,
                None,
                Some(ack(first.seq)),
            ))
            .await
            .unwrap();
        assert_eq!(
            other_route.status(),
            StatusCode::NOT_FOUND,
            "another bus base never acks this connection"
        );
        assert!(state.supervisor.worker_infos().await.is_empty());
    }
}
