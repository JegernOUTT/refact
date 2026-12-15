use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::BoxBody;
use axum::Router;
use hyper::body::HttpBody;
use hyper::{Body, Method, Request, Response, StatusCode};
use refact_app::daemon::config::DaemonConfig;
use refact_app::daemon::events::EventBus;
use refact_app::daemon::projects::ProjectEntry;
use refact_app::daemon::state::DaemonState;
use refact_app::daemon::supervisor::{WorkerInfo, WorkerState};
use serial_test::serial;
use tempfile::{tempdir, TempDir};
use tokio::time::timeout;
use tower::ServiceExt;

struct EnvGuard {
    keys: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set() -> Option<Self> {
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
        let previous = vec![
            (
                "REFACT_DAEMON_WORKER_CMD",
                std::env::var("REFACT_DAEMON_WORKER_CMD").ok(),
            ),
            (
                "REFACT_DAEMON_SUPERVISOR_BACKOFF_MS",
                std::env::var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS").ok(),
            ),
            ("FAKE_WORKER_CRASH", std::env::var("FAKE_WORKER_CRASH").ok()),
        ];
        std::env::set_var(
            "REFACT_DAEMON_WORKER_CMD",
            shell_words::join([python.as_str(), script.to_string_lossy().as_ref()]),
        );
        std::env::set_var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1");
        std::env::remove_var("FAKE_WORKER_CRASH");
        Some(Self {
            keys: previous,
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

/// Points the home directory of this process (HOME on Unix, USERPROFILE on Windows, which is
/// what `home::home_dir()` reads) and the XDG base directories, and so those of the workers its
/// daemon starts, at a temporary home until dropped: a real worker writes its default
/// configuration there instead of the user's home. Serial tests only.
struct TempHome {
    _home: TempDir,
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl TempHome {
    fn set() -> Self {
        let home = tempfile::tempdir().unwrap();
        const HOMES: [&str; 2] = ["HOME", "USERPROFILE"];
        const KEYS: [&str; 6] = [
            "HOME",
            "USERPROFILE",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
        ];
        let previous = KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        for key in HOMES {
            std::env::set_var(key, home.path());
        }
        for key in &KEYS[HOMES.len()..] {
            std::env::remove_var(key);
        }
        Self {
            _home: home,
            previous,
        }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

struct Harness {
    _dir: TempDir,
    state: Arc<DaemonState>,
    router: Router,
    entry: ProjectEntry,
    listener: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

impl Harness {
    async fn new(name: &str) -> Self {
        Self::with_config(name, DaemonConfig::default(), None).await
    }

    async fn with_config(name: &str, config: DaemonConfig, token: Option<String>) -> Self {
        // The daemon serves here in-process: give it every runtime the binary installs.
        refact_app::install_runtimes();
        let dir = tempdir().unwrap();
        let project_root = dir.path().join(name);
        std::fs::create_dir_all(&project_root).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            token,
            dir.path().join("daemon"),
            port,
        );
        state.load_projects(dir.path().join("projects.json")).await;
        let entry = {
            let mut registry = state.projects.write().await;
            registry.open(project_root).await.unwrap()
        };
        let router = refact_app::daemon::server::make_router(state.clone(), 8488);
        let listener = serve_daemon(listener, state.clone(), port);
        Self {
            _dir: dir,
            state,
            router,
            entry,
            listener,
        }
    }

    fn v1_uri(&self, suffix: &str) -> String {
        format!("/p/{}/v1{}", self.entry.id, suffix)
    }

    async fn stop(&self) {
        self.state.supervisor.stop_all().await;
    }
}

fn signed_project_cookie(project_id: &str, token: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2_observation::Sha256>::new_from_slice(token.as_bytes()).unwrap();
    mac.update(b"refact.daemon.project-cookie.v1\0");
    mac.update(project_id.as_bytes());
    format!(
        "project:{project_id}:{}",
        hex::encode(mac.finalize().into_bytes())
    )
}

async fn send(router: Router, request: Request<Body>) -> Response<BoxBody> {
    router.oneshot(request).await.unwrap()
}

async fn json_body(response: Response<BoxBody>) -> serde_json::Value {
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn request(method: Method, uri: String) -> hyper::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "daemon")
}

async fn read_chunk<B>(body: &mut B) -> String
where
    B: HttpBody<Data = hyper::body::Bytes> + Unpin,
    B::Error: std::fmt::Debug,
{
    let chunk = timeout(Duration::from_secs(3), body.data())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&chunk).to_string()
}

async fn wait_for_live_streams(state: &DaemonState, project_id: &str, expected: u64) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let activity = state.proxy_activity(project_id).await;
        if activity.live_proxy_streams == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "live stream count did not settle"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_ready_with_new_pid(
    state: &DaemonState,
    project_id: &str,
    old_pid: u32,
) -> WorkerInfo {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(info) = state.supervisor.worker_info(project_id).await {
            if matches!(info.state, WorkerState::Ready) && info.pid != Some(old_pid) {
                return info;
            }
        }
        assert!(Instant::now() < deadline, "worker did not restart in time");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }

    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .output();
    }
}

async fn wait_for_port_closed(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            return;
        }
        assert!(Instant::now() < deadline, "worker port did not close");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_roundtrip_preserves_method_query_headers_body_and_auto_wakes() {
    let Some(_env) = EnvGuard::set() else {
        return;
    };
    let harness = Harness::new("roundtrip-project").await;
    assert!(harness
        .state
        .supervisor
        .worker_info(&harness.entry.id)
        .await
        .is_none());

    let response = send(
        harness.router.clone(),
        request(
            Method::POST,
            harness.v1_uri("/echo?name=refact&space=a%20b"),
        )
        .header("x-custom", "kept")
        .header("connection", "x-hop")
        .header("x-hop", "stripped")
        .body(Body::from("hello proxy"))
        .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-hop-test").unwrap(), "visible");
    assert!(response.headers().get("x-hidden").is_none());
    let body = json_body(response).await;
    assert_eq!(body["method"], "POST");
    assert!(
        body["path"] == "/v1/echo?name=refact&space=a%20b"
            || body["path"] == "/v1/echo?name=refact&space=a+b"
    );
    assert_eq!(body["headers"]["x-custom"], "kept");
    assert_eq!(body["headers"]["x-refact-project-id"], harness.entry.id);
    assert!(body["headers"].get("x-hop").is_none());
    assert_eq!(body["body_text"], "hello proxy");
    assert_eq!(body["body_len"], 11);
    assert_eq!(
        harness
            .state
            .supervisor
            .worker_info(&harness.entry.id)
            .await
            .unwrap()
            .state,
        WorkerState::Ready
    );
    assert!(
        harness
            .state
            .proxy_activity(&harness.entry.id)
            .await
            .last_proxy_activity_ms
            > 0
    );
    assert_eq!(
        harness
            .state
            .proxy_activity(&harness.entry.id)
            .await
            .live_proxy_streams,
        0
    );

    let echoed = send(
        harness.router.clone(),
        Request::builder()
            .uri(harness.v1_uri("/echo/after-wake"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(echoed.status(), StatusCode::OK);
    let echoed = json_body(echoed).await;
    assert_eq!(echoed["method"], "GET");
    assert_eq!(echoed["path"], "/v1/echo/after-wake");
    assert_eq!(echoed["headers"]["x-refact-project-id"], harness.entry.id);

    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_replaces_a_client_forward_marker_and_admits_a_lan_gui_to_a_real_worker() {
    let _home = TempHome::set();
    let _env = EnvGuard::set().expect("python3 test tools are required");
    std::env::set_var(
        "REFACT_DAEMON_WORKER_CMD",
        shell_words::quote(env!("CARGO_BIN_EXE_refact-lsp")).into_owned(),
    );
    let mut config = DaemonConfig::default();
    config.bind = "0.0.0.0".into();
    config.auth.enabled = true;
    config.auth.token = Some("daemon-test-token".into());
    let harness = Harness::with_config(
        "browser-origin-project",
        config,
        Some("daemon-test-token".into()),
    )
    .await;
    let release = serde_json::json!({"runtime_id": "r", "tab_id": "t", "viewer_id": "v"});
    let response = send(
        harness.router.clone(),
        Request::post(harness.v1_uri("/browser/project/viewer/release"))
            .header("host", "devbox.lan:8488")
            .header("origin", "http://devbox.lan:8488")
            .header("content-type", "application/json")
            .header("authorization", "Bearer daemon-test-token")
            .header("x-refact-worker-forward", "forged-marker")
            .body(Body::from(release.to_string()))
            .unwrap(),
    )
    .await;
    let worker = harness
        .state
        .supervisor
        .worker_info(&harness.entry.id)
        .await
        .expect("the daemon starts an owned worker");
    let forwarded_status = response.status();
    let forwarded = hyper::body::to_bytes(response.into_body()).await.unwrap();
    let direct = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!(
            "http://127.0.0.1:{}/v1/browser/project/viewer/release",
            worker.http_port
        ))
        .header("host", "devbox.lan:8488")
        .header("origin", "http://devbox.lan:8488")
        .header("content-type", "application/json")
        .header("x-refact-worker-forward", "forged-marker")
        .body(release.to_string())
        .send()
        .await
        .unwrap();
    let direct_status = direct.status().as_u16();
    let direct: serde_json::Value = direct.json().await.unwrap();
    harness.stop().await;
    assert_eq!(
        forwarded_status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&forwarded)
    );
    assert_eq!(direct_status, 403);
    assert_eq!(direct["code"], "untrusted_caller");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn loopback_daemon_refuses_originless_browser_host_before_waking_worker() {
    let _env = EnvGuard::set().expect("python3 test tools are required");
    let mut config = DaemonConfig::default();
    config.auth.enabled = true;
    let harness = Harness::with_config(
        "browser-host-boundary",
        config,
        Some("harness-token".into()),
    )
    .await;
    let get = Request::get(harness.v1_uri("/browser/project/favicon"))
        .header("host", "evil.example:8488")
        .header("referer", "http://evil.example:8488/page")
        .body(Body::empty())
        .unwrap();
    let post = Request::post(harness.v1_uri("/browser/project/navigate"))
        .header("host", "evil.example:8488")
        .header("origin", "http://evil.example:8488")
        .header("authorization", "Bearer harness-token")
        .body(Body::from("{}"))
        .unwrap();
    let mut requests = vec![(get, StatusCode::FORBIDDEN), (post, StatusCode::FORBIDDEN)];
    for (path, expected) in [
        (
            "/x/../browser/project/downloads/content",
            StatusCode::FORBIDDEN,
        ),
        (
            "/./browser/project/downloads/content",
            StatusCode::FORBIDDEN,
        ),
        (
            "/x/%2e%2e/browser/project/downloads/content",
            StatusCode::FORBIDDEN,
        ),
        (
            "//browser/project/downloads/content",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/browser%2fproject/downloads/content",
            StatusCode::BAD_REQUEST,
        ),
    ] {
        requests.push((
            Request::get(harness.v1_uri(path))
                .header("host", "evil.example:8488")
                .header("referer", "http://evil.example:8488/page")
                .body(Body::empty())
                .unwrap(),
            expected,
        ));
    }
    let mut replies = Vec::new();
    for (request, expected) in requests {
        let path = request.uri().path().to_owned();
        let response = send(harness.router.clone(), request).await;
        replies.push((
            path,
            expected,
            response.status(),
            hyper::body::to_bytes(response.into_body()).await.unwrap(),
        ));
    }
    let worker = harness
        .state
        .supervisor
        .worker_info(&harness.entry.id)
        .await;
    harness.stop().await;
    for (path, expected, status, body) in replies {
        assert_eq!(status, expected, "{path}: {body:?}");
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if expected == StatusCode::FORBIDDEN {
            assert_eq!(body["code"], "untrusted_caller", "{path}");
        } else {
            assert_eq!(body["error"], "invalid worker request URL", "{path}");
        }
    }
    assert!(worker.is_none(), "guard must run before worker wake");
}

const LAN_TOKEN: &str = "lan-daemon-token";
const LAN_BASIC: &str = "Basic bGFuLXVzZXI6bGFuLXBhc3M=";

fn lan_daemon_config() -> DaemonConfig {
    let mut config = DaemonConfig::default();
    config.bind = "0.0.0.0".into();
    config.port = 0;
    config.auth.enabled = true;
    config.auth.token = Some(LAN_TOKEN.into());
    config.auth.username = Some("lan-user".into());
    config.auth.password = Some("lan-pass".into());
    config
}

fn from_peer(mut request: Request<Body>, peer: &str) -> Request<Body> {
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        peer.parse::<std::net::SocketAddr>().unwrap(),
    ));
    request
}

fn listens_on_loopback(config: &DaemonConfig) -> bool {
    refact_app::daemon::server::bind_listener(config)
        .unwrap()
        .local_addr()
        .unwrap()
        .ip()
        .is_loopback()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn wildcard_bind_without_auth_listens_on_loopback_and_applies_the_host_rule() {
    let _env = EnvGuard::set().expect("python3 test tools are required");
    let mut config = DaemonConfig::default();
    config.bind = "0.0.0.0".into();
    config.port = 0;
    let loopback_listener = listens_on_loopback(&config);
    let harness = Harness::with_config("wildcard-bind-no-auth", config, None).await;
    let favicon = |host: &str| {
        Request::get(harness.v1_uri("/browser/project/favicon?runtime_id=r&tab_id=t&rev=1"))
            .header("host", host.to_owned())
            .header("referer", format!("http://{host}/page"))
            .body(Body::empty())
            .unwrap()
    };
    let rebinding = send(harness.router.clone(), favicon("evil.example:8488")).await;
    let rebinding_status = rebinding.status();
    let rebinding_body = hyper::body::to_bytes(rebinding.into_body()).await.unwrap();
    let woken = harness
        .state
        .supervisor
        .worker_info(&harness.entry.id)
        .await
        .is_some();
    let local = send(harness.router.clone(), favicon("127.0.0.1:8488")).await;
    let local_status = local.status();
    harness.stop().await;
    assert!(
        loopback_listener,
        "a wildcard bind without LAN auth must fall back to a loopback listener"
    );
    assert_eq!(
        rebinding_status,
        StatusCode::FORBIDDEN,
        "{rebinding_body:?}"
    );
    let error: serde_json::Value = serde_json::from_slice(&rebinding_body).unwrap();
    assert_eq!(error["code"], "untrusted_caller");
    assert!(!woken, "the Host rule must run before the worker wakes");
    assert_eq!(
        local_status,
        StatusCode::NOT_FOUND,
        "a loopback Host still reaches the worker"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn lan_daemon_refuses_a_rebinding_host_from_a_loopback_peer_without_valid_credentials() {
    let _env = EnvGuard::set().expect("python3 test tools are required");
    let config = lan_daemon_config();
    let loopback_listener = listens_on_loopback(&config);
    let harness = Harness::with_config("lan-rebinding", config, Some(LAN_TOKEN.into())).await;
    let favicon = |host: &str, authorization: Option<&str>| {
        let mut builder =
            Request::get(harness.v1_uri("/browser/project/favicon?runtime_id=r&tab_id=t&rev=1"))
                .header("host", host.to_owned())
                .header("referer", format!("http://{host}/page"));
        if let Some(authorization) = authorization {
            builder = builder.header("authorization", authorization.to_owned());
        }
        from_peer(builder.body(Body::empty()).unwrap(), "127.0.0.1:41000")
    };
    let mut denied = Vec::new();
    for (host, authorization) in [
        ("evil.example:8488", None),
        ("evil.example:8488", Some("Bearer wrong-token")),
        ("192.168.1.5:8488", None),
    ] {
        let response = send(harness.router.clone(), favicon(host, authorization)).await;
        let status = response.status();
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        denied.push((host, authorization, status, body));
    }
    let woken = harness
        .state
        .supervisor
        .worker_info(&harness.entry.id)
        .await
        .is_some();
    let mut admitted = Vec::new();
    for (host, authorization) in [
        ("evil.example:8488", Some("Bearer lan-daemon-token")),
        ("evil.example:8488", Some(LAN_BASIC)),
        ("127.0.0.1:8488", None),
        ("localhost:8488", None),
        ("[::1]:8488", None),
    ] {
        let response = send(harness.router.clone(), favicon(host, authorization)).await;
        admitted.push((host, authorization, response.status()));
    }
    harness.stop().await;
    assert!(
        !loopback_listener,
        "a LAN daemon with credentials listens on every interface"
    );
    for (host, authorization, status, body) in denied {
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{host} {authorization:?}: {body:?}"
        );
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            error["code"], "untrusted_caller",
            "{host} {authorization:?}"
        );
    }
    assert!(!woken, "the Host rule must run before the worker wakes");
    for (host, authorization, status) in admitted {
        assert_eq!(status, StatusCode::NOT_FOUND, "{host} {authorization:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn lan_daemon_admits_an_authenticated_remote_peer_with_a_lan_host() {
    let _env = EnvGuard::set().expect("python3 test tools are required");
    let harness = Harness::with_config(
        "lan-remote-gui",
        lan_daemon_config(),
        Some(LAN_TOKEN.into()),
    )
    .await;
    let browser_request = |authorization: Option<&str>| {
        let mut builder = Request::post(harness.v1_uri("/browser/project/navigate"))
            .header("host", "devbox.lan:8488")
            .header("origin", "http://devbox.lan:8488");
        if let Some(authorization) = authorization {
            builder = builder.header("authorization", authorization.to_owned());
        }
        from_peer(builder.body(Body::from("{}")).unwrap(), "192.0.2.7:51234")
    };
    let mut replies = Vec::new();
    for authorization in [Some("Bearer lan-daemon-token"), Some(LAN_BASIC), None] {
        let response = send(harness.router.clone(), browser_request(authorization)).await;
        replies.push((authorization, response.status()));
    }
    harness.stop().await;
    assert_eq!(
        replies,
        vec![
            (Some("Bearer lan-daemon-token"), StatusCode::NOT_FOUND),
            (Some(LAN_BASIC), StatusCode::NOT_FOUND),
            (None, StatusCode::UNAUTHORIZED),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn percent_encoded_non_browser_paths_are_forwarded_unchanged() {
    let _env = EnvGuard::set().expect("python3 test tools are required");
    let harness = Harness::new("percent-encoded-paths").await;
    let mut replies = Vec::new();
    for path in [
        "/echo/a%20b%2Fc%25d",
        "/echo/browser%2Fproject/x",
        "/echo/gui%2Fsubscribe",
        "/echo/%C3%A9%2Fv1",
    ] {
        let response = send(
            harness.router.clone(),
            request(Method::GET, harness.v1_uri(path))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let status = response.status();
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        replies.push((path, status, body));
    }
    harness.stop().await;
    for (path, status, body) in replies {
        assert_eq!(status, StatusCode::OK, "{path}: {body:?}");
        let echoed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(echoed["path"], format!("/v1{path}"), "{path}");
    }
}

fn use_browser_echo_worker(dir: &std::path::Path) {
    let script = dir.join("browser_echo_worker.py");
    let worker_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests");
    std::fs::write(
        &script,
        format!(
            r#"import sys
sys.dont_write_bytecode = True
sys.path.insert(0, {worker_dir:?})
import fake_worker
handler = fake_worker.WorkerHandler
def echoing(original):
    def routed(self):
        path = self.path.split('?')[0]
        if path.startswith('/v1/browser/project/'):
            length = int(self.headers.get('content-length', '0') or '0')
            self.send_echo(self.rfile.read(length))
        else:
            original(self)
    return routed
handler.do_GET = echoing(handler.do_GET)
handler.do_POST = echoing(handler.do_POST)
fake_worker.main()
"#,
            worker_dir = worker_dir.to_string_lossy(),
        ),
    )
    .unwrap();
    let python = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".to_string());
    std::env::set_var(
        "REFACT_DAEMON_WORKER_CMD",
        shell_words::join([python.as_str(), script.to_string_lossy().as_ref()]),
    );
}

fn serve_daemon(
    listener: std::net::TcpListener,
    state: Arc<DaemonState>,
    port: u16,
) -> tokio::task::JoinHandle<()> {
    let router = refact_app::daemon::server::make_router(state.clone(), port);
    let mut shutdown = state.shutdown_receiver();
    tokio::spawn(async move {
        hyper::Server::from_tcp(listener)
            .unwrap()
            .serve(router.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .with_graceful_shutdown(async move {
                if !state.is_shutting_down() {
                    let _ = shutdown.recv().await;
                }
            })
            .await
            .unwrap();
    })
}

async fn tcp_get(
    client: &reqwest::Client,
    url: &str,
    host: &str,
    authorization: Option<&str>,
) -> (u16, String) {
    let mut request = client
        .get(url)
        .header("host", host.to_owned())
        .header("referer", format!("http://{host}/page"));
    if let Some(authorization) = authorization {
        request = request.header("authorization", authorization.to_owned());
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.text().await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn wildcard_listener_without_auth_is_loopback_only_and_refuses_a_rebinding_host_over_tcp() {
    let _env = EnvGuard::set().expect("python3 test tools are required");
    let mut config = DaemonConfig::default();
    config.bind = "0.0.0.0".into();
    config.port = 0;
    let listener = refact_app::daemon::server::bind_listener(&config).unwrap();
    let addr = listener.local_addr().unwrap();
    // This harness infers listener_ip from bind; production passes the bound address.
    config.bind = addr.ip().to_string();
    let harness = Harness::with_config("tcp-wildcard-no-auth", config, None).await;
    let mut server = serve_daemon(listener, harness.state.clone(), addr.port());
    let port = addr.port();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!(
        "http://127.0.0.1:{port}/p/{}/v1/browser/project/favicon?runtime_id=r&tab_id=t&rev=1",
        harness.entry.id
    );
    let (rebinding_status, rebinding_body) =
        tcp_get(&client, &url, &format!("evil.example:{port}"), None).await;
    let woken = harness
        .state
        .supervisor
        .worker_info(&harness.entry.id)
        .await
        .is_some();
    let (local_status, _) = tcp_get(&client, &url, &format!("127.0.0.1:{port}"), None).await;
    drop(client);
    harness.state.request_shutdown("test finished".into());
    if timeout(Duration::from_secs(10), &mut server).await.is_err() {
        server.abort();
    }
    harness.stop().await;
    assert!(
        addr.ip().is_loopback(),
        "a wildcard bind without LAN auth must listen on loopback only, not on {addr}"
    );
    assert_eq!(rebinding_status, 403, "{rebinding_body}");
    assert!(
        rebinding_body.contains("untrusted_caller"),
        "{rebinding_body}"
    );
    assert!(!woken, "the Host rule must run before the worker wakes");
    assert_eq!(
        local_status, 404,
        "a loopback Host still reaches the worker"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn lan_listener_refuses_a_rebinding_host_from_a_real_loopback_peer_unless_authenticated() {
    let _env = EnvGuard::set().expect("python3 test tools are required");
    let config = lan_daemon_config();
    let listener = refact_app::daemon::server::bind_listener(&config).unwrap();
    let addr = listener.local_addr().unwrap();
    let harness = Harness::with_config("tcp-lan", config, Some(LAN_TOKEN.into())).await;
    let mut server = serve_daemon(listener, harness.state.clone(), addr.port());
    let port = addr.port();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!(
        "http://127.0.0.1:{port}/p/{}/v1/browser/project/favicon?runtime_id=r&tab_id=t&rev=1",
        harness.entry.id
    );
    let rebinding = format!("evil.example:{port}");
    let mut denied = Vec::new();
    for authorization in [None, Some("Bearer wrong-token")] {
        let (status, body) = tcp_get(&client, &url, &rebinding, authorization).await;
        denied.push((authorization, status, body));
    }
    let woken = harness
        .state
        .supervisor
        .worker_info(&harness.entry.id)
        .await
        .is_some();
    let mut admitted = Vec::new();
    for (host, authorization) in [
        (rebinding.clone(), Some("Bearer lan-daemon-token")),
        (format!("localhost:{port}"), None),
    ] {
        let (status, _) = tcp_get(&client, &url, &host, authorization).await;
        admitted.push((host, authorization, status));
    }
    drop(client);
    harness.state.request_shutdown("test finished".into());
    if timeout(Duration::from_secs(10), &mut server).await.is_err() {
        server.abort();
    }
    harness.stop().await;
    assert!(
        !addr.ip().is_loopback(),
        "a LAN daemon with credentials listens on every interface, not on {addr}"
    );
    for (authorization, status, body) in denied {
        assert_eq!(status, 403, "{authorization:?}: {body}");
        assert!(
            body.contains("untrusted_caller"),
            "{authorization:?}: {body}"
        );
    }
    assert!(!woken, "the Host rule must run before the worker wakes");
    for (host, authorization, status) in admitted {
        assert_eq!(status, 404, "{host} {authorization:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn lan_daemon_replaces_a_forged_forward_marker_on_non_browser_paths() {
    let _env = EnvGuard::set().expect("python3 test tools are required");
    let fixture = tempdir().unwrap();
    use_browser_echo_worker(fixture.path());
    let harness = Harness::with_config(
        "lan-forward-marker",
        lan_daemon_config(),
        Some(LAN_TOKEN.into()),
    )
    .await;
    let echo = |host: &str, authorization: Option<&str>| {
        let mut builder = Request::post(harness.v1_uri("/echo"))
            .header("host", host.to_owned())
            .header("content-type", "application/json")
            .header("x-refact-worker-forward", "forged-marker");
        if let Some(authorization) = authorization {
            builder = builder.header("authorization", authorization.to_owned());
        }
        from_peer(builder.body(Body::from("{}")).unwrap(), "127.0.0.1:41000")
    };
    let mut replies = Vec::new();
    for (host, authorization) in [
        ("evil.example:8488", None),
        ("evil.example:8488", Some("Bearer lan-daemon-token")),
        ("127.0.0.1:8488", None),
    ] {
        let response = send(harness.router.clone(), echo(host, authorization)).await;
        let status = response.status();
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        replies.push((host, authorization, status, body));
    }
    harness.stop().await;
    for (host, authorization, status, body) in replies {
        assert_eq!(status, StatusCode::OK, "{host} {authorization:?}: {body:?}");
        let echoed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_ne!(
            echoed["headers"]["x-refact-worker-forward"].as_str(),
            Some("forged-marker"),
            "{host} {authorization:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_auto_wakes_stopped_worker() {
    let Some(_env) = EnvGuard::set() else {
        return;
    };
    let harness = Harness::new("stopped-worker-project").await;
    harness
        .state
        .supervisor
        .ensure_worker(&harness.entry)
        .await
        .unwrap();
    let stopped = harness
        .state
        .supervisor
        .stop_worker(&harness.entry.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.state, WorkerState::Stopped);

    let response = send(
        harness.router.clone(),
        Request::builder()
            .uri(harness.v1_uri("/echo"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["path"], "/v1/echo");
    assert_eq!(
        harness
            .state
            .supervisor
            .worker_info(&harness.entry.id)
            .await
            .unwrap()
            .state,
        WorkerState::Ready
    );
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_sse_delivers_first_chunk_before_second_is_sent() {
    let Some(_env) = EnvGuard::set() else {
        return;
    };
    let harness = Harness::new("sse-project").await;
    harness
        .state
        .supervisor
        .ensure_worker(&harness.entry)
        .await
        .unwrap();

    let started = Instant::now();
    let response = send(
        harness.router.clone(),
        Request::builder()
            .uri(harness.v1_uri("/sse"))
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_for_live_streams(&harness.state, &harness.entry.id, 1).await;
    let opened_activity = harness
        .state
        .proxy_activity(&harness.entry.id)
        .await
        .last_proxy_activity_ms;
    let mut body = response.into_body();
    let mut collected = String::new();
    let mut first_at = None;
    let mut second_at = None;
    while second_at.is_none() {
        collected.push_str(&read_chunk(&mut body).await);
        if first_at.is_none() && collected.contains("chunk-a") {
            first_at = Some(Instant::now());
        }
        if second_at.is_none() && collected.contains("chunk-b") {
            second_at = Some(Instant::now());
        }
    }
    let first_at = first_at.unwrap();
    let second_at = second_at.unwrap();
    let streamed_activity = harness
        .state
        .proxy_activity(&harness.entry.id)
        .await
        .last_proxy_activity_ms;
    assert!(first_at.duration_since(started) < Duration::from_millis(400));
    assert!(second_at.duration_since(first_at) >= Duration::from_millis(400));
    assert!(streamed_activity > opened_activity);
    drop(body);
    wait_for_live_streams(&harness.state, &harness.entry.id, 0).await;
    assert!(
        harness
            .state
            .proxy_activity(&harness.entry.id)
            .await
            .last_proxy_activity_ms
            >= streamed_activity
    );
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_concurrent_streams_to_same_worker_do_not_block_each_other() {
    let Some(_env) = EnvGuard::set() else {
        return;
    };
    let harness = Harness::new("concurrent-sse-project").await;
    harness
        .state
        .supervisor
        .ensure_worker(&harness.entry)
        .await
        .unwrap();

    async fn first_chunk(router: Router, uri: String) -> (StatusCode, String, Duration) {
        let started = Instant::now();
        let response = send(
            router,
            Request::builder().uri(uri).body(Body::empty()).unwrap(),
        )
        .await;
        let status = response.status();
        let mut body = response.into_body();
        let chunk = read_chunk(&mut body).await;
        (status, chunk, started.elapsed())
    }

    let (first, second) = tokio::join!(
        first_chunk(harness.router.clone(), harness.v1_uri("/sse")),
        first_chunk(harness.router.clone(), harness.v1_uri("/sse")),
    );
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(second.0, StatusCode::OK);
    assert!(first.1.contains("chunk-a"));
    assert!(second.1.contains("chunk-a"));
    assert!(first.2 < Duration::from_millis(400));
    assert!(second.2 < Duration::from_millis(400));
    wait_for_live_streams(&harness.state, &harness.entry.id, 0).await;
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_unknown_project_returns_404_json() {
    let Some(_env) = EnvGuard::set() else {
        return;
    };
    let harness = Harness::new("unknown-project").await;
    let response = send(
        harness.router.clone(),
        Request::builder()
            .uri("/p/missing/v1/echo")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = json_body(response).await;
    assert_eq!(body["error"], "project not found");
    assert_eq!(body["project_id"], "missing");
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_dead_worker_returns_502_emits_event_and_restarts() {
    let Some(_env) = EnvGuard::set() else {
        return;
    };
    let harness = Harness::new("dead-worker-project").await;
    let info = harness
        .state
        .supervisor
        .ensure_worker(&harness.entry)
        .await
        .unwrap();
    let old_pid = info.pid.unwrap();
    kill_pid(old_pid);
    wait_for_port_closed(info.http_port).await;

    let response = send(
        harness.router.clone(),
        Request::builder()
            .uri(harness.v1_uri("/echo"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    match response.status() {
        StatusCode::BAD_GATEWAY => {
            let body = json_body(response).await;
            assert_eq!(body["error"], "worker unavailable");
            assert_eq!(body["project_id"], harness.entry.id);
            let events = harness.state.events.snapshot().await;
            assert!(events.iter().any(|event| {
                event.kind == "proxy_worker_unreachable"
                    && event.project_id.as_deref() == Some(harness.entry.id.as_str())
            }));
        }
        StatusCode::OK => {}
        status => panic!("unexpected proxy status after worker kill: {status}"),
    }
    let restarted = wait_for_ready_with_new_pid(&harness.state, &harness.entry.id, old_pid).await;
    assert_eq!(restarted.state, WorkerState::Ready);
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_body_limit_accepts_15mb_and_rejects_larger() {
    let Some(_env) = EnvGuard::set() else {
        return;
    };
    let harness = Harness::new("body-limit-project").await;
    let accepted = vec![b'a'; refact_app::daemon::proxy::PROXY_BODY_LIMIT];
    let response = send(
        harness.router.clone(),
        request(Method::POST, harness.v1_uri("/echo"))
            .body(Body::from(accepted))
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await["body_len"],
        refact_app::daemon::proxy::PROXY_BODY_LIMIT
    );

    let rejected = vec![b'a'; refact_app::daemon::proxy::PROXY_BODY_LIMIT + 1];
    let response = send(
        harness.router.clone(),
        request(Method::POST, harness.v1_uri("/echo"))
            .body(Body::from(rejected))
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_apps_commands_forwards_large_body_with_exact_boundaries_and_auth() {
    async fn send(router: Router, mut request: Request<Body>) -> Response<BoxBody> {
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [192, 168, 1, 50],
                40000,
            ))));
        router.oneshot(request).await.unwrap()
    }

    let _env = EnvGuard::set().expect("python3 fake worker is required");
    let fixture = tempdir().unwrap();
    let script = fixture.path().join("apps_worker.py");
    let worker_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests");
    std::fs::write(
        &script,
        format!(
            r#"import sys
sys.dont_write_bytecode = True
sys.path.insert(0, {worker_dir:?})
import fake_worker
original_post = fake_worker.WorkerHandler.do_POST
def apps_post(self):
    if self.path.split('?')[0] not in ['/v1/apps/commands', '/v1/chats/workspace-chat/app-workspace']:
        return original_post(self)
    body = self.rfile.read(int(self.headers.get('content-length', '0')))
    self.send_response(200)
    self.send_header('content-length', str(len(body)))
    self.send_header('x-worker-authorization', self.headers.get('authorization', ''))
    self.send_header('x-worker-cookie', self.headers.get('cookie', ''))
    self.send_header('x-worker-project', self.headers.get('x-refact-project-id', ''))
    self.send_header('x-worker-path', self.path)
    self.end_headers()
    self.wfile.write(body)
fake_worker.WorkerHandler.do_POST = apps_post
fake_worker.main()
"#,
            worker_dir = worker_dir.to_string_lossy(),
        ),
    )
    .unwrap();
    let python = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".to_string());
    std::env::set_var(
        "REFACT_DAEMON_WORKER_CMD",
        shell_words::join([python.as_str(), script.to_string_lossy().as_ref()]),
    );
    let mut config = DaemonConfig::default();
    config.auth.enabled = true;
    let harness =
        Harness::with_config("apps-body-project", config, Some("worker-secret".into())).await;
    let body: Vec<u8> = (0..refact_app::daemon::proxy::PROXY_BODY_LIMIT + 1024)
        .map(|index| (index % 251) as u8)
        .collect();
    let cookie = format!(
        "refact_daemon_auth={}; theme=dark",
        signed_project_cookie(&harness.entry.id, "worker-secret")
    );

    for suffix in ["/apps/commands", "/chats/workspace-chat/app-workspace"] {
        for cookie in [None, Some("refact_daemon_auth=project:other:worker-secret")] {
            let mut denied = request(Method::POST, harness.v1_uri(suffix));
            if let Some(cookie) = cookie {
                denied = denied.header("cookie", cookie);
            }
            let response = send(
                harness.router.clone(),
                denied.body(Body::from(body.clone())).unwrap(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(harness.state.supervisor.worker_count().await, 0);
        }
    }
    for suffix in [
        "/apps/commands",
        "/apps/commands?source=test",
        "/chats/workspace-chat/app-workspace",
        "/chats/workspace-chat/app-workspace?source=test",
    ] {
        let response = send(
            harness.router.clone(),
            request(Method::POST, harness.v1_uri(suffix))
                .header("cookie", &cookie)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["x-worker-authorization"],
            if suffix.starts_with("/apps/") {
                "Bearer worker-secret"
            } else {
                ""
            }
        );
        assert_eq!(response.headers()["x-worker-cookie"], "theme=dark");
        assert_eq!(response.headers()["x-worker-project"], harness.entry.id);
        assert_eq!(response.headers()["x-worker-path"], format!("/v1{suffix}"));
        let received = hyper::body::to_bytes(response.into_body()).await.unwrap();
        assert_eq!(received.as_ref(), body.as_slice());
    }

    for (method, suffix) in [
        (Method::POST, "/apps/commands/"),
        (Method::POST, "/apps/commands/extra"),
        (Method::POST, "/apps/commands-extra"),
        (Method::POST, "/apps/events"),
        (Method::POST, "/chats/workspace-chat/commands"),
        (Method::POST, "/chats/workspace-chat/app-workspace/"),
        (Method::POST, "/chats/workspace-chat/app-workspace/extra"),
        (Method::POST, "/chats/workspace-chat/app-workspace-extra"),
        (Method::POST, "/chats/nested/id/app-workspace"),
        (Method::POST, "/chats//app-workspace"),
        (Method::POST, "/chats/invalid.id/app-workspace"),
        (
            Method::POST,
            "/echo?path=/v1/chats/workspace-chat/app-workspace",
        ),
        (Method::GET, "/chats/workspace-chat/app-workspace"),
        (Method::PUT, "/chats/workspace-chat/app-workspace"),
        (Method::PATCH, "/chats/workspace-chat/app-workspace"),
        (Method::DELETE, "/chats/workspace-chat/app-workspace"),
        (Method::POST, "/echo"),
        (Method::GET, "/apps/commands"),
        (Method::PUT, "/apps/commands"),
        (Method::PATCH, "/apps/commands"),
        (Method::DELETE, "/apps/commands"),
    ] {
        let response = send(
            harness.router.clone(),
            request(method.clone(), harness.v1_uri(suffix))
                .header("cookie", &cookie)
                .body(Body::from(body.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "{method} {suffix}"
        );
    }
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_upgrade_requests_return_501() {
    let Some(_env) = EnvGuard::set() else {
        return;
    };
    let harness = Harness::new("upgrade-project").await;
    let response = send(
        harness.router.clone(),
        Request::builder()
            .uri(harness.v1_uri("/sse"))
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn proxy_streams_browser_download_content_with_its_range_headers() {
    let _env = EnvGuard::set().expect("python3 fake worker is required");
    let fixture = tempdir().unwrap();
    let script = fixture.path().join("download_worker.py");
    let worker_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests");
    std::fs::write(
        &script,
        format!(
            r#"import sys, time
sys.dont_write_bytecode = True
sys.path.insert(0, {worker_dir:?})
import fake_worker
original_get = fake_worker.WorkerHandler.do_GET
def content_get(self):
    if self.path.split('?')[0] != '/v1/browser/project/downloads/content':
        return original_get(self)
    self.send_response(206)
    self.send_header('content-type', 'application/octet-stream')
    self.send_header('content-disposition', "attachment; filename*=UTF-8''report.bin")
    self.send_header('content-range', 'bytes 2-13/40')
    self.send_header('x-worker-range', self.headers.get('range', ''))
    self.send_header('x-worker-path', self.path)
    self.end_headers()
    self.wfile.write(b'part-a')
    self.wfile.flush()
    time.sleep(0.8)
    self.wfile.write(b'part-b')
    self.wfile.flush()
fake_worker.WorkerHandler.do_GET = content_get
fake_worker.main()
"#,
            worker_dir = worker_dir.to_string_lossy(),
        ),
    )
    .unwrap();
    let python = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".to_string());
    std::env::set_var(
        "REFACT_DAEMON_WORKER_CMD",
        shell_words::join([python.as_str(), script.to_string_lossy().as_ref()]),
    );
    let harness = Harness::new("download-content-project").await;
    harness
        .state
        .supervisor
        .ensure_worker(&harness.entry)
        .await
        .unwrap();

    let started = Instant::now();
    let response = send(
        harness.router.clone(),
        Request::get(harness.v1_uri("/browser/project/downloads/content?download_id=abc123"))
            .header("host", "localhost:8488")
            .header("range", "bytes=2-13")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let header = |name: &str| response.headers()[name].to_str().unwrap().to_owned();
    assert_eq!(header("content-range"), "bytes 2-13/40");
    assert_eq!(
        header("content-disposition"),
        "attachment; filename*=UTF-8''report.bin"
    );
    assert_eq!(header("x-worker-range"), "bytes=2-13");
    assert_eq!(
        header("x-worker-path"),
        "/v1/browser/project/downloads/content?download_id=abc123"
    );
    wait_for_live_streams(&harness.state, &harness.entry.id, 1).await;
    let mut body = response.into_body();
    let first = read_chunk(&mut body).await;
    assert!(first.starts_with("part-a"), "{first}");
    assert!(started.elapsed() < Duration::from_millis(700));
    let mut rest = first;
    while !rest.contains("part-b") {
        rest.push_str(&read_chunk(&mut body).await);
    }
    assert_eq!(rest, "part-apart-b");
    drop(body);
    wait_for_live_streams(&harness.state, &harness.entry.id, 0).await;
    harness.stop().await;
}
