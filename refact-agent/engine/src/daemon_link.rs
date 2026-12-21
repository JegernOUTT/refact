use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::chat::types::SessionState;
use crate::exec::{ExecProcessFilter, ExecStatusKind};
use crate::global_context::GlobalContext;

const BROKER_LEASE_TIMEOUT: Duration = Duration::from_secs(60);
static WORKER_ACTIVITY: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
    std::sync::OnceLock::new();
static LSP_BOUND: std::sync::OnceLock<tokio::sync::watch::Sender<bool>> =
    std::sync::OnceLock::new();
static BROKER_LEASE: std::sync::OnceLock<tokio::sync::watch::Sender<usize>> =
    std::sync::OnceLock::new();
const DAEMON_LINK_POST_TIMEOUT: Duration = Duration::from_secs(2);
pub const DAEMON_LINK_FAILURE_LIMIT: u32 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonLinkError {
    PlannedShutdown,
    Auth(String),
    Transient(String),
    Fatal(String),
}

impl std::fmt::Display for DaemonLinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PlannedShutdown => write!(f, "daemon reported planned shutdown"),
            Self::Auth(message) | Self::Transient(message) | Self::Fatal(message) => {
                f.write_str(message)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerStatusReport {
    pub project_id: String,
    pub pid: u32,
    #[serde(default)]
    pub instance_token: String,
    pub lsp_clients: usize,
    pub busy_chats: usize,
    pub exec_running: usize,
    pub last_activity_ts: u64,
}

pub fn should_self_terminate(consecutive_failures: u32) -> bool {
    consecutive_failures >= DAEMON_LINK_FAILURE_LIMIT
}

pub async fn collect_status_snapshot(gcx: Arc<GlobalContext>) -> WorkerStatusReport {
    let project_id = gcx.cmdline.project_id.clone();
    let lsp_clients = gcx.lsp_tcp_client_count.load(Ordering::SeqCst);
    let (busy_chats, last_activity_ts) = collect_chat_status(gcx.clone()).await;
    let exec_running = gcx
        .exec_registry
        .list(ExecProcessFilter {
            status: Some(ExecStatusKind::Running),
            ..Default::default()
        })
        .await
        .len();
    WorkerStatusReport {
        project_id,
        pid: std::process::id(),
        instance_token: gcx.cmdline.ping_message.clone(),
        lsp_clients,
        busy_chats,
        exec_running,
        last_activity_ts,
    }
}

async fn collect_chat_status(gcx: Arc<GlobalContext>) -> (usize, u64) {
    let sessions = {
        let sessions = gcx.chat_sessions.read().await;
        sessions.values().cloned().collect::<Vec<_>>()
    };
    let mut busy_chats = 0;
    let mut newest_activity: Option<u64> = None;
    for session_arc in sessions {
        let session = session_arc.lock().await;
        if matches!(
            session.runtime.state,
            SessionState::Generating | SessionState::ExecutingTools
        ) {
            busy_chats += 1;
        }
        let activity = std::time::Instant::now()
            .checked_duration_since(session.last_activity)
            .and_then(|elapsed| {
                current_timestamp_ms()
                    .checked_sub(elapsed.as_millis().min(u128::from(u64::MAX)) as u64)
            })
            .unwrap_or_else(current_timestamp_ms);
        newest_activity = Some(newest_activity.map_or(activity, |current| current.max(activity)));
    }
    (busy_chats, newest_activity.unwrap_or(0))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerReadyReport {
    pub project_id: String,
    pub pid: u32,
    pub instance_token: String,
}

fn worker_activity() -> &'static tokio::sync::watch::Sender<u64> {
    WORKER_ACTIVITY.get_or_init(|| tokio::sync::watch::channel(0).0)
}

pub fn worker_activity_changed() {
    worker_activity().send_modify(|revision| *revision = revision.wrapping_add(1));
}

fn lsp_ready() -> &'static tokio::sync::watch::Sender<bool> {
    LSP_BOUND.get_or_init(|| tokio::sync::watch::channel(false).0)
}

pub fn lsp_bound(gcx: &Arc<GlobalContext>) {
    if !gcx.cmdline.daemon_endpoint.is_empty() {
        lsp_ready().send_replace(true);
    }
}

fn broker_leases() -> &'static tokio::sync::watch::Sender<usize> {
    BROKER_LEASE.get_or_init(|| tokio::sync::watch::channel(0).0)
}

pub struct BrokerLease;

pub fn broker_lease(_: &Arc<GlobalContext>) -> BrokerLease {
    broker_leases().send_modify(|count| *count = count.saturating_add(1));
    BrokerLease
}

impl Drop for BrokerLease {
    fn drop(&mut self) {
        broker_leases().send_modify(|count| *count = count.saturating_sub(1));
    }
}

async fn watch_broker_lease(gcx: &GlobalContext) {
    let mut lease = broker_leases().subscribe();
    loop {
        let vacant = *lease.borrow_and_update() == 0;
        if vacant {
            tokio::select! {
                _ = tokio::time::sleep(BROKER_LEASE_TIMEOUT) => {
                    if *lease.borrow() == 0 { request_worker_shutdown(gcx, "daemon-lease-expired"); return; }
                }
                _ = lease.changed() => {}
            }
        } else if lease.changed().await.is_err() {
            return;
        }
    }
}

async fn invalidation<T: Clone>(receiver: &mut Option<tokio::sync::broadcast::Receiver<T>>) {
    if let Some(rx) = receiver {
        if !matches!(
            rx.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Closed)
        ) {
            return;
        }
        *receiver = None;
    }
    std::future::pending::<()>().await;
}

pub fn worker_client_builder(ca_der: Option<&[u8]>) -> reqwest::Result<reqwest::ClientBuilder> {
    // HTTP/1.1 keeps the proxied browser Host distinct from the loopback TLS authority.
    let builder = reqwest::Client::builder()
        .http1_only()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    Ok(match ca_der {
        Some(der) => builder
            .https_only(true)
            .tls_certs_only([reqwest::Certificate::from_der(der)?]),
        None => builder.tls_certs_only([]),
    })
}

fn callback_uses_https(endpoint: &str) -> Result<bool, String> {
    let (scheme, host) = endpoint
        .trim_end_matches('/')
        .split_once("://")
        .ok_or("missing daemon callback scheme")?;
    let addr = host
        .parse::<std::net::SocketAddr>()
        .map_err(|_| "invalid daemon callback address")?;
    if addr.port() == 0 {
        return Err("missing daemon callback port".into());
    }
    match scheme {
        "https" if addr.ip() == std::net::Ipv4Addr::LOCALHOST => Ok(true),
        "http" if addr.ip().is_loopback() => Ok(false), // Explicit legacy daemon.
        _ => Err("invalid daemon callback endpoint".into()),
    }
}

pub async fn daemon_callback_client(endpoint: &str) -> Result<reqwest::Client, String> {
    let ca = if callback_uses_https(endpoint)? {
        let path = crate::host::paths::multiuser_config_path()
            .map_err(|e| format!("resolve local CA: {e}"))?
            .with_file_name("tls")
            .join("ca.der");
        Some(
            tokio::fs::read(path)
                .await
                .map_err(|e| format!("read local CA: {e}"))?,
        )
    } else {
        None
    };
    worker_client_builder(ca.as_deref())
        .and_then(|builder| builder.timeout(DAEMON_LINK_POST_TIMEOUT).build())
        .map_err(|e| format!("build daemon callback client: {e}"))
}

pub async fn daemon_link_task(gcx: Arc<GlobalContext>) {
    let endpoint = gcx.cmdline.daemon_endpoint.trim_end_matches('/');
    if endpoint.is_empty() {
        return;
    }
    let client = match daemon_callback_client(endpoint).await {
        Ok(client) => client,
        Err(error) => {
            tracing::error!("cannot initialize daemon link: {error}");
            request_worker_shutdown(&gcx, "daemon-link-fatal");
            return;
        }
    };
    let mut activity = worker_activity().subscribe();
    let mut lsp = lsp_ready().subscribe();
    let mut trajectories = gcx.trajectory_events_tx.as_ref().map(|tx| tx.subscribe());
    let mut workspace = gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe());
    let mut buddy = gcx.buddy_events_tx.as_ref().map(|tx| tx.subscribe());
    let mut exec_spawn = gcx.exec_registry.subscribe_spawn();
    let mut exec_complete = gcx.exec_registry.subscribe_completion();
    let mut failures = 0;
    let mut last_report: Option<WorkerStatusReport> = None;
    let mut buddy_cursor = 0u64;
    let mut buddy_changed = true;
    let status_url = format!("{endpoint}/daemon/v1/worker-status");
    let run = async {
        while !*lsp.borrow_and_update() {
            if lsp.changed().await.is_err() {
                return;
            }
        }
        let identity = WorkerReadyReport {
            project_id: gcx.cmdline.project_id.clone(),
            pid: std::process::id(),
            instance_token: gcx.cmdline.ping_message.clone(),
        };
        let ready_url = format!("{endpoint}/daemon/v1/internal/worker-ready");
        loop {
            match post_status(&client, &gcx, &ready_url, &identity).await {
                Ok(()) => break,
                Err(error) => {
                    if !wait_after_failure(&gcx, &mut failures, error).await {
                        return;
                    }
                }
            }
        }
        failures = 0;
        loop {
            let report = collect_status_snapshot(gcx.clone()).await;
            if last_report.as_ref() != Some(&report) {
                match post_status(&client, &gcx, &status_url, &report).await {
                    Ok(()) => {
                        last_report = Some(report);
                        failures = 0;
                    }
                    Err(error) => {
                        if !wait_after_failure(&gcx, &mut failures, error).await {
                            return;
                        }
                        continue;
                    }
                }
            }
            if buddy_changed {
                buddy_changed = false;
                buddy_cursor = buddy_cursor.saturating_add(1);
                let _ =
                    publish_supervision_projection(gcx.clone(), &client, endpoint, buddy_cursor)
                        .await;
            }
            tokio::select! {
                _ = activity.changed() => {},
                _ = invalidation(&mut trajectories) => { buddy_changed = true; },
                _ = invalidation(&mut workspace) => { buddy_changed = true; },
                _ = invalidation(&mut buddy) => { buddy_changed = true; },
                _ = exec_spawn.recv() => {},
                _ = exec_complete.recv() => {},
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    tokio::select! { _ = run => {}, _ = watch_broker_lease(&gcx) => {} }
}

async fn wait_after_failure(
    gcx: &GlobalContext,
    failures: &mut u32,
    error: DaemonLinkError,
) -> bool {
    match error {
        DaemonLinkError::PlannedShutdown => request_worker_shutdown(gcx, "daemon-planned-shutdown"),
        DaemonLinkError::Auth(_) => request_worker_shutdown(gcx, "daemon-auth-failed"),
        DaemonLinkError::Fatal(_) => request_worker_shutdown(gcx, "daemon-link-fatal"),
        DaemonLinkError::Transient(_) => {
            *failures = failures.saturating_add(1);
            if !should_self_terminate(*failures) {
                tokio::time::sleep(daemon_link_retry_backoff(*failures)).await;
                return true;
            }
            request_worker_shutdown(gcx, "daemon-lost");
        }
    }
    false
}

async fn publish_supervision_projection(
    gcx: Arc<GlobalContext>,
    client: &reqwest::Client,
    endpoint: &str,
    cursor: u64,
) -> Result<(), String> {
    gcx.cmdline
        .daemon_auth_token
        .as_deref()
        .filter(|v| !v.is_empty())
        .ok_or("authenticated daemon link unavailable")?;
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    // Includes the store scan in the bound; this is not a worker localhost API call.
    tokio::time::timeout(DAEMON_LINK_POST_TIMEOUT, async {
        let supervision = crate::wiring::buddy::supervision_daemon_projection(&app).await?;
        let crate::chat::native_decisions::BuddyRootScope::Bound(canonical_root) =
            crate::chat::native_decisions::buddy_root_scope(&app).await
        else {
            return Err("Buddy project root is not open in this workspace".into());
        };
        let report = crate::host::worker_projection::WorkerProjection {
            project_id: gcx.cmdline.project_id.clone(),
            canonical_root,
            pid: std::process::id(),
            instance_token: gcx.cmdline.ping_message.clone(),
            cursor,
            supervision,
        };
        let url = format!("{endpoint}/daemon/v1/buddy/worker-projection");
        post_status(client, &gcx, &url, &report)
            .await
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| "supervision projection timed out".to_string())?
}

fn request_worker_shutdown(gcx: &GlobalContext, reason: &str) {
    let _ = gcx
        .ask_shutdown_sender
        .lock()
        .unwrap()
        .send(reason.to_string());
}

fn daemon_link_retry_backoff(consecutive_failures: u32) -> Duration {
    let exponent = consecutive_failures.saturating_sub(1).min(5);
    Duration::from_secs(1u64 << exponent)
}

async fn post_status(
    client: &reqwest::Client,
    gcx: &GlobalContext,
    url: &str,
    report: &impl Serialize,
) -> Result<(), DaemonLinkError> {
    let mut request = client.post(url).json(report);
    if let Some(token) = &gcx.cmdline.daemon_auth_token {
        request = request.bearer_auth(token);
    }
    let response = tokio::time::timeout(DAEMON_LINK_POST_TIMEOUT, request.send())
        .await
        .map_err(|_| DaemonLinkError::Transient("request timed out".to_string()))?
        .map_err(|error| DaemonLinkError::Transient(error.to_string()))?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(classify_daemon_link_status(status))
    }
}

fn classify_daemon_link_status(status: reqwest::StatusCode) -> DaemonLinkError {
    if status == reqwest::StatusCode::GONE {
        DaemonLinkError::PlannedShutdown
    } else if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        DaemonLinkError::Auth(format!("daemon returned {status}"))
    } else if status.is_server_error()
        || matches!(
            status,
            reqwest::StatusCode::REQUEST_TIMEOUT
                | reqwest::StatusCode::TOO_MANY_REQUESTS
                | reqwest::StatusCode::BAD_GATEWAY
                | reqwest::StatusCode::GATEWAY_TIMEOUT
        )
    {
        DaemonLinkError::Transient(format!("daemon returned {status}"))
    } else {
        DaemonLinkError::Fatal(format!("daemon returned {status}"))
    }
}

fn current_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;

    #[test]
    fn daemon_callback_requires_an_explicit_loopback_socket() {
        assert_eq!(callback_uses_https("https://127.0.0.1:8443/"), Ok(true));
        for old in ["http://127.0.0.1:8488", "http://[::1]:8488"] {
            assert_eq!(callback_uses_https(old), Ok(false));
        }
        for invalid in [
            "127.0.0.1:8488",
            "http://192.0.2.1:8488",
            "https://127.0.0.1:0",
            "https://127.0.0.1:8443@other.invalid:8443",
            "https://example.com:8443",
            "https://127.0.0.1:8443/other",
            "https://127.0.0.1:8443?redirect=1",
            "ftp://127.0.0.1:8488",
        ] {
            assert!(callback_uses_https(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn self_terminate_threshold_is_six_failures() {
        assert!(!should_self_terminate(5));
        assert!(should_self_terminate(6));
        assert!(should_self_terminate(7));
    }

    #[test]
    fn daemon_link_retry_backoff_caps_at_thirty_two_seconds() {
        assert_eq!(daemon_link_retry_backoff(1), Duration::from_secs(1));
        assert_eq!(daemon_link_retry_backoff(2), Duration::from_secs(2));
        assert_eq!(daemon_link_retry_backoff(6), Duration::from_secs(32));
        assert_eq!(daemon_link_retry_backoff(99), Duration::from_secs(32));
    }

    #[test]
    fn daemon_link_classifies_response_statuses() {
        assert_eq!(
            classify_daemon_link_status(reqwest::StatusCode::GONE),
            DaemonLinkError::PlannedShutdown
        );
        assert!(matches!(
            classify_daemon_link_status(reqwest::StatusCode::UNAUTHORIZED),
            DaemonLinkError::Auth(_)
        ));
        assert!(matches!(
            classify_daemon_link_status(reqwest::StatusCode::SERVICE_UNAVAILABLE),
            DaemonLinkError::Transient(_)
        ));
        assert!(matches!(
            classify_daemon_link_status(reqwest::StatusCode::TOO_MANY_REQUESTS),
            DaemonLinkError::Transient(_)
        ));
        assert!(matches!(
            classify_daemon_link_status(reqwest::StatusCode::BAD_REQUEST),
            DaemonLinkError::Fatal(_)
        ));
    }

    #[tokio::test]
    async fn post_worker_status_sends_bearer_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().route(
            "/daemon/v1/worker-status",
            post(
                |headers: axum::http::HeaderMap, Json(_): Json<WorkerStatusReport>| async move {
                    if headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        == Some("Bearer secret-token")
                    {
                        (axum::http::StatusCode::OK, Json(json!({"success": true})))
                    } else {
                        (
                            axum::http::StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "Unauthorized"})),
                        )
                    }
                },
            ),
        );
        let server = axum::Server::from_tcp(listener.into_std().unwrap())
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(server);
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        let cmdline = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmdline.daemon_auth_token = Some("secret-token".to_string());
        cmdline.daemon_endpoint = format!("http://127.0.0.1:{port}");
        let client = daemon_callback_client(&gcx.cmdline.daemon_endpoint)
            .await
            .unwrap();
        let report = WorkerStatusReport {
            project_id: "project".to_string(),
            pid: 42,
            instance_token: "token".to_string(),
            lsp_clients: 0,
            busy_chats: 0,
            exec_running: 0,
            last_activity_ts: 1,
        };

        let result = post_status(
            &client,
            &gcx,
            &format!("{}/daemon/v1/worker-status", gcx.cmdline.daemon_endpoint),
            &report,
        )
        .await;

        assert_eq!(result, Ok(()));
        task.abort();
    }
}
