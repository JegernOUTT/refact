use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{CONNECTION, CONTENT_TYPE, COOKIE, HeaderName, HeaderValue};
use axum::http::{HeaderMap, Request, Response, StatusCode, Uri};
use futures::StreamExt;
use hyper::body::HttpBody;
use serde::Deserialize;
use serde_json::json;

use refact_lsp::host::browser_session_cookie::{
    browser_session_from_headers, BrowserSessionCookie, BrowserSessionToken, BROWSER_SESSION_COOKIE,
};
use refact_lsp::http::multiuser::{PairedDevice, RequestIdentity};
use refact_runtime_api::caller::{Caller, MultiUserMode};

use crate::daemon::projects::ProjectEntry;
use crate::daemon::state::DaemonState;
use crate::daemon::supervisor::{WorkerInfo, WorkerState};
use refact_server::http::routers::v1::client_state::INDEXING_REFRESH_PATH;
pub(crate) use refact_lsp::host::worker_forward::{
    WORKER_FORWARD_HEADER, WORKER_FORWARD_ENV, RECOVERY_OPERATOR_HEADER, RecoveryOperatorCheck,
};

pub const PROXY_BODY_LIMIT: usize = 15 * 1024 * 1024;
#[cfg(not(test))]
const PROXY_WORKER_READY_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const PROXY_WORKER_READY_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(not(test))]
const PROXY_STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const PROXY_STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(5);

const PROJECT_HEADER: &str = "x-refact-project-id";
const CALLER_HEADER: &str = "x-refact-multiuser-caller";
const DISABLE_HEADER: &str = "x-refact-multiuser-disable";
struct RecoveryOperatorRequest {
    daemon: std::sync::Weak<DaemonState>,
    project: String,
    operation: String,
    expires: std::time::Instant,
}

type RecoveryRequests = std::collections::HashMap<uuid::Uuid, RecoveryOperatorRequest>;
static RECOVERY_REQUESTS: std::sync::LazyLock<std::sync::Mutex<RecoveryRequests>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

pub(super) fn consume_recovery_operator_request(
    state: &Arc<DaemonState>,
    check: RecoveryOperatorCheck,
) -> bool {
    let Ok(mut pending) = RECOVERY_REQUESTS.lock() else {
        return false;
    };
    let valid = pending.get(&check.receipt).is_some_and(|entry| {
        entry.daemon.ptr_eq(&Arc::downgrade(state))
            && entry.project == check.project
            && entry.operation == check.operation
            && entry.expires > std::time::Instant::now()
    });
    if valid {
        pending.remove(&check.receipt);
    }
    valid
}

struct RecoveryOperatorLease(uuid::Uuid);

impl Drop for RecoveryOperatorLease {
    fn drop(&mut self) {
        if let Ok(mut pending) = RECOVERY_REQUESTS.lock() {
            pending.remove(&self.0);
        }
    }
}

fn recovery_operator_lease(
    state: &Arc<DaemonState>,
    project: String,
    operation: String,
) -> Option<RecoveryOperatorLease> {
    let mut pending = RECOVERY_REQUESTS.lock().ok()?;
    let now = std::time::Instant::now();
    pending.retain(|_, entry| entry.expires > now);
    if pending.len() >= 256 {
        return None;
    }
    let receipt = uuid::Uuid::new_v4();
    pending.insert(
        receipt,
        RecoveryOperatorRequest {
            daemon: Arc::downgrade(state),
            project,
            operation,
            expires: now + Duration::from_secs(30),
        },
    );
    Some(RecoveryOperatorLease(receipt))
}
const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

#[derive(Deserialize)]
pub struct ProxyV1Path {
    project_id: String,
}

pub async fn proxy_v1(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    AxumPath(path): AxumPath<ProxyV1Path>,
    request: Request<Body>,
) -> Response<Body> {
    let Some(worker_path) = worker_v1_path(request.uri()) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid project proxy path"}),
        );
    };
    proxy_to_worker(state, path.project_id, worker_path, request).await
}

async fn proxy_to_worker(
    state: Arc<DaemonState>,
    project_id: String,
    worker_path: String,
    request: Request<Body>,
) -> Response<Body> {
    if worker_path.starts_with("/v1/event-bus")
        || (worker_path.contains(['.', '%', '\\'])
            && reqwest::Url::parse(&target_url(1, &worker_path, None))
                .is_ok_and(|url| url.path().starts_with("/v1/event-bus")))
    {
        return json_response(StatusCode::NOT_FOUND, json!({"error": "not found"}));
    }
    let mut upstream = match parse_worker_url(&worker_path, request.uri().query()) {
        Ok(url) => url,
        Err(response) => return response,
    };
    let path = upstream.path();
    if (automation_control(path)
        || (request.method() == axum::http::Method::POST && voice_stream_command(path)))
        && !super::auth::protected_origin_allowed(request.headers())
    {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "Command origin is not allowed"}),
        );
    }
    let Some(identity) = request.extensions().get::<RequestIdentity>() else {
        return json_response(StatusCode::FORBIDDEN, json!({"code": "forbidden"}));
    };
    if matches!(path, "/v1/voice/call/subscribe" | "/v1/voice/call/reply")
        && !(identity.is_host_owner()
            && refact_lsp::http::multiuser::voice_origin_allowed(&request))
    {
        return json_response(StatusCode::FORBIDDEN, json!({"code":"forbidden"}));
    }
    let enabled = identity.mode == MultiUserMode::On;
    if path == "/v1/access/check"
        || (path != worker_path && (enabled || path.starts_with("/v1/auth/")))
    {
        return json_response(StatusCode::NOT_FOUND, json!({"error": "not found"}));
    }
    if enabled && identity.project.as_ref().map(|id| id.as_str()) != Some(project_id.as_str()) {
        return json_response(StatusCode::FORBIDDEN, json!({"code":"forbidden"}));
    }
    let shared = path
        .strip_prefix("/v1/")
        .is_some_and(|api| super::multiuser::shared_view(api, request.method()));
    if is_project_browser_path(path)
        && !refact_integrations_rt::http::routers::v1::v1_browser_project::shell::guard::daemon_host_trusted(
            request.headers(),
            if enabled || state.network.get().is_some() {
                state.public_ip()
            } else {
                super::server::listener_ip(&state.config)
            },
            || {
                (enabled && matches!(identity.caller, Caller::Account(_)))
                    || request.extensions().get::<PairedDevice>().is_some()
                    || crate::daemon::auth::remote_authorized(
                        &request,
                        &super::server::auth_policy(&state),
                    )
            },
        )
    {
        let mut response = json_response(
            StatusCode::FORBIDDEN,
            json!({"detail": "Untrusted browser request Host", "code": "untrusted_caller"}),
        );
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        return response;
    }
    let recovery = board_owner_recovery_endpoint(path);
    if recovery && !super::server::buddy_user_authorized(&state, request.headers()) {
        let mut response = json_response(
            StatusCode::UNAUTHORIZED,
            json!({"code":"operator_required", "error":"Sign in with daemon operator credentials for board owner recovery"}),
        );
        response.headers_mut().insert(
            axum::http::header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"Refact\""),
        );
        return response;
    }
    if is_upgrade_request(&request) {
        return json_response(
            StatusCode::NOT_IMPLEMENTED,
            json!({"error": "websocket upgrades are not supported by the daemon proxy"}),
        );
    }

    if state.is_shutting_down() {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "daemon is shutting down"}),
        );
    }

    let entry = match project_entry(&state, &project_id).await {
        Some(entry) => entry,
        None => {
            return json_response(
                StatusCode::NOT_FOUND,
                json!({"error": "project not found", "project_id": project_id}),
            );
        }
    };

    let cached_indexing_refresh = is_indexing_refresh_path(&worker_path);
    if cached_indexing_refresh && request.method() != axum::http::Method::POST {
        let mut response = json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "indexing status refresh requires POST"}),
        );
        response
            .headers_mut()
            .insert(axum::http::header::ALLOW, HeaderValue::from_static("POST"));
        return response;
    }
    if cached_indexing_refresh && !request.body().is_end_stream() {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "indexing status refresh requires an empty body"}),
        );
    }
    if !cached_indexing_refresh {
        state.update_proxy_activity(&project_id).await;
    }
    let use_stream_client = !cached_indexing_refresh && is_sse_request(request.headers(), path);
    let guard = if use_stream_client {
        state.increment_live_proxy_stream(&project_id).await;
        Some(ProxyStreamGuard::new(state.clone(), project_id.clone()))
    } else {
        None
    };
    let worker = if cached_indexing_refresh {
        match state.supervisor.worker_info(&entry.id).await {
            Some(worker) if matches!(worker.state, WorkerState::Ready) => worker,
            _ => return indexing_worker_unavailable(),
        }
    } else {
        match ready_worker(&state, &entry).await {
            Ok(worker) => worker,
            Err(_) if enabled && identity.actor().is_none() => {
                return json_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"code":"unavailable"}),
                );
            }
            Err(response) => return response,
        }
    };

    let (mut parts, body) = request.into_parts();
    let identity = parts
        .extensions
        .remove::<RequestIdentity>()
        .expect("checked identity");
    if shared {
        parts.headers.remove(COOKIE);
    }
    let body = if cached_indexing_refresh {
        hyper::body::Bytes::new()
    } else {
        match limited_body_bytes(body, proxy_body_limit(&parts.method, path)).await {
            Ok(body) => body,
            Err(response) => return response,
        }
    };

    let transport = state.supervisor.worker_transport();
    let client = if use_stream_client {
        &transport.stream
    } else {
        &transport.proxy
    };
    let recovery_operation = recovery.then(|| format!("{} {path}", parts.method));
    upstream
        .set_scheme(transport.scheme())
        .expect("worker URL supports the configured HTTP scheme");
    upstream
        .set_port(Some(worker.http_port))
        .expect("HTTP URL has a port");
    let Some(forward_token) = state.supervisor.worker_forward_token(&worker).await else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"code":"unavailable"}),
        );
    };
    let mut request = match worker_request(
        client,
        &project_id,
        upstream,
        &parts,
        body,
        if recovery {
            state.auth_token.as_deref()
        } else {
            crate::daemon::hooks::worker_forward_token(&state)
        },
    ) {
        Ok(request) => request,
        Err(response) => return response,
    };
    request = with_identity(request, &forward_token, &identity, shared);
    let _operator_lease = if let Some(operation) = recovery_operation {
        let Some(lease) = recovery_operator_lease(&state, project_id.clone(), operation) else {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code":"operator_required", "error":"Operator transport is unavailable"}),
            );
        };
        let mut receipt = reqwest::header::HeaderValue::from_str(&lease.0.to_string())
            .expect("UUID is a valid header");
        receipt.set_sensitive(true);
        request = request.header(RECOVERY_OPERATOR_HEADER, receipt);
        Some(lease)
    } else {
        None
    };
    let request = if cached_indexing_refresh {
        request.timeout(Duration::from_secs(3))
    } else {
        request
    };
    let response = send_worker_request(request, use_stream_client).await;

    match response {
        Ok(response) => {
            worker_response(
                state,
                entry,
                worker.pid,
                response,
                guard,
                !cached_indexing_refresh,
            )
            .await
        }
        Err(ProxySendError::StreamHeaderTimeout) => json_response(
            StatusCode::GATEWAY_TIMEOUT,
            json!({"error": "worker stream response headers timed out"}),
        ),
        Err(ProxySendError::Request(error)) if error.is_timeout() => json_response(
            StatusCode::GATEWAY_TIMEOUT,
            json!({"error": "worker request timed out"}),
        ),
        Err(ProxySendError::Request(_)) if cached_indexing_refresh => indexing_worker_unavailable(),
        Err(ProxySendError::Request(error)) => {
            worker_unreachable(state, entry, worker.pid, error.without_url().to_string()).await
        }
    }
}

fn is_indexing_refresh_path(path: &str) -> bool {
    path == INDEXING_REFRESH_PATH
        || (path.contains(['.', '\\', '%'])
            && reqwest::Url::parse(&target_url(1, path, None))
                .is_ok_and(|url| url.path() == INDEXING_REFRESH_PATH))
}

fn indexing_worker_unavailable() -> Response<Body> {
    let mut response = json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": "indexing status cache unavailable"}),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn with_identity(
    request: reqwest::RequestBuilder,
    marker: &str,
    identity: &RequestIdentity,
    shared: bool,
) -> reqwest::RequestBuilder {
    let mut marker = reqwest::header::HeaderValue::from_str(marker).expect("hex worker marker");
    marker.set_sensitive(true);
    let label = match &identity.caller {
        _ if shared => "anonymous".to_owned(),
        Caller::Owner if identity.is_host_owner() => "owner".to_owned(),
        Caller::Account(account) => format!("account:{}", account.id.as_str()),
        _ => "anonymous".to_owned(),
    };
    let request = request
        .header(WORKER_FORWARD_HEADER, marker)
        .header(CALLER_HEADER, label);
    if !shared
        && identity.mode == MultiUserMode::On
        && identity.disable_allowed
        && identity.actor().is_some()
    {
        request.header(DISABLE_HEADER, "allowed")
    } else {
        request
    }
}

#[derive(Deserialize)]
pub(super) struct CheckedAccess {
    pub project: bool,
    pub chats: Vec<String>,
    pub tasks: Vec<String>,
}

const ACCESS_UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

fn access_session(
    state: &DaemonState,
    project: &str,
    identity: &RequestIdentity,
    headers: &HeaderMap,
) -> Result<BrowserSessionToken, StatusCode> {
    if identity.mode != MultiUserMode::On
        || !super::multiuser::is_member(identity)
        || identity
            .project
            .as_ref()
            .is_some_and(|id| id.as_str() != project)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let BrowserSessionCookie::Valid(session) = browser_session_from_headers(headers) else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    if state.is_shutting_down() {
        return Err(ACCESS_UNAVAILABLE);
    }
    Ok(session)
}

pub(super) async fn check_access(
    state: &DaemonState,
    project: &str,
    identity: &RequestIdentity,
    headers: &HeaderMap,
    chat_ids: &[String],
    task_ids: &[String],
) -> Result<CheckedAccess, StatusCode> {
    let session = access_session(state, project, identity, headers)?;
    let entry = project_entry(state, project)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    let worker = ready_worker(state, &entry)
        .await
        .map_err(|_| ACCESS_UNAVAILABLE)?;
    worker_access(state, &worker, identity, &session, chat_ids, task_ids).await
}

pub(super) async fn check_existing_access(
    state: &DaemonState,
    project: &str,
    identity: &RequestIdentity,
    headers: &HeaderMap,
    chat_ids: &[String],
    task_ids: &[String],
) -> Result<CheckedAccess, StatusCode> {
    let session = access_session(state, project, identity, headers)?;
    if state.projects.read().await.get(project).is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    let worker = state
        .supervisor
        .worker_info(project)
        .await
        .filter(|info| info.state == WorkerState::Ready)
        .ok_or(ACCESS_UNAVAILABLE)?;
    // Never substitute stored membership for the live authority on subscribed data.
    worker_access(state, &worker, identity, &session, chat_ids, task_ids).await
}

pub(super) async fn listed_membership(
    state: &DaemonState,
    project: &str,
    identity: &RequestIdentity,
    headers: &HeaderMap,
) -> Result<bool, StatusCode> {
    let session = access_session(state, project, identity, headers)?;
    let entry = project_entry(state, project)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    if let Some(worker) = picker_worker(state, project).await? {
        return Ok(worker_access(state, &worker, identity, &session, &[], &[])
            .await?
            .project);
    }
    let stored =
        refact_lsp::http::resource_guard::stored_member(&identity.caller, &entry.root).await;
    // If a worker became ready while we read the backing, use that authority instead.
    if let Some(worker) = picker_worker(state, project).await? {
        return Ok(worker_access(state, &worker, identity, &session, &[], &[])
            .await?
            .project);
    }
    if !state
        .projects
        .read()
        .await
        .get(project)
        .is_some_and(|p| p.root == entry.root)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    stored
}

async fn picker_worker(
    state: &DaemonState,
    project: &str,
) -> Result<Option<WorkerInfo>, StatusCode> {
    match state.supervisor.worker_info(project).await {
        Some(info) if info.state == WorkerState::Ready => Ok(Some(info)),
        Some(info)
            if info.pid.is_none()
                && matches!(info.state, WorkerState::Stopped | WorkerState::Crashed) =>
        {
            Ok(None)
        }
        None => Ok(None),
        // An in-flight or failed worker is not evidence that persisted backing is authoritative.
        _ => Err(ACCESS_UNAVAILABLE),
    }
}

async fn worker_access(
    state: &DaemonState,
    worker: &WorkerInfo,
    identity: &RequestIdentity,
    session: &BrowserSessionToken,
    chat_ids: &[String],
    task_ids: &[String],
) -> Result<CheckedAccess, StatusCode> {
    let marker = state
        .supervisor
        .worker_forward_token(worker)
        .await
        .ok_or(ACCESS_UNAVAILABLE)?;
    let mut cookie = reqwest::header::HeaderValue::from_str(&format!(
        "{BROWSER_SESSION_COOKIE}={}",
        session.as_str()
    ))
    .map_err(|_| StatusCode::UNAUTHORIZED)?;
    cookie.set_sensitive(true);
    let transport = state.supervisor.worker_transport();
    let request = transport
        .proxy
        .post(format!(
            "{}/v1/access/check",
            transport.origin(worker.http_port)
        ))
        .timeout(Duration::from_secs(5))
        .header(PROJECT_HEADER, &worker.project_id)
        .header(reqwest::header::COOKIE, cookie)
        .json(&json!({"chatIds":chat_ids, "taskIds":task_ids}));
    let response = with_identity(request, &marker, identity, false)
        .send()
        .await
        .map_err(|_| ACCESS_UNAVAILABLE)?;
    let grants = match response.status().as_u16() {
        200 => response.json().await.map_err(|_| ACCESS_UNAVAILABLE)?,
        401 => return Err(StatusCode::UNAUTHORIZED),
        403 => return Err(StatusCode::FORBIDDEN),
        404 => return Err(StatusCode::NOT_FOUND),
        _ => return Err(ACCESS_UNAVAILABLE),
    };
    if state
        .supervisor
        .worker_forward_token(worker)
        .await
        .as_deref()
        != Some(marker.as_str())
    {
        return Err(ACCESS_UNAVAILABLE);
    }
    Ok(grants)
}

fn worker_request(
    client: &reqwest::Client,
    project_id: &str,
    url: reqwest::Url,
    parts: &axum::http::request::Parts,
    body: hyper::body::Bytes,
    token: Option<&str>,
) -> Result<reqwest::RequestBuilder, Response<Body>> {
    let method =
        reqwest::Method::from_bytes(parts.method.as_str().as_bytes()).map_err(|error| {
            json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("invalid request method: {error}")}),
            )
        })?;
    let protected = board_owner_recovery_endpoint(url.path())
        || requires_worker_authorization(&method, url.path());
    let request = client
        .request(method, url)
        .headers(request_headers(&parts.headers, project_id))
        .body(body.to_vec());
    Ok(match token.filter(|_| protected) {
        Some(token) => request.bearer_auth(token),
        None => request,
    })
}

fn board_owner_recovery_endpoint(path: &str) -> bool {
    path.strip_prefix("/v1/tasks/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(task, tail)| {
            !task.is_empty()
                && matches!(
                    tail,
                    "board/owner-recovery"
                        | "board/owner-recovery/preview"
                        | "board/provenance-repair"
                        | "board/provenance-repair/preview"
                )
        })
}

fn voice_stream_command(path: &str) -> bool {
    if matches!(path, "/v1/voice/call/subscribe" | "/v1/voice/call/reply") {
        return true;
    }
    path.strip_prefix("/v1/voice/stream/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(session, action)| !session.is_empty() && matches!(action, "start" | "chunk"))
}

fn automation_control(path: &str) -> bool {
    path == "/v1/automation/status"
        || path
            .strip_prefix("/v1/chats/")
            .and_then(|tail| tail.split_once('/'))
            .is_some_and(|(id, action)| !id.is_empty() && action == "automation")
}

fn requires_worker_authorization(method: &reqwest::Method, path: &str) -> bool {
    if matches!(method.as_str(), "GET" | "HEAD" | "POST") && automation_control(path) {
        return true;
    }
    if [
        "/v1/apps",
        "/v1/scheduler/automation",
        "/v1/scheduler/credentials",
    ]
    .iter()
    .any(|prefix| {
        path == *prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with('/'))
    }) {
        return true;
    }
    if let Some((_, suffix)) = path
        .strip_prefix("/v1/chats/")
        .and_then(|tail| tail.split_once("/tool-jobs/"))
    {
        if let Some((job, action)) = suffix.split_once('/') {
            if !job.is_empty()
                && matches!(
                    (method.as_str(), action),
                    ("GET" | "HEAD", "result") | ("POST", "cancel")
                )
            {
                return true;
            }
        }
    }
    if method == reqwest::Method::POST
        && path
            .strip_prefix("/v1/providers/")
            .and_then(|tail| tail.split_once('/'))
            .is_some_and(|(provider, action)| {
                !provider.is_empty()
                    && matches!(action, "oauth/start" | "oauth/exchange" | "oauth/logout")
            })
    {
        return true;
    }
    if matches!(method.as_str(), "GET" | "HEAD") {
        if let Some((chat, rest)) = path
            .strip_prefix("/v1/chats/")
            .and_then(|tail| tail.split_once('/'))
        {
            return !chat.is_empty()
                && (matches!(rest, "history" | "history/message")
                    || rest
                        .strip_prefix("messages/")
                        .is_some_and(|id| !id.is_empty() && !id.contains('/')));
        }
        if let Some((task, rest)) = path
            .strip_prefix("/v1/task/")
            .and_then(|tail| tail.split_once('/'))
        {
            if !task.is_empty()
                && (matches!(rest, "memories" | "memories/facets")
                    || rest.strip_prefix("documents/").is_some_and(|tail| {
                        !tail.is_empty()
                            && (!tail.contains('/')
                                || tail
                                    .strip_suffix("/history")
                                    .is_some_and(|slug| !slug.is_empty() && !slug.contains('/')))
                    }))
            {
                return true;
            }
        }
    }
    match method.as_str() {
        "GET" | "HEAD" => {
            matches!(
                path,
                "/v1/work"
                    | "/v1/work/subscribe"
                    | "/v1/work/wait-graph"
                    | "/v1/work/causal"
                    | "/v1/work/causal/subscribe"
                    | "/v1/client-state/subscribe"
                    | "/v1/attention"
                    | "/v1/metrics"
            ) || path
                .strip_prefix("/v1/work/")
                .is_some_and(|id| !id.is_empty() && !id.contains('/') && id != "provenance")
        }
        "DELETE" => path == "/v1/work/provenance",
        "POST" => {
            matches!(
                path,
                INDEXING_REFRESH_PATH
                    | "/v1/chats"
                    | "/v1/review-chats"
                    | "/v1/providers/quotas/refresh"
                    | "/v1/browser-settings"
                    | "/v1/browser-settings/reveal-launch"
                    | "/v1/catalog/caps/refresh"
                    | "/v1/integration-get"
                    | "/v1/mcp/server/detail"
                    | "/v1/mcp-server-reconnect"
                    | "/v1/integrations-mcp-logs"
                    | "/v1/mcp/interactions/detail"
                    | "/v1/mcp/interactions/respond"
                    | "/v1/mcp/oauth/start"
                    | "/v1/mcp/oauth/exchange"
                    | "/v1/mcp/oauth/logout"
                    | "/v1/mcp/oauth/cancel"
            ) || path
                .strip_prefix("/v1/setup-chats/")
                .is_some_and(|target| !target.is_empty() && !target.contains('/'))
                || voice_stream_command(path)
                || path
                    .strip_prefix("/v1/chats/")
                    .and_then(|tail| tail.split_once('/'))
                    .is_some_and(|(id, action)| {
                        !id.is_empty() && matches!(action, "commands" | "trajectory/continue")
                    })
        }
        _ => false,
    }
}

#[derive(Debug)]
enum ProxySendError {
    StreamHeaderTimeout,
    Request(reqwest::Error),
}

async fn send_worker_request(
    request: reqwest::RequestBuilder,
    stream: bool,
) -> Result<reqwest::Response, ProxySendError> {
    if stream {
        match tokio::time::timeout(PROXY_STREAM_HEADER_TIMEOUT, request.send()).await {
            Ok(result) => result.map_err(ProxySendError::Request),
            Err(_) => Err(ProxySendError::StreamHeaderTimeout),
        }
    } else {
        request.send().await.map_err(ProxySendError::Request)
    }
}

async fn ready_worker(
    state: &DaemonState,
    entry: &ProjectEntry,
) -> Result<WorkerInfo, Response<Body>> {
    ready_worker_with_timeout(state, entry, PROXY_WORKER_READY_TIMEOUT).await
}

async fn ready_worker_with_timeout(
    state: &DaemonState,
    entry: &ProjectEntry,
    timeout: Duration,
) -> Result<WorkerInfo, Response<Body>> {
    let supervisor = state.supervisor.clone();
    let entry_for_task = entry.clone();
    let mut readiness =
        tokio::spawn(async move { supervisor.ensure_ready_worker(&entry_for_task).await });

    match tokio::time::timeout(timeout, &mut readiness).await {
        Ok(Ok(Ok(worker))) => Ok(worker),
        Ok(Ok(Err(error))) => Err(json_response(
            StatusCode::BAD_GATEWAY,
            json!({"error": error, "project_id": entry.id}),
        )),
        Ok(Err(error)) => Err(json_response(
            StatusCode::BAD_GATEWAY,
            json!({"error": format!("worker readiness task failed: {error}"), "project_id": entry.id}),
        )),
        Err(_) => {
            let info = state.supervisor.worker_info(&entry.id).await;
            if let Some(info) = info {
                if matches!(info.state, WorkerState::Ready) {
                    return Ok(info);
                }
                let error = proxy_worker_timeout_reason(&info);
                return Err(json_response(
                    StatusCode::BAD_GATEWAY,
                    json!({"error": error, "project_id": entry.id}),
                ));
            }
            Err(json_response(
                StatusCode::BAD_GATEWAY,
                json!({"error": "worker unavailable", "project_id": entry.id}),
            ))
        }
    }
}

fn proxy_worker_timeout_reason(info: &WorkerInfo) -> String {
    match &info.state {
        WorkerState::Failed {
            reason,
        } => reason.clone(),
        WorkerState::Crashed => info
            .last_error
            .clone()
            .unwrap_or_else(|| "worker crashed".to_string()),
        WorkerState::Stopped => "worker stopped".to_string(),
        WorkerState::Stopping => "worker stopping".to_string(),
        WorkerState::Starting => info
            .last_error
            .clone()
            .unwrap_or_else(|| "worker readiness timed out".to_string()),
        WorkerState::Ready => "worker readiness timed out".to_string(),
    }
}

async fn project_entry(state: &DaemonState, project_id: &str) -> Option<ProjectEntry> {
    state.projects.read().await.get(project_id).cloned()
}

fn proxy_body_limit(method: &axum::http::Method, worker_path: &str) -> Option<usize> {
    let workspace_chat_id = worker_path
        .strip_prefix("/v1/chats/")
        .and_then(|path| path.strip_suffix("/app-workspace"));
    let workspace = workspace_chat_id
        .is_some_and(|id| refact_lsp::chat::trajectories::validate_trajectory_id(id).is_ok());
    if method == axum::http::Method::POST && (worker_path == "/v1/apps/commands" || workspace) {
        None
    } else {
        Some(PROXY_BODY_LIMIT)
    }
}

async fn limited_body_bytes(
    mut body: Body,
    limit: Option<usize>,
) -> Result<hyper::body::Bytes, Response<Body>> {
    let mut out = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                return Err(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"error": format!("failed to read request body: {error}")}),
                ));
            }
        };
        if limit.is_some_and(|limit| out.len().saturating_add(chunk.len()) > limit) {
            return Err(json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"error": "request body too large"}),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(hyper::body::Bytes::from(out))
}

async fn worker_response(
    state: Arc<DaemonState>,
    entry: ProjectEntry,
    worker_pid: Option<u32>,
    response: reqwest::Response,
    guard: Option<ProxyStreamGuard>,
    recover_worker_on_failure: bool,
) -> Response<Body> {
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = response_headers(response.headers());
    let stream_state = state.clone();
    let stream_entry = entry.clone();
    let stream_refreshes_activity = guard.is_some();
    let stream = async_stream::stream! {
        let _guard = guard;
        let mut upstream = response.bytes_stream();
        while let Some(chunk) = upstream.next().await {
            match chunk {
                Ok(chunk) => {
                    if stream_refreshes_activity {
                        stream_state.refresh_proxy_activity(&stream_entry.id).await;
                    }
                    yield Ok::<_, io::Error>(chunk);
                }
                Err(error) => {
                    let message = error.without_url().to_string();
                    if stream_refreshes_activity {
                        stream_state.refresh_proxy_activity(&stream_entry.id).await;
                    }
                    if recover_worker_on_failure {
                        let _ = stream_state.events.emit(
                            "proxy_worker_unreachable",
                            Some(stream_entry.id.clone()),
                            json!({"error": message}),
                        ).await;
                        stream_state
                            .supervisor
                            .notify_proxy_unreachable(
                                stream_entry.clone(),
                                stream_state.is_shutting_down(),
                                worker_pid,
                            )
                            .await;
                    }
                    yield Err(io::Error::new(io::ErrorKind::Other, message));
                    break;
                }
            }
        }
        if stream_refreshes_activity {
            stream_state.refresh_proxy_activity(&stream_entry.id).await;
        }
    };
    let mut proxied = Response::new(Body::wrap_stream(stream));
    *proxied.status_mut() = status;
    *proxied.headers_mut() = headers;
    proxied
}

async fn worker_unreachable(
    state: Arc<DaemonState>,
    entry: ProjectEntry,
    worker_pid: Option<u32>,
    error: String,
) -> Response<Body> {
    let _ = state
        .events
        .emit(
            "proxy_worker_unreachable",
            Some(entry.id.clone()),
            json!({"error": error}),
        )
        .await;
    state
        .supervisor
        .notify_proxy_unreachable(entry.clone(), state.is_shutting_down(), worker_pid)
        .await;
    json_response(
        StatusCode::BAD_GATEWAY,
        json!({"error": "worker unavailable", "project_id": entry.id}),
    )
}

fn worker_v1_path(uri: &Uri) -> Option<String> {
    let (_, tail) = uri.path().strip_prefix("/p/")?.split_once('/')?;
    (tail == "v1" || tail.starts_with("v1/")).then(|| format!("/{tail}"))
}

fn parse_worker_url(raw_path: &str, query: Option<&str>) -> Result<reqwest::Url, Response<Body>> {
    let invalid = || {
        json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid worker request URL"}),
        )
    };
    let url = reqwest::Url::parse(&target_url(0, raw_path, query)).map_err(|_| invalid())?;
    let path = url.path();
    if ambiguous_browser_path(path)
        || (path != raw_path
            && (board_owner_recovery_endpoint(raw_path) || board_owner_recovery_endpoint(path)))
    {
        return Err(invalid());
    }
    Ok(url)
}

fn is_project_browser_path(path: &str) -> bool {
    path.starts_with("/v1/browser/project/")
}

fn ambiguous_browser_path(path: &str) -> bool {
    if !path.contains('%') && !path.contains("//") {
        return false;
    }
    let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    let mut segments = Vec::new();
    for segment in decoded.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    matches!(
        segments.as_slice(),
        ["v1", "browser", "project", ..] | ["v1", "gui", "subscribe"]
    )
}

fn target_url(port: u16, path: &str, query: Option<&str>) -> String {
    match crate::daemon::auth::query_without_daemon_token(query) {
        Some(query) => format!("https://127.0.0.1:{port}{path}?{query}"),
        None => format!("https://127.0.0.1:{port}{path}"),
    }
}

fn is_upgrade_request<B>(request: &Request<B>) -> bool {
    request.headers().contains_key(axum::http::header::UPGRADE)
        || request
            .headers()
            .get(CONNECTION)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
            })
            .unwrap_or(false)
}

fn is_sse_request(headers: &HeaderMap, path: &str) -> bool {
    headers
        .get("accept")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.contains("text/event-stream"))
        .unwrap_or(false)
        || path_is_streaming(path)
}

fn path_is_streaming(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    path.ends_with("/subscribe")
        || path.ends_with("/chats/subscribe-many")
        || path.ends_with("/browser/project/downloads/content")
}

fn request_headers(headers: &HeaderMap, project_id: &str) -> reqwest::header::HeaderMap {
    let connection_tokens = connection_tokens(headers);
    let mut out = reqwest::header::HeaderMap::new();
    for (name, value) in headers.iter() {
        if should_strip_header(name.as_str(), &connection_tokens) {
            continue;
        }
        if name == axum::http::header::AUTHORIZATION
            || matches!(
                name.as_str(),
                RECOVERY_OPERATOR_HEADER
                    | WORKER_FORWARD_HEADER
                    | CALLER_HEADER
                    | DISABLE_HEADER
                    | PROJECT_HEADER
            )
        {
            continue;
        }
        if name == COOKIE {
            if let Some(value) = scrub_cookie_header(value) {
                out.append(reqwest::header::COOKIE, value);
            }
            continue;
        }
        let Ok(name) = reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()) else {
            continue;
        };
        let Ok(value) = reqwest::header::HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        out.append(name, value);
    }
    if let Ok(value) = reqwest::header::HeaderValue::from_str(project_id) {
        out.insert(PROJECT_HEADER, value);
    }
    out
}

fn scrub_cookie_header(value: &HeaderValue) -> Option<reqwest::header::HeaderValue> {
    let value = value.to_str().ok()?;
    let cookies = value
        .split(';')
        .filter_map(|cookie| {
            let cookie = cookie.trim();
            if cookie.is_empty() {
                return None;
            }
            let name = cookie.split('=').next()?.trim();
            if name == crate::daemon::auth::DAEMON_AUTH_COOKIE
                || name.starts_with("__Host-refact-device-")
            {
                return None;
            }
            Some(cookie.to_string())
        })
        .collect::<Vec<_>>();
    if cookies.is_empty() {
        return None;
    }
    reqwest::header::HeaderValue::from_str(&cookies.join("; ")).ok()
}

fn response_headers(headers: &reqwest::header::HeaderMap) -> HeaderMap {
    let connection_tokens = reqwest_connection_tokens(headers);
    let mut out = HeaderMap::new();
    for (name, value) in headers.iter() {
        if should_strip_header(name.as_str(), &connection_tokens) {
            continue;
        }
        let Ok(name) = HeaderName::from_bytes(name.as_str().as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        out.append(name, value);
    }
    out
}

fn connection_tokens(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .collect()
}

fn reqwest_connection_tokens(headers: &reqwest::header::HeaderMap) -> Vec<String> {
    headers
        .get_all(reqwest::header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .collect()
}

fn should_strip_header(name: &str, connection_tokens: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    HOP_BY_HOP_HEADERS.contains(&lower.as_str())
        || connection_tokens.iter().any(|token| token == &lower)
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response<Body> {
    let body = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string());
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}

pub(super) struct ProxyStreamGuard {
    state: Arc<DaemonState>,
    project_id: String,
}

impl ProxyStreamGuard {
    pub(super) fn new(state: Arc<DaemonState>, project_id: String) -> Self {
        Self {
            state,
            project_id,
        }
    }
}

impl Drop for ProxyStreamGuard {
    fn drop(&mut self) {
        self.state.decrement_live_proxy_stream(&self.project_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::config::DaemonConfig;
    use crate::daemon::events::EventBus;
    use crate::daemon::projects::ProjectEntry;
    use axum::http::header::HeaderValue;
    use axum::http::Method;
    use futures::StreamExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Instant;
    use tempfile::{tempdir, TempDir};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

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
            let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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

    async fn proxy_harness() -> (TempDir, Arc<DaemonState>, ProjectEntry) {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("proxy-project");
        std::fs::create_dir_all(&project_root).unwrap();
        let state = DaemonState::new_with_daemon_dir(
            DaemonConfig::default(),
            EventBus::new(dir.path().join("events.jsonl")),
            None,
            dir.path().join("daemon"),
            8488,
        );
        let entry = {
            let mut registry = state.projects.write().await;
            registry.open(project_root).await.unwrap()
        };
        state.sync_project_liveness(&entry).await;
        (dir, state, entry)
    }

    #[tokio::test]
    async fn off_mode_setup_permission_is_not_worker_owner_authority() {
        let (_dir, state, _) = proxy_harness().await;
        let identity = refact_lsp::http::multiuser::resolve(
            state.accounts.clone(),
            Some("192.0.2.10:4000".parse().unwrap()),
            &HeaderMap::new(),
            false,
        )
        .await
        .unwrap();
        assert!(identity.setup_allowed);
        let request = reqwest::Client::new().get("http://localhost/v1/auth/whoami");
        let forwarded = with_identity(request, "marker", &identity, false)
            .build()
            .unwrap();
        assert_eq!(forwarded.headers()[CALLER_HEADER], "anonymous");
    }

    #[tokio::test]
    async fn multiuser_proxy_binds_worker_identity_and_filters_member_projects() {
        use axum::extract::ConnectInfo;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use refact_auth_core::{InviteAccess, InviteExpiry, InviteRole, ProjectId};
        use std::net::SocketAddr;
        use std::time::SystemTime;

        let (dir, state, entry) = proxy_harness().await;
        let hidden_root = dir.path().join("private-project");
        std::fs::create_dir(&hidden_root).unwrap();
        let hidden = state
            .projects
            .write()
            .await
            .open(hidden_root)
            .await
            .unwrap();
        let store = &state.accounts;
        store
            .bootstrap_first_admin("admin", "fixture-admin")
            .unwrap();
        let project = ProjectId::parse(&entry.id).unwrap();
        let invite = store
            .issue_invite(
                &project,
                InviteRole::User(InviteAccess::Everything {}),
                1,
                InviteExpiry::Never,
                SystemTime::UNIX_EPOCH,
            )
            .unwrap();
        let member = store
            .redeem_invite(
                invite.code().as_str(),
                &project,
                "member",
                "fixture-pass",
                SystemTime::UNIX_EPOCH,
            )
            .unwrap();
        assert!(store
            .complete_pending_grant(member.grant().unwrap())
            .unwrap());
        let cookie = format!("refact_session={}", member.session().token().as_str());
        let label = format!("account:{}", member.session().account().id().as_str());
        // A live negative answer wins even when the on-disk grant alone would list the project.
        let member_id =
            refact_runtime_api::caller::AccountId::new(member.session().account().id().as_str())
                .unwrap();
        refact_lsp::event_bus_core::grant_store::GrantStore::new(&hidden.root)
            .unwrap()
            .replace(
                &member_id,
                Some(refact_runtime_api::resource_access::Grant::Everything {}),
            )
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        for project in [&entry.id, &hidden.id] {
            state
                .supervisor
                .set_test_worker_info(project, 91, WorkerState::Ready, project)
                .await;
            state
                .supervisor
                .set_test_worker_http_port(project, port)
                .await;
        }
        let info = state.supervisor.worker_info(&entry.id).await.unwrap();
        let marker = state.supervisor.worker_forward_token(&info).await.unwrap();
        let granted = entry.id.clone();
        let check = move |headers: HeaderMap| async move {
            Json(
                json!({"chats":[], "tasks":[], "project": headers[PROJECT_HEADER] == granted.as_str()}),
            )
        };
        let (observed, mut received) = tokio::sync::mpsc::unbounded_channel();
        let capture = move |headers: HeaderMap| async move {
            observed.send(headers).unwrap();
            StatusCode::NO_CONTENT
        };
        let worker = Router::new()
            .route("/v1/access/check", post(check))
            .route("/v1/ping", get(capture.clone()))
            .route("/v1/shared/:code", get(capture));
        let server = axum::Server::from_tcp(listener)
            .unwrap()
            .serve(worker.into_make_service());
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(server));
        let router = crate::daemon::server::make_router(state.clone(), 8488);
        let send = |path: &str, local: bool, origin: &str| {
            let peer = if local {
                "127.0.0.1:4567"
            } else {
                "192.0.2.1:4567"
            };
            let req = Request::get(path)
                .header("host", "daemon.test")
                .header("origin", origin)
                .header(COOKIE, &cookie)
                .header(PROJECT_HEADER, &hidden.id)
                .header(CALLER_HEADER, "owner")
                .header(CALLER_HEADER, "account:impostor")
                .header(WORKER_FORWARD_HEADER, "spoofed")
                .header(DISABLE_HEADER, "allowed")
                .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap();
            router.clone().oneshot(req)
        };
        let origin = "http://daemon.test";
        let ping = format!("/p/{}/v1/ping", entry.id);
        let response = send(&ping, false, origin).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let worker_headers = received.try_recv().unwrap();
        assert_eq!(worker_headers.get_all(CALLER_HEADER).iter().count(), 1);
        assert_eq!(worker_headers[CALLER_HEADER], label.as_str());
        assert_eq!(worker_headers[WORKER_FORWARD_HEADER], marker.as_str());
        assert_eq!(worker_headers[PROJECT_HEADER], entry.id.as_str());
        assert_eq!(worker_headers[COOKIE], cookie.as_str());
        assert!(!worker_headers.contains_key(DISABLE_HEADER));
        for path in [
            format!("/p/{}/v1/ping", hidden.id),
            format!("/p/{}/v1/users", entry.id),
            "/daemon/v1/logs".to_owned(),
        ] {
            assert_eq!(
                send(&path, false, origin).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            send(&ping, false, "http://other.test")
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert!(received.try_recv().is_err());
        let picker = send("/picker", false, origin).await.unwrap();
        assert_eq!(picker.status(), StatusCode::OK);
        let html = String::from_utf8(
            hyper::body::to_bytes(picker.into_body())
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains(&format!("/p/{}/", entry.id)));
        assert!(!html.contains(&hidden.id));
        assert!(!html.contains(&hidden.slug));
        assert!(!html.contains(&entry.root.to_string_lossy().to_string()));
        let shared = format!("/p/{}/v1/shared/{}", hidden.id, "a".repeat(64));
        for (local, origin) in [(false, "http://other.test"), (true, "http://localhost")] {
            assert_eq!(
                send(&shared, local, origin).await.unwrap().status(),
                StatusCode::NO_CONTENT
            );
            let headers = received.try_recv().unwrap();
            assert_eq!(headers[CALLER_HEADER], "anonymous");
            assert_eq!(headers[PROJECT_HEADER], hidden.id.as_str());
            assert!(!headers.contains_key(COOKIE));
            assert!(!headers.contains_key(DISABLE_HEADER));
        }
        assert_eq!(
            send(&ping, true, "http://localhost")
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        let headers = received.try_recv().unwrap();
        assert_eq!(headers[CALLER_HEADER], "owner");
        assert_eq!(headers[DISABLE_HEADER], "allowed");
    }

    async fn wait_for_starting(state: &DaemonState, project_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if state
                .supervisor
                .worker_info(project_id)
                .await
                .map(|info| matches!(info.state, WorkerState::Starting))
                .unwrap_or(false)
            {
                return;
            }
            assert!(Instant::now() < deadline, "worker did not enter startup");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[test]
    fn target_url_strips_daemon_token_query() {
        let url = target_url(
            1234,
            "/v1/chats/subscribe",
            Some("chat_id=abc&daemon_token=secret-token&tail=1"),
        );

        assert_eq!(
            url,
            "https://127.0.0.1:1234/v1/chats/subscribe?chat_id=abc&tail=1"
        );
        assert!(!url.contains("secret-token"));
        assert!(!url.contains(crate::daemon::auth::DAEMON_AUTH_QUERY));
    }

    #[test]
    fn percent_encoded_paths_stay_unchanged_unless_they_spell_a_browser_route() {
        for path in [
            "/v1/echo/a%20b%2Fc%25d",
            "/v1/echo/browser%2Fproject/x",
            "/v1/echo/gui%2Fsubscribe",
            "/v1/chats/%C3%A9/messages",
        ] {
            let url = parse_worker_url(path, None).unwrap_or_else(|_| panic!("{path} was refused"));
            assert_eq!(url.path(), path);
        }
        for path in [
            "/v1/browser%2Fproject/status",
            "/v1/%67ui/subscribe",
            "/v1/browser/project%2Fstatus",
        ] {
            assert!(parse_worker_url(path, None).is_err(), "{path} was accepted");
        }
    }

    #[test]
    fn request_headers_strip_hop_by_hop_and_add_project_id() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("x-remove, keep-alive"));
        headers.insert("x-remove", HeaderValue::from_static("bad"));
        headers.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        headers.insert("x-keep", HeaderValue::from_static("ok"));

        let out = request_headers(&headers, "project");
        assert!(out.get("x-remove").is_none());
        assert!(out.get("keep-alive").is_none());
        assert_eq!(out.get("x-keep").unwrap(), "ok");
        assert_eq!(out.get(PROJECT_HEADER).unwrap(), "project");
    }

    #[test]
    fn request_headers_strips_authorization_and_daemon_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer malicious-browser-token"),
        );
        headers.insert(
            COOKIE,
            HeaderValue::from_static(
                "refact_daemon_auth=secret; theme=dark; __Host-refact-device-8443=secret",
            ),
        );
        headers.insert(WORKER_FORWARD_HEADER, HeaderValue::from_static("spoofed"));
        headers.insert(
            RECOVERY_OPERATOR_HEADER,
            HeaderValue::from_static("spoofed"),
        );
        headers.insert(
            axum::http::header::ORIGIN,
            HeaderValue::from_static("http://browser.invalid"),
        );
        headers.insert(
            axum::http::header::HOST,
            HeaderValue::from_static("browser.invalid"),
        );

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for token in [Some("worker-token"), None] {
            for (method, path, protected) in [
                (Method::GET, "/v1/work", true),
                (Method::GET, "/v1/work/run-1", true),
                (Method::GET, "/v1/work/subscribe", true),
                (Method::GET, "/v1/work/wait-graph", true),
                (Method::GET, "/v1/work/causal", true),
                (Method::GET, "/v1/work/causal/subscribe", true),
                (Method::GET, "/v1/client-state/subscribe", true),
                (Method::POST, INDEXING_REFRESH_PATH, true),
                (Method::POST, "/v1/browser-settings", true),
                (Method::POST, "/v1/browser-settings/reveal-launch", true),
                (Method::POST, "/v1/catalog/caps/refresh", true),
                (Method::POST, "/v1/mcp/server/detail", true),
                (Method::GET, "/v1/chats/chat/history", true),
                (Method::HEAD, "/v1/chats/chat/history", true),
                (Method::GET, "/v1/chats/chat/history/message", true),
                (Method::HEAD, "/v1/chats/chat/history/message", true),
                (Method::GET, "/v1/chats/chat/messages/msg-1", true),
                (Method::HEAD, "/v1/chats/chat/messages/msg-1", true),
                (Method::POST, "/v1/chats/chat/history", false),
                (Method::POST, "/v1/chats/chat/history/message", false),
                (Method::DELETE, "/v1/chats/chat/messages/msg-1", false),
                (Method::GET, "/v1/chats//history", false),
                (Method::GET, "/v1/chats/chat/nested/history", false),
                (Method::GET, "/v1/chats/chat/history/message/extra", false),
                (Method::GET, "/v1/chats/chat/messages/", false),
                (Method::GET, "/v1/chats/chat/messages/msg-1/extra", false),
                (Method::GET, "/v1/chats/chat/tool-jobs/job/result", true),
                (Method::POST, "/v1/chats/chat/tool-jobs/job/cancel", true),
                (Method::GET, "/v1/chats/chat/tool-jobs/job", false),
                (Method::POST, "/v1/chats/chat/commands", true),
                (Method::GET, "/v1/chats/chat/commands", false),
                (Method::POST, "/v1/chats/chat/commands/extra", false),
                (Method::POST, "/v1/chats/chat/trajectory/continue", true),
                (Method::GET, "/v1/chats/chat/trajectory/continue", false),
                (Method::PUT, "/v1/chats/chat/trajectory/continue", false),
                (Method::POST, "/v1/chats//trajectory/continue", false),
                (Method::POST, "/v1/chats/chat/trajectory/continue/", false),
                (
                    Method::POST,
                    "/v1/chats/chat/trajectory/continue-extra",
                    false,
                ),
                (
                    Method::POST,
                    "/v1/chats/chat/nested/trajectory/continue",
                    false,
                ),
                (
                    Method::POST,
                    "/v1/chats/chat/trajectory/llm-compress/apply",
                    false,
                ),
                (
                    Method::POST,
                    "/v1/chats/chat/trajectory/mode-transition/apply",
                    false,
                ),
                (Method::GET, INDEXING_REFRESH_PATH, false),
                (
                    Method::POST,
                    "/v1/client-state/indexing/refresh-extra",
                    false,
                ),
                (Method::DELETE, "/v1/work/provenance", true),
                (Method::GET, "/v1/attention", true),
                (Method::GET, "/v1/metrics", true),
                (Method::GET, "/v1/hooks", false),
                (Method::HEAD, "/v1/hooks", false),
                (Method::POST, "/v1/voice/stream/session-a/start", true),
                (Method::POST, "/v1/voice/call/subscribe", true),
                (Method::POST, "/v1/voice/call/reply", true),
                (Method::GET, "/v1/automation/status", true),
                (Method::GET, "/v1/automation/status/extra", false),
                (Method::POST, "/v1/chats/chat/automation", true),
                (Method::GET, "/v1/chats/chat/automation", true),
                (Method::GET, "/v1/chats/chat/automation/extra", false),
                (Method::GET, "/v1/voice/call/subscribe", false),
                (Method::POST, "/v1/voice/call/reply/extra", false),
                (Method::POST, "/v1/voice/stream/session-a/chunk", true),
                (
                    Method::POST,
                    "/v1/voice/stream/tmp/%2e%2e/session-a/chunk",
                    true,
                ),
                (Method::GET, "/v1/voice/stream/session-a/start", false),
                (Method::PUT, "/v1/voice/stream/session-a/chunk", false),
                (Method::POST, "/v1/voice/stream/session-a/start/", false),
                (
                    Method::POST,
                    "/v1/voice/stream/session-a/chunk-extra",
                    false,
                ),
                (
                    Method::POST,
                    "/v1/voice/stream/session-a/extra/start",
                    false,
                ),
                (Method::POST, "/v1/voice/stream//chunk", false),
                (Method::POST, "/v1/voice/stream/session-a/subscribe", false),
                (Method::POST, "/v1/voice/transcribe", false),
                (Method::POST, "/v1/voice/download", false),
                (Method::GET, "/v1/scheduler/automation", true),
                (Method::GET, "/v1/scheduler/automation/job-1", true),
                (Method::POST, "/v1/scheduler/automation", true),
                (Method::PUT, "/v1/scheduler/automation/job-1", true),
                (Method::DELETE, "/v1/scheduler/automation/job-1", true),
                (Method::POST, "/v1/scheduler/automation/job-1/control", true),
                (Method::GET, "/v1/scheduler/credentials", true),
                (Method::POST, "/v1/scheduler/credentials", true),
                (Method::DELETE, "/v1/scheduler/credentials/key-1", true),
                (Method::GET, "/v1/scheduler/automation-extra", false),
                (Method::POST, "/v1/scheduler/credentials-extra", false),
                (Method::GET, "/v1/worktrees", false),
                (Method::GET, "/v1/hooks-evil", false),
                (Method::POST, "/v1/hooks/fire", false),
                (Method::GET, "/v1/attention/action", false),
                (Method::POST, "/v1/attention", false),
                (Method::GET, "/v1/metrics-extra", false),
                (Method::GET, "/v1/work/run-1/extra", false),
                (Method::GET, "/v1/work/provenance", false),
                (Method::POST, "/v1/work", false),
                (Method::GET, "/v1/work/.", false),
                (Method::GET, "/v1/work/%2e%2e", false),
                (Method::GET, "/v1/chat/completions", false),
            ] {
                let mut incoming = Request::builder()
                    .method(method.clone())
                    .uri(format!(
                        "http://browser.invalid/p/project{path}?daemon_token=browser-query&limit=3"
                    ))
                    .body(Body::empty())
                    .unwrap();
                *incoming.headers_mut() = headers.clone();
                let (parts, _) = incoming.into_parts();
                let worker_path = worker_v1_path(&parts.uri).unwrap();
                let outgoing = worker_request(
                    &client,
                    "project",
                    reqwest::Url::parse(&target_url(1234, &worker_path, parts.uri.query()))
                        .unwrap(),
                    &parts,
                    hyper::body::Bytes::new(),
                    token,
                )
                .unwrap()
                .build()
                .unwrap();

                assert_eq!(outgoing.method().as_str(), method.as_str());
                let normalized_path = match path {
                    "/v1/work/." => "/v1/work/",
                    "/v1/work/%2e%2e" => "/v1/",
                    "/v1/voice/stream/tmp/%2e%2e/session-a/chunk" => {
                        "/v1/voice/stream/session-a/chunk"
                    }
                    _ => path,
                };
                assert_eq!(
                    outgoing.url().as_str(),
                    format!("https://127.0.0.1:1234{normalized_path}?limit=3")
                );
                let authorization = outgoing
                    .headers()
                    .get(reqwest::header::AUTHORIZATION)
                    .map(|value| value.to_str().unwrap());
                assert_eq!(
                    authorization,
                    token.filter(|_| protected).map(|_| "Bearer worker-token"),
                    "{method} {path}"
                );
                assert!(!outgoing.headers().contains_key(WORKER_FORWARD_HEADER));
                assert!(!outgoing.headers().contains_key(RECOVERY_OPERATOR_HEADER));
                assert_eq!(outgoing.headers().get(PROJECT_HEADER).unwrap(), "project");
                assert_eq!(outgoing.headers()[reqwest::header::HOST], "browser.invalid");
                assert_eq!(
                    outgoing.headers()[reqwest::header::ORIGIN],
                    "http://browser.invalid"
                );
                assert_eq!(
                    outgoing.headers().get(reqwest::header::COOKIE).unwrap(),
                    "theme=dark"
                );
            }
        }
    }

    #[test]
    fn project_browser_paths_are_forwarded_like_any_worker_path() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut incoming = Request::builder()
            .method(Method::POST)
            .uri("/p/project/v1/browser/project/start")
            .header(axum::http::header::ORIGIN, "http://devbox.lan:8488")
            .header(axum::http::header::AUTHORIZATION, "Bearer client-token")
            .header(COOKIE, "refact_daemon_auth=secret; theme=dark")
            .header(PROJECT_HEADER, "client-project")
            .body(Body::empty())
            .unwrap();
        incoming.extensions_mut().insert(axum::extract::ConnectInfo(
            "192.0.2.5:4321".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let (parts, _) = incoming.into_parts();
        let worker_path = worker_v1_path(&parts.uri).unwrap();
        for token in [Some("worker-token"), None] {
            let outgoing = worker_request(
                &client,
                "project",
                reqwest::Url::parse(&target_url(1234, &worker_path, parts.uri.query())).unwrap(),
                &parts,
                hyper::body::Bytes::new(),
                token,
            )
            .unwrap()
            .build()
            .unwrap();
            assert_eq!(
                outgoing.url().as_str(),
                "https://127.0.0.1:1234/v1/browser/project/start"
            );
            let headers = outgoing.headers();
            assert_eq!(headers[reqwest::header::ORIGIN], "http://devbox.lan:8488");
            assert_eq!(headers[reqwest::header::COOKIE], "theme=dark");
            assert_eq!(headers[PROJECT_HEADER], "project");
            assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));
        }
    }

    #[test]
    fn chat_history_and_deferred_message_reads_forward_worker_authorization() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (method, path, worker_path, protected) in [
            (Method::GET, "/v1/chats/chat-1/history", None, true),
            (Method::HEAD, "/v1/chats/chat-1/history", None, true),
            (Method::GET, "/v1/chats/chat-1/history/message", None, true),
            (Method::HEAD, "/v1/chats/chat-1/history/message", None, true),
            (Method::GET, "/v1/chats/chat-1/messages/msg-1", None, true),
            (Method::HEAD, "/v1/chats/chat-1/messages/msg-1", None, true),
            (
                Method::GET,
                "/v1/chats/chat%201/messages/msg%2F1",
                None,
                true,
            ),
            (
                Method::GET,
                "/v1/chats/chat-1/other/%2e%2e/history",
                Some("/v1/chats/chat-1/history"),
                true,
            ),
            (Method::POST, "/v1/chats/chat-1/history", None, false),
            (Method::PUT, "/v1/chats/chat-1/history/message", None, false),
            (
                Method::DELETE,
                "/v1/chats/chat-1/messages/msg-1",
                None,
                false,
            ),
            (
                Method::PATCH,
                "/v1/chats/chat-1/messages/msg-1",
                None,
                false,
            ),
            (Method::GET, "/v1/chats//history", None, false),
            (Method::GET, "/v1/chats//history/message", None, false),
            (Method::GET, "/v1/chats//messages/msg-1", None, false),
            (Method::GET, "/v1/chats/history", None, false),
            (Method::GET, "/v1/chats/chat-1", None, false),
            (Method::GET, "/v1/chats/chat-1/", None, false),
            (Method::GET, "/v1/chats/chat-1/history/", None, false),
            (Method::GET, "/v1/chats/chat-1/history-extra", None, false),
            (
                Method::GET,
                "/v1/chats/chat-1/history/message/",
                None,
                false,
            ),
            (
                Method::GET,
                "/v1/chats/chat-1/history/message/extra",
                None,
                false,
            ),
            (Method::GET, "/v1/chats/chat-1/history/other", None, false),
            (Method::GET, "/v1/chats/chat-1/nested/history", None, false),
            (Method::GET, "/v1/chats/chat-1/messages", None, false),
            (Method::GET, "/v1/chats/chat-1/messages/", None, false),
            (Method::GET, "/v1/chats/chat-1/messages/msg-1/", None, false),
            (
                Method::GET,
                "/v1/chats/chat-1/messages/msg-1/extra",
                None,
                false,
            ),
            (
                Method::GET,
                "/v1/chats/chat-1/messages/%2e%2e",
                Some("/v1/chats/chat-1/"),
                false,
            ),
            (
                Method::GET,
                "/v1/chats/chat-1/attachments/file.txt",
                None,
                false,
            ),
            (
                Method::GET,
                "/v1/chats/chat-1/skill-diagnostics",
                None,
                false,
            ),
            (Method::GET, "/v1/review-chats/chat-1/history", None, false),
            (Method::GET, "/v1/chat/chat-1/history", None, false),
            (
                Method::GET,
                "/v1/task/task-1/chats/chat-1/history",
                None,
                false,
            ),
        ] {
            let mut incoming = Request::builder()
                .method(method.clone())
                .uri(format!(
                    "http://browser.invalid/p/project{path}?before=3&revision=r1&daemon_token=browser-query"
                ))
                .header(
                    axum::http::header::AUTHORIZATION,
                    "Bearer browser-supplied-token",
                )
                .body(Body::empty())
                .unwrap();
            incoming.headers_mut().insert(
                COOKIE,
                HeaderValue::from_static("refact_daemon_auth=secret; theme=dark"),
            );
            let (parts, _) = incoming.into_parts();
            let raw = worker_v1_path(&parts.uri).unwrap();
            let mut url = parse_worker_url(&raw, parts.uri.query()).unwrap();
            url.set_port(Some(1234)).unwrap();
            assert_eq!(
                url.path(),
                worker_path.unwrap_or(path),
                "{method} {path} normalizes before authorization"
            );
            assert_eq!(
                requires_worker_authorization(
                    &reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap(),
                    url.path(),
                ),
                protected,
                "{method} {path}"
            );
            for token in [Some("worker-token"), None] {
                let outgoing = worker_request(
                    &client,
                    "project",
                    url.clone(),
                    &parts,
                    hyper::body::Bytes::new(),
                    token,
                )
                .unwrap()
                .build()
                .unwrap();
                assert_eq!(outgoing.url().query(), Some("before=3&revision=r1"));
                assert_eq!(
                    outgoing
                        .headers()
                        .get(reqwest::header::AUTHORIZATION)
                        .map(|value| value.to_str().unwrap()),
                    token.filter(|_| protected).map(|_| "Bearer worker-token"),
                    "{method} {path} with daemon token {token:?}"
                );
                assert_eq!(outgoing.headers()[reqwest::header::COOKIE], "theme=dark");
            }
        }
    }

    #[tokio::test]
    async fn daemon_proxy_authorizes_chat_history_pages_and_deferred_messages_on_the_worker() {
        use axum::extract::ConnectInfo;
        use axum::http::header::{AUTHORIZATION, HOST};
        use axum::Router;
        use std::net::SocketAddr;

        let dir = tempdir().unwrap();
        let project_root = dir.path().join("history-project");
        std::fs::create_dir_all(&project_root).unwrap();
        let token = "history-daemon-test-token";
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some(token.into()),
            dir.path().join("daemon"),
            8488,
        );
        let entry = state
            .projects
            .write()
            .await
            .open(project_root)
            .await
            .unwrap();
        state.sync_project_liveness(&entry).await;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        state
            .supervisor
            .set_test_worker_info(&entry.id, 91, WorkerState::Ready, &entry.id)
            .await;
        state
            .supervisor
            .set_test_worker_http_port(&entry.id, port)
            .await;
        let marker = {
            let info = state.supervisor.worker_info(&entry.id).await.unwrap();
            state.supervisor.worker_forward_token(&info).await.unwrap()
        };
        // Mirrors the worker's `daemon_auth::authorize`: every read needs the daemon bearer.
        let expected = format!("Bearer {token}");
        let (observed, mut received) = tokio::sync::mpsc::unbounded_channel();
        let worker = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let observed = observed.clone();
            let expected = expected.clone();
            async move {
                let authorized = headers
                    .get(AUTHORIZATION)
                    .is_some_and(|value| value.as_bytes() == expected.as_bytes());
                observed.send((uri.to_string(), headers)).unwrap();
                if authorized {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }
        });
        let server = axum::Server::from_tcp(listener)
            .unwrap()
            .serve(worker.into_make_service());
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(server));
        let router = crate::daemon::server::make_router(state.clone(), 8488);
        // The browser authenticates to the daemon with its project cookie. Its own bearer is a
        // different value, so the worker bearer below can only come from the proxy.
        let daemon_cookie = format!(
            "{}={}; theme=dark",
            crate::daemon::auth::DAEMON_AUTH_COOKIE,
            crate::daemon::auth::project_cookie_value(&entry.id, token)
        );
        let send = |path: String, daemon_auth: bool| {
            let mut request = Request::get(format!("/p/{}{path}", entry.id))
                .header(HOST, "daemon.example")
                .header(AUTHORIZATION, "Bearer browser-supplied-token")
                .header(
                    COOKIE,
                    if daemon_auth {
                        daemon_cookie.as_str()
                    } else {
                        "theme=dark"
                    },
                )
                .body(Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo("192.0.2.5:4321".parse::<SocketAddr>().unwrap()));
            router.clone().oneshot(request)
        };

        for path in [
            "/v1/chats/chat-1/history?before=12&revision=rev-1",
            "/v1/chats/chat-1/history/message?index=4&revision=rev-1",
            "/v1/chats/chat-1/messages/msg-1",
        ] {
            let response = send(path.to_owned(), true).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let (uri, headers) = received.try_recv().unwrap();
            assert_eq!(uri, path);
            assert_eq!(headers.get_all(AUTHORIZATION).iter().count(), 1);
            assert_eq!(headers[AUTHORIZATION], format!("Bearer {token}").as_str());
            assert_eq!(headers[WORKER_FORWARD_HEADER], marker.as_str());
            assert_eq!(headers[PROJECT_HEADER], entry.id.as_str());
            // Off mode: a verified daemon credential is the host owner, as for every proxied call.
            assert_eq!(headers.get_all(CALLER_HEADER).iter().count(), 1);
            assert_eq!(headers[CALLER_HEADER], "owner");
            assert!(!headers.contains_key(DISABLE_HEADER));
            assert_eq!(headers[COOKIE], "theme=dark");

            // The daemon gate still runs first: a browser bearer alone reaches no worker.
            let response = send(path.to_owned(), false).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert!(received.try_recv().is_err(), "{path} reached the worker");
        }

        // Neighbouring chat reads keep the old contract: the browser's own bearer is stripped and
        // the worker token is not attached, so the worker's guard still refuses them.
        for path in [
            "/v1/chats/chat-1/messages",
            "/v1/chats/chat-1/messages/msg-1/extra",
            "/v1/chats/chat-1/history/other",
            "/v1/chats/chat-1/attachments/file.txt",
        ] {
            let response = send(path.to_owned(), true).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
            let (uri, headers) = received.try_recv().unwrap();
            assert_eq!(uri, path);
            assert!(!headers.contains_key(AUTHORIZATION), "{path}");
            assert_eq!(headers[CALLER_HEADER], "owner");
        }
    }

    #[tokio::test]
    async fn project_browser_proxy_without_daemon_auth_is_not_gated() {
        let dir = tempdir().unwrap();
        let mut config = DaemonConfig::default();
        config.auth.enabled = false;
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            None,
            dir.path().join("daemon"),
            8488,
        );
        let request = Request::builder()
            .method(Method::POST)
            .uri("/p/unknown-project/v1/browser/project/start")
            .header(axum::http::header::HOST, "127.0.0.1:8488")
            .header(axum::http::header::ORIGIN, "http://127.0.0.1:8488")
            .body(Body::empty())
            .unwrap();
        let response = crate::daemon::server::make_router(state, 8488)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], "project not found");
    }

    #[tokio::test]
    async fn daemon_voice_and_automation_reject_unauthorized_peers_and_foreign_origins_before_worker_start(
    ) {
        use axum::extract::ConnectInfo;
        use axum::http::header::{AUTHORIZATION, HOST, ORIGIN};
        use std::net::SocketAddr;

        let dir = tempdir().unwrap();
        let project_root = dir.path().join("voice-project");
        std::fs::create_dir_all(&project_root).unwrap();
        let token = "voice-daemon-test-token";
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some(token.into()),
            dir.path().join("daemon"),
            8488,
        );
        let entry = state
            .projects
            .write()
            .await
            .open(project_root)
            .await
            .unwrap();
        let router = crate::daemon::server::make_router(state.clone(), 8488);
        let peer: SocketAddr = "192.0.2.5:4321".parse().unwrap();

        for (suffix, body) in [
            ("chats/chat-a/automation", r#"{"op":"desktop_start"}"#),
            ("other/%2e%2e/chats/chat-a/automation", "{}"),
            ("voice/stream/session-a/start", "{}"),
            (
                "voice/stream/session-a/chunk",
                r#"{"audio_data":"AAA=","is_final":true}"#,
            ),
            ("voice/call/subscribe", "{}"),
            ("voice/call/reply", "{}"),
        ] {
            for (auth, origin, expected) in [
                (None, "https://daemon.example", StatusCode::UNAUTHORIZED),
                (
                    Some(token),
                    "https://foreign.example",
                    StatusCode::FORBIDDEN,
                ),
            ] {
                let mut builder = Request::builder()
                    .method(Method::POST)
                    .uri(format!("/p/{}/v1/{suffix}", entry.id))
                    .header(HOST, "daemon.example")
                    .header(ORIGIN, origin)
                    .header(CONTENT_TYPE, "application/json");
                if let Some(auth) = auth {
                    builder = builder.header(AUTHORIZATION, format!("Bearer {auth}"));
                }
                let mut request = builder.body(Body::from(body)).unwrap();
                request.extensions_mut().insert(ConnectInfo(peer));
                let response = router.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), expected, "{suffix}");
                assert!(state.supervisor.worker_info(&entry.id).await.is_none());
            }
        }
    }

    #[tokio::test]
    async fn https_voice_proxy_only_forwards_a_verified_owner_to_the_http_worker() {
        use axum::{extract::ConnectInfo, routing::post, Router};
        use refact_lsp::host::auth_tokens::browser_origin::TrustedTransport;
        use std::net::SocketAddr;
        let dir = tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        config.auth.token = Some("fixture-token".into());
        config.https.enabled = true;
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some("fixture-token".into()),
            dir.path().join("daemon"),
            8488,
        );
        let entry = state.projects.write().await.open(root).await.unwrap();
        let router = crate::daemon::server::make_router(state.clone(), 8488);
        let call = |suffix: &str| {
            Request::post(format!("/p/{}/v1/{suffix}", entry.id))
                .extension(ConnectInfo("192.0.2.5:4321".parse::<SocketAddr>().unwrap()))
                .header("host", "fixture.local:8443")
                .header("origin", "https://fixture.local:8443")
                .header("authorization", "Bearer fixture-token")
        };
        for path in [
            "voice/call/subscribe",
            "voice/call/reply",
            "other/%2e%2e/voice/call/reply",
        ] {
            for (origin, spoofed) in [
                ("http://fixture.local:8443", false),
                ("https://fixture.local:8443", false),
                ("https://fixture.local:8443", true),
            ] {
                let mut req = call(path).body(Body::empty()).unwrap();
                req.headers_mut()
                    .insert("origin", HeaderValue::from_static(origin));
                if spoofed {
                    req.headers_mut()
                        .insert("x-forwarded-proto", HeaderValue::from_static("https"));
                }
                let response = router.clone().oneshot(req).await.unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                assert!(state.supervisor.worker_info(&entry.id).await.is_none());
            }
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        state
            .supervisor
            .set_test_worker_info(&entry.id, 91, WorkerState::Ready, &entry.id)
            .await;
        state
            .supervisor
            .set_test_worker_http_port(&entry.id, listener.local_addr().unwrap().port())
            .await;
        let info = state.supervisor.worker_info(&entry.id).await.unwrap();
        let marker = state.supervisor.worker_forward_token(&info).await.unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let capture = move |headers: HeaderMap| async move {
            tx.send(headers).unwrap();
            StatusCode::NO_CONTENT
        };
        let worker = Router::new().route("/v1/voice/call/reply", post(capture));
        let _worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(worker.into_make_service()),
        ));
        let req = call("voice/call/reply")
            .extension(TrustedTransport::Https)
            .header(CALLER_HEADER, "anonymous")
            .header(WORKER_FORWARD_HEADER, "forged")
            .body(Body::empty())
            .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), router.oneshot(req))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let headers = rx.try_recv().unwrap();
        assert_eq!(headers[CALLER_HEADER], "owner");
        assert_eq!(headers[WORKER_FORWARD_HEADER], marker.as_str());
        assert_eq!(headers[PROJECT_HEADER], entry.id.as_str());
        assert_eq!(headers["authorization"], "Bearer fixture-token");
    }

    #[test]
    fn classifies_normalized_indexing_refresh_for_cache_only_dispatch() {
        assert!(is_indexing_refresh_path(INDEXING_REFRESH_PATH));
        assert!(is_indexing_refresh_path(
            "/v1/indexing/other/%2e%2e/refresh"
        ));
        assert!(!is_indexing_refresh_path(
            "/v1/client-state/indexing/refresh-extra"
        ));
    }

    #[tokio::test]
    async fn indexing_refresh_does_not_start_a_dormant_worker() {
        let (_dir, state, entry) = proxy_harness().await;
        assert!(state.supervisor.worker_info(&entry.id).await.is_none());
        for method in [Method::GET, Method::HEAD, Method::POST] {
            let request = Request::builder()
                .method(method.clone())
                .uri(format!("/p/{}{INDEXING_REFRESH_PATH}", entry.id))
                .header(axum::http::header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .unwrap();
            let response = crate::daemon::server::make_router(state.clone(), 8488)
                .oneshot(request)
                .await
                .unwrap();
            if method == Method::POST {
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(
                    response.headers()[axum::http::header::CACHE_CONTROL],
                    "private, no-store"
                );
            } else {
                assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
                assert_eq!(response.headers()[axum::http::header::ALLOW], "POST");
            }
            assert!(state.supervisor.worker_info(&entry.id).await.is_none());
        }
    }

    #[tokio::test]
    async fn indexing_refresh_preserves_the_suffix_with_an_encoded_project_segment() {
        let (_dir, state, entry) = proxy_harness().await;
        let project = &entry.id;
        let encoded_project = format!("%{:02X}{}", project.as_bytes()[0], &project[1..]);
        let router = crate::daemon::server::make_router(state.clone(), 8488);
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("/p/{encoded_project}{INDEXING_REFRESH_PATH}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(state.supervisor.worker_info(project).await.is_none());
    }

    #[tokio::test]
    async fn indexing_refresh_rejects_an_open_upload_without_waiting_for_eof() {
        use futures::FutureExt;

        let (_dir, state, entry) = proxy_harness().await;
        let (_still_open, body) = Body::channel();
        let identity = refact_lsp::http::multiuser::resolve(
            state.accounts.clone(),
            Some("127.0.0.1:4567".parse().unwrap()),
            &HeaderMap::new(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(identity.mode, MultiUserMode::Off);
        let request = Request::builder()
            .method(Method::POST)
            .extension(identity)
            .uri(format!("/p/{}{INDEXING_REFRESH_PATH}", entry.id))
            .body(body)
            .unwrap();
        let response = proxy_v1(
            State((state, 8488)),
            AxumPath(ProxyV1Path {
                project_id: entry.id,
            }),
            request,
        )
        .now_or_never()
        .expect("refresh must reject uploads without waiting");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn response_headers_strip_connection_named_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::CONNECTION, "x-secret".parse().unwrap());
        headers.insert("x-secret", "bad".parse().unwrap());
        headers.insert("x-visible", "ok".parse().unwrap());

        let out = response_headers(&headers);
        assert!(out.get("x-secret").is_none());
        assert_eq!(out.get("x-visible").unwrap(), "ok");
    }

    #[test]
    fn sse_request_false_for_regular_api_path() {
        let headers = HeaderMap::new();

        assert!(!is_sse_request(&headers, "/v1/chat/completions"));
    }

    #[test]
    fn sse_request_detected_for_subscribe_endpoints_without_accept_header() {
        let headers = HeaderMap::new();

        assert!(is_sse_request(&headers, "/v1/sidebar/subscribe"));
        assert!(is_sse_request(&headers, "/v1/tasks/subscribe"));
        assert!(is_sse_request(&headers, "/v1/synthetic/stream/subscribe"));
        assert!(!is_sse_request(&headers, "/v1/browser/project/start"));
        assert!(is_sse_request(
            &headers,
            "/v1/sidebar/subscribe?after_seq=3"
        ));
        assert!(!is_sse_request(&headers, "/v1/voice/stream/abc123/chunk"));
        assert!(!is_sse_request(&headers, "/v1/voice/stream/abc123/start"));
        assert!(is_sse_request(
            &headers,
            "/v1/chats/subscribe-many?chat_ids=%5B%22chat%22%5D"
        ));
    }

    #[tokio::test]
    async fn limited_body_bytes_rejects_proxy_bodies_over_limit() {
        let body = Body::from(vec![b'x'; PROXY_BODY_LIMIT + 1]);

        let response = limited_body_bytes(body, Some(PROXY_BODY_LIMIT))
            .await
            .unwrap_err();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    async fn proxy_waits_for_existing_starting_worker_and_succeeds() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        std::env::set_var("FAKE_WORKER_DELAY_READY", "0.5");
        let (_dir, state, entry) = proxy_harness().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        state.supervisor.set_daemon_port(port).await;
        let router = crate::daemon::server::make_router(state.clone(), port);
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            hyper::Server::from_tcp(listener.into_std().unwrap())
                .unwrap()
                .serve(
                    router
                        .clone()
                        .into_make_service_with_connect_info::<std::net::SocketAddr>(),
                ),
        ));
        let start = tokio::spawn({
            let state = state.clone();
            let entry = entry.clone();
            async move { state.supervisor.ensure_worker(&entry).await }
        });
        wait_for_starting(&state, &entry.id).await;

        let started = Instant::now();
        let response = router
            .oneshot(
                Request::builder()
                    .uri(format!("/p/{}/v1/echo", entry.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        let status = response.status();
        let body = hyper::body::to_bytes(response.into_body()).await;
        let worker = start.await;
        state.supervisor.stop_all().await;

        let body = body.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert!(elapsed >= Duration::from_millis(200));
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["path"], "/v1/echo");
        assert_eq!(worker.unwrap().unwrap().state, WorkerState::Ready);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    async fn proxy_times_out_waiting_for_starting_worker() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        std::env::set_var("FAKE_WORKER_DELAY_READY", "30");
        let (_dir, state, entry) = proxy_harness().await;
        let start = tokio::spawn({
            let state = state.clone();
            let entry = entry.clone();
            async move { state.supervisor.ensure_worker(&entry).await }
        });
        wait_for_starting(&state, &entry.id).await;

        let started = Instant::now();
        let error = ready_worker_with_timeout(&state, &entry, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert_eq!(error.status(), StatusCode::BAD_GATEWAY);
        let body = hyper::body::to_bytes(error.into_body()).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["error"], "worker readiness timed out");
        state.supervisor.stop_all().await;
        let _ = tokio::time::timeout(Duration::from_secs(10), start)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    async fn proxy_surfaces_worker_spawn_failure() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        std::env::set_var(
            "REFACT_DAEMON_WORKER_CMD",
            "/definitely/missing/refact-worker",
        );
        let (_dir, state, entry) = proxy_harness().await;

        let response = crate::daemon::server::make_router(state.clone(), 8488)
            .oneshot(
                Request::builder()
                    .uri(format!("/p/{}/v1/echo", entry.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("failed to spawn worker"));
    }

    #[tokio::test]
    async fn stream_request_times_out_waiting_for_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = client.get(format!("http://127.0.0.1:{port}/v1/chats/subscribe"));
        let mut task = tokio::spawn(send_worker_request(request, true));

        let accepted = tokio::time::timeout(Duration::from_secs(10), accepted_rx).await;
        let outcome = tokio::time::timeout(
            PROXY_STREAM_HEADER_TIMEOUT + Duration::from_secs(5),
            &mut task,
        )
        .await;
        server.abort();
        let _ = server.await;
        if outcome.is_err() {
            task.abort();
            let _ = task.await;
        }
        assert!(
            matches!(accepted, Ok(Ok(()))),
            "server did not accept request"
        );
        assert!(matches!(
            outcome
                .expect("header request did not settle")
                .expect("header request task panicked"),
            Err(ProxySendError::StreamHeaderTimeout)
        ));
    }

    #[tokio::test]
    async fn stream_request_keeps_body_unbounded_after_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
                assert!(request.len() <= 16 * 1024);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
            socket.write_all(b"data: late\n\n").await.unwrap();
            std::future::pending::<()>().await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = client.get(format!("http://127.0.0.1:{port}/v1/chats/subscribe"));
        let response = send_worker_request(request, true).await.unwrap();
        let mut stream = response.bytes_stream();
        let next = tokio::spawn(async move { stream.next().await });

        let chunk = next.await.unwrap().unwrap().unwrap();
        assert_eq!(&chunk[..], b"data: late\n\n");
        server.abort();
    }

    #[test]
    fn proxy_stream_guard_decrements_live_streams_inline_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let state = DaemonState::new(
            crate::daemon::config::DaemonConfig::default(),
            crate::daemon::events::EventBus::new(dir.path().join("events.jsonl")),
            None,
        );
        {
            let mut activity = state.proxy_activity.write();
            activity.insert(
                "project".to_string(),
                crate::daemon::state::ProxyActivity {
                    last_proxy_activity_ms: 0,
                    live_proxy_streams: 1,
                },
            );
        }

        drop(ProxyStreamGuard::new(state.clone(), "project".to_string()));

        assert_eq!(
            state
                .proxy_activity
                .read()
                .get("project")
                .unwrap()
                .live_proxy_streams,
            0
        );
    }
}
