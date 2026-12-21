use std::cmp::Ordering;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use refact_runtime_api::event_bus::Identity;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::daemon::state::DaemonInfo;

pub(crate) use refact_core::semver::compare_versions;

/// Daemon control requests give up on a connect after this long. `ping_daemon` tells the
/// stale discovery file of a dead daemon from a live daemon by a refused connect, so the
/// bound must outlast the system's report of a refusal. Windows answers the RST from a
/// loopback port nobody listens on by resending the SYN, and reports WSAECONNREFUSED only
/// after about two seconds; other systems report it at once.
#[cfg(windows)]
const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(not(windows))]
const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CONTROL_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_READINESS_TIMEOUT: Duration = Duration::from_secs(125);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const DAEMON_NO_UPGRADE_ENV: &str = "REFACT_DAEMON_NO_UPGRADE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonUpgradeReason {
    OlderVersion,
    SameVersionDifferentExecutable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlRequestTimeout {
    Short,
    Readiness,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonInfoReadError {
    Corrupt { path: PathBuf, message: String },
    Io { path: PathBuf, message: String },
}

impl std::fmt::Display for DaemonInfoReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DaemonInfoReadError::Corrupt {
                path,
                message,
            } => {
                write!(f, "daemon info corrupt at {}: {message}", path.display())
            }
            DaemonInfoReadError::Io {
                path,
                message,
            } => {
                write!(
                    f,
                    "failed to read daemon info at {}: {message}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for DaemonInfoReadError {}

pub async fn read_daemon_json() -> Result<Option<DaemonInfo>, DaemonInfoReadError> {
    read_daemon_json_path(&crate::daemon::paths::daemon_json_path()).await
}

async fn read_daemon_json_path(path: &Path) -> Result<Option<DaemonInfo>, DaemonInfoReadError> {
    match tokio::fs::read_to_string(path).await {
        Ok(content) => {
            serde_json::from_str(&content)
                .map(Some)
                .map_err(|error| DaemonInfoReadError::Corrupt {
                    path: path.to_path_buf(),
                    message: error.to_string(),
                })
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DaemonInfoReadError::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
    }
}

#[derive(Debug)]
pub enum DaemonClientError {
    Http(String),
    Status { status: u16, body: String },
    Json(String),
}

impl std::fmt::Display for DaemonClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DaemonClientError::Http(message) => write!(f, "{message}"),
            DaemonClientError::Status {
                status,
                body,
            } => {
                write!(f, "daemon request failed with status {status}: {body}")
            }
            DaemonClientError::Json(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for DaemonClientError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonPingStatus {
    Alive,
    NotRunning { message: String },
    Error { message: String },
}

impl DaemonPingStatus {
    pub fn is_alive(&self) -> bool {
        matches!(self, Self::Alive)
    }

    #[cfg(test)]
    pub fn is_not_running(&self) -> bool {
        matches!(self, Self::NotRunning { .. })
    }

    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Alive => None,
            Self::NotRunning {
                message,
            }
            | Self::Error {
                message,
            } => Some(message),
        }
    }
}

pub async fn ping_daemon(info: &DaemonInfo) -> DaemonPingStatus {
    let client = reqwest::Client::builder()
        .connect_timeout(CONTROL_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build();
    let Ok(client) = client else {
        return DaemonPingStatus::Error {
            message: "failed to create daemon bus client".into(),
        };
    };
    let url = format!(
        "{}/daemon/v1/event-bus",
        super::chat_client::daemon_base_url(info)
    );
    match super::chat_client::bus_hello(&client, &url, info.auth_token.as_deref()).await {
        Ok(hello) => match hello.identity {
            Identity::Daemon {
                launch_nonce,
                project_id: None,
                ..
            } if launch_nonce == info.launch_nonce => DaemonPingStatus::Alive,
            _ => DaemonPingStatus::Error {
                message: "daemon event-bus identity does not match discovery record".into(),
            },
        },
        Err(error) if error.is_connect_refused() => DaemonPingStatus::NotRunning {
            message: error.to_string(),
        },
        Err(error) => DaemonPingStatus::Error {
            message: error.to_string(),
        },
    }
}

pub async fn ensure_daemon_running() -> Result<DaemonInfo, String> {
    if let Some(info) = shutdown_for_upgrade_if_stale(refact_lsp::version::VERSION).await? {
        return Ok(info);
    }
    ensure_daemon_running_with_starter(
        Some(uuid::Uuid::new_v4().to_string()),
        spawn_detached_daemon,
    )
    .await
}

pub async fn shutdown_for_upgrade_if_stale(my_version: &str) -> Result<Option<DaemonInfo>, String> {
    let Some(info) = read_daemon_json()
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if !daemon_needs_upgrade(&info, my_version) {
        return Ok(None);
    }
    let Some(upgrade_reason) = daemon_upgrade_reason(&info, my_version) else {
        return Ok(None);
    };
    if upgrade_reason == DaemonUpgradeReason::OlderVersion {
        let path = crate::daemon::paths::daemon_json_path();
        let Some(retired) = retire_older_daemon(&path, my_version).await? else {
            return Ok(None);
        };
        eprintln!(
            "{}",
            daemon_takeover_warning(&retired, my_version, upgrade_reason)
        );
        wait_until_dead(&retired, STARTUP_TIMEOUT).await?;
    } else {
        match ping_daemon(&info).await {
            DaemonPingStatus::Alive => {
                eprintln!(
                    "{}",
                    daemon_takeover_warning(&info, my_version, upgrade_reason)
                );
                post_shutdown(&info, "upgrade").await?;
                wait_until_dead(&info, STARTUP_TIMEOUT).await?;
            }
            DaemonPingStatus::NotRunning {
                ..
            } => {}
            DaemonPingStatus::Error {
                message,
            } => {
                return Err(format!("daemon reachable but unhealthy: {message}"));
            }
        }
    }
    let upgraded = ensure_daemon_running_with_starter(
        Some(uuid::Uuid::new_v4().to_string()),
        spawn_detached_daemon,
    )
    .await?;
    Ok(Some(upgraded))
}

#[derive(Debug, Deserialize)]
struct LegacyDaemonStatus {
    pid: u32,
    version: String,
}

async fn bus_endpoint_absent(info: &DaemonInfo) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(CONTROL_CONNECT_TIMEOUT)
        .timeout(CONTROL_TOTAL_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    else {
        return false;
    };
    let url = format!(
        "{}/daemon/v1/event-bus",
        super::chat_client::daemon_base_url(info)
    );
    let mut request = client
        .get(url)
        .header(reqwest::header::ACCEPT, "text/event-stream");
    if let Some(token) = info.auth_token.as_deref() {
        request = request.bearer_auth(token);
    }
    matches!(request.send().await, Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND)
}

async fn legacy_daemon_matches(info: &DaemonInfo) -> bool {
    get_json::<LegacyDaemonStatus>(info, "/daemon/v1/status")
        .await
        .is_ok_and(|status| status.pid == info.pid && status.version.trim() == info.version.trim())
}

async fn upgrade_target_status(info: &DaemonInfo) -> DaemonPingStatus {
    let status = ping_daemon(info).await;
    if matches!(status, DaemonPingStatus::Error { .. })
        && info.launch_nonce.is_none()
        && bus_endpoint_absent(info).await
        && legacy_daemon_matches(info).await
    {
        return DaemonPingStatus::Alive;
    }
    status
}

async fn request_upgrade_shutdown(info: &DaemonInfo, my_version: &str) -> Result<bool, String> {
    let response = send_control_request(
        daemon_request(info, reqwest::Method::POST, "/daemon/v1/shutdown")
            .json(&serde_json::json!({"reason": "upgrade", "only_if_older_than": my_version})),
    )
    .await
    .map_err(|error| error.to_string())?;
    match response.status() {
        status if status.is_success() => Ok(true),
        reqwest::StatusCode::CONFLICT => Ok(false),
        status => Err(format!(
            "daemon shutdown failed with status {}",
            status.as_u16()
        )),
    }
}

pub(crate) async fn retire_older_daemon(
    daemon_json_path: &Path,
    my_version: &str,
) -> Result<Option<DaemonInfo>, String> {
    let Some(info) = read_daemon_json_path(daemon_json_path)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if !version_is_older(&info.version, my_version) {
        return Ok(None);
    }
    match upgrade_target_status(&info).await {
        DaemonPingStatus::Alive => Ok(request_upgrade_shutdown(&info, my_version)
            .await?
            .then_some(info)),
        DaemonPingStatus::NotRunning {
            ..
        } => Ok(None),
        DaemonPingStatus::Error {
            message,
        } => Err(format!("daemon reachable but unhealthy: {message}")),
    }
}

pub(crate) async fn superseded_by_current_daemon(
    daemon_json_path: &Path,
    retired: &DaemonInfo,
    my_version: &str,
) -> bool {
    matches!(
        read_daemon_json_path(daemon_json_path).await,
        Ok(Some(current)) if current.pid != retired.pid && !version_is_older(&current.version, my_version)
    )
}

fn daemon_needs_upgrade(info: &DaemonInfo, my_version: &str) -> bool {
    daemon_upgrade_reason(info, my_version).is_some_and(|reason| {
        daemon_upgrade_is_enabled(
            reason,
            cfg!(debug_assertions),
            daemon_hash_upgrade_opted_out(),
        )
    })
}

fn daemon_upgrade_reason(info: &DaemonInfo, my_version: &str) -> Option<DaemonUpgradeReason> {
    if version_is_older(&info.version, my_version) {
        return Some(DaemonUpgradeReason::OlderVersion);
    }
    if info.version.trim() != my_version.trim() {
        return None;
    }
    let Some(running_hash) = info.executable_sha256.as_deref() else {
        return None;
    };
    let Some(current_hash) = crate::daemon::state::current_executable_sha256() else {
        return None;
    };
    (running_hash != current_hash).then_some(DaemonUpgradeReason::SameVersionDifferentExecutable)
}

fn daemon_upgrade_is_enabled(
    reason: DaemonUpgradeReason,
    debug_build: bool,
    hash_upgrade_opted_out: bool,
) -> bool {
    match reason {
        DaemonUpgradeReason::OlderVersion => true,
        DaemonUpgradeReason::SameVersionDifferentExecutable => {
            !debug_build && !hash_upgrade_opted_out
        }
    }
}

fn daemon_hash_upgrade_opted_out() -> bool {
    std::env::var_os(DAEMON_NO_UPGRADE_ENV)
        .map(|value| !value.is_empty())
        .unwrap_or(false)
}

fn daemon_takeover_warning(
    info: &DaemonInfo,
    my_version: &str,
    reason: DaemonUpgradeReason,
) -> String {
    let reason = match reason {
        DaemonUpgradeReason::OlderVersion => "the running daemon is older",
        DaemonUpgradeReason::SameVersionDifferentExecutable => {
            "the same-version executable hash differs"
        }
    };
    format!(
        "warning: replacing running daemon pid {} at {}:{} (version {}) with version {} because {reason}",
        info.pid, info.bind, info.port, info.version, my_version
    )
}

pub async fn get_json<T: DeserializeOwned>(
    info: &DaemonInfo,
    path: &str,
) -> Result<T, DaemonClientError> {
    let response = send_auth_required(info, |attempt| {
        daemon_request(attempt, reqwest::Method::GET, path)
    })
    .await?;
    decode_json_response(response).await
}

pub async fn get_text(info: &DaemonInfo, path: &str) -> Result<String, DaemonClientError> {
    let response = send_auth_required(info, |attempt| {
        daemon_request(attempt, reqwest::Method::GET, path)
    })
    .await?;
    decode_text_response(response).await
}

pub async fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
    info: &DaemonInfo,
    path: &str,
    body: &B,
) -> Result<T, DaemonClientError> {
    let response = send_auth_required(info, |attempt| {
        daemon_request(attempt, reqwest::Method::POST, path).json(body)
    })
    .await?;
    decode_json_response(response).await
}

pub async fn post_empty_json<T: DeserializeOwned>(
    info: &DaemonInfo,
    path: &str,
) -> Result<T, DaemonClientError> {
    post_json(info, path, &Value::Object(Default::default())).await
}

pub async fn patch_json<B: Serialize + ?Sized, T: DeserializeOwned>(
    info: &DaemonInfo,
    path: &str,
    body: &B,
) -> Result<T, DaemonClientError> {
    let response = send_auth_required(info, |attempt| {
        daemon_request(attempt, reqwest::Method::PATCH, path).json(body)
    })
    .await?;
    decode_json_response(response).await
}

pub async fn delete_json<T: DeserializeOwned>(
    info: &DaemonInfo,
    path: &str,
) -> Result<T, DaemonClientError> {
    let response = send_auth_required(info, |attempt| {
        daemon_request(attempt, reqwest::Method::DELETE, path)
    })
    .await?;
    decode_json_response(response).await
}

pub async fn shutdown_daemon(info: &DaemonInfo, reason: &str) -> Result<(), String> {
    post_shutdown(info, reason).await
}

pub async fn wait_for_daemon_stop(info: &DaemonInfo, timeout: Duration) -> Result<(), String> {
    wait_until_dead(info, timeout).await
}

fn daemon_request(
    info: &DaemonInfo,
    method: reqwest::Method,
    path: &str,
) -> reqwest::RequestBuilder {
    let timeout = control_timeout_for_path(&method, path);
    daemon_request_with_timeout(info, method, path, timeout)
}

fn daemon_request_with_timeout(
    info: &DaemonInfo,
    method: reqwest::Method,
    path: &str,
    timeout: ControlRequestTimeout,
) -> reqwest::RequestBuilder {
    let url = format!(
        "{}{}",
        crate::daemon::chat_client::daemon_base_url(info),
        path
    );
    let request = control_client_for(timeout).request(method, url);
    match &info.auth_token {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

fn control_timeout_for_path(method: &reqwest::Method, path: &str) -> ControlRequestTimeout {
    if method.as_str() == reqwest::Method::POST.as_str()
        && (path == "/daemon/v1/projects/open"
            || (path.starts_with("/daemon/v1/projects/") && path.ends_with("/restart")))
    {
        ControlRequestTimeout::Readiness
    } else {
        ControlRequestTimeout::Short
    }
}

fn control_client_for(timeout: ControlRequestTimeout) -> &'static reqwest::Client {
    match timeout {
        ControlRequestTimeout::Short => control_client(),
        ControlRequestTimeout::Readiness => readiness_control_client(),
    }
}

fn control_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| build_control_client().expect("failed to build daemon control client"))
}

fn readiness_control_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        build_readiness_control_client().expect("failed to build daemon readiness control client")
    })
}

fn build_control_client() -> Result<reqwest::Client, reqwest::Error> {
    build_control_client_with_timeout(CONTROL_TOTAL_TIMEOUT)
}

fn build_readiness_control_client() -> Result<reqwest::Client, reqwest::Error> {
    build_control_client_with_timeout(CONTROL_READINESS_TIMEOUT)
}

fn build_control_client_with_timeout(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(CONTROL_CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
}

async fn send_auth_required<F>(
    info: &DaemonInfo,
    build: F,
) -> Result<reqwest::Response, DaemonClientError>
where
    F: Fn(&DaemonInfo) -> reqwest::RequestBuilder,
{
    let response = send_control_request(build(info)).await?;
    if response.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(response);
    }
    let Some(refreshed) = refresh_info_for_auth_retry(info).await? else {
        return Ok(response);
    };
    send_control_request(build(&refreshed)).await
}

async fn send_control_request(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, DaemonClientError> {
    request.send().await.map_err(|error| {
        DaemonClientError::Http(crate::daemon::auth::redact_daemon_query_token(&format!(
            "failed to contact daemon: {error}"
        )))
    })
}

async fn refresh_info_for_auth_retry(
    current: &DaemonInfo,
) -> Result<Option<DaemonInfo>, DaemonClientError> {
    let refreshed = read_daemon_json().await.map_err(|error| {
        DaemonClientError::Http(format!(
            "failed to refresh daemon auth token after 401 Unauthorized: {error}"
        ))
    })?;
    Ok(refreshed.filter(|info| info.port == current.port))
}

async fn decode_json_response<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, DaemonClientError> {
    if !response.status().is_success() {
        return Err(response_status_error(response).await);
    }
    response
        .json::<T>()
        .await
        .map_err(|error| DaemonClientError::Json(format!("invalid daemon JSON: {error}")))
}

async fn decode_text_response(response: reqwest::Response) -> Result<String, DaemonClientError> {
    if !response.status().is_success() {
        return Err(response_status_error(response).await);
    }
    response.text().await.map_err(|error| {
        DaemonClientError::Http(crate::daemon::auth::redact_daemon_query_token(&format!(
            "failed to read daemon response: {error}"
        )))
    })
}

async fn response_status_error(response: reqwest::Response) -> DaemonClientError {
    let status = response.status().as_u16();
    let body = response
        .text()
        .await
        .unwrap_or_else(|error| error.to_string());
    let body = crate::daemon::auth::redact_daemon_query_token(&body);
    let body = if status == reqwest::StatusCode::UNAUTHORIZED.as_u16() {
        let body = body.trim();
        if body.is_empty() {
            "Unauthorized: daemon auth token is missing, stale, or invalid".to_string()
        } else {
            format!("Unauthorized: daemon auth token is missing, stale, or invalid ({body})")
        }
    } else {
        body
    };
    DaemonClientError::Status {
        status,
        body,
    }
}

async fn ensure_daemon_running_with_starter<F>(
    nonce: Option<String>,
    starter: F,
) -> Result<DaemonInfo, String>
where
    F: FnOnce(Option<&str>) -> Result<Option<tokio::process::Child>, String>,
{
    match read_daemon_json().await {
        Ok(Some(info)) => match ping_daemon(&info).await {
            DaemonPingStatus::Alive => {
                return Ok(info);
            }
            DaemonPingStatus::NotRunning {
                ..
            } => {}
            DaemonPingStatus::Error {
                message,
            } => {
                return Err(format!("daemon reachable but unhealthy: {message}"));
            }
        },
        Ok(None) => {}
        Err(error) => return Err(error.to_string()),
    }
    let path = crate::daemon::paths::daemon_json_path();
    let (_watcher, mut revisions) = watch_discovery_file(&path).await?;
    let mut child = starter(nonce.as_deref())?;
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            if let Some(info) = read_daemon_json_path(&path).await.map_err(|error| error.to_string())? {
                if nonce.is_none() || info.launch_nonce == nonce {
                    return match ping_daemon(&info).await {
                        DaemonPingStatus::Alive => Ok(info),
                        failure => Err(failure.message().unwrap_or("daemon startup failed").to_owned()),
                    };
                }
            }
            tokio::select! {
                result = revisions.changed() => { result.map_err(|_| "daemon discovery watcher closed".to_owned())?; }
                result = async {
                    match &mut child { Some(child) => child.wait().await, None => std::future::pending().await }
                } => return Err(format!("daemon exited before publishing readiness: {result:?}")),
            }
        }
    }).await.map_err(|_| "daemon did not become ready before timeout".to_owned())?
}

async fn watch_discovery_file(
    path: &Path,
) -> Result<
    (
        notify::RecommendedWatcher,
        tokio::sync::watch::Receiver<u64>,
    ),
    String,
> {
    use notify::Watcher;
    let parent = path
        .parent()
        .ok_or_else(|| "invalid daemon discovery path".to_owned())?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| e.to_string())?;
    let expected = path.to_path_buf();
    let (tx, rx) = tokio::sync::watch::channel(0u64);
    let mut watcher =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
            Ok(event) if concerns_discovery_file(&event, &expected) => {
                tx.send_modify(|n| *n = n.wrapping_add(1))
            }
            Err(_) => tx.send_modify(|n| *n = n.wrapping_add(1)),
            _ => {}
        })
        .map_err(|e| format!("failed to initialize daemon discovery watcher: {e}"))?;
    watcher
        .watch(parent, notify::RecursiveMode::NonRecursive)
        .map_err(|e| format!("failed to watch daemon discovery file: {e}"))?;
    Ok((watcher, rx))
}

/// Whether an event of the non-recursive watch on the discovery file's directory names the
/// discovery file. Every event path is that directory or one of its entries, so compare entry
/// names: FSEvents (macOS) reports canonical paths, `/private/var/...` for a discovery file
/// configured under `/var/...`, which never equal the configured path.
fn concerns_discovery_file(event: &notify::Event, discovery_path: &Path) -> bool {
    let name = discovery_path.file_name();
    event
        .paths
        .iter()
        .any(|path| name.is_some() && path.file_name() == name)
}

pub(super) const LOCAL_START: &str = "REFACT_DAEMON_LOCAL_START";

pub(super) async fn start_local_daemon() -> Result<DaemonInfo, String> {
    ensure_daemon_running_with_starter(Some(uuid::Uuid::new_v4().to_string()), |nonce| {
        spawn_daemon(nonce, true)
    })
    .await
}

fn spawn_detached_daemon(nonce: Option<&str>) -> Result<Option<tokio::process::Child>, String> {
    spawn_daemon(nonce, false)
}

fn spawn_daemon(
    nonce: Option<&str>,
    local_only: bool,
) -> Result<Option<tokio::process::Child>, String> {
    let exe =
        std::env::current_exe().map_err(|error| format!("failed to find current exe: {error}"))?;
    let mut command = Command::new(exe);
    command
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if local_only {
        command.env(LOCAL_START, "1");
    }
    if let Some(nonce) = nonce {
        command.env("REFACT_DAEMON_LAUNCH_NONCE", nonce);
    }
    #[cfg(windows)]
    isolate_launcher_pipes().map_err(|error| format!("cannot isolate launcher pipes: {error}"))?;
    configure_detached(&mut command);
    tokio::process::Command::from(command)
        .spawn()
        .map(Some)
        .map_err(|error| format!("failed to spawn daemon: {error}"))
}

#[cfg(unix)]
fn configure_detached(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
fn isolate_launcher_pipes() -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};

    // NUL stdio on the detached daemon does not exclude other inheritable handles.
    // Clear inheritance without closing the CLI streams or toggling flags back
    // while another spawn could be in progress.
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if !handle.is_null()
            && unsafe { GetFileType(handle) } == FILE_TYPE_PIPE
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn configure_detached(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x00000008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(any(unix, windows)))]
fn configure_detached(_: &mut Command) {}

async fn wait_until_dead(info: &DaemonInfo, timeout: Duration) -> Result<(), String> {
    let path = crate::daemon::paths::daemon_json_path();
    let (_watcher, mut revisions) = watch_discovery_file(&path).await?;
    tokio::time::timeout(timeout, async {
        loop {
            let current = read_daemon_json_path(&path)
                .await
                .map_err(|error| error.to_string())?;
            if current.is_none_or(|current| {
                current.pid != info.pid
                    || current.started_at_ms != info.started_at_ms
                    || current.launch_nonce != info.launch_nonce
            }) {
                return Ok(());
            }
            revisions
                .changed()
                .await
                .map_err(|_| "daemon discovery watcher closed".to_owned())?;
        }
    })
    .await
    .map_err(|_| "daemon did not shut down before timeout".to_owned())?
}

async fn post_shutdown(info: &DaemonInfo, reason: &str) -> Result<(), String> {
    post_json::<_, Value>(
        info,
        "/daemon/v1/shutdown",
        &serde_json::json!({"reason": reason}),
    )
    .await
    .map(|_| ())
    .map_err(|error| match error {
        DaemonClientError::Http(message) => format!("failed to request daemon shutdown: {message}"),
        DaemonClientError::Status {
            status,
            body,
        } => {
            format!("daemon shutdown failed with status {status}: {body}")
        }
        DaemonClientError::Json(message) => message,
    })
}

pub(crate) fn version_is_older(current: &str, mine: &str) -> bool {
    compare_versions(current, mine) == Ordering::Less
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use serial_test::serial;

    struct EnvGuard {
        daemon_dir: Option<std::ffi::OsString>,
        cache: Option<std::ffi::OsString>,
        config: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(cache: &std::path::Path, config: &std::path::Path) -> Self {
            // Core honours the daemon root overrides only in test mode.
            refact_lsp::test_mode::activate();
            let guard = Self {
                daemon_dir: std::env::var_os(crate::daemon::paths::DAEMON_DIR_ENV),
                cache: std::env::var_os("REFACT_DAEMON_CACHE_DIR"),
                config: std::env::var_os("REFACT_DAEMON_CONFIG_DIR"),
            };
            std::env::set_var(crate::daemon::paths::DAEMON_DIR_ENV, cache.join("daemon"));
            std::env::set_var("REFACT_DAEMON_CACHE_DIR", cache);
            std::env::set_var("REFACT_DAEMON_CONFIG_DIR", config);
            guard
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in [
                (crate::daemon::paths::DAEMON_DIR_ENV, self.daemon_dir.take()),
                ("REFACT_DAEMON_CACHE_DIR", self.cache.take()),
                ("REFACT_DAEMON_CONFIG_DIR", self.config.take()),
            ] {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    #[serial(daemon)]
    fn client_fixtures_isolate_and_restore_inherited_discovery() {
        let parent = tempfile::tempdir().unwrap();
        let child = tempfile::tempdir().unwrap();
        let _parent = EnvGuard::set(parent.path(), parent.path());
        let inherited = parent.path().join("outer-daemon");
        std::env::set_var(crate::daemon::paths::DAEMON_DIR_ENV, &inherited);
        {
            let _child = EnvGuard::set(child.path(), child.path());
            assert_eq!(
                crate::daemon::paths::daemon_json_path(),
                child.path().join("daemon/daemon.json")
            );
        }
        assert_eq!(crate::daemon::paths::daemon_dir(), inherited);
    }

    #[test]
    fn control_client_builds_with_bounded_timeouts() {
        // Windows reports a refused loopback connect after about two seconds; the connect
        // bound must outlast it there (see `ping_daemon_reports_a_refused_port_as_not_running`).
        #[cfg(windows)]
        assert_eq!(CONTROL_CONNECT_TIMEOUT, Duration::from_secs(5));
        #[cfg(not(windows))]
        assert_eq!(CONTROL_CONNECT_TIMEOUT, Duration::from_secs(2));
        assert_eq!(CONTROL_TOTAL_TIMEOUT, Duration::from_secs(10));
        assert_eq!(CONTROL_READINESS_TIMEOUT, Duration::from_secs(125));
        assert_eq!(
            control_timeout_for_path(&reqwest::Method::GET, "/daemon/v1/projects/open"),
            ControlRequestTimeout::Short
        );
        assert_eq!(
            control_timeout_for_path(&reqwest::Method::POST, "/daemon/v1/projects/open"),
            ControlRequestTimeout::Readiness
        );
        assert_eq!(
            control_timeout_for_path(&reqwest::Method::POST, "/daemon/v1/projects/p/restart"),
            ControlRequestTimeout::Readiness
        );
        let _ = build_control_client().unwrap();
        let _ = build_readiness_control_client().unwrap();
        assert!(std::ptr::eq(control_client(), control_client()));
        assert!(std::ptr::eq(
            readiness_control_client(),
            readiness_control_client()
        ));
    }

    #[test]
    fn daemon_needs_upgrade_detects_older_version() {
        let mut info = daemon_info(8488, None);
        info.version = "0.0.1".to_string();
        assert!(daemon_needs_upgrade(&info, refact_lsp::version::VERSION));
        assert!(daemon_upgrade_is_enabled(
            DaemonUpgradeReason::OlderVersion,
            true,
            true
        ));
    }

    #[test]
    fn daemon_needs_upgrade_keeps_newer_version() {
        let mut info = daemon_info(8488, None);
        info.version = "999.0.0".to_string();
        info.executable_sha256 = Some("differs-from-current".to_string());
        assert!(!daemon_needs_upgrade(&info, refact_lsp::version::VERSION));
    }

    #[test]
    fn daemon_needs_upgrade_same_version_without_hash_is_kept() {
        let info = daemon_info(8488, None);
        assert!(!daemon_needs_upgrade(&info, refact_lsp::version::VERSION));
    }

    #[test]
    fn daemon_needs_upgrade_same_version_same_hash_is_kept() {
        let mut info = daemon_info(8488, None);
        info.executable_sha256 = crate::daemon::state::current_executable_sha256();
        assert!(info.executable_sha256.is_some());
        assert!(!daemon_needs_upgrade(&info, refact_lsp::version::VERSION));
    }

    #[test]
    fn daemon_needs_upgrade_same_version_different_hash_upgrades() {
        let mut info = daemon_info(8488, None);
        info.executable_sha256 = Some("0".repeat(64));
        assert_eq!(
            daemon_needs_upgrade(&info, refact_lsp::version::VERSION),
            !cfg!(debug_assertions)
        );
        assert_eq!(
            daemon_upgrade_reason(&info, refact_lsp::version::VERSION),
            Some(DaemonUpgradeReason::SameVersionDifferentExecutable)
        );
    }

    #[test]
    fn daemon_needs_upgrade_same_version_different_hash_upgrades_in_release() {
        assert!(daemon_upgrade_is_enabled(
            DaemonUpgradeReason::SameVersionDifferentExecutable,
            false,
            false
        ));
    }

    #[test]
    fn daemon_needs_upgrade_same_version_different_hash_keeps_debug_daemon() {
        assert!(!daemon_upgrade_is_enabled(
            DaemonUpgradeReason::SameVersionDifferentExecutable,
            true,
            false
        ));
    }

    #[test]
    #[serial(daemon)]
    fn daemon_needs_upgrade_same_version_different_hash_honors_opt_out() {
        let previous = std::env::var_os(DAEMON_NO_UPGRADE_ENV);
        std::env::set_var(DAEMON_NO_UPGRADE_ENV, "1");

        assert!(daemon_hash_upgrade_opted_out());
        assert!(!daemon_upgrade_is_enabled(
            DaemonUpgradeReason::SameVersionDifferentExecutable,
            false,
            daemon_hash_upgrade_opted_out()
        ));

        if let Some(previous) = previous {
            std::env::set_var(DAEMON_NO_UPGRADE_ENV, previous);
        } else {
            std::env::remove_var(DAEMON_NO_UPGRADE_ENV);
        }
    }

    #[tokio::test]
    async fn read_daemon_json_path_reports_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.json");
        tokio::fs::write(&path, b"not json").await.unwrap();
        let error = read_daemon_json_path(&path).await.unwrap_err();
        assert!(matches!(error, DaemonInfoReadError::Corrupt { .. }));
        assert!(error.to_string().contains("daemon info corrupt at"));
        assert!(error.to_string().contains(&path.display().to_string()));
    }

    fn daemon_info(port: u16, auth_token: Option<&str>) -> DaemonInfo {
        DaemonInfo {
            pid: 1,
            port,
            bind: "127.0.0.1".to_string(),
            https_bind: None,
            version: refact_lsp::version::VERSION.to_string(),
            executable_sha256: None,
            launch_nonce: None,
            auth_token: auth_token.map(str::to_string),
            started_at_ms: 0,
            hostname_local: "test.local".to_string(),
            urls: crate::daemon::state::DaemonUrls {
                loopback: format!("http://127.0.0.1:{port}"),
                mdns: String::new(),
                https: None,
            },
        }
    }

    fn auth_header(headers: &axum::http::HeaderMap) -> Option<String> {
        headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    }

    fn hello_fixture() -> axum::response::Response {
        use axum::response::IntoResponse;
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            "data:{\"v\":1,\"topic\":\"_bus\",\"type\":\"hello\",\"payload\":{\"connection_id\":\"test\",\"identity\":{\"kind\":\"daemon\",\"instance_id\":\"daemon-test\"},\"heartbeat_interval_ms\":15000,\"heartbeat_deadline_ms\":45000}}\n\n",
        ).into_response()
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn auth_required_request_retries_once_after_daemon_json_token_refresh() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(cache_dir.path(), config_dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let route_seen = seen.clone();
        let app = axum::Router::new()
            .route(
                "/daemon/v1/event-bus",
                axum::routing::get(|| async { hello_fixture() }),
            )
            .route(
                "/daemon/v1/projects/open",
                axum::routing::post(move |headers: axum::http::HeaderMap| {
                    let route_seen = route_seen.clone();
                    async move {
                        let auth = auth_header(&headers);
                        route_seen.lock().unwrap().push(auth.clone());
                        if auth.as_deref() == Some("Bearer new") {
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({"project_id": "p"})),
                            )
                        } else {
                            (
                                axum::http::StatusCode::UNAUTHORIZED,
                                axum::Json(serde_json::json!({"error": "Unauthorized"})),
                            )
                        }
                    }
                }),
            );
        let server = axum::Server::from_tcp(listener.into_std().unwrap())
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(server);
        let old_info = daemon_info(port, Some("old"));
        crate::daemon::state::write_daemon_info_atomic(
            &crate::daemon::paths::daemon_json_path(),
            &daemon_info(port, Some("new")),
        )
        .await
        .unwrap();

        assert!(ping_daemon(&old_info).await.is_alive());
        let value: Value = post_json(
            &old_info,
            "/daemon/v1/projects/open",
            &serde_json::json!({"root": "/tmp/project"}),
        )
        .await
        .unwrap();

        assert_eq!(value["project_id"], "p");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                Some("Bearer old".to_string()),
                Some("Bearer new".to_string())
            ]
        );
        task.abort();
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn shutdown_retries_once_after_daemon_json_token_refresh() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(cache_dir.path(), config_dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let route_seen = seen.clone();
        let app = axum::Router::new().route(
            "/daemon/v1/shutdown",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let route_seen = route_seen.clone();
                async move {
                    let auth = auth_header(&headers);
                    route_seen.lock().unwrap().push(auth.clone());
                    if auth.as_deref() == Some("Bearer new") {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({"ok": true})),
                        )
                    } else {
                        (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({"error": "Unauthorized"})),
                        )
                    }
                }
            }),
        );
        let server = axum::Server::from_tcp(listener.into_std().unwrap())
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(server);
        let old_info = daemon_info(port, Some("old"));
        crate::daemon::state::write_daemon_info_atomic(
            &crate::daemon::paths::daemon_json_path(),
            &daemon_info(port, Some("new")),
        )
        .await
        .unwrap();

        shutdown_daemon(&old_info, "upgrade").await.unwrap();

        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                Some("Bearer old".to_string()),
                Some("Bearer new".to_string())
            ]
        );
        task.abort();
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn auth_required_request_retries_at_most_once() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(cache_dir.path(), config_dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let route_seen = seen.clone();
        let app = axum::Router::new().route(
            "/daemon/v1/projects",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let route_seen = route_seen.clone();
                async move {
                    route_seen.lock().unwrap().push(auth_header(&headers));
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({"error": "Unauthorized"})),
                    )
                }
            }),
        );
        let server = axum::Server::from_tcp(listener.into_std().unwrap())
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(server);
        let old_info = daemon_info(port, Some("old"));
        crate::daemon::state::write_daemon_info_atomic(
            &crate::daemon::paths::daemon_json_path(),
            &daemon_info(port, Some("new")),
        )
        .await
        .unwrap();

        let error = get_json::<Value>(&old_info, "/daemon/v1/projects")
            .await
            .unwrap_err();

        assert!(matches!(
            &error,
            DaemonClientError::Status {
                status: 401,
                ..
            }
        ));
        assert!(error.to_string().contains("stale, or invalid"));
        assert_eq!(seen.lock().unwrap().len(), 2);
        task.abort();
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn auth_required_request_does_not_retry_port_mismatch() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(cache_dir.path(), config_dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(0usize));
        let route_seen = seen.clone();
        let app = axum::Router::new().route(
            "/daemon/v1/projects",
            axum::routing::get(move || {
                let route_seen = route_seen.clone();
                async move {
                    *route_seen.lock().unwrap() += 1;
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({"error": "Unauthorized"})),
                    )
                }
            }),
        );
        let server = axum::Server::from_tcp(listener.into_std().unwrap())
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(server);
        let old_info = daemon_info(port, Some("old"));
        crate::daemon::state::write_daemon_info_atomic(
            &crate::daemon::paths::daemon_json_path(),
            &daemon_info(port.wrapping_add(1), Some("new")),
        )
        .await
        .unwrap();

        let error = get_json::<Value>(&old_info, "/daemon/v1/projects")
            .await
            .unwrap_err();

        assert!(matches!(
            &error,
            DaemonClientError::Status {
                status: 401,
                ..
            }
        ));
        assert_eq!(*seen.lock().unwrap(), 1);
        task.abort();
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn auth_required_request_does_not_retry_missing_daemon_json() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(cache_dir.path(), config_dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(0usize));
        let route_seen = seen.clone();
        let app = axum::Router::new().route(
            "/daemon/v1/projects",
            axum::routing::get(move || {
                let route_seen = route_seen.clone();
                async move {
                    *route_seen.lock().unwrap() += 1;
                    (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({"error": "Unauthorized"})),
                    )
                }
            }),
        );
        let server = axum::Server::from_tcp(listener.into_std().unwrap())
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(server);
        let old_info = daemon_info(port, Some("old"));

        let error = get_json::<Value>(&old_info, "/daemon/v1/projects")
            .await
            .unwrap_err();

        assert!(matches!(
            &error,
            DaemonClientError::Status {
                status: 401,
                ..
            }
        ));
        assert_eq!(*seen.lock().unwrap(), 1);
        task.abort();
    }

    #[tokio::test]
    async fn ping_daemon_sends_bearer_token() {
        use axum::response::IntoResponse;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let route_seen = seen.clone();
        let app = axum::Router::new().route(
            "/daemon/v1/event-bus",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let route_seen = route_seen.clone();
                async move {
                    let auth = auth_header(&headers);
                    route_seen.lock().unwrap().push(auth.clone());
                    match auth.as_deref() {
                        Some("Bearer secret") => hello_fixture(),
                        Some("Bearer unavailable") => {
                            axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                        }
                        _ => axum::http::StatusCode::UNAUTHORIZED.into_response(),
                    }
                }
            }),
        );
        let server = axum::Server::from_tcp(listener.into_std().unwrap())
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(server);

        assert!(ping_daemon(&daemon_info(port, Some("secret")))
            .await
            .is_alive());
        assert_eq!(
            ping_daemon(&daemon_info(port, Some("wrong"))).await,
            DaemonPingStatus::Error {
                message: "request failed with status 401: ".into(),
            },
        );
        assert_eq!(
            ping_daemon(&daemon_info(port, Some("unavailable"))).await,
            DaemonPingStatus::Error {
                message: "request failed with status 503: ".into(),
            },
        );
        let mut mismatched = daemon_info(port, Some("secret"));
        mismatched.launch_nonce = Some("different-launch".into());
        assert_eq!(
            ping_daemon(&mismatched).await,
            DaemonPingStatus::Error {
                message: "daemon event-bus identity does not match discovery record".into(),
            },
        );
        assert_eq!(
            *seen.lock().unwrap(),
            ["secret", "wrong", "unavailable", "secret"]
                .map(|token| Some(format!("Bearer {token}"))),
        );
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn ping_daemon_does_not_classify_post_connect_failures_as_stale() {
        use crate::daemon::chat_client::CHAT_REQUEST_TIMEOUT;
        use tokio::io::AsyncReadExt;

        for keep_open in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut info = daemon_info(listener.local_addr().unwrap().port(), None);
            info.pid = 0;
            let probe = tokio::spawn(async move { ping_daemon(&info).await });
            let socket = tokio::time::timeout(Duration::from_secs(5), async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                    assert!(request.len() <= 16 * 1024);
                }
                assert!(request.starts_with(b"GET /daemon/v1/event-bus HTTP/1.1\r\n"));
                socket
            })
            .await
            .expect("fixture must accept and read the probe request");

            let status = if keep_open {
                tokio::time::pause();
                tokio::time::advance(CHAT_REQUEST_TIMEOUT).await;
                let status = tokio::time::timeout(Duration::from_secs(5), probe)
                    .await
                    .expect("probe must time out while the peer is still connected")
                    .unwrap();
                tokio::time::resume();
                drop(socket);
                assert!(status.message().unwrap().contains("request timed out"));
                status
            } else {
                drop(socket);
                tokio::time::timeout(Duration::from_secs(5), probe)
                    .await
                    .unwrap()
                    .unwrap()
            };
            assert!(matches!(status, DaemonPingStatus::Error { message }
                if message.starts_with("failed to open event bus:")));
        }
    }

    #[tokio::test]
    async fn ping_daemon_classifies_malformed_json_as_live_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/daemon/v1/event-bus",
            axum::routing::get(|| async move { "data:not json\n\n" }),
        );
        let server = axum::Server::from_tcp(listener.into_std().unwrap())
            .unwrap()
            .serve(app.into_make_service());
        let task = tokio::spawn(server);

        let status = ping_daemon(&daemon_info(port, None)).await;

        assert!(matches!(status, DaemonPingStatus::Error { .. }));
        assert!(status
            .message()
            .unwrap_or_default()
            .contains("invalid event bus JSON"));
        task.abort();
    }

    #[tokio::test]
    async fn ping_daemon_reports_a_refused_port_as_not_running() {
        let (port, _reservation) = crate::daemon::test_support::refused_loopback_port();
        let status = ping_daemon(&daemon_info(port, None)).await;
        assert!(status.is_not_running(), "{status:?}");
    }

    #[test]
    fn discovery_events_name_the_file_under_any_spelling_of_its_directory() {
        let discovery = Path::new("/var/folders/t/T/.tmp1/daemon/daemon.json");
        let event =
            |path: &str| notify::Event::new(notify::EventKind::Any).add_path(PathBuf::from(path));
        // FSEvents (macOS) spells the directory canonically: `/var` links to `/private/var`.
        for named in [
            "/private/var/folders/t/T/.tmp1/daemon/daemon.json",
            "/var/folders/t/T/.tmp1/daemon/daemon.json",
        ] {
            assert!(concerns_discovery_file(&event(named), discovery), "{named}");
        }
        for other in [
            "/private/var/folders/t/T/.tmp1/daemon/daemon.json.tmp",
            "/private/var/folders/t/T/.tmp1/daemon",
        ] {
            assert!(
                !concerns_discovery_file(&event(other), discovery),
                "{other}"
            );
        }
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn ensure_daemon_running_finds_foreground_task_variant() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(cache_dir.path(), config_dir.path());
        let runtime_paths =
            crate::daemon::RuntimePaths::in_dir(&crate::daemon::paths::daemon_dir());
        let handle_slot = Arc::new(Mutex::new(None));
        let starter_paths = runtime_paths.clone();
        let handle_slot_for_start = handle_slot.clone();
        let info = ensure_daemon_running_with_starter(None, move |_| {
            let config = crate::daemon::config::DaemonConfig {
                bind: "127.0.0.1".to_string(),
                port: 0,
                ..crate::daemon::config::DaemonConfig::default()
            };
            let handle =
                tokio::spawn(
                    async move { crate::daemon::run_test_daemon(config, starter_paths).await },
                );
            *handle_slot_for_start.lock().unwrap() = Some(handle);
            Ok(None)
        })
        .await
        .unwrap();
        assert!(ping_daemon(&info).await.is_alive());
        post_shutdown(&info, "test").await.unwrap();
        let handle = handle_slot.lock().unwrap().take().unwrap();
        assert_eq!(handle.await.unwrap(), 0);
    }
}
