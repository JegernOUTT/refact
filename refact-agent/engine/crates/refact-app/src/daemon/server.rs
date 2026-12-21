use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::HeaderMap;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use hyper::{Server, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tower_http::cors::{AllowCredentials, AllowHeaders, AllowMethods, AllowOrigin, CorsLayer};

use crate::daemon::config::DaemonConfig;
use refact_lsp::http::multiuser::RequestIdentity;
use refact_runtime_api::caller::MultiUserMode;
use crate::daemon::state::{DaemonState, DaemonUpdateState, UpdatePhase};

#[path = "runtime_routes.rs"]
pub(super) mod runtime_routes;

const UPDATE_CHECK_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Deserialize)]
struct ShutdownRequest {
    reason: String,
    #[serde(default)]
    only_if_older_than: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UpdateCheckQuery {
    #[serde(default)]
    refresh: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateInstallRequest {
    version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    project_id: Option<String>,
    #[serde(default = "default_log_tail")]
    tail: usize,
}

fn default_log_tail() -> usize {
    200
}

fn requested_bind_ip(config: &DaemonConfig) -> Result<IpAddr, String> {
    config
        .bind
        .parse::<IpAddr>()
        .map_err(|error| format!("invalid daemon bind address '{}': {error}", config.bind))
}

fn effective_bind_ip(config: &DaemonConfig, requested_ip: IpAddr) -> IpAddr {
    if !config.https.enabled
        || (!requested_ip.is_loopback()
            && !config.paired_lan
            && !crate::daemon::auth::daemon_lan_auth_ok(config))
    {
        IpAddr::from([127, 0, 0, 1])
    } else {
        requested_ip
    }
}

pub(crate) fn listener_ip(config: &DaemonConfig) -> IpAddr {
    requested_bind_ip(config).map_or_else(
        |_| IpAddr::from([127, 0, 0, 1]),
        |requested_ip| effective_bind_ip(config, requested_ip),
    )
}

pub fn bind_listener(config: &DaemonConfig) -> Result<TcpListener, String> {
    bind_listener_for_mode(config, false).map(|(listener, _)| listener)
}

pub(super) fn bind_listener_for_mode(
    config: &DaemonConfig,
    multi_user: bool,
) -> Result<(TcpListener, IpAddr), String> {
    let requested_ip = requested_bind_ip(config)?;
    config.https.validate_bind(requested_ip)?;
    crate::daemon::auth::validate_hooks_auth_policy(config, requested_ip)?;
    let ip = if multi_user && config.https.enabled {
        requested_ip
    } else {
        effective_bind_ip(config, requested_ip)
    };
    if ip != requested_ip {
        tracing::warn!("Daemon LAN bind {requested_ip} inactive; enable authenticated HTTPS with refact https enable");
    }
    let addr = SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), config.port);
    let listener = TcpListener::bind(addr)
        .map_err(|error| format!("failed to bind daemon control API at {addr}: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("failed to set daemon listener nonblocking: {error}"))?;
    Ok((listener, ip))
}

pub(crate) fn auth_policy(state: &DaemonState) -> crate::daemon::auth::DaemonAuthPolicy {
    let (token, username, password) = if state.config.auth.enabled {
        (
            state.auth_token.clone(),
            state.config.auth.username.clone(),
            state.config.auth.password.clone(),
        )
    } else {
        (None, None, None)
    };
    crate::daemon::auth::DaemonAuthPolicy {
        token,
        username,
        password,
        hook_token: state.config.hooks.token.clone(),
        open_hooks_allowed: crate::daemon::auth::hooks_unauthenticated_allowed_for_bind(
            &state.public_ip().to_string(),
        ),
    }
}

fn worker_routes() -> Router<(Arc<DaemonState>, u16)> {
    Router::new()
        .route(
            "/daemon/v1/internal/board-owner-recovery/operator",
            post(verify_board_owner_recovery_operator).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/daemon/v1/worker-status", post(worker_status))
        .route(
            "/daemon/v1/internal/worker-ready",
            post(worker_ready).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/daemon/v1/buddy/worker-projection",
            post(buddy_worker_projection).layer(DefaultBodyLimit::max(65_536)),
        )
}

pub fn make_router(state: Arc<DaemonState>, port: u16) -> Router {
    let auth_state = state.clone();
    let requests = state.requests_in_flight.clone();
    let control = Router::new()
        .merge(runtime_routes::routes())
        .merge(crate::daemon::console::routes(state.clone()))
        .route("/", get(crate::daemon::web::handle_dashboard_index))
        .route("/picker", get(crate::daemon::web::handle_project_picker))
        .route("/hooks", post(crate::daemon::hooks::bare))
        .route("/hooks/", post(crate::daemon::hooks::bare))
        .route("/hooks/wake", post(crate::daemon::hooks::wake))
        .route("/hooks/agent", post(crate::daemon::hooks::agent))
        .route("/hooks/:name", post(crate::daemon::hooks::named))
        .route(
            "/p/:project_id",
            get(crate::daemon::web::handle_project_gui_redirect),
        )
        .route(
            "/p/:project_id/",
            get(crate::daemon::web::handle_project_gui_index),
        )
        .route(
            "/dist/chat/*path",
            get(crate::daemon::web::handle_daemon_gui_asset),
        )
        .route("/daemon/v1/doctor", get(doctor))
        .route(
            "/daemon/v1/settings",
            post(update_settings).route_layer(middleware::from_fn(local_network_change)),
        )
        .route(
            "/daemon/v1/host",
            post(update_host).route_layer(middleware::from_fn(local_network_change)),
        )
        .route("/daemon/v1/restart", post(restart))
        .route("/daemon/v1/update/check", get(update_check))
        .route("/daemon/v1/update/install", post(update_install))
        .route(
            "/daemon/v1/projects/:id/candidate-installation/:hash/observation",
            get(observe_candidate_installation),
        )
        .route(
            "/daemon/v1/projects/:id/candidate-installation/prepare",
            post(prepare_candidate_installation).layer(DefaultBodyLimit::max(16384)),
        )
        .route(
            "/daemon/v1/projects/:id/candidate-installation/grant",
            post(grant_candidate_installation).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/daemon/v1/projects/:id/candidate-installation",
            post(candidate_installation).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/daemon/v1/projects/:id/operator/policy/preview",
            post(preview_operator_policy).layer(DefaultBodyLimit::max(16384)),
        )
        .route(
            "/daemon/v1/projects/:id/operator/policy/confirm",
            post(confirm_operator_policy).layer(DefaultBodyLimit::max(16384)),
        )
        .route(
            "/daemon/v1/projects/:id/host-release/prepare",
            post(prepare_host_release).layer(DefaultBodyLimit::max(16384)),
        )
        .route(
            "/daemon/v1/projects/:id/host-release/grant",
            post(grant_host_release).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/daemon/v1/projects/:id/host-release/dispatch",
            post(dispatch_host_release).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/daemon/v1/projects/:id/host-release/artifact",
            post(artifact_host_release).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/daemon/v1/projects/:id/host-release/receipt",
            post(receipt_host_release).layer(DefaultBodyLimit::max(16384)),
        )
        .route(
            "/daemon/v1/projects/:id/host-release/observe",
            post(observe_host_release).layer(DefaultBodyLimit::max(16384)),
        )
        .route(
            "/daemon/v1/projects/:id/gui-owner/observe",
            post(gui_owner_observation).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/daemon/v1/shutdown", post(shutdown))
        .route("/daemon/v1/logs", get(logs))
        .route(
            "/daemon/v1/fs/browse",
            post(crate::daemon::fs_browse::browse),
        )
        .merge(worker_routes())
        .route(
            "/daemon/v1/projects/:id/buddy-wake-grant",
            get(buddy_wake_get)
                .post(buddy_wake_issue)
                .delete(buddy_wake_revoke)
                .layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/daemon/v1/projects/:id/buddy-projection",
            get(buddy_project_projection),
        )
        .route(
            "/daemon/v1/projects/open",
            post(crate::daemon::projects::open_project),
        )
        .route(
            "/daemon/v1/projects/:id",
            delete(crate::daemon::projects::forget_project),
        )
        .route(
            "/daemon/v1/projects/:id/pin",
            post(crate::daemon::projects::pin_project),
        )
        .route(
            "/daemon/v1/projects/:id/restart",
            post(crate::daemon::projects::restart_project_worker),
        )
        .route(
            "/daemon/v1/projects/:id/stop",
            post(crate::daemon::projects::stop_project_worker),
        )
        .layer(DefaultBodyLimit::disable())
        .merge(super::event_bus::routes());
    let proxy = Router::new()
        .route("/p/:project_id/v1", any(crate::daemon::proxy::proxy_v1))
        .route(
            "/p/:project_id/v1/*path",
            any(crate::daemon::proxy::proxy_v1),
        )
        .layer(DefaultBodyLimit::max(
            crate::daemon::proxy::PROXY_BODY_LIMIT,
        ));
    let accounts = refact_server::http::routers::v1::multiuser::router()
        .merge(refact_server::http::routers::v1::account_management::account_router());
    let router = control
        .merge(proxy)
        .nest("/v1", accounts.clone())
        .nest("/daemon/v1", accounts)
        .layer(middleware::from_fn(move |req, next| {
            crate::daemon::auth::enforce(auth_state.clone(), req, next)
        }));
    cross_origin(router)
        .layer(middleware::from_fn(move |req, next| {
            count_in_flight(requests.clone(), req, next)
        }))
        .with_state((state, port))
}

/// Cross-origin access for loopback and IDE webview origins only. `CorsLayer` replaces the
/// `Vary` a handler set with its own names, so the layer outside it puts back the
/// `Accept-Encoding` GUI assets vary by.
fn cross_origin<S: Clone + Send + Sync + 'static>(router: Router<S>) -> Router<S> {
    router
        .layer(
            CorsLayer::new()
                .allow_methods(AllowMethods::mirror_request())
                .allow_headers(AllowHeaders::mirror_request())
                .allow_credentials(AllowCredentials::predicate(|origin, _parts| {
                    origin
                        .to_str()
                        .map(crate::daemon::auth::origin_allowed_for_loopback_or_ide)
                        .unwrap_or(false)
                }))
                .allow_origin(AllowOrigin::predicate(|origin, _parts| {
                    origin
                        .to_str()
                        .map(crate::daemon::auth::origin_allowed_for_loopback_or_ide)
                        .unwrap_or(false)
                })),
        )
        .layer(middleware::from_fn(
            refact_lsp::http::routers::gui::vary_by_encoding,
        ))
}

/// The requests the daemon's server is handling, each counted from routing until its response
/// body has been sent or dropped. A shutdown waits for these, not for connections: hyper's
/// graceful shutdown also waits for a connection that has not sent its first request (an HTTP/1
/// connection starts busy, not idle), which a racing HTTP client pool or a browser's preconnect
/// leaves open for as long as it likes.
#[derive(Default)]
pub(crate) struct RequestsInFlight {
    count: std::sync::atomic::AtomicUsize,
    finished: tokio::sync::Notify,
}

impl RequestsInFlight {
    fn begin(self: &Arc<Self>) -> RequestInFlight {
        self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        RequestInFlight(self.clone())
    }

    pub(crate) fn count(&self) -> usize {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Resolves once no request is in flight.
    pub(crate) async fn idle(&self) {
        loop {
            let finished = self.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            if self.count() == 0 {
                return;
            }
            finished.await;
        }
    }
}

struct RequestInFlight(Arc<RequestsInFlight>);

impl Drop for RequestInFlight {
    fn drop(&mut self) {
        if self
            .0
            .count
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            self.0.finished.notify_waiters();
        }
    }
}

/// A response body that keeps its request counted in flight until it has been sent or dropped.
struct CountedBody {
    body: axum::body::BoxBody,
    _in_flight: RequestInFlight,
}

impl axum::body::HttpBody for CountedBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_data(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Self::Data, Self::Error>>> {
        std::pin::Pin::new(&mut self.body).poll_data(cx)
    }

    fn poll_trailers(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Option<HeaderMap>, Self::Error>> {
        std::pin::Pin::new(&mut self.body).poll_trailers(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

async fn count_in_flight<B>(
    requests: Arc<RequestsInFlight>,
    request: axum::http::Request<B>,
    next: middleware::Next<B>,
) -> Response {
    let in_flight = requests.begin();
    next.run(request).await.map(|body| {
        axum::body::boxed(CountedBody {
            body,
            _in_flight: in_flight,
        })
    })
}

pub(super) fn prepare(
    listener: TcpListener,
    state: Arc<DaemonState>,
    port: u16,
) -> Result<hyper::server::Builder<hyper::server::conn::AddrIncoming>, String> {
    let listener = Server::from_tcp(listener)
        .map_err(|error| format!("failed to create daemon server: {error}"))?;
    super::event_bus::start_local_sources(state, port);
    Ok(listener)
}

pub(super) fn callback_router(state: Arc<DaemonState>, port: u16) -> Router {
    let guard = state.clone();
    worker_routes()
        .layer(middleware::from_fn(
            move |req: hyper::Request<hyper::Body>, next: middleware::Next<hyper::Body>| {
                let authenticated = buddy_transport_authorized(&guard, req.headers())
                    && !super::auth::has_multiple_authorization_headers(req.headers());
                async move {
                    if !authenticated {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    next.run(req).await
                }
            },
        ))
        .with_state((state, port))
}

pub(super) async fn wait_for_shutdown(state: Arc<DaemonState>) {
    let mut shutdown = state.shutdown_receiver();
    if !state.is_shutting_down() {
        let _ = shutdown.recv().await;
    }
}

async fn shutdown(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    Json(request): Json<ShutdownRequest>,
) -> Response {
    if let Some(requester) = request.only_if_older_than.as_deref() {
        if !super::client::version_is_older(refact_lsp::version::VERSION, requester) {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": "daemon is not older than the requester", "version": refact_lsp::version::VERSION})),
            )
                .into_response();
        }
    }
    state.request_shutdown(request.reason);
    Json(json!({"success": true})).into_response()
}

async fn restart(State((state, _)): State<(Arc<DaemonState>, u16)>) -> Response {
    if let Err(error) = spawn_daemon_relaunch(&state) {
        tracing::warn!("daemon restart relaunch failed: {error}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("daemon restart failed: {error}")})),
        )
            .into_response();
    }
    state.request_shutdown("restart_requested".to_string());
    Json(json!({"success": true, "restarting": true})).into_response()
}

async fn update_check(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    Query(query): Query<UpdateCheckQuery>,
) -> Response {
    let info = match cached_update_check(&state, query.refresh).await {
        Ok(info) => info,
        Err(error) => {
            return (StatusCode::BAD_GATEWAY, Json(json!({"error": error}))).into_response();
        }
    };
    update_check_response(info).into_response()
}

pub(crate) async fn cached_update_check(
    state: &DaemonState,
    refresh: bool,
) -> Result<refact_self_update::UpdateCheckInfo, String> {
    let now = Instant::now();
    if !refresh {
        let cached = {
            let cache = state.update_check_cache.lock().await;
            cache
                .as_ref()
                .filter(|(checked_at, _)| now.duration_since(*checked_at) < UPDATE_CHECK_CACHE_TTL)
                .map(|(_, info)| info.clone())
        };
        if let Some(info) = cached {
            return Ok(info);
        }
    }
    let info = refact_self_update::check_update_info(10).await?;
    let mut cache = state.update_check_cache.lock().await;
    *cache = Some((now, info.clone()));
    Ok(info)
}

fn update_check_response(info: refact_self_update::UpdateCheckInfo) -> Json<serde_json::Value> {
    Json(json!({
        "current_version": info.current_version,
        "latest_version": info.latest_version,
        "update_available": info.update_available,
        "releases": info.releases,
        "checked_at_ms": crate::daemon::state::now_ms(),
    }))
}

async fn update_install(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    Json(request): Json<UpdateInstallRequest>,
) -> Response {
    let target_version = request.version.clone();
    {
        let mut update_state = state.update_state.lock().await;
        if update_phase_active(&update_state.phase) {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": "update already in progress"})),
            )
                .into_response();
        }
        *update_state = DaemonUpdateState {
            phase: UpdatePhase::Checking,
            detail: None,
            target_version: target_version.clone(),
            started_at_ms: Some(crate::daemon::state::now_ms()),
            finished_at_ms: None,
        };
    }
    state.event_bus.changed();
    let task_state = state.clone();
    let task_version = target_version.clone();
    let handle = tokio::spawn(async move {
        set_update_phase(
            &task_state,
            UpdatePhase::Downloading,
            None,
            task_version.clone(),
        )
        .await;
        match refact_self_update::install_update_version(task_version.as_deref(), false).await {
            Ok(outcome) => {
                {
                    let mut update_state = task_state.update_state.lock().await;
                    update_state.phase = UpdatePhase::Restarting;
                    update_state.detail = Some(format!("installed {}", outcome.installed_version));
                    update_state.finished_at_ms = Some(crate::daemon::state::now_ms());
                }
                task_state.event_bus.changed();
                match spawn_daemon_relaunch(&task_state) {
                    Ok(()) => task_state.request_shutdown("self_update".to_string()),
                    Err(error) => {
                        let mut update_state = task_state.update_state.lock().await;
                        update_state.phase = UpdatePhase::Failed;
                        update_state.detail = Some(format!(
                            "update installed, but daemon relaunch failed: {error}; restart the daemon manually"
                        ));
                        task_state.event_bus.changed();
                    }
                }
            }
            Err(error) => {
                let mut update_state = task_state.update_state.lock().await;
                update_state.phase = UpdatePhase::Failed;
                update_state.detail = Some(error);
                update_state.finished_at_ms = Some(crate::daemon::state::now_ms());
                task_state.event_bus.changed();
            }
        }
    });
    {
        let mut update_task = state.update_task.lock().await;
        *update_task = Some(handle);
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({"started": true, "target_version": target_version})),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrepareInstallationRequest {
    spec: refact_buddy_core::operator_types::ActionSpec,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantInstallationRequest {
    prepared_hash: String,
    expires_in_seconds: u32,
}

async fn prepare_candidate_installation(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<PrepareInstallationRequest>,
) -> Response {
    installation_producer(state, id, headers, Some(request.spec), None).await
}
async fn grant_candidate_installation(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<GrantInstallationRequest>,
) -> Response {
    installation_producer(state, id, headers, None, Some(request)).await
}

async fn installation_producer(
    state: Arc<DaemonState>,
    id: String,
    headers: HeaderMap,
    spec: Option<refact_buddy_core::operator_types::ActionSpec>,
    grant: Option<GrantInstallationRequest>,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (id, spec, grant);
        StatusCode::NOT_IMPLEMENTED.into_response()
    }
    #[cfg(target_os = "linux")]
    {
        let result: Result<serde_json::Value, String> = async {
            use refact_buddy::buddy::{resource_execution::*, action_execution::*, improvement::installation::*};
            use refact_buddy::buddy::resources::AsyncResourceAdapter;
            use refact_buddy_core::operator_types::*;
            let _execution = execution_gate().lock().await;
            let update = state.update_state.lock().await;
            if state.is_shutting_down() || update_phase_active(&update.phase) { return Err("daemon update/shutdown active".into()); }
            let _drained = state.supervisor.installation_drained().await?;
            let registry = state.projects.read().await;
            let entry = registry.get(&id).ok_or("registered project unavailable")?;
            let project = ProjectIdentity { project_id: entry.id.clone(), canonical_root: entry.root.to_string_lossy().into_owned() };
            let worker = WorkerIdentity { worker_id: "daemon-native-installer".into(), engine_instance_id: format!("daemon:{}:{}", std::process::id(), state.started_at_ms), epoch: state.started_at_ms };
            let runtime = refact_buddy::buddy::outcome_runtime::OutcomeRuntime::open(&entry.root, project, worker).map_err(|e| e.to_string())?;
            let result = async {
                if let Some(mut spec) = spec {
                    let reference = spec.parameter_ref.clone().ok_or("draft missing")?;
                    let draft = load_draft::<InstallationDraft>(&runtime, reference).await.map_err(|e| e.to_string())?.ok_or("draft missing")?;
                    validate_spec(&spec, &draft).map_err(|e| e.to_string())?;
                    if spec.project != runtime.project() { return Err("project changed".into()); }
                    let adapter = DaemonInstallationAdapter { registry: state.supervisor.native_exec.clone(), shutdown: state.supervisor.native_shutdown.clone(), runtime: runtime.clone(), request: NativeRequest { prepared_hash: String::new(), grant_id: String::new() }, executable: state.relaunch_executable()?.to_path_buf(), spec: spec.clone() };
                    let caps = adapter.capabilities();
                    adapter.preview(&spec).await.map_err(|e| format!("{e:?}"))?;
                    spec.capabilities = ActionCapabilities { can_preview: caps.preview, can_execute: caps.apply, can_verify: caps.verify, can_recover: caps.recover, can_cancel: false };
                    let prepared = PreparedAction { spec_hash: action_spec_hash(&spec, &spec.parameter_ref), bound_parameter_ref: spec.parameter_ref.clone(), spec };
                    bind_prepared_draft(&runtime, &prepared).await.map_err(|e| e.to_string())?;
                    let value = json!({"schema_version": 1, "project": runtime.project(), "payload": prepared, "daemon_prepared_by": state.config.auth.username, "daemon_preparation_version": 1});
                    let key = prepared.spec_hash.clone();
                    runtime.with_store(move |s| s.put_document("prepared_action", &key, &value, None)).await.map_err(|e| e.to_string())?;
                    Ok(json!({"prepared": prepared, "authority": "daemon_user_only", "running_upgrade_verified": false}))
                } else {
                    let request = grant.ok_or("request missing")?;
                    if !(1..=3600).contains(&request.expires_in_seconds) { return Err("invalid grant duration".into()); }
                    let prepared = load_prepared(&runtime, request.prepared_hash.clone()).await?;
                    let key = request.prepared_hash.clone();
                    let user = state.config.auth.username.clone().ok_or("user unavailable")?;
                    runtime.with_store(move |s| {
                        let value = s.get_document::<serde_json::Value>("prepared_action", &key)?.ok_or(refact_buddy::buddy::operator_store::OperatorStoreError::Conflict("preparation missing"))?.value;
                        if value["daemon_prepared_by"].as_str() != Some(user.as_str()) || value["daemon_preparation_version"] != 1 { return Err(refact_buddy::buddy::operator_store::OperatorStoreError::Conflict("daemon user preparation required")); }
                        Ok(())
                    }).await.map_err(|e| e.to_string())?;
                    validate_prepared_draft(&runtime, &prepared).await?;
                    let draft = load_draft::<InstallationDraft>(&runtime, prepared.spec.parameter_ref.clone().ok_or("draft missing")?).await.map_err(|e| e.to_string())?.ok_or("draft missing")?;
                    validate_spec(&prepared.spec, &draft).map_err(|e| e.to_string())?;
                    if prepared.spec.project != runtime.project() || !prepared.spec.capabilities.can_execute { return Err("daemon preparation required".into()); }
                    DaemonInstallationAdapter { registry: state.supervisor.native_exec.clone(), shutdown: state.supervisor.native_shutdown.clone(), runtime: runtime.clone(), request: NativeRequest { prepared_hash: prepared.spec_hash.clone(), grant_id: String::new() }, executable: state.relaunch_executable()?.to_path_buf(), spec: prepared.spec.clone() }.preview(&prepared.spec).await.map_err(|e| format!("{e:?}"))?;
                    let id = uuid::Uuid::new_v4().to_string();
                    let value = ExactActionGrant {
                        native_rights: None, recovery_execution_id: None, spec_hash: request.prepared_hash,
                        requester: NativeSourceIdentity { source_kind: NativeSourceKind::External, source_id: state.config.auth.username.clone().ok_or("user unavailable")?, source_version: "daemon-basic-user-v1".into() },
                        decision: Some(DecisionReference { project: runtime.project(), worker: runtime.worker(), native: NativeSourceIdentity { source_kind: NativeSourceKind::External, source_id: id.clone(), source_version: "daemon-installation-grant-v1".into() } }),
                        expires_at: (chrono::Utc::now() + chrono::Duration::seconds(request.expires_in_seconds.into())).to_rfc3339(), revoked: false,
                    };
                    persist_grant(&runtime, id.clone(), value.clone()).await.map_err(|e| e.to_string())?;
                    Ok(json!({"grant_id": id, "grant": value}))
                }
            }.await;
            runtime.shutdown().await;
            result
        }.await;
        match result {
            Ok(value) => Json(value).into_response(),
            Err(error) => (StatusCode::CONFLICT, Json(json!({"error": error}))).into_response(),
        }
    }
}

async fn prepare_host_release(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<PrepareInstallationRequest>,
) -> Response {
    host_release_producer(state, id, headers, Some(request.spec), None).await
}
async fn grant_host_release(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<GrantInstallationRequest>,
) -> Response {
    host_release_producer(state, id, headers, None, Some(request)).await
}

async fn host_release_producer(
    state: Arc<DaemonState>,
    id: String,
    headers: HeaderMap,
    spec: Option<refact_buddy_core::operator_types::ActionSpec>,
    grant: Option<GrantInstallationRequest>,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (id, spec, grant);
        StatusCode::NOT_IMPLEMENTED.into_response()
    }
    #[cfg(target_os = "linux")]
    {
        let result: Result<serde_json::Value, String> = async {
            use refact_buddy::buddy::{resource_execution::*, action_execution::*, improvement::installation::{NativeRequest, release::*}};
            use refact_buddy::buddy::resources::AsyncResourceAdapter;
            use refact_buddy_core::operator_types::*;
            let _execution = execution_gate().lock().await;
            let update = state.update_state.lock().await;
            if state.is_shutting_down() || update_phase_active(&update.phase) { return Err("daemon update/shutdown active".into()); }
            let _drained = state.supervisor.installation_drained().await?;
            let registry = state.projects.read().await;
            let entry = registry.get(&id).ok_or("registered project unavailable")?;
            let project = ProjectIdentity { project_id: entry.id.clone(), canonical_root: entry.root.to_string_lossy().into_owned() };
            let worker = WorkerIdentity { worker_id: "daemon-native-host-release".into(), engine_instance_id: format!("daemon:{}:{}", std::process::id(), state.started_at_ms), epoch: state.started_at_ms };
            let runtime = refact_buddy::buddy::outcome_runtime::OutcomeRuntime::open(&entry.root, project, worker).map_err(|e| e.to_string())?;
            let result = async {
                if let Some(mut spec) = spec {
                    let reference = spec.parameter_ref.clone().ok_or("draft missing")?;
                    let draft = load_draft::<ReleaseDraft>(&runtime, reference).await.map_err(|e| e.to_string())?.ok_or("draft missing")?;
                    validate_spec(&spec, &draft).map_err(|e| e.to_string())?;
                    if spec.project != runtime.project() { return Err("project changed".into()); }
                    let adapter = ReleaseAdapter { runtime: runtime.clone(), native: NativeRequest { prepared_hash: String::new(), grant_id: String::new() }, spec: spec.clone() };
                    let caps = adapter.capabilities();
                    adapter.preview(&spec).await.map_err(|e| format!("{e:?}"))?;
                    spec.capabilities = ActionCapabilities { can_preview: caps.preview, can_execute: caps.apply, can_verify: caps.verify, can_recover: caps.recover, can_cancel: false };
                    let prepared = PreparedAction { spec_hash: action_spec_hash(&spec, &spec.parameter_ref), bound_parameter_ref: spec.parameter_ref.clone(), spec };
                    bind_prepared_draft(&runtime, &prepared).await.map_err(|e| e.to_string())?;
                    let value = json!({"schema_version": 1, "project": runtime.project(), "payload": prepared, "daemon_prepared_by": state.config.auth.username, "daemon_preparation_version": 1});
                    let key = prepared.spec_hash.clone();
                    runtime.with_store(move |s| s.put_document("prepared_action", &key, &value, None)).await.map_err(|e| e.to_string())?;
                    Ok(json!({"prepared": prepared, "authority": "daemon_user_only", "running_upgrade_verified": false}))
                } else {
                    let request = grant.ok_or("request missing")?;
                    if !(1..=3600).contains(&request.expires_in_seconds) { return Err("invalid grant duration".into()); }
                    let prepared = load_prepared(&runtime, request.prepared_hash.clone()).await?;
                    let key = request.prepared_hash.clone();
                    let user = state.config.auth.username.clone().ok_or("user unavailable")?;
                    runtime.with_store(move |s| {
                        let value = s.get_document::<serde_json::Value>("prepared_action", &key)?.ok_or(refact_buddy::buddy::operator_store::OperatorStoreError::Conflict("preparation missing"))?.value;
                        if value["daemon_prepared_by"].as_str() != Some(user.as_str()) || value["daemon_preparation_version"] != 1 { return Err(refact_buddy::buddy::operator_store::OperatorStoreError::Conflict("daemon user preparation required")); }
                        Ok(())
                    }).await.map_err(|e| e.to_string())?;
                    validate_prepared_draft(&runtime, &prepared).await?;
                    let draft = load_draft::<ReleaseDraft>(&runtime, prepared.spec.parameter_ref.clone().ok_or("draft missing")?).await.map_err(|e| e.to_string())?.ok_or("draft missing")?;
                    validate_spec(&prepared.spec, &draft).map_err(|e| e.to_string())?;
                    if prepared.spec.project != runtime.project() || !prepared.spec.capabilities.can_execute { return Err("daemon preparation required".into()); }
                    ReleaseAdapter { runtime: runtime.clone(), native: NativeRequest { prepared_hash: prepared.spec_hash.clone(), grant_id: String::new() }, spec: prepared.spec.clone() }.preview(&prepared.spec).await.map_err(|e| format!("{e:?}"))?;
                    let id = uuid::Uuid::new_v4().to_string();
                    let value = ExactActionGrant {
                        native_rights: None, recovery_execution_id: None, spec_hash: request.prepared_hash,
                        requester: NativeSourceIdentity { source_kind: NativeSourceKind::External, source_id: state.config.auth.username.clone().ok_or("user unavailable")?, source_version: "daemon-basic-user-v1".into() },
                        decision: Some(DecisionReference { project: runtime.project(), worker: runtime.worker(), native: NativeSourceIdentity { source_kind: NativeSourceKind::External, source_id: id.clone(), source_version: "daemon-installation-grant-v1".into() } }),
                        expires_at: (chrono::Utc::now() + chrono::Duration::seconds(request.expires_in_seconds.into())).to_rfc3339(), revoked: false,
                    };
                    persist_grant(&runtime, id.clone(), value.clone()).await.map_err(|e| e.to_string())?;
                    Ok(json!({"grant_id": id, "grant": value}))
                }
            }.await;
            runtime.shutdown().await;
            result
        }.await;
        match result {
            Ok(value) => Json(value).into_response(),
            Err(error) => (StatusCode::CONFLICT, Json(json!({"error": error}))).into_response(),
        }
    }
}

/// Reconciliation is observation only: never dispatch or replay a restart.
async fn observe_candidate_installation(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path((id, hash)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (id, hash);
        StatusCode::NOT_IMPLEMENTED.into_response()
    }
    #[cfg(target_os = "linux")]
    {
        let result: Result<serde_json::Value, String> = async {
            use refact_buddy::buddy::improvement::installation::*;
            let _execution = refact_buddy::buddy::resource_execution::execution_gate().lock().await;
            let _drained = state.supervisor.installation_drained().await?;
            let registry = state.projects.read().await;
            let entry = registry.get(&id).ok_or("registered project unavailable")?;
            let project = refact_buddy_core::operator_types::ProjectIdentity { project_id: entry.id.clone(), canonical_root: entry.root.to_string_lossy().into_owned() };
            let generation = format!("daemon:{}:{}", std::process::id(), state.started_at_ms);
            let worker = refact_buddy_core::operator_types::WorkerIdentity { worker_id: "daemon-native-installer".into(), engine_instance_id: generation.clone(), epoch: state.started_at_ms };
            let runtime = refact_buddy::buddy::outcome_runtime::OutcomeRuntime::open(&entry.root, project, worker).map_err(|e| e.to_string())?;
            let running = refact_self_update::candidate_install::running_digest();
            let result = match running {
                Err(error) => Err(error),
                Ok(running) => runtime.with_store(move |s| {
                    let stored = s.get_document::<InstallationRecord>(NAMESPACE, &hash)?.ok_or(refact_buddy::buddy::operator_store::OperatorStoreError::Conflict("installation record missing"))?;
                    let mut record = stored.value;
                    if refact_buddy::buddy::improvement::installation::reconcile_running(&mut record, &generation, &running) {
                        s.put_reserved_document("native_installation", &hash, NAMESPACE, &hash, &record, Some(stored.revision))?;
                    }
                    Ok(json!({"native_observation": record, "workers_upgrade_verified": false, "restart_dispatched": false}))
                }).await.map_err(|e| e.to_string()),
            };
            runtime.shutdown().await;
            result
        }.await;
        match result {
            Ok(value) => Json(value).into_response(),
            Err(error) => (StatusCode::CONFLICT, Json(json!({"error": error}))).into_response(),
        }
    }
}

async fn candidate_installation(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<refact_buddy::buddy::improvement::installation::NativeRequest>,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (id, request);
        return (
            StatusCode::NOT_IMPLEMENTED,
            "Native candidate installation supports Linux only",
        )
            .into_response();
    }
    #[cfg(target_os = "linux")]
    {
        match consume_candidate_installation(state, id, request).await {
            Ok(result) => Json(result).into_response(),
            Err(error) => (StatusCode::CONFLICT, Json(json!({"error": error}))).into_response(),
        }
    }
}

#[cfg(target_os = "linux")]
async fn consume_candidate_installation(
    state: Arc<DaemonState>,
    id: String,
    request: refact_buddy::buddy::improvement::installation::NativeRequest,
) -> Result<serde_json::Value, String> {
    use refact_buddy::buddy::{
        improvement::installation::*, resource_execution::*, action_execution::*,
    };
    let _execution = execution_gate().lock().await;
    let _update = state.update_state.lock().await;
    if state.is_shutting_down() || update_phase_active(&_update.phase) {
        return Err("daemon update/shutdown active".into());
    }
    let _drained = state.supervisor.installation_drained().await?;
    let registry = state.projects.read().await;
    let entry = registry.get(&id).ok_or("registered project unavailable")?;
    let project = refact_buddy_core::operator_types::ProjectIdentity {
        project_id: entry.id.clone(),
        canonical_root: entry.root.to_string_lossy().into_owned(),
    };
    let worker = refact_buddy_core::operator_types::WorkerIdentity {
        worker_id: "daemon-native-installer".into(),
        engine_instance_id: format!("daemon:{}:{}", std::process::id(), state.started_at_ms),
        epoch: state.started_at_ms,
    };
    // Existing OperatorStore exclusive owner lock prevents opening a live evaluator.
    let runtime = refact_buddy::buddy::outcome_runtime::OutcomeRuntime::open(
        &entry.root,
        project,
        worker.clone(),
    )
    .map_err(|e| e.to_string())?;
    let result = async {
        let prepared = load_prepared(&runtime, request.prepared_hash.clone()).await?;
        validate_prepared_draft(&runtime, &prepared).await?;
        let grant = load_grant(&runtime, request.grant_id.clone()).await.map_err(|e| e.to_string())?.ok_or("grant unavailable")?;
        if !daemon_grant(&grant, &request.grant_id) || !grant.authorize(&prepared.spec, &grant.requester, grant.decision.as_ref()) { return Err("explicit exact daemon user grant unavailable".into()); }
        let key = prepared.spec_hash.clone();
        runtime.with_store(move |s| refact_buddy::buddy::desk_actions::validate_resource_origin(s, &key)).await.map_err(|e| e.to_string())?;
        let action = ActionRequest {
            execution_id: format!("native-install:{}", request.prepared_hash), idempotency_key: format!("native-install:{}", request.prepared_hash),
            spec: prepared.spec.clone(), bound_parameter_ref: prepared.bound_parameter_ref,
            requester: grant.requester.clone(), decision: grant.decision.clone(), worker,
        };
        let mut catalog = ResourceCatalog::default();
        catalog.register(ACTION.into(), Arc::new(DaemonInstallationAdapter { registry: state.supervisor.native_exec.clone(), shutdown: state.supervisor.native_shutdown.clone(), runtime: runtime.clone(), request: request.clone(), executable: state.relaunch_executable()?.to_path_buf(), spec: action.spec.clone() })).map_err(|e| format!("{e:?}"))?;
        let outcome = catalog.service(runtime.clone(), Arc::new(grant)).map_err(|_| "native catalog unavailable")?.execute_async(&action).await;
        let key = request.prepared_hash.clone();
        let record = runtime.with_store(move |s| s.get_document::<InstallationRecord>(NAMESPACE, &key)).await.map_err(|e| e.to_string())?;
        // Restart is separate consent and happens only after ActionService persisted
        // its terminal receipt. A response-lost duplicate must not restart again.
        if matches!(&outcome, ActionResult::Finished(value) if value.execution.status == refact_buddy_core::operator_types::ActionExecutionState::Partial) && record.as_ref().is_some_and(|r| r.value.phase == "restart_requested_running_unverified") {
            let key = request.prepared_hash.clone();
            let generation = format!("daemon:{}:{}", std::process::id(), state.started_at_ms);
            runtime.with_store(move |s| {
                let stored = s.get_document::<InstallationRecord>(NAMESPACE, &key)?.ok_or(refact_buddy::buddy::operator_store::OperatorStoreError::Conflict("restart record missing"))?;
                if stored.value.restart_intent_generation.is_some() { return Err(refact_buddy::buddy::operator_store::OperatorStoreError::Conflict("restart already dispatched or outcome unknown")); }
                let mut record = stored.value;
                record.restart_intent_generation = Some(generation);
                record.phase = "restart_dispatch_outcome_unknown".into();
                s.put_reserved_document("native_installation", &key, NAMESPACE, &key, &record, Some(stored.revision))?;
                Ok(())
            }).await.map_err(|e| e.to_string())?;
            spawn_daemon_relaunch(&state)?;
            state.request_shutdown("exact_candidate_restart".into());
        }
        let key = request.prepared_hash.clone();
        let record = runtime.with_store(move |s| s.get_document::<InstallationRecord>(NAMESPACE, &key)).await.map_err(|e| e.to_string())?;
        Ok(json!({"action_result": outcome, "native_observation": record.map(|r| r.value)}))
    }.await;
    runtime.shutdown().await;
    result
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuiOwnerRequest {
    gui_candidate_id: String,
    gui_candidate_digest: String,
    owner_candidate_id: String,
    owner_candidate_digest: String,
}

async fn gui_owner_observation(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<GuiOwnerRequest>,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (id, request);
        StatusCode::NOT_IMPLEMENTED.into_response()
    }
    #[cfg(target_os = "linux")]
    {
        native_control_response(async {
        use refact_buddy::buddy::improvement::{self, artifacts};
        let _execution = refact_buddy::buddy::resource_execution::execution_gate().lock().await;
        let _drained = state.supervisor.installation_drained().await?;
        let registry = state.projects.read().await;
        let entry = registry.get(&id).ok_or("registered project unavailable")?;
        let project = refact_buddy_core::operator_types::ProjectIdentity { project_id: entry.id.clone(), canonical_root: entry.root.to_string_lossy().into_owned() };
        let store = refact_buddy::buddy::operator_store::OperatorStore::open(&entry.root, &project).map_err(|e| e.to_string())?;
        let gui = improvement::candidate(&store, &request.gui_candidate_id).map_err(|e| e.to_string())?.value;
        let owner = improvement::candidate(&store, &request.owner_candidate_id).map_err(|e| e.to_string())?.value;
        if refact_buddy::buddy::improvement_evaluation::digest(&gui).map_err(|e| e.to_string())? != request.gui_candidate_digest || refact_buddy::buddy::improvement_evaluation::digest(&owner).map_err(|e| e.to_string())? != request.owner_candidate_digest { return Err("candidate binding changed".into()); }
        let binding = artifacts::gui_owner_binding(&store, &gui, &owner).map_err(|e| format!("{e:?}"))?;
        let observation = if binding.required_owner == "daemon_engine" { Some(artifacts::observe_daemon_gui(&binding).map_err(|e| format!("{e:?}"))?) } else { None };
        Ok(json!({"binding": binding, "native_observation": observation, "browser_loaded_verified": false, "standalone_install_supported": false}))
    }.await)
    }
}

fn native_controller_worker(
    state: &DaemonState,
    worker_id: &str,
) -> refact_buddy_core::operator_types::WorkerIdentity {
    refact_buddy_core::operator_types::WorkerIdentity {
        worker_id: worker_id.into(),
        engine_instance_id: format!("daemon:{}:{}", std::process::id(), state.started_at_ms),
        epoch: state.started_at_ms,
    }
}

fn native_control_response(result: Result<serde_json::Value, String>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => (StatusCode::CONFLICT, Json(json!({"error": error}))).into_response(),
    }
}

async fn preview_operator_policy(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(proposal): Json<refact_buddy::http::routers::v1::buddy_observability::PolicyProposal>,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let result = async {
        let registry = state.projects.read().await;
        let entry = registry.get(&id).ok_or("registered project unavailable")?;
        let project = refact_buddy_core::operator_types::ProjectIdentity {
            project_id: entry.id.clone(),
            canonical_root: entry.root.to_string_lossy().into_owned(),
        };
        let root = entry.root.clone();
        let worker = native_controller_worker(&state, "daemon-native-policy-controller");
        tokio::task::spawn_blocking(move || {
            let (before, charge) = refact_buddy::buddy::operator_store::OperatorStore::read_document_policy_snapshot(&root, &project)
                .map_err(|e| e.to_string())?;
            let preview = refact_buddy::http::routers::v1::buddy_observability::preview_policy_control_from_snapshot(
                before, charge, project, worker, proposal,
            ).map_err(|e| e.to_string())?;
            Ok(json!(preview))
        }).await.map_err(|e| e.to_string())?
    }.await;
    native_control_response(result)
}

async fn confirm_operator_policy(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<refact_buddy::http::routers::v1::buddy_observability::PolicyConfirmation>,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let result = async {
        use refact_buddy::buddy::operator_store::OperatorStore;
        use refact_buddy_core::operator_types::*;
        let _execution = refact_buddy::buddy::resource_execution::execution_gate()
            .lock()
            .await;
        let update = state.update_state.lock().await;
        if state.is_shutting_down() || update_phase_active(&update.phase) {
            return Err("daemon update/shutdown active".into());
        }
        let _drained = state.supervisor.installation_drained().await?;
        let registry = state.projects.read().await;
        let entry = registry.get(&id).ok_or("registered project unavailable")?;
        let project = ProjectIdentity {
            project_id: entry.id.clone(),
            canonical_root: entry.root.to_string_lossy().into_owned(),
        };
        let root = entry.root.clone();
        let worker = native_controller_worker(&state, "daemon-native-policy-controller");
        let requester = NativeSourceIdentity {
            source_kind: NativeSourceKind::External,
            source_id: state
                .config
                .auth
                .username
                .clone()
                .ok_or("user unavailable")?,
            source_version: "daemon-basic-user-v1".into(),
        };
        if request.consent.project != project
            || request.consent.worker != worker
            || !request.confirm
        {
            return Err("exact native user policy confirmation required".into());
        }
        tokio::task::spawn_blocking(move || {
            OperatorStore::read_document_policy_snapshot(&root, &project)
                .map_err(|e| e.to_string())?;
            let mut store = OperatorStore::open(&root, &project).map_err(|e| e.to_string())?;
            let record =
                refact_buddy::http::routers::v1::buddy_observability::confirm_policy_control(
                    &mut store, &project, &worker, requester, request,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!(record))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    .await;
    native_control_response(result)
}

enum HostReleaseControl {
    Dispatch(refact_buddy::buddy::improvement::installation::NativeRequest),
    Artifact(refact_buddy::buddy::improvement::installation::NativeRequest),
    Receipt(refact_buddy::buddy::improvement::installation::release::HostReleaseReceipt),
    Observe(refact_buddy::buddy::improvement::installation::release::HostRunningObservation),
}

async fn dispatch_host_release(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<refact_buddy::buddy::improvement::installation::NativeRequest>,
) -> Response {
    host_release_control(state, id, headers, HostReleaseControl::Dispatch(request)).await
}

async fn artifact_host_release(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<refact_buddy::buddy::improvement::installation::NativeRequest>,
) -> Response {
    host_release_control(state, id, headers, HostReleaseControl::Artifact(request)).await
}

async fn receipt_host_release(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<
        refact_buddy::buddy::improvement::installation::release::HostReleaseReceipt,
    >,
) -> Response {
    host_release_control(state, id, headers, HostReleaseControl::Receipt(request)).await
}

async fn observe_host_release(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<
        refact_buddy::buddy::improvement::installation::release::HostRunningObservation,
    >,
) -> Response {
    host_release_control(state, id, headers, HostReleaseControl::Observe(request)).await
}

#[cfg(target_os = "linux")]
fn host_release_user_binding(
    store: &refact_buddy::buddy::operator_store::OperatorStore,
    native: &refact_buddy::buddy::improvement::installation::NativeRequest,
    user: &str,
) -> Result<(), refact_buddy::buddy::operator_store::OperatorStoreError> {
    use refact_buddy::buddy::operator_store::OperatorStoreError;
    use refact_buddy::buddy::resource_execution::{ExactActionGrant, ResourceDocument};
    let preparation = store
        .get_document::<serde_json::Value>("prepared_action", &native.prepared_hash)?
        .ok_or(OperatorStoreError::Conflict("native preparation missing"))?;
    let grant = store
        .get_document::<ResourceDocument<ExactActionGrant>>("action_grant", &native.grant_id)?
        .ok_or(OperatorStoreError::Conflict("native grant missing"))?
        .value
        .payload;
    if preparation.value["daemon_prepared_by"].as_str() != Some(user)
        || preparation.value["daemon_preparation_version"] != 1
        || grant.requester.source_id != user
        || grant.spec_hash != native.prepared_hash
        || !refact_buddy::buddy::improvement::installation::daemon_grant(&grant, &native.grant_id)
    {
        return Err(OperatorStoreError::Conflict(
            "same native user preparation and grant required",
        ));
    }
    Ok(())
}

async fn host_release_control(
    state: Arc<DaemonState>,
    id: String,
    headers: HeaderMap,
    control: HostReleaseControl,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (id, control);
        StatusCode::NOT_IMPLEMENTED.into_response()
    }
    #[cfg(target_os = "linux")]
    {
        let result = async {
            use refact_buddy::buddy::improvement::installation::{NativeRequest, release};
            use refact_buddy::buddy::operator_store::OperatorStoreError;
            use refact_buddy::buddy::resource_execution::*;
            let _execution = execution_gate().lock().await;
            let update = state.update_state.lock().await;
            if state.is_shutting_down() || update_phase_active(&update.phase) {
                return Err("daemon update/shutdown active".into());
            }
            let _drained = state.supervisor.installation_drained().await?;
            let registry = state.projects.read().await;
            let entry = registry.get(&id).ok_or("registered project unavailable")?;
            let project = refact_buddy_core::operator_types::ProjectIdentity {
                project_id: entry.id.clone(), canonical_root: entry.root.to_string_lossy().into_owned(),
            };
            let worker = native_controller_worker(&state, "daemon-native-host-release");
            let user = state.config.auth.username.clone().ok_or("user unavailable")?;
            let runtime = refact_buddy::buddy::outcome_runtime::OutcomeRuntime::open(&entry.root, project, worker)
                .map_err(|e| e.to_string())?;
            let result = match control {
                HostReleaseControl::Dispatch(native) => execute_host_release(&runtime, native, user).await,
                HostReleaseControl::Artifact(native) => runtime.with_store(move |store| {
                    use base64::Engine;
                    host_release_user_binding(store, &native, &user)?;
                    let retained = store.get_document::<release::ReleaseRecord>(release::NAMESPACE, &native.prepared_hash)?
                        .ok_or(OperatorStoreError::Conflict("release not dispatched"))?.value;
                    if retained.request.grant_id != native.grant_id || retained.receipt.is_some() {
                        return Err(OperatorStoreError::Conflict("release already consumed or foreign grant"));
                    }
                    let (request, bytes) = release::prepare_request(store, &native)?;
                    if request != retained.request {
                        return Err(OperatorStoreError::Conflict("dispatched release changed"));
                    }
                    Ok(json!({"request": request, "artifact_base64": base64::prelude::BASE64_STANDARD.encode(bytes)}))
                }).await.map_err(|e| e.to_string()),
                HostReleaseControl::Receipt(receipt) => runtime.with_store(move |store| {
                    let native = NativeRequest { prepared_hash: receipt.prepared_hash.clone(), grant_id: receipt.grant_id.clone() };
                    host_release_user_binding(store, &native, &user)?;
                    Ok(json!(release::record_receipt(store, receipt)?))
                }).await.map_err(|e| e.to_string()),
                HostReleaseControl::Observe(observation) => runtime.with_store(move |store| {
                    let native = NativeRequest { prepared_hash: observation.prepared_hash.clone(), grant_id: observation.grant_id.clone() };
                    host_release_user_binding(store, &native, &user)?;
                    Ok(json!(release::record_running(store, observation)?))
                }).await.map_err(|e| e.to_string()),
            };
            runtime.shutdown().await;
            result
        }.await;
        native_control_response(result)
    }
}

#[cfg(target_os = "linux")]
async fn execute_host_release(
    runtime: &refact_buddy::buddy::outcome_runtime::OutcomeRuntime,
    native: refact_buddy::buddy::improvement::installation::NativeRequest,
    user: String,
) -> Result<serde_json::Value, String> {
    use refact_buddy::buddy::action_execution::*;
    use refact_buddy::buddy::improvement::installation::release;
    use refact_buddy::buddy::resource_execution::*;
    let binding = native.clone();
    runtime
        .with_store(move |store| host_release_user_binding(store, &binding, &user))
        .await
        .map_err(|e| e.to_string())?;
    let prepared = load_prepared(runtime, native.prepared_hash.clone()).await?;
    validate_prepared_draft(runtime, &prepared).await?;
    let grant = load_grant(runtime, native.grant_id.clone())
        .await
        .map_err(|e| e.to_string())?
        .ok_or("grant unavailable")?;
    if !grant.authorize(&prepared.spec, &grant.requester, grant.decision.as_ref()) {
        return Err("explicit exact daemon user grant unavailable".into());
    }
    let key = native.prepared_hash.clone();
    runtime
        .with_store(move |store| {
            refact_buddy::buddy::desk_actions::validate_resource_origin(store, &key)
        })
        .await
        .map_err(|e| e.to_string())?;
    let action = ActionRequest {
        execution_id: format!("native-host-release:{}", native.prepared_hash),
        idempotency_key: format!("native-host-release:{}", native.prepared_hash),
        spec: prepared.spec.clone(),
        bound_parameter_ref: prepared.bound_parameter_ref,
        requester: grant.requester.clone(),
        decision: grant.decision.clone(),
        worker: runtime.worker(),
    };
    let mut catalog = ResourceCatalog::default();
    catalog
        .register(
            release::ACTION.into(),
            Arc::new(release::ReleaseAdapter {
                runtime: runtime.clone(),
                native: native.clone(),
                spec: action.spec.clone(),
            }),
        )
        .map_err(|e| format!("{e:?}"))?;
    let outcome = catalog
        .service(runtime.clone(), Arc::new(grant))
        .map_err(|_| "native catalog unavailable")?
        .execute_async(&action)
        .await;
    let record = runtime
        .with_store(move |store| {
            store.get_document::<release::ReleaseRecord>(release::NAMESPACE, &native.prepared_hash)
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({"action_result": outcome, "native_observation": record.map(|r| r.value)}))
}

pub(super) fn update_phase_active(phase: &UpdatePhase) -> bool {
    matches!(
        phase,
        UpdatePhase::Checking | UpdatePhase::Downloading | UpdatePhase::Restarting
    )
}

async fn set_update_phase(
    state: &DaemonState,
    phase: UpdatePhase,
    detail: Option<String>,
    target_version: Option<String>,
) {
    let mut update_state = state.update_state.lock().await;
    update_state.phase = phase;
    update_state.detail = detail;
    if target_version.is_some() {
        update_state.target_version = target_version;
    }
    state.event_bus.changed();
}

pub(super) async fn bus_update(state: &DaemonState) -> DaemonUpdateState {
    let mut update = state.update_state.lock().await.clone();
    update.detail = match update.phase {
        UpdatePhase::Failed => Some("update failed".into()),
        UpdatePhase::Restarting => Some("restart in progress".into()),
        _ => None,
    };
    update.target_version = update.target_version.filter(|version| {
        version.len() <= 128
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
    });
    update
}

pub(super) async fn bus_projects(state: &DaemonState) -> Vec<crate::daemon::projects::ProjectView> {
    let mut entries = state.projects.read().await.list();
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    entries
        .into_iter()
        .map(|entry| crate::daemon::projects::ProjectView {
            workspace_busy: state.supervisor.workspace_busy(&entry.id),
            entry,
        })
        .collect()
}

async fn doctor(
    State((state, port)): State<(Arc<DaemonState>, u16)>,
    axum::Extension(identity): axum::Extension<RequestIdentity>,
) -> Json<super::doctor::DoctorResponse> {
    let mut report = super::doctor::doctor_report(state.clone(), port).await;
    if identity.mode == MultiUserMode::On {
        report
            .findings
            .retain(|finding| finding.id != "lan_without_auth");
        for finding in &mut report.findings {
            if finding
                .detail
                .as_deref()
                .is_some_and(|line| super::multiuser::sensitive_log_line(&state, line))
            {
                finding.detail = None;
            }
            if super::multiuser::sensitive_log_line(&state, &finding.message) {
                finding.message = "[redacted]".into();
            }
        }
    }
    Json(report)
}

async fn logs(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::Extension(identity): axum::Extension<RequestIdentity>,
    Query(query): Query<LogsQuery>,
) -> Response {
    let path = match log_path(&state, query.project_id.as_deref()).await {
        Ok(path) => path,
        Err(response) => return response,
    };
    match tail_file(&path, query.tail.clamp(1, 10_000)).await {
        Ok(text) => {
            let text = if identity.mode == MultiUserMode::On {
                text.split_inclusive('\n')
                    .map(|line| {
                        if super::multiuser::sensitive_log_line(&state, line) {
                            "[redacted]\n"
                        } else {
                            line
                        }
                    })
                    .collect::<String>()
            } else {
                text
            };
            ([("content-type", "text/plain; charset=utf-8")], text).into_response()
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response(),
    }
}

#[derive(Debug, Serialize)]
pub(super) struct SettingsResponse {
    bind: String,
    lan_enabled: bool,
    mdns_enabled: bool,
    auth_enabled: bool,
    username: Option<String>,
    has_username: bool,
    has_password: bool,
    hostname_local: String,
    urls: crate::daemon::state::DaemonUrls,
}

#[derive(Debug, Deserialize)]
struct UpdateSettingsRequest {
    lan_enabled: bool,
    mdns_enabled: bool,
    auth_enabled: bool,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

fn bind_is_loopback(bind: &str) -> bool {
    bind.parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

pub(super) fn bus_settings(state: &DaemonState, port: u16) -> SettingsResponse {
    let config = state.effective_config();
    let info = state.daemon_info(port, "127.0.0.1".into());
    let lan_enabled = !bind_is_loopback(&config.bind);
    let mdns_enabled = config.mdns.enabled.unwrap_or(lan_enabled);
    SettingsResponse {
        bind: config.bind,
        lan_enabled,
        mdns_enabled,
        auth_enabled: state.config.auth.enabled,
        username: None,
        has_username: state
            .config
            .auth
            .username
            .as_deref()
            .is_some_and(|name| !name.is_empty()),
        has_password: state
            .config
            .auth
            .password
            .as_deref()
            .map(|value| !value.is_empty())
            .unwrap_or(false),
        hostname_local: info.hostname_local,
        urls: info.urls,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateHost {
    host: IpAddr,
}

async fn local_network_change(
    req: hyper::Request<hyper::Body>,
    next: middleware::Next<hyper::Body>,
) -> Response {
    if !refact_server::http::https::direct_host(&req) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"Network settings require a direct local connection"})),
        )
            .into_response();
    }
    next.run(req).await
}

async fn update_host(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::Extension(identity): axum::Extension<RequestIdentity>,
    Json(request): Json<UpdateHost>,
) -> Response {
    let _guard = match state.network.get() {
        Some(live) => Some(live.lock().await),
        None => None,
    };
    let mut config = state.effective_config();
    let old_bind = config.bind.clone();
    if request.host != std::net::Ipv4Addr::LOCALHOST && !config.https.enabled {
        return settings_error("Enable HTTPS before changing the listener address.");
    }
    if let Err(error) = config.https.validate_bind(request.host) {
        return settings_error(&error);
    }
    config.bind = request.host.to_string();
    if !request.host.is_loopback()
        && identity.mode != MultiUserMode::On
        && !crate::daemon::auth::daemon_lan_auth_ok(&config)
    {
        return settings_error("Enabling LAN access requires daemon authentication with a username and password or an explicit token.");
    }
    if let Err(error) = crate::daemon::auth::validate_hooks_auth_policy(&config, request.host) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response();
    }
    if config.bind == old_bind {
        return Json(json!({"restarting": false})).into_response();
    }
    if let Err(error) = TcpListener::bind(SocketAddr::new(request.host, 0)) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("cannot bind daemon to {}: {error}", request.host),
            })),
        )
            .into_response();
    }
    save_settings_and_relaunch(&state, &config).await
}

async fn update_settings(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::Extension(identity): axum::Extension<RequestIdentity>,
    Json(request): Json<UpdateSettingsRequest>,
) -> Response {
    let _guard = match state.network.get() {
        Some(live) => Some(live.lock().await),
        None => None,
    };
    let current = state.effective_config();
    if let Some(live) = state.network.get() {
        let settings = live.settings();
        if request.lan_enabled == settings.ip.is_loopback() || request.mdns_enabled != settings.mdns
        {
            return (StatusCode::CONFLICT,Json(json!({"error":"Network settings changed. Refresh before editing credentials."}))).into_response();
        }
    }
    let mut config = match settings_config(current.clone(), request, identity.mode) {
        Ok(config) => config,
        Err(error) => return settings_error(error),
    };
    if state.network.get().is_some() {
        config.bind = current.bind;
    }
    if let Err(error) = crate::daemon::auth::validate_hooks_auth_policy(
        &config,
        config.bind.parse().expect("validated bind"),
    ) {
        return settings_error(&error);
    }
    save_settings_and_relaunch(&state, &config).await
}

async fn save_settings_and_relaunch(state: &DaemonState, config: &DaemonConfig) -> Response {
    let update = state.update_state.lock().await;
    if state.is_shutting_down() || update_phase_active(&update.phase) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "daemon update/shutdown active"})),
        )
            .into_response();
    }
    if let Err(error) =
        crate::daemon::config::save_to_path(config, &crate::daemon::paths::daemon_config_path())
            .await
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response();
    }
    if let Err(error) = spawn_daemon_relaunch(state) {
        tracing::warn!("settings relaunch failed: {error}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": format!("settings saved, but daemon restart failed: {error}")
            })),
        )
            .into_response();
    }
    state.request_shutdown("settings_changed".to_string());
    Json(json!({"success": true, "restarting": true})).into_response()
}

fn settings_config(
    mut config: DaemonConfig,
    request: UpdateSettingsRequest,
    mode: MultiUserMode,
) -> Result<DaemonConfig, &'static str> {
    config.bind = if request.lan_enabled {
        "0.0.0.0".to_string()
    } else {
        "127.0.0.1".to_string()
    };
    config.mdns.enabled = Some(request.mdns_enabled);
    config.auth.enabled = request.auth_enabled;
    if let Some(username) = request.username {
        let username = username.trim();
        config.auth.username = (!username.is_empty()).then(|| username.to_owned());
    }
    if let Some(password) = request.password.filter(|value| !value.is_empty()) {
        config.auth.password = Some(password);
    }
    if request.lan_enabled && mode == MultiUserMode::Off && !config.paired_lan {
        if !config.auth.enabled {
            return Err("Enabling LAN access requires authentication to be enabled.");
        }
        let has_username = config
            .auth
            .username
            .as_deref()
            .map(|value| !value.is_empty())
            .unwrap_or(false);
        let has_password = config
            .auth
            .password
            .as_deref()
            .map(|value| !value.is_empty())
            .unwrap_or(false);
        if !has_username || !has_password {
            return Err("Enabling LAN access requires a username and password.");
        }
    }
    if config.auth.enabled
        && config
            .auth
            .token
            .as_deref()
            .map(|value| value.trim().is_empty())
            .unwrap_or(true)
    {
        config.auth.token = Some(crate::daemon::auth::generate_token());
    }
    Ok(config)
}

fn settings_error(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response()
}

#[cfg(test)]
fn spawn_daemon_relaunch(_state: &DaemonState) -> Result<(), String> {
    Ok(())
}

#[cfg(not(test))]
fn spawn_daemon_relaunch(state: &DaemonState) -> Result<(), String> {
    let mut command = daemon_relaunch_command(state.relaunch_executable()?);
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("spawn failed: {error}"))
}

#[cfg(not(test))]
fn daemon_relaunch_command(executable: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(executable);
    command
        .arg("daemon")
        .env("REFACT_DAEMON_RELAUNCH", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

fn native_user_auth_configured(auth: &crate::daemon::config::AuthConfig) -> bool {
    auth.enabled
        && auth.username.as_ref().is_some_and(|s| !s.is_empty())
        && auth.password.as_ref().is_some_and(|s| !s.is_empty())
}

/// User credentials are deliberately distinct from daemon/worker/hook bearer tokens.
pub(super) fn buddy_user_authorized(state: &DaemonState, headers: &HeaderMap) -> bool {
    use base64::Engine;
    if !native_user_auth_configured(&state.config.auth)
        || headers.get_all("authorization").iter().count() != 1
    {
        return false;
    }
    let (Some(user), Some(password)) = (
        state.config.auth.username.as_deref(),
        state.config.auth.password.as_deref(),
    ) else {
        return false;
    };
    let Some(encoded) = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Basic "))
    else {
        return false;
    };
    let Ok(decoded) = base64::prelude::BASE64_STANDARD.decode(encoded) else {
        return false;
    };
    let Ok(decoded) = String::from_utf8(decoded) else {
        return false;
    };
    let Some((actual_user, actual_pass)) = decoded.split_once(':') else {
        return false;
    };
    crate::daemon::auth::token_matches(actual_user, user)
        && crate::daemon::auth::token_matches(actual_pass, password)
}

async fn buddy_wake_get(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.buddy_wake_grant(&id).await {
        Ok(grant) => Json(json!({"grant": grant, "authority": "worker_start_only", "goal_authority": false, "tool_consent": false})).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn buddy_wake_issue(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<crate::daemon::buddy_wake::WakeGrantRequest>,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if state.is_shutting_down() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match state
        .issue_buddy_wake_grant(&id, request, state.config.auth.username.clone().unwrap())
        .await
    {
        Ok(grant) => Json(json!({"grant": grant})).into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response(),
    }
}

async fn buddy_wake_revoke(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    if !buddy_user_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.revoke_buddy_wake_grant(&id).await {
        Ok(()) => Json(json!({"revoked": true, "running_worker_stopped": false})).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": error})),
        )
            .into_response(),
    }
}

async fn verify_board_owner_recovery_operator(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    headers: HeaderMap,
    Json(check): Json<crate::daemon::proxy::RecoveryOperatorCheck>,
) -> Response {
    let auth = state
        .auth_token
        .as_deref()
        .zip(crate::daemon::auth::bearer_token_from_headers(&headers))
        .is_some_and(|(expected, actual)| {
            !expected.is_empty() && crate::daemon::auth::token_matches(actual, expected)
        });
    let project = check.project.clone();
    if auth && crate::daemon::proxy::consume_recovery_operator_request(&state, check) {
        if let Some(entry) = state.projects.read().await.get(&project).cloned() {
            return Json(entry.root).into_response();
        }
    }
    StatusCode::FORBIDDEN.into_response()
}

fn buddy_transport_authorized(state: &DaemonState, headers: &HeaderMap) -> bool {
    let expected = state
        .auth_token
        .as_deref()
        .or_else(|| state.config.hooks.token.as_deref())
        .filter(|v| !v.is_empty());
    expected
        .zip(crate::daemon::auth::bearer_token_from_headers(headers))
        .is_some_and(|(expected, actual)| crate::daemon::auth::token_matches(actual, expected))
}

async fn buddy_worker_projection(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    headers: HeaderMap,
    Json(report): Json<crate::daemon::buddy_reconciliation::WorkerProjection>,
) -> Response {
    if !buddy_transport_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.accept_buddy_projection(report).await {
        Ok(changed) => {
            Json(json!({"accepted": true, "changed": changed, "wake_authorized": false}))
                .into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response(),
    }
}

async fn buddy_project_projection(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    if !buddy_transport_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match state.buddy_projection(&id).await {
        Ok(Some(observation)) => Json(json!({"observation": observation, "daemon_wake_supported": true, "coverage": "Observed references only; offline gaps are unknown, not completion. Worker must verify live mandate; no grant, goal, tool consent or question replay."})).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": error}))).into_response(),
    }
}

async fn worker_ready(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    Json(ready): Json<refact_lsp::daemon_link::WorkerReadyReport>,
) -> Response {
    if state.is_shutting_down() {
        return StatusCode::GONE.into_response();
    }
    if state
        .supervisor
        .mark_lsp_bound(&ready.project_id, ready.pid, &ready.instance_token)
        .await
    {
        return StatusCode::NO_CONTENT.into_response();
    }
    StatusCode::CONFLICT.into_response()
}

async fn worker_status(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    Json(report): Json<refact_lsp::daemon_link::WorkerStatusReport>,
) -> Response {
    match state.store_validated_worker_status(report).await {
        Ok(event_emitted) => {
            Json(json!({"success": true, "event_emitted": event_emitted})).into_response()
        }
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"success": false, "error": error})),
        )
            .into_response(),
    }
}

async fn log_path(state: &Arc<DaemonState>, project_id: Option<&str>) -> Result<PathBuf, Response> {
    let Some(project_id) = project_id.filter(|value| !value.is_empty()) else {
        return Ok(state.daemon_dir.join("logs").join("daemon.log"));
    };
    let registry = state.projects.read().await;
    registry
        .project_log_path(&state.daemon_dir, project_id)
        .ok_or_else(|| (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response())
}

async fn tail_file(path: &std::path::Path, tail: usize) -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(format!("failed to open {}: {error}", path.display())),
    };
    let len = file
        .metadata()
        .await
        .map_err(|error| format!("failed to stat {}: {error}", path.display()))?
        .len();
    let start = len.saturating_sub(1024 * 1024);
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|error| format!("failed to seek {}: {error}", path.display()))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .await
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    let text = String::from_utf8_lossy(&buf);
    let lines = text.lines().collect::<Vec<_>>();
    let start = lines.len().saturating_sub(tail);
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(crate::daemon::auth::redact_daemon_query_token(&out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::events::EventBus;
    use crate::daemon::projects::ProjectRegistry;

    #[tokio::test]
    async fn a_request_stays_in_flight_until_its_response_body_is_done() {
        use tower::ServiceExt;

        let requests = Arc::new(RequestsInFlight::default());
        let (frames, mut receiver) = tokio::sync::mpsc::channel::<&'static str>(1);
        let receiver = Arc::new(std::sync::Mutex::new(Some(async_stream::stream! {
            while let Some(frame) = receiver.recv().await {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from(frame));
            }
        })));
        let router = Router::new()
            .route(
                "/stream",
                get(move || {
                    let stream = receiver.lock().unwrap().take().unwrap();
                    async move { axum::body::StreamBody::new(stream) }
                }),
            )
            .route("/plain", get(|| async { "done" }))
            .layer(middleware::from_fn({
                let requests = requests.clone();
                move |req, next| count_in_flight(requests.clone(), req, next)
            }));
        let request = |uri: &str| {
            axum::http::Request::builder()
                .uri(uri)
                .body(hyper::Body::empty())
                .unwrap()
        };

        let response = router.clone().oneshot(request("/stream")).await.unwrap();
        assert_eq!(requests.count(), 1);
        let idle = requests.idle();
        tokio::pin!(idle);
        assert!(futures::poll!(idle.as_mut()).is_pending());
        frames.send("frame").await.unwrap();
        drop(frames);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        assert_eq!(body, "frame");
        assert_eq!(requests.count(), 0);
        idle.await;

        let response = router.clone().oneshot(request("/plain")).await.unwrap();
        assert_eq!(requests.count(), 1);
        drop(response);
        assert_eq!(requests.count(), 0);
    }

    #[tokio::test]
    async fn rest_project_logs_are_root_only_and_follow_the_registered_owner() {
        use axum::extract::ConnectInfo;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("root-auth-fixture".into()),
            dir.path().to_path_buf(),
            0,
        );
        let router = make_router(state.clone(), 0);
        let request = |id: Option<&str>, root_auth: bool, cookie: Option<&str>| {
            let uri = id.map_or_else(
                || "/daemon/v1/logs".to_string(),
                |id| format!("/daemon/v1/logs?project_id={id}"),
            );
            let mut request = axum::http::Request::builder().uri(uri);
            if root_auth {
                request = request.header("authorization", "Bearer root-auth-fixture");
            }
            if let Some(cookie) = cookie {
                request = request.header("cookie", cookie);
            }
            let mut request = request.body(axum::body::Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 12], 40000))));
            router.clone().oneshot(request)
        };
        let root = dir.path().join("first").join("duplicate");
        let other_root = dir.path().join("second").join("duplicate");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other_root).unwrap();
        let original = state
            .projects
            .write()
            .await
            .open(root.clone())
            .await
            .unwrap();
        let old = super::super::paths::project_worker_log_path(dir.path(), &original.id, &root);
        let directory = dir.path().join("logs");
        let legacy = directory.join("worker-duplicate.log");
        let rotated = directory.join("worker-duplicate.log.1");
        std::fs::create_dir(&directory).unwrap();
        let old_text = "first project\nGET /x?daemon_token=never-returned&chat=1\n";
        let retained = [
            (&old, old_text),
            (&legacy, "old active\n"),
            (&rotated, "old rotation\n"),
        ];
        for (path, text) in retained {
            std::fs::write(path, text).unwrap();
        }
        std::fs::write(directory.join("daemon.log"), "daemon\n").unwrap();
        let project_cookie = format!(
            "{}={}",
            crate::daemon::auth::DAEMON_AUTH_COOKIE,
            crate::daemon::auth::project_cookie_value(&original.id, "root-auth-fixture")
        );
        for cookie in [None, Some(project_cookie.as_str())] {
            let response = request(Some(&original.id), false, cookie).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let response = request(None, true, None).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            &hyper::body::to_bytes(response.into_body()).await.unwrap()[..],
            b"daemon\n"
        );

        assert!(state
            .projects
            .write()
            .await
            .forget(&original.id)
            .await
            .unwrap());
        let response = request(Some(&original.id), true, None).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let replacement = state.projects.write().await.open(other_root).await.unwrap();
        assert_eq!(replacement.slug, original.slug);
        let response = request(Some(&replacement.id), true, None).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(hyper::body::to_bytes(response.into_body())
            .await
            .unwrap()
            .is_empty());

        let replacement_path = super::super::paths::project_worker_log_path(
            dir.path(),
            &replacement.id,
            &replacement.root,
        );
        std::fs::write(&replacement_path, "replacement only\n").unwrap();
        let response = request(Some(&replacement.id), true, None).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            &hyper::body::to_bytes(response.into_body()).await.unwrap()[..],
            b"replacement only\n"
        );

        let reopened = state.projects.write().await.open(root).await.unwrap();
        assert_eq!(reopened.id, original.id);
        assert_ne!(reopened.slug, original.slug);
        let response = request(Some(&reopened.id), true, None).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            &hyper::body::to_bytes(response.into_body()).await.unwrap()[..],
            b"first project\nGET /x?daemon_token=<redacted>&chat=1\n"
        );
        for (path, text) in retained {
            assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        }
    }

    #[tokio::test]
    async fn daemon_settings_partial_save_preserves_redacted_basic_auth() {
        use crate::daemon::auth::{remote_authorized, DaemonAuthPolicy};

        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.username = Some("fixture-user".into());
        config.auth.password = Some("fixture-password".into());
        config.auth.token = Some("fixture-token".into());
        let initial = json!({"lan_enabled": true, "mdns_enabled": true, "auth_enabled": true});
        let mut null_username = initial.clone();
        null_username["username"] = serde_json::Value::Null;
        for patch in [initial.clone(), null_username] {
            let updated = settings_config(
                config.clone(),
                serde_json::from_value(patch).unwrap(),
                MultiUserMode::Off,
            )
            .unwrap();
            let auth = DaemonAuthPolicy {
                username: updated.auth.username,
                password: updated.auth.password,
                ..DaemonAuthPolicy::default()
            };
            let request = axum::http::Request::builder()
                .header(
                    axum::http::header::AUTHORIZATION,
                    "Basic Zml4dHVyZS11c2VyOmZpeHR1cmUtcGFzc3dvcmQ=",
                )
                .body(())
                .unwrap();
            assert!(remote_authorized(&request, &auth));
        }
        let mut clear = initial;
        clear["username"] = json!(" ");
        assert_eq!(
            settings_config(
                config.clone(),
                serde_json::from_value(clear.clone()).unwrap(),
                MultiUserMode::Off,
            )
            .err(),
            Some("Enabling LAN access requires a username and password.")
        );
        clear["lan_enabled"] = json!(false);
        let cleared = settings_config(
            config.clone(),
            serde_json::from_value(clear).unwrap(),
            MultiUserMode::Off,
        )
        .unwrap();
        assert!(cleared.auth.username.is_none());

        let dir = tempfile::tempdir().unwrap();
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            None,
            dir.path().to_path_buf(),
            0,
        );
        let settings = serde_json::to_value(bus_settings(&state, 8488)).unwrap();
        assert_eq!(settings["has_username"], true);
        assert!(settings["username"].is_null());
        let wire = settings.to_string();
        assert!(
            !wire.contains("fixture-user")
                && !wire.contains("fixture-password")
                && !wire.contains("fixture-token")
        );
    }

    async fn native_router_fixture() -> (
        tempfile::TempDir,
        Arc<DaemonState>,
        refact_buddy_core::operator_types::ProjectIdentity,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.username = Some("native-user".into());
        config.auth.password = Some("native-password".into());
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("worker-token".into()),
            dir.path().join("daemon"),
            0,
        );
        state.load_projects(dir.path().join("projects.json")).await;
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let entry = state.projects.write().await.open(root).await.unwrap();
        let project = refact_buddy_core::operator_types::ProjectIdentity {
            project_id: entry.id,
            canonical_root: entry.root.to_string_lossy().into_owned(),
        };
        (dir, state, project)
    }

    async fn native_post(
        router: Router,
        uri: &str,
        authorization: &str,
        body: serde_json::Value,
    ) -> Response {
        use tower::ServiceExt;
        let mut request = hyper::Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .header("authorization", authorization)
            .body(hyper::Body::from(body.to_string()))
            .unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))));
        router.oneshot(request).await.unwrap()
    }

    fn native_basic() -> String {
        use base64::Engine;
        format!(
            "Basic {}",
            base64::prelude::BASE64_STANDARD.encode("native-user:native-password")
        )
    }

    #[tokio::test]
    async fn policy_router_preview_no_documents_and_exact_raise_replay() {
        use refact_buddy::buddy::operator_store::OperatorStore;
        let (_dir, state, project) = native_router_fixture().await;
        let root = std::path::Path::new(&project.canonical_root);
        drop(OperatorStore::open(root, &project).unwrap());
        let before = OperatorStore::read_document_policy_snapshot(root, &project).unwrap();
        let router = make_router(state.clone(), 0);
        let preview_uri = format!(
            "/daemon/v1/projects/{}/operator/policy/preview",
            project.project_id
        );
        let confirm_uri = format!(
            "/daemon/v1/projects/{}/operator/policy/confirm",
            project.project_id
        );
        let proposal = json!({"project_id": project.project_id, "policy": {"max_rows_per_namespace": 8, "replace_editorial_aggregate": false}});
        assert_eq!(
            native_post(
                router.clone(),
                &preview_uri,
                "Bearer worker-token",
                proposal.clone()
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        let (status, preview) = response_json(
            native_post(router.clone(), &preview_uri, &native_basic(), proposal).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(
            OperatorStore::read_document_policy_snapshot(root, &project).unwrap(),
            before
        );
        assert_eq!(
            preview["consent"]["worker"]["worker_id"],
            "daemon-native-policy-controller"
        );
        let request = json!({"consent": preview["consent"], "expected_digest": preview["digest"], "idempotency_key": "native-policy", "confirm": true});
        assert_eq!(
            native_post(
                router.clone(),
                &confirm_uri,
                "Bearer worker-token",
                request.clone()
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        let (status, receipt) = response_json(
            native_post(
                router.clone(),
                &confirm_uri,
                &native_basic(),
                request.clone(),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let (status, replay) = response_json(
            native_post(
                router.clone(),
                &confirm_uri,
                &native_basic(),
                request.clone(),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(receipt, replay);
        let mut changed = request;
        changed["consent"]["worker"]["epoch"] = json!(state.started_at_ms + 1);
        assert_eq!(
            native_post(router, &confirm_uri, &native_basic(), changed)
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert!(!state.is_shutting_down());
        assert_eq!(state.supervisor.worker_count().await, 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn host_release_router_native_prepare_grant_bind_same_worker() {
        use refact_buddy::buddy::{
            operator_store::OperatorStore, improvement::installation::release::*,
        };
        use refact_buddy_core::operator_types::*;
        let (_dir, state, project) = native_router_fixture().await;
        let draft = ReleaseDraft {
            recovery_ref: None,
            project: project.clone(),
            candidate_id: "unproven-fixture".into(),
            candidate_digest: "b".repeat(64),
            proof_id: "missing-proof".into(),
            artifact_digest: "c".repeat(64),
            host_session_id: "native-host".into(),
            target: HostTarget::Vscode,
            operation: HostOperation::Install,
            expected_installed_manifest_digest: "d".repeat(64),
            expected_running_manifest_digest: "e".repeat(64),
        };
        let version = refact_buddy::buddy::improvement_evaluation::digest(&draft).unwrap();
        let spec = ActionSpec {
            schema_version: 1,
            action_id: "fixture-release".into(),
            kind: ACTION.into(),
            adapter: ADAPTER.into(),
            project: project.clone(),
            resource: ResourceRef {
                resource_kind: ADAPTER.into(),
                resource_id: "vscode".into(),
                version: version.clone(),
            },
            expected_version: version,
            parameter_ref: Some("fixture-release-draft".into()),
            availability: ActionAvailability::Available,
            confirmation: ConfirmationClass::UserConfirmationRequired,
            authority_class: AuthorityClass::Mutating,
            capabilities: ActionCapabilities {
                can_preview: true,
                can_execute: false,
                can_verify: false,
                can_recover: false,
                can_cancel: false,
            },
        };
        {
            let mut store =
                OperatorStore::open(std::path::Path::new(&project.canonical_root), &project)
                    .unwrap();
            store
                .put_document(
                    "resource_draft",
                    "fixture-release-draft",
                    &json!({"schema_version":1,"project":project,"payload":draft}),
                    None,
                )
                .unwrap();
        }
        let router = make_router(state.clone(), 0);
        let base = format!("/daemon/v1/projects/{}/host-release", project.project_id);
        assert_eq!(
            native_post(
                router.clone(),
                &format!("{base}/prepare"),
                "Bearer worker-token",
                json!({"spec":spec})
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        let (status, prepared) = response_json(
            native_post(
                router.clone(),
                &format!("{base}/prepare"),
                &native_basic(),
                json!({"spec":spec}),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{prepared}");
        assert_eq!(
            prepared["prepared"]["spec"]["capabilities"]["can_execute"],
            true
        );
        let hash = prepared["prepared"]["spec_hash"].as_str().unwrap();
        let (status, grant) = response_json(
            native_post(
                router.clone(),
                &format!("{base}/grant"),
                &native_basic(),
                json!({"prepared_hash":hash,"expires_in_seconds":60}),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{grant}");
        assert_eq!(
            grant["grant"]["decision"]["worker"],
            json!(native_controller_worker(
                &state,
                "daemon-native-host-release"
            ))
        );
        assert_eq!(grant["grant"]["requester"]["source_id"], "native-user");
        let native = json!({"prepared_hash":hash,"grant_id":grant["grant_id"]});
        assert_eq!(
            native_post(
                router.clone(),
                &format!("{base}/artifact"),
                &native_basic(),
                native.clone()
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        // Preparation/consent is not compiler proof: the real ActionService must
        // fail closed on this deliberately unproven candidate, without a release.
        let response = native_post(
            router.clone(),
            &format!("{base}/dispatch"),
            &native_basic(),
            native.clone(),
        )
        .await;
        assert!(response.status() == StatusCode::OK || response.status() == StatusCode::CONFLICT);
        assert_eq!(
            native_post(router, &format!("{base}/artifact"), &native_basic(), native)
                .await
                .status(),
            StatusCode::CONFLICT
        );
        let store =
            OperatorStore::open(std::path::Path::new(&project.canonical_root), &project).unwrap();
        assert!(store
            .get_document::<ReleaseRecord>(NAMESPACE, hash)
            .unwrap()
            .is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn host_release_router_dispatch_fence_immutable_receipt_exact_reconcile() {
        use refact_buddy::buddy::{
            operator_store::OperatorStore, improvement::installation::release::*,
        };
        let (_dir, state, project) = native_router_fixture().await;
        let root = std::path::Path::new(&project.canonical_root);
        let hash = "a".repeat(64);
        let request = HostReleaseRequest {
            schema_version: 1,
            prepared_hash: hash.clone(),
            grant_id: "fixture-grant".into(),
            project_id: project.project_id.clone(),
            host_session_id: "old-host".into(),
            target: HostTarget::Vscode,
            operation: HostOperation::Install,
            candidate_id: "candidate".into(),
            candidate_digest: "b".repeat(64),
            proof_id: "proof".into(),
            artifact_digest: "c".repeat(64),
            manifest_digest: "d".repeat(64),
            package_version: "1.2.3".into(),
            expected_installed_manifest_digest: "e".repeat(64),
            expected_running_manifest_digest: "e".repeat(64),
            files: std::collections::BTreeMap::new(),
        };
        {
            let mut store = OperatorStore::open(root, &project).unwrap();
            store
                .put_document(
                    "prepared_action",
                    &hash,
                    &json!({"schema_version":1,"project":project,"daemon_prepared_by":"native-user","daemon_preparation_version":1}),
                    None,
                )
                .unwrap();
        }
        {
            use refact_buddy_core::operator_types::*;
            let mut store = OperatorStore::open(root, &project).unwrap();
            let grant = refact_buddy::buddy::resource_execution::ExactActionGrant {
                native_rights: None,
                recovery_execution_id: None,
                spec_hash: hash.clone(),
                requester: NativeSourceIdentity {
                    source_kind: NativeSourceKind::External,
                    source_id: "native-user".into(),
                    source_version: "daemon-basic-user-v1".into(),
                },
                decision: Some(DecisionReference {
                    project: project.clone(),
                    worker: native_controller_worker(&state, "daemon-native-host-release"),
                    native: NativeSourceIdentity {
                        source_kind: NativeSourceKind::External,
                        source_id: "fixture-grant".into(),
                        source_version: "daemon-installation-grant-v1".into(),
                    },
                }),
                expires_at: (chrono::Utc::now() + chrono::Duration::minutes(5)).to_rfc3339(),
                revoked: false,
            };
            store
                .put_document(
                    "action_grant",
                    "fixture-grant",
                    &json!({"schema_version":1,"project":project,"payload":grant}),
                    None,
                )
                .unwrap();
        }
        let router = make_router(state.clone(), 0);
        let base = format!("/daemon/v1/projects/{}/host-release", project.project_id);
        let native = json!({"prepared_hash":hash,"grant_id":"fixture-grant"});
        assert_eq!(
            native_post(
                router.clone(),
                &format!("{base}/artifact"),
                &native_basic(),
                native.clone()
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        let receipt = HostReleaseReceipt {
            schema_version: 1,
            prepared_hash: hash.clone(),
            grant_id: request.grant_id.clone(),
            host_session_id: request.host_session_id.clone(),
            artifact_digest: request.artifact_digest.clone(),
            status: ReceiptStatus::InstallerReturned,
            installed: Some(InstalledIdentity {
                manifest_digest: request.manifest_digest.clone(),
                version: request.package_version.clone(),
            }),
            running: None,
        };
        let observation = HostRunningObservation {
            schema_version: 1,
            prepared_hash: hash.clone(),
            grant_id: request.grant_id.clone(),
            host_session_id: request.host_session_id.clone(),
            artifact_digest: request.artifact_digest.clone(),
            installed: InstalledIdentity {
                manifest_digest: request.manifest_digest.clone(),
                version: request.package_version.clone(),
            },
            running: RunningIdentity {
                manifest_digest: request.manifest_digest.clone(),
                version: request.package_version.clone(),
                host_session_id: "fresh-host".into(),
            },
        };
        for (endpoint, body) in [
            ("artifact", native.clone()),
            ("dispatch", native.clone()),
            (
                "grant",
                json!({"prepared_hash":hash,"expires_in_seconds":60}),
            ),
            ("receipt", json!(receipt)),
            ("observe", json!(observation)),
        ] {
            for auth in ["Bearer worker-token", "Basic Zm9yZWlnbjpwdw=="] {
                assert_eq!(
                    native_post(
                        router.clone(),
                        &format!("{base}/{endpoint}"),
                        auth,
                        body.clone()
                    )
                    .await
                    .status(),
                    StatusCode::UNAUTHORIZED,
                    "{endpoint}"
                );
            }
        }
        {
            let mut store = OperatorStore::open(root, &project).unwrap();
            store
                .reserve_native_documents("host_release", &hash, &[(NAMESPACE, hash.clone(), 3)])
                .unwrap();
            store
                .put_reserved_document(
                    "host_release",
                    &hash,
                    NAMESPACE,
                    &hash,
                    &ReleaseRecord {
                        schema_version: 1,
                        project: project.clone(),
                        request,
                        receipt: None,
                        installed_verified: false,
                        running_verified: false,
                        running_observation: None,
                    },
                    None,
                )
                .unwrap();
        }
        let (status, installed) = response_json(
            native_post(
                router.clone(),
                &format!("{base}/receipt"),
                &native_basic(),
                json!(receipt),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{installed}");
        assert_eq!(installed["installed_verified"], true);
        assert_eq!(installed["running_verified"], false);
        let mut changed = receipt.clone();
        changed.status = ReceiptStatus::Declined;
        assert_eq!(
            native_post(
                router.clone(),
                &format!("{base}/receipt"),
                &native_basic(),
                json!(changed)
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            native_post(
                router.clone(),
                &format!("{base}/artifact"),
                &native_basic(),
                native
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        let mut wrong = observation.clone();
        wrong.running.manifest_digest = "e".repeat(64);
        assert_eq!(
            native_post(
                router.clone(),
                &format!("{base}/observe"),
                &native_basic(),
                json!(wrong)
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        let (status, running) = response_json(
            native_post(
                router.clone(),
                &format!("{base}/observe"),
                &native_basic(),
                json!(observation),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{running}");
        assert_eq!(running["running_verified"], true);
        assert_eq!(running["receipt"], json!(receipt));
        assert!(!state.is_shutting_down());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn host_release_router_evaluated_packages_restart_and_known_good_recovery() {
        use refact_buddy::buddy::{
            improvement::installation::release::*, operator_store::OperatorStore,
        };
        use refact_buddy_core::operator_types::*;
        for target in [HostTarget::Vscode, HostTarget::Jetbrains] {
            let (_dir, state, project) = native_router_fixture().await;
            let root = std::path::Path::new(&project.canonical_root);
            let runtime = refact_buddy::buddy::outcome_runtime::OutcomeRuntime::open(
                root,
                project.clone(),
                native_controller_worker(&state, "daemon-native-host-release"),
            )
            .unwrap();
            let (mut good, good_bytes) =
                refact_buddy::buddy::improvement::installation::release::tests::evaluated_package(
                    &runtime,
                    target.clone(),
                    "1.0.0",
                )
                .await;
            let (mut next, next_bytes) =
                refact_buddy::buddy::improvement::installation::release::tests::evaluated_package(
                    &runtime,
                    target.clone(),
                    "2.0.0",
                )
                .await;
            // Obtain the physical owner manifest from real ZIP inspection, not bundle existence.
            let known_good = runtime
                .with_store(move |store| {
                    let candidate = refact_buddy::buddy::improvement::activation_gate(
                        store,
                        &good.candidate_id,
                        &good.candidate_digest,
                        &good.proof_id,
                    )?;
                    let manifest =
                        refact_buddy::buddy::improvement::installation::release::tests::package_manifest(
                            store, &candidate,
                        );
                    Ok((good, manifest))
                })
                .await
                .unwrap();
            good = known_good.0;
            next.expected_installed_manifest_digest = known_good.1.clone();
            next.expected_running_manifest_digest = known_good.1;
            runtime.shutdown().await;
            let base = format!("/daemon/v1/projects/{}/host-release", project.project_id);
            let mut original: Option<(String, Option<HostReleaseReceipt>)> = None;
            let mut install_count = 0;
            for (index, bytes) in [next_bytes, good_bytes].into_iter().enumerate() {
                let draft = if index == 0 {
                    next.clone()
                } else {
                    good.clone()
                };
                let version = refact_buddy::buddy::improvement_evaluation::digest(&draft).unwrap();
                let reference = format!("release-draft-{index}");
                let spec = ActionSpec {
                    schema_version: 1,
                    action_id: format!("release-{index}"),
                    kind: ACTION.into(),
                    adapter: ADAPTER.into(),
                    project: project.clone(),
                    resource: ResourceRef {
                        resource_kind: ADAPTER.into(),
                        resource_id: match target {
                            HostTarget::Vscode => "vscode",
                            HostTarget::Jetbrains => "jetbrains",
                        }
                        .into(),
                        version: version.clone(),
                    },
                    expected_version: version,
                    parameter_ref: Some(reference.clone()),
                    availability: ActionAvailability::Available,
                    confirmation: ConfirmationClass::UserConfirmationRequired,
                    authority_class: AuthorityClass::Mutating,
                    capabilities: ActionCapabilities {
                        can_preview: true,
                        can_execute: false,
                        can_verify: false,
                        can_recover: false,
                        can_cancel: false,
                    },
                };
                {
                    let mut store = OperatorStore::open(root, &project).unwrap();
                    store
                        .put_document(
                            "resource_draft",
                            &reference,
                            &json!({"schema_version":1,"project":project,"payload":draft}),
                            None,
                        )
                        .unwrap();
                }
                // New router for each operation also exercises reconnect with retained store.
                let router = make_router(state.clone(), 0);
                let (status, prepared) = response_json(
                    native_post(
                        router.clone(),
                        &format!("{base}/prepare"),
                        &native_basic(),
                        json!({"spec":spec}),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{prepared}");
                let hash = prepared["prepared"]["spec_hash"].as_str().unwrap();
                let (status, grant) = response_json(
                    native_post(
                        router.clone(),
                        &format!("{base}/grant"),
                        &native_basic(),
                        json!({"prepared_hash":hash,"expires_in_seconds":3600}),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{grant}");
                assert_eq!(grant["grant"]["requester"]["source_id"], "native-user");
                let native = json!({"prepared_hash":hash,"grant_id":grant["grant_id"]});
                let (status, dispatch) = response_json(
                    native_post(
                        router.clone(),
                        &format!("{base}/dispatch"),
                        &native_basic(),
                        native.clone(),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{dispatch}");
                assert_eq!(dispatch["native_observation"]["running_verified"], false);
                let (status, fetched) = response_json(
                    native_post(
                        router.clone(),
                        &format!("{base}/artifact"),
                        &native_basic(),
                        native.clone(),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{fetched}");
                use base64::Engine;
                assert_eq!(
                    base64::prelude::BASE64_STANDARD
                        .decode(fetched["artifact_base64"].as_str().unwrap())
                        .unwrap(),
                    bytes
                );
                let request: HostReleaseRequest =
                    serde_json::from_value(fetched["request"].clone()).unwrap();
                assert_eq!(request.target, target);
                assert_eq!(
                    request.operation,
                    if index == 0 {
                        HostOperation::Install
                    } else {
                        HostOperation::Recover
                    }
                );
                assert!(!request.files.is_empty());
                // Inject only native installer return. No host API, reload or installation runs.
                install_count += 1;
                let receipt = HostReleaseReceipt {
                    schema_version: 1,
                    prepared_hash: hash.into(),
                    grant_id: request.grant_id.clone(),
                    host_session_id: request.host_session_id.clone(),
                    artifact_digest: request.artifact_digest.clone(),
                    status: ReceiptStatus::InstallerReturned,
                    installed: Some(InstalledIdentity {
                        manifest_digest: request.expected_installed_manifest_digest.clone(),
                        version: "restart-required-old".into(),
                    }),
                    running: Some(RunningIdentity {
                        manifest_digest: request.expected_running_manifest_digest.clone(),
                        version: "restart-required-old".into(),
                        host_session_id: request.host_session_id.clone(),
                    }),
                };
                let (status, pending) = response_json(
                    native_post(
                        router.clone(),
                        &format!("{base}/receipt"),
                        &native_basic(),
                        json!(receipt),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{pending}");
                assert_eq!(pending["installed_verified"], false);
                assert_eq!(pending["running_verified"], false);
                let observation = HostRunningObservation {
                    schema_version: 1,
                    prepared_hash: hash.into(),
                    grant_id: request.grant_id.clone(),
                    host_session_id: request.host_session_id.clone(),
                    artifact_digest: request.artifact_digest.clone(),
                    installed: InstalledIdentity {
                        manifest_digest: request.manifest_digest.clone(),
                        version: request.package_version.clone(),
                    },
                    running: RunningIdentity {
                        manifest_digest: request.manifest_digest.clone(),
                        version: request.package_version.clone(),
                        host_session_id: format!("fresh-host-{index}"),
                    },
                };
                for field in [
                    "prepared_hash",
                    "grant_id",
                    "artifact_digest",
                    "host_session_id",
                    "version",
                    "manifest",
                    "session",
                ] {
                    let mut wrong = json!(observation);
                    match field {
                        "version" => wrong["running"]["version"] = json!("wrong"),
                        "manifest" => wrong["installed"]["manifest_digest"] = json!("f".repeat(64)),
                        "session" => {
                            wrong["running"]["host_session_id"] = json!(request.host_session_id)
                        }
                        _ => wrong[field] = json!("foreign"),
                    }
                    assert_eq!(
                        native_post(
                            router.clone(),
                            &format!("{base}/observe"),
                            &native_basic(),
                            wrong
                        )
                        .await
                        .status(),
                        StatusCode::CONFLICT,
                        "{field}"
                    );
                }
                assert_eq!(
                    native_post(
                        router.clone(),
                        &format!("{base}/observe"),
                        "Basic Zm9yZWlnbjpwdw==",
                        json!(observation)
                    )
                    .await
                    .status(),
                    StatusCode::UNAUTHORIZED
                );
                let (status, final_record) = response_json(
                    native_post(
                        make_router(state.clone(), 0),
                        &format!("{base}/observe"),
                        &native_basic(),
                        json!(observation),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{final_record}");
                assert_eq!(final_record["installed_verified"], true);
                assert_eq!(final_record["running_verified"], true);
                assert_eq!(final_record["receipt"], json!(receipt));
                assert_eq!(
                    native_post(
                        router.clone(),
                        &format!("{base}/artifact"),
                        &native_basic(),
                        native.clone()
                    )
                    .await
                    .status(),
                    StatusCode::CONFLICT
                );
                let (_, replay) = response_json(
                    native_post(
                        router.clone(),
                        &format!("{base}/dispatch"),
                        &native_basic(),
                        native,
                    )
                    .await,
                )
                .await;
                assert_eq!(replay["native_observation"]["receipt"], json!(receipt));
                let store = OperatorStore::open(root, &project).unwrap();
                let retained = store
                    .get_document::<ReleaseRecord>(NAMESPACE, hash)
                    .unwrap()
                    .unwrap()
                    .value;
                assert_eq!(retained.receipt, Some(receipt));
                if let Some((old_hash, old_receipt)) = &original {
                    assert_eq!(
                        store
                            .get_document::<ReleaseRecord>(NAMESPACE, old_hash)
                            .unwrap()
                            .unwrap()
                            .value
                            .receipt,
                        *old_receipt
                    );
                } else {
                    original = Some((hash.to_string(), retained.receipt.clone()));
                    good.operation = HostOperation::Recover;
                    good.recovery_ref = Some(hash.into());
                    good.host_session_id = observation.running.host_session_id;
                    good.expected_installed_manifest_digest = request.manifest_digest.clone();
                    good.expected_running_manifest_digest = request.manifest_digest;
                }
            }
            assert_eq!(install_count, 2);
            assert!(!state.is_shutting_down());
        }
    }

    async fn test_state(dir: &tempfile::TempDir) -> Arc<DaemonState> {
        // Worker logs and daemon state stay in the test's directory, not the user's cache.
        let state = DaemonState::new_with_daemon_dir(
            DaemonConfig::default(),
            EventBus::new(dir.path().join("events.jsonl")),
            None,
            dir.path().join("daemon"),
            0,
        );
        *state.projects.write().await = ProjectRegistry::empty(dir.path().join("projects.json"));
        state
    }

    struct EnvGuard {
        keys: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn fake_worker() -> Option<Self> {
            let python = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".to_string());
            if std::process::Command::new(&python)
                .arg("--version")
                .output()
                .is_err()
            {
                return None;
            }
            let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("tests")
                .join("fake_worker.py");
            let keys = vec![
                (
                    "REFACT_DAEMON_WORKER_CMD",
                    std::env::var("REFACT_DAEMON_WORKER_CMD").ok(),
                ),
                (
                    "REFACT_DAEMON_SUPERVISOR_BACKOFF_MS",
                    std::env::var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS").ok(),
                ),
                ("FAKE_WORKER_CRASH", std::env::var("FAKE_WORKER_CRASH").ok()),
                (
                    "FAKE_WORKER_DELAY_READY",
                    std::env::var("FAKE_WORKER_DELAY_READY").ok(),
                ),
                (
                    "FAKE_WORKER_PORT_BUSY_EXIT",
                    std::env::var("FAKE_WORKER_PORT_BUSY_EXIT").ok(),
                ),
                (
                    "FAKE_WORKER_SKIP_LSP",
                    std::env::var("FAKE_WORKER_SKIP_LSP").ok(),
                ),
            ];
            std::env::set_var(
                "REFACT_DAEMON_WORKER_CMD",
                shell_words::join([python.as_str(), script.to_string_lossy().as_ref()]),
            );
            std::env::set_var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1");
            std::env::remove_var("FAKE_WORKER_CRASH");
            std::env::remove_var("FAKE_WORKER_DELAY_READY");
            std::env::remove_var("FAKE_WORKER_PORT_BUSY_EXIT");
            std::env::remove_var("FAKE_WORKER_SKIP_LSP");
            Some(Self {
                keys,
            })
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.keys.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn daemon_server_bind_enforces_loopback_open_hooks_policy() {
        let loopback = DaemonConfig {
            bind: "127.0.0.1".to_string(),
            port: 0,
            hooks: crate::daemon::config::HooksConfig {
                enabled: true,
                ..Default::default()
            },
            ..DaemonConfig::default()
        };
        let listener = bind_listener(&loopback).unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());

        let wildcard = DaemonConfig {
            bind: "0.0.0.0".to_string(),
            hooks: crate::daemon::config::HooksConfig {
                enabled: true,
                ..Default::default()
            },
            ..DaemonConfig::default()
        };
        let error = bind_listener(&wildcard).unwrap_err();
        assert!(error.contains("hooks without hooks.token or daemon auth"));
    }

    #[test]
    fn daemon_server_bind_falls_back_to_loopback_without_lan_auth() {
        let wildcard = DaemonConfig {
            bind: "0.0.0.0".to_string(),
            port: 0,
            ..DaemonConfig::default()
        };
        let listener = bind_listener(&wildcard).unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
    }

    #[test]
    fn daemon_control_is_always_loopback_and_public_ip_requires_opt_in() {
        use crate::daemon::config::AuthConfig;
        let with_token = AuthConfig {
            enabled: true,
            token: Some("lan-token".into()),
            ..AuthConfig::default()
        };
        let with_basic = AuthConfig {
            enabled: true,
            username: Some("user".into()),
            password: Some("pass".into()),
            ..AuthConfig::default()
        };
        let without_credentials = AuthConfig {
            enabled: true,
            ..AuthConfig::default()
        };
        for (bind, auth, expected) in [
            ("127.0.0.1", AuthConfig::default(), "127.0.0.1"),
            ("0.0.0.0", AuthConfig::default(), "127.0.0.1"),
            ("0.0.0.0", without_credentials, "127.0.0.1"),
            ("0.0.0.0", with_token, "0.0.0.0"),
            ("0.0.0.0", with_basic, "0.0.0.0"),
        ] {
            let config = DaemonConfig {
                bind: bind.into(),
                port: 0,
                auth,
                ..DaemonConfig::default()
            };
            let expected: IpAddr = expected.parse().unwrap();
            assert_eq!(listener_ip(&config), expected, "{bind}");
            let bound = bind_listener(&config).unwrap().local_addr().unwrap().ip();
            assert_eq!(bound, std::net::Ipv4Addr::LOCALHOST, "{bind}");
            let (_, public) = bind_listener_for_mode(&config, false).unwrap();
            assert_eq!(public, expected);
        }
    }

    #[test]
    fn listener_ip_falls_back_to_loopback_for_ipv6_wildcards_and_unparsable_binds() {
        let config = |bind: &str| DaemonConfig {
            bind: bind.into(),
            ..DaemonConfig::default()
        };
        let loopback = IpAddr::from([127, 0, 0, 1]);
        assert_eq!(listener_ip(&config("::")), loopback);
        assert_eq!(
            listener_ip(&config("::1")),
            "::1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(listener_ip(&config("devbox.lan")), loopback);
        assert!(bind_listener(&config("devbox.lan")).is_err());
    }

    #[test]
    fn auth_policy_carries_credentials_only_while_daemon_auth_is_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = DaemonConfig::default();
        config.auth.username = Some("user".into());
        config.auth.password = Some("pass".into());
        let events = || EventBus::new(dir.path().join("events.jsonl"));
        let disabled = auth_policy(&DaemonState::new(
            config.clone(),
            events(),
            Some("daemon-token".into()),
        ));
        assert_eq!(disabled.token, None);
        assert_eq!(disabled.username, None);
        assert_eq!(disabled.password, None);
        config.auth.enabled = true;
        let enabled = auth_policy(&DaemonState::new(
            config,
            events(),
            Some("daemon-token".into()),
        ));
        assert_eq!(enabled.token.as_deref(), Some("daemon-token"));
        assert_eq!(enabled.username.as_deref(), Some("user"));
        assert_eq!(enabled.password.as_deref(), Some("pass"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn installation_producer_requires_basic_and_persisted_daemon_preparation() {
        use refact_buddy::buddy::{resource_execution::*, action_execution::*};
        use refact_buddy_core::operator_types::*;
        use refact_buddy::buddy::improvement::installation::*;
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        // The native owner rejects a shared install parent, independently of
        // the image mode. Keep this scratch fixture private under any umask.
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.username = Some("fixture-user".into());
        config.auth.password = Some("fixture-password".into());
        let target = dir.path().join("test-owned-engine");
        let state = DaemonState::with_test_installation_target(
            config,
            dir.path().join("daemon"),
            target.clone(),
        );
        state
            .load_projects(dir.path().join("daemon/projects.json"))
            .await;
        let entry = state.projects.write().await.open(root).await.unwrap();
        let project = ProjectIdentity {
            project_id: entry.id.clone(),
            canonical_root: entry.root.to_string_lossy().into_owned(),
        };
        let worker = WorkerIdentity {
            worker_id: "fixture".into(),
            engine_instance_id: "fixture".into(),
            epoch: 1,
        };
        let runtime = refact_buddy::buddy::outcome_runtime::OutcomeRuntime::open(
            &entry.root,
            project,
            worker,
        )
        .unwrap();
        let (draft, mut spec) =
            refact_buddy::buddy::improvement::installation::tests::seed(&runtime, &target).await;
        spec.capabilities.can_execute = false;
        spec.capabilities.can_verify = false;
        let generic = PreparedAction {
            spec_hash: action_spec_hash(&spec, &spec.parameter_ref),
            spec: spec.clone(),
            bound_parameter_ref: spec.parameter_ref.clone(),
        };
        bind_prepared_draft(&runtime, &generic).await.unwrap();
        RuntimeActionRepository(runtime.clone())
            .prepare(generic.clone())
            .await
            .unwrap();
        runtime.shutdown().await;
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer worker-bearer".parse().unwrap());
        assert_eq!(
            prepare_candidate_installation(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers.clone(),
                Json(PrepareInstallationRequest {
                    spec: spec.clone()
                })
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        headers.insert(
            "authorization",
            format!(
                "Basic {}",
                base64::prelude::BASE64_STANDARD.encode("fixture-user:fixture-password")
            )
            .parse()
            .unwrap(),
        );
        assert_eq!(
            grant_candidate_installation(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers.clone(),
                Json(GrantInstallationRequest {
                    prepared_hash: generic.spec_hash,
                    expires_in_seconds: 60
                })
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        let (status, body) = response_json(
            prepare_candidate_installation(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers.clone(),
                Json(PrepareInstallationRequest {
                    spec,
                }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["prepared"]["spec"]["capabilities"]["can_execute"],
            true
        );
        let hash = body["prepared"]["spec_hash"].as_str().unwrap().to_string();
        let (status, body) = response_json(
            grant_candidate_installation(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers.clone(),
                Json(GrantInstallationRequest {
                    prepared_hash: hash.clone(),
                    expires_in_seconds: 3600,
                }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["grant"]["requester"]["source_id"], "fixture-user");
        assert_eq!(body["grant"]["spec_hash"], hash);
        let request = NativeRequest {
            prepared_hash: hash.clone(),
            grant_id: body["grant_id"].as_str().unwrap().into(),
        };
        let (status, effect) = response_json(
            candidate_installation(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers.clone(),
                Json(request.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{effect}");
        assert_eq!(effect["native_observation"]["phase"], "installed");
        assert_eq!(
            refact_self_update::candidate_install::Installer::open(&target)
                .unwrap()
                .installed_digest()
                .unwrap(),
            draft.artifact_digest
        );
        let (status, retry) = response_json(
            candidate_installation(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers.clone(),
                Json(request),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{retry}");
        assert_eq!(retry["native_observation"], effect["native_observation"]);
        assert!(!state.is_shutting_down());
        assert_eq!(state.supervisor.worker_count().await, 0);
        assert!(serde_json::from_value::<GrantInstallationRequest>(
            json!({"prepared_hash": hash, "expires_in_seconds": 60, "requester": "forged"})
        )
        .is_err());
    }

    #[tokio::test]
    async fn candidate_installer_disabled_default_does_not_open_project_or_install() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let response = candidate_installation(
            State((state, 0)),
            axum::extract::Path("missing".into()),
            HeaderMap::new(),
            Json(
                refact_buddy::buddy::improvement::installation::NativeRequest {
                    prepared_hash: "a".repeat(64),
                    grant_id: "missing".into(),
                },
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(!dir.path().join(".refact").exists());
    }

    #[tokio::test]
    async fn auth_matrix_project_cookie_cannot_reach_fs_browse_or_doctor() {
        use crate::daemon::config::AuthConfig;
        use axum::extract::ConnectInfo;
        use hyper::{Body, Request, StatusCode};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let config = DaemonConfig {
            auth: AuthConfig {
                enabled: true,
                token: Some("secret".to_string()),
                ..Default::default()
            },
            ..DaemonConfig::default()
        };
        let state = DaemonState::new(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("secret".to_string()),
        );
        let cookie = format!(
            "{}={}",
            crate::daemon::auth::DAEMON_AUTH_COOKIE,
            crate::daemon::auth::project_cookie_value("project-a", "secret")
        );
        let router = make_router(state, 8488);
        let remote = || ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 40000)));

        let mut browse = Request::builder()
            .method("POST")
            .uri("/daemon/v1/fs/browse")
            .header("content-type", "application/json")
            .header("cookie", &cookie)
            .body(Body::from(r#"{}"#))
            .unwrap();
        browse.extensions_mut().insert(remote());
        let browse = router.clone().oneshot(browse).await.unwrap();
        assert_eq!(browse.status(), StatusCode::UNAUTHORIZED);

        let mut doctor = Request::builder()
            .uri("/daemon/v1/doctor")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap();
        doctor.extensions_mut().insert(remote());
        let doctor = router.oneshot(doctor).await.unwrap();
        assert_eq!(doctor.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn auth_matrix_project_cookie_scopes_proxied_v1_routes() {
        use crate::daemon::config::AuthConfig;
        use axum::extract::ConnectInfo;
        use hyper::{Body, Request, StatusCode};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let config = DaemonConfig {
            auth: AuthConfig {
                enabled: true,
                token: Some("secret".to_string()),
                ..Default::default()
            },
            ..DaemonConfig::default()
        };
        let state = DaemonState::new(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("secret".to_string()),
        );
        let cookie = format!(
            "{}={}",
            crate::daemon::auth::DAEMON_AUTH_COOKIE,
            crate::daemon::auth::project_cookie_value("project-a", "secret")
        );
        let router = make_router(state, 8488);
        let remote = || ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 40000)));

        let mut own_project = Request::builder()
            .uri("/p/project-a/v1/files/read?path=%2Ftmp%2Fx")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap();
        own_project.extensions_mut().insert(remote());
        let own_project = router.clone().oneshot(own_project).await.unwrap();
        assert_eq!(own_project.status(), StatusCode::NOT_FOUND);
        let body = hyper::body::to_bytes(own_project.into_body())
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], "project not found");

        for (method, uri) in [
            ("GET", "/p/project-b/v1/files/read?path=%2Ftmp%2Fx"),
            ("GET", "/p/project-b/v1/git/status"),
            ("POST", "/p/project-b/v1/exec/spawn"),
        ] {
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .header("cookie", &cookie)
                .body(Body::from(r#"{}"#))
                .unwrap();
            request.extensions_mut().insert(remote());
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} must not accept another project's cookie"
            );
        }
    }

    #[tokio::test]
    async fn daemon_router_restart_returns_success_and_requests_shutdown() {
        use hyper::{Body, Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let mut shutdown_rx = state.shutdown_receiver();
        let response = make_router(state, 8488)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/daemon/v1/restart")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, json) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["success"], true);
        assert_eq!(json["restarting"], true);
        assert_eq!(shutdown_rx.recv().await.unwrap(), "restart_requested");
    }

    #[tokio::test]
    async fn daemon_router_update_install_conflicts_when_active() {
        use hyper::{Body, Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        {
            let mut update_state = state.update_state.lock().await;
            update_state.phase = UpdatePhase::Downloading;
        }
        let response = make_router(state, 8488)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/daemon/v1/update/install")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, json) = response_json(response).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json["error"], "update already in progress");
    }

    #[tokio::test]
    async fn https_legacy_host_and_credentials_reject_remote_owners_and_forwarding() {
        use axum::extract::ConnectInfo;
        use refact_lsp::host::auth_tokens::browser_origin::{ListenerAddr, TrustedTransport};
        use refact_lsp::http::multiuser::PairedDevice;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.username = Some("user".into());
        config.auth.password = Some("pass".into());
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events")),
            Some("token".into()),
            dir.path().to_owned(),
            8488,
        );
        let router = make_router(state.clone(), 8488);
        for route in ["/daemon/v1/host", "/daemon/v1/settings"] {
            for paired in [false, true] {
                for (peer, host, forwarded) in [
                    ("192.0.2.4:1", "127.0.0.1:8443", false),
                    ("127.0.0.1:1", "host.local:8443", false),
                    ("127.0.0.1:1", "127.0.0.1:8443", true),
                ] {
                    let mut req = hyper::Request::post(route)
                        .header("host", host)
                        .header("origin", format!("https://{host}"))
                        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
                        .extension(ListenerAddr("0.0.0.0:8443".parse().unwrap()))
                        .extension(TrustedTransport::Https)
                        .header("content-type", "application/json");
                    req = if paired {
                        req.extension(PairedDevice("device".into()))
                    } else {
                        req.header("authorization", "Basic dXNlcjpwYXNz")
                    };
                    if forwarded {
                        req = req.header("via", "proxy");
                    }
                    let response = router
                        .clone()
                        .oneshot(req.body(hyper::Body::from("{}")).unwrap())
                        .await
                        .unwrap();
                    assert_eq!(
                        response.status(),
                        403,
                        "{route} {peer} {host} paired={paired}"
                    );
                }
            }
        }
        assert!(!state.is_shutting_down());
    }

    #[tokio::test]
    async fn update_settings_rejects_lan_without_credentials() {
        use hyper::{Body, Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let response = make_router(state, 8488)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/daemon/v1/settings")
                    .header("host", "127.0.0.1:8488")
                    .extension(axum::extract::ConnectInfo(SocketAddr::from((
                        [127, 0, 0, 1],
                        5151,
                    ))))
                    .extension(refact_lsp::host::auth_tokens::browser_origin::ListenerAddr(
                        SocketAddr::from(([127, 0, 0, 1], 8488)),
                    ))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"lan_enabled":true,"mdns_enabled":true,"auth_enabled":false}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn daemon_server_auth_enabled_rejects_missing_token() {
        use crate::daemon::config::AuthConfig;
        use axum::extract::ConnectInfo;
        use hyper::{Body, Request, StatusCode};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let config = DaemonConfig {
            auth: AuthConfig {
                enabled: true,
                token: Some("secret".to_string()),
                ..Default::default()
            },
            ..DaemonConfig::default()
        };
        let state = DaemonState::new(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("secret".to_string()),
        );
        let mut request = Request::builder()
            .method("POST")
            .uri("/daemon/v1/shutdown")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"reason":"t"}"#))
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 40000))));
        let response = make_router(state, 8488).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn daemon_server_auth_enabled_accepts_correct_token() {
        use crate::daemon::config::AuthConfig;
        use axum::extract::ConnectInfo;
        use hyper::{Body, Request, StatusCode};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let config = DaemonConfig {
            auth: AuthConfig {
                enabled: true,
                token: Some("secret".to_string()),
                ..Default::default()
            },
            ..DaemonConfig::default()
        };
        let state = DaemonState::new(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("secret".to_string()),
        );
        let mut request = Request::builder()
            .method("POST")
            .uri("/daemon/v1/shutdown")
            .header("content-type", "application/json")
            .header("Authorization", "Bearer secret")
            .body(Body::from(r#"{"reason":"t"}"#))
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 40000))));
        let response = make_router(state, 8488).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn daemon_server_auth_enabled_accepts_basic_auth_from_remote() {
        use crate::daemon::config::AuthConfig;
        use axum::extract::ConnectInfo;
        use base64::Engine;
        use hyper::{Body, Request, StatusCode};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let config = DaemonConfig {
            auth: AuthConfig {
                enabled: true,
                token: Some("secret".to_string()),
                username: Some("alice".to_string()),
                password: Some("hunter2".to_string()),
            },
            ..DaemonConfig::default()
        };
        let state = DaemonState::new(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("secret".to_string()),
        );
        let encoded = base64::prelude::BASE64_STANDARD.encode("alice:hunter2");
        let mut request = Request::builder()
            .uri("/daemon/v1/event-bus")
            .header("Authorization", format!("Basic {encoded}"))
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 40000))));
        let response = make_router(state, 8488).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn daemon_control_plane_body_is_not_proxy_limited() {
        use hyper::{Body, Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let body = serde_json::json!({
            "project_id": "missing",
            "pid": 1,
            "lsp_clients": 0,
            "busy_chats": 0,
            "exec_running": 0,
            "last_activity_ts": 0,
            "padding": "x".repeat(crate::daemon::proxy::PROXY_BODY_LIMIT + 1024),
        })
        .to_string();

        let response = make_router(state, 8488)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/daemon/v1/worker-status")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn tail_file_redacts_daemon_token_query_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");
        tokio::fs::write(
            &path,
            "GET /p/project/v1?daemon_token=secret-token&chat=1 failed\n",
        )
        .await
        .unwrap();

        let text = tail_file(&path, 10).await.unwrap();

        assert!(!text.contains("secret-token"));
        assert!(text.contains("daemon_token=<redacted>&chat=1"));
    }

    #[tokio::test]
    async fn worker_status_handler_rejects_missing_project_and_wrong_pid() {
        use refact_lsp::daemon_link::WorkerStatusReport;

        fn report(project_id: &str, pid: u32) -> WorkerStatusReport {
            WorkerStatusReport {
                project_id: project_id.to_string(),
                pid,
                instance_token: "token".to_string(),
                lsp_clients: 1,
                busy_chats: 0,
                exec_running: 0,
                last_activity_ts: 55,
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let root = tempfile::tempdir().unwrap();
        let entry = {
            let mut registry = state.projects.write().await;
            registry.open(root.path().to_path_buf()).await.unwrap()
        };
        state
            .supervisor
            .set_test_worker_info(
                &entry.id,
                123,
                crate::daemon::supervisor::WorkerState::Ready,
                "token",
            )
            .await;

        let missing =
            worker_status(State((state.clone(), 8488)), Json(report("missing", 123))).await;
        let (status, missing) = response_json(missing).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(missing["success"], false);
        assert!(missing["error"]
            .as_str()
            .unwrap()
            .contains("project not found"));

        let wrong_pid =
            worker_status(State((state.clone(), 8488)), Json(report(&entry.id, 999))).await;
        let (status, wrong_pid) = response_json(wrong_pid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(wrong_pid["success"], false);
        assert!(wrong_pid["error"]
            .as_str()
            .unwrap()
            .contains("current worker"));
        assert!(state.latest_worker_status(&entry.id).await.is_none());
    }

    #[tokio::test]
    async fn cors_preflight_allows_ide_webview_origins_on_proxy_path() {
        use axum::http::header;
        use hyper::{Body, Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let response = make_router(state, 8488)
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/p/project/v1/ping")
                    .header(header::ORIGIN, "http://refactai")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("http://refactai")
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .and_then(|value| value.to_str().ok()),
            Some("true")
        );
    }

    #[tokio::test]
    async fn cors_preflight_allows_vscode_webview_origin_on_subscribe_path() {
        use axum::http::header;
        use hyper::{Body, Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let origin = "vscode-webview://11112222-3333-4444-5555-666677778888";
        let response = make_router(state, 8488)
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/p/project/v1/sidebar/subscribe")
                    .header(header::ORIGIN, origin)
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some(origin)
        );
    }

    #[tokio::test]
    async fn cors_preflight_rejects_untrusted_origin() {
        use axum::http::header;
        use hyper::{Body, Request};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let response = make_router(state, 8488)
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/p/project/v1/ping")
                    .header(header::ORIGIN, "http://evil.example")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
    }

    #[tokio::test]
    async fn gui_assets_keep_vary_accept_encoding_through_cors() {
        use axum::http::header;
        use hyper::{Body, Request};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.js");
        std::fs::write(&file, "export const app = 1;\n".repeat(100)).unwrap();
        let router: Router = cross_origin(
            Router::new()
                .route(
                    "/dist/chat/*path",
                    get(move |headers: HeaderMap| {
                        let file = file.clone();
                        async move {
                            refact_lsp::http::routers::gui::file_asset_response(
                                "dist/chat/daemon-vary-fixture.js",
                                &file,
                                &headers,
                            )
                            .unwrap()
                        }
                    }),
                )
                .route("/daemon/v1/doctor", get(|| async { "ok" })),
        );
        let send = |uri: &str, origin: &str, etag: Option<&str>| {
            let mut request = Request::builder()
                .uri(uri)
                .header(header::ORIGIN, origin)
                .header(header::ACCEPT_ENCODING, "gzip");
            if let Some(etag) = etag {
                request = request.header(header::IF_NONE_MATCH, etag);
            }
            router.clone().oneshot(request.body(Body::empty()).unwrap())
        };
        let vary = |response: &Response| -> Vec<String> {
            response
                .headers()
                .get_all(header::VARY)
                .iter()
                .flat_map(|value| value.to_str().unwrap().split(','))
                .map(|name| name.trim().to_ascii_lowercase())
                .collect()
        };
        let cors = [
            "origin",
            "access-control-request-method",
            "access-control-request-headers",
        ];
        let asset = [cors[0], cors[1], cors[2], "accept-encoding"];
        let ide = "vscode-webview://11112222-3333-4444-5555-666677778888";

        let fresh = send("/dist/chat/app.js", ide, None).await.unwrap();
        assert_eq!(fresh.status(), StatusCode::OK);
        assert_eq!(fresh.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(fresh.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ide);
        assert_eq!(
            fresh.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
            "true"
        );
        assert_eq!(vary(&fresh), asset);
        let etag = fresh.headers()[header::ETAG].to_str().unwrap().to_owned();
        let cached = send("/dist/chat/app.js", ide, Some(&etag)).await.unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[header::ETAG], etag.as_str());
        assert_eq!(vary(&cached), asset);
        // The origin rules hold as before, and other responses keep exactly the CORS names.
        let refused = send("/dist/chat/app.js", "http://evil.example", None)
            .await
            .unwrap();
        assert!(refused
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
        assert_eq!(vary(&refused), asset);
        let other = send("/daemon/v1/doctor", ide, None).await.unwrap();
        assert_eq!(vary(&other), cors);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    async fn daemon_proxy_path_trusts_ide_webview_origin_and_rejects_others() {
        use axum::extract::ConnectInfo;
        use axum::http::header;
        use hyper::{Body, Request, StatusCode};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(&dir).await;
        let project_root = dir.path().join("proxy-project");
        std::fs::create_dir_all(&project_root).unwrap();
        let entry = {
            let mut registry = state.projects.write().await;
            registry.open(project_root).await.unwrap()
        };
        state.sync_project_liveness(&entry).await;
        let proxy_path = format!("/p/{}/v1/echo", entry.id);
        let (_router, _server) = crate::daemon::test_support::serve_worker_callbacks(&state).await;

        let mut trusted = Request::builder()
            .uri(&proxy_path)
            .header(header::ORIGIN, "http://refactai")
            .body(Body::empty())
            .unwrap();
        trusted
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        let response = make_router(state.clone(), 8488)
            .oneshot(trusted)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("http://refactai")
        );

        let mut untrusted = Request::builder()
            .uri(&proxy_path)
            .header(header::ORIGIN, "http://evil.example")
            .body(Body::empty())
            .unwrap();
        untrusted
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        let response = make_router(state.clone(), 8488)
            .oneshot(untrusted)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        state.supervisor.stop_all().await;
    }

    #[tokio::test]
    async fn daemon_auth_trusts_ide_webview_origin_but_requires_auth_from_remote() {
        use crate::daemon::config::AuthConfig;
        use axum::extract::ConnectInfo;
        use axum::http::header;
        use hyper::{Body, Request, StatusCode};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let config = DaemonConfig {
            auth: AuthConfig {
                enabled: true,
                token: Some("secret".to_string()),
                ..Default::default()
            },
            ..DaemonConfig::default()
        };
        let state = DaemonState::new(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("secret".to_string()),
        );

        let mut trusted = Request::builder()
            .uri("/daemon/v1/doctor")
            .header(header::ORIGIN, "http://refactai")
            .body(Body::empty())
            .unwrap();
        trusted
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        let response = make_router(state.clone(), 8488)
            .oneshot(trusted)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("http://refactai")
        );

        for origin in ["http://evil.example", "null"] {
            let mut request = Request::builder()
                .uri("/daemon/v1/doctor")
                .header(header::ORIGIN, origin)
                .body(Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
            let response = make_router(state.clone(), 8488)
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "loopback origin {origin} must not be trusted"
            );
        }

        let mut remote = Request::builder()
            .uri("/daemon/v1/doctor")
            .header(header::ORIGIN, "http://refactai")
            .body(Body::empty())
            .unwrap();
        remote
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 40000))));
        let response = make_router(state, 8488).oneshot(remote).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    async fn response_json(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    async fn buddy_projection_fake_workers_restart_dedup_and_no_authority_replay() {
        use crate::daemon::buddy_reconciliation::{WorkerProjection, SupervisionRef};
        let _env = EnvGuard::fake_worker().expect("python3 fake worker is required");
        let dir = tempfile::tempdir().unwrap();
        let state = DaemonState::new_with_daemon_dir(
            DaemonConfig::default(),
            EventBus::new(dir.path().join("events.jsonl")),
            Some("fixture-secret".into()),
            dir.path().join("daemon"),
            0,
        );
        let path = dir.path().join("daemon/projects.json");
        state.load_projects(path.clone()).await;
        let (_router, _server) = crate::daemon::test_support::serve_worker_callbacks(&state).await;
        let mut entries = Vec::new();
        for name in ["a", "b"] {
            let root = dir.path().join(name);
            std::fs::create_dir_all(&root).unwrap();
            entries.push(state.projects.write().await.open(root).await.unwrap());
        }
        let mut reports = Vec::new();
        for entry in &entries {
            let worker = state.supervisor.ensure_ready_worker(entry).await.unwrap();
            reports.push(WorkerProjection {
                project_id: entry.id.clone(),
                canonical_root: entry.root.clone(),
                pid: worker.pid.unwrap(),
                instance_token: state
                    .supervisor
                    .test_worker_instance_token(&entry.id)
                    .await
                    .unwrap(),
                cursor: 1,
                supervision: vec![SupervisionRef {
                    mandate_id: "ref-only".into(),
                    owner_epoch: 1,
                    chat_id: "chat".into(),
                    worker_agent_id: None,
                }],
            });
        }
        let mut headers = HeaderMap::new();
        let denied = buddy_worker_projection(
            State((state.clone(), 0)),
            headers.clone(),
            Json(reports[0].clone()),
        )
        .await;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        headers.insert("authorization", "Bearer fixture-secret".parse().unwrap());
        for report in &reports {
            let response = buddy_worker_projection(
                State((state.clone(), 0)),
                headers.clone(),
                Json(report.clone()),
            )
            .await;
            let (status, body) = response_json(response).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["wake_authorized"], false);
            assert_eq!(body["changed"], true);
            assert!(!state.accept_buddy_projection(report.clone()).await.unwrap());
        }
        let before_b = state
            .buddy_projection(&entries[1].id)
            .await
            .unwrap()
            .unwrap();
        let before_a = state
            .buddy_projection(&entries[0].id)
            .await
            .unwrap()
            .unwrap();
        let next = state.supervisor.restart_worker(&entries[0]).await.unwrap();
        assert!(state
            .accept_buddy_projection(reports[0].clone())
            .await
            .is_err());
        let mut stale_token = reports[0].clone();
        stale_token.pid = next.pid.unwrap();
        assert!(state
            .accept_buddy_projection(stale_token.clone())
            .await
            .is_err());
        stale_token.instance_token = state
            .supervisor
            .test_worker_instance_token(&entries[0].id)
            .await
            .unwrap();
        assert!(state.accept_buddy_projection(stale_token).await.unwrap());
        let after_a = state
            .buddy_projection(&entries[0].id)
            .await
            .unwrap()
            .unwrap();
        assert!(after_a.worker.generation > before_a.worker.generation);
        assert_ne!(
            after_a.worker.instance_digest,
            before_a.worker.instance_digest
        );
        assert_eq!(
            state
                .buddy_projection(&entries[1].id)
                .await
                .unwrap()
                .unwrap(),
            before_b
        );
        state.supervisor.stop_all().await;
        let restarted = DaemonState::new_with_daemon_dir(
            DaemonConfig::default(),
            EventBus::new(dir.path().join("events2.jsonl")),
            Some("fixture-secret".into()),
            dir.path().join("daemon"),
            0,
        );
        restarted.load_projects(path).await;
        restarted
            .reconcile_buddy_batch(crate::daemon::state::now_ms())
            .await;
        assert_eq!(restarted.supervisor.worker_count().await, 0);
        assert!(restarted
            .accept_buddy_projection(reports[1].clone())
            .await
            .is_err());
        for entry in entries {
            let row = restarted
                .buddy_projection(&entry.id)
                .await
                .unwrap()
                .unwrap();
            assert!(row.offline_gap.unwrap().recovered_at_ms.is_none());
        }
        let bytes = tokio::fs::read_to_string(dir.path().join("daemon/buddy-observations.json"))
            .await
            .unwrap();
        for report in reports {
            assert!(!bytes.contains(&report.instance_token));
        }
        assert!(!bytes.contains("allowed_operations"));
        assert!(!bytes.contains("tool_consent"));
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    async fn buddy_wake_user_auth_fake_worker_bound_and_revoke() {
        use base64::Engine;
        let _env = EnvGuard::fake_worker().expect("python3 fake worker required");
        let dir = tempfile::tempdir().unwrap();
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.username = Some("fixture-user".into());
        config.auth.password = Some("fixture-password".into());
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("worker-bearer".into()),
            dir.path().join("daemon"),
            0,
        );
        state
            .load_projects(dir.path().join("daemon/projects.json"))
            .await;
        let (_router, _server) = crate::daemon::test_support::serve_worker_callbacks(&state).await;
        let root = dir.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let entry = state
            .projects
            .write()
            .await
            .open(dunce::canonicalize(&root).unwrap())
            .await
            .unwrap();
        let request = crate::daemon::buddy_wake::WakeGrantRequest {
            canonical_root: entry.root.clone(),
            trigger_kind: crate::daemon::buddy_wake::WakeTriggerKind::ObservationTick,
            trigger_id: "explicit-timer".into(),
            expires_at_ms: crate::daemon::state::now_ms() + 600_000,
            max_starts: 1,
            interval_ms: 60_000,
            wake_only: true,
        };
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer worker-bearer".parse().unwrap());
        assert_eq!(
            buddy_wake_issue(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers.clone(),
                Json(request.clone())
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        headers.insert(
            "authorization",
            format!(
                "Basic {}",
                base64::prelude::BASE64_STANDARD.encode("fixture-user:fixture-password")
            )
            .parse()
            .unwrap(),
        );
        assert_eq!(
            buddy_wake_issue(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers.clone(),
                Json(request)
            )
            .await
            .status(),
            StatusCode::OK
        );
        let grant = state.buddy_wake_grant(&entry.id).await.unwrap().unwrap();
        assert_eq!(grant.authored_by, "fixture-user");
        let due = grant.issued_at_ms + 60_000;
        state.tick_buddy_wakes(due).await;
        let worker = state.supervisor.worker_info(&entry.id).await.unwrap();
        assert_eq!(worker.state, crate::daemon::supervisor::WorkerState::Ready);
        state.tick_buddy_wakes(due + 1).await;
        assert_eq!(
            state.supervisor.worker_info(&entry.id).await.unwrap().pid,
            worker.pid
        );
        assert_eq!(
            state
                .buddy_wake_grant(&entry.id)
                .await
                .unwrap()
                .unwrap()
                .remaining_starts,
            0
        );
        assert!(state.buddy_projection(&entry.id).await.unwrap().is_none());
        assert!(!entry.root.join(".refact/buddy").exists());
        assert_eq!(
            buddy_wake_revoke(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                HeaderMap::new()
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            buddy_wake_revoke(
                State((state.clone(), 0)),
                axum::extract::Path(entry.id.clone()),
                headers
            )
            .await
            .status(),
            StatusCode::OK
        );
        state.supervisor.stop_all().await;
        let bytes = tokio::fs::read_to_string(dir.path().join("daemon/buddy-wake-grants.json"))
            .await
            .unwrap();
        assert!(!bytes.contains("worker-bearer"));
        assert!(!bytes.contains("fixture-password"));
        assert!(!bytes.contains("tool_consent"));
        assert!(!bytes.contains("mandate_id"));
    }
}
