use std::time::Duration;

use axum::Router;
use refact_lsp::app_state::AppState;
use refact_lsp::global_context::{create_global_context, CommandLine};
use refact_lsp::http::routers::make_refact_http_server;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, Instant};

#[path = "mcp_auth_e2e/browser.rs"]
mod browser;
#[path = "mcp_auth_e2e/fixture.rs"]
mod fixture;
#[path = "mcp_auth_e2e/stateless.rs"]
mod stateless;
#[path = "mcp_auth_e2e/tls.rs"]
mod tls;
use fixture::{Auth, McpFixture, Transport};

const ADMIN_TOKEN: &str = "mcp-auth-e2e-operator";
const WAIT: Duration = Duration::from_secs(15);

struct HttpServer {
    base: String,
    task: JoinHandle<()>,
}

impl HttpServer {
    fn start(router: Router, listener: std::net::TcpListener) -> Self {
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = axum::Server::from_tcp(listener)
            .unwrap()
            .serve(router.into_make_service());
        let task = tokio::spawn(async move { server.await.unwrap() });
        Self {
            base,
            task,
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn loopback_listener() -> std::net::TcpListener {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap()
}

struct Engine {
    server: HttpServer,
    dirs: TempDir,
    client: reqwest::Client,
}

impl Engine {
    async fn start() -> Self {
        Self::start_with_callback(None).await
    }

    async fn start_with_callback(callback: Option<&str>) -> Self {
        // Canonical: the extension writer refuses symlinked ancestors (macOS /var -> /private/var).
        Self::start_with_dirs(refact_lsp::test_paths::tempdir(), false, callback).await
    }

    async fn restart(self) -> Self {
        let Self {
            server,
            dirs,
            ..
        } = self;
        drop(server);
        Self::start_with_dirs(dirs, true, None).await
    }

    async fn start_with_dirs(dirs: TempDir, reload: bool, callback: Option<&str>) -> Self {
        Self::start_with_dirs_and_listener(dirs, reload, callback, loopback_listener()).await
    }

    async fn start_with_dirs_and_listener(
        dirs: TempDir,
        reload: bool,
        callback: Option<&str>,
        listener: std::net::TcpListener,
    ) -> Self {
        refact_lsp::test_mode::isolate_private_runtime();
        let workspace = dirs.path().join("workspace");
        let config = dirs.path().join(".config/refact");
        std::fs::create_dir_all(workspace.join(".refact").join("integrations.d")).unwrap();
        std::fs::create_dir_all(config.join("integrations.d")).unwrap();
        let mut cmd = CommandLine::from_iter_safe([
            "mcp-auth-e2e",
            "--no-scheduler",
            "--workspace-folder",
            workspace.to_str().unwrap(),
        ])
        .unwrap();
        cmd.daemon_auth_token = Some(ADMIN_TOKEN.to_owned());
        cmd.http_port = listener.local_addr().unwrap().port();
        cmd.mcp_oauth_callback_url = callback.map(std::ffi::OsString::from);
        let mut app = timeout(WAIT, async {
            let cache = dirs.path().join("cache");
            refact_lsp::yaml_configs::create_configs::yaml_configs_for_startup(
                &config, &cache, &cmd,
            )
            .await
            .expect("bootstrap worker configuration before publishing CLI roots");
            // A production-mode context (test mode stays inactive) with every install a binary makes.
            refact_app::install_runtimes();
            let (gcx, _) = create_global_context(cache, config, cmd).await.unwrap();
            refact_lsp::privacy::initialize_privacy(gcx.clone())
                .await
                .unwrap();
            assert!(gcx.privacy_policy_load.read().unwrap().error.is_none());
            gcx.caps_state
                .write()
                .await
                .models_dev_startup_refresh_attempted = true;
            if reload {
                let (_, errors) =
                    refact_integrations_rt::integrations::running_integrations::load_integrations(
                        gcx.clone(),
                        &["**/mcp_*".into()],
                    )
                    .await;
                assert!(
                    errors.is_empty(),
                    "failed to reload persisted MCP integration"
                );
            }
            refact_buddy::buddy::start_event_bus_for_operator_worker(&gcx).await;
            AppState::from_gcx(gcx).await
        })
        .await
        .expect("engine initialization timed out");
        assert!(!app.paths.use_config_dir_for_test_accounts);
        app.paths.use_config_dir_for_test_accounts = true;
        Self {
            server: HttpServer::start(make_refact_http_server(app), listener),
            dirs,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(WAIT)
                .build()
                .unwrap(),
        }
    }

    fn config(&self, name: &str) -> String {
        // Discovery uses native paths under the canonical workspace root; MCP routes
        // use that exact string as the admission key. The YAML may not exist yet.
        dunce::canonicalize(self.dirs.path().join("workspace"))
            .unwrap()
            .join(".refact")
            .join("integrations.d")
            .join(format!("{name}.yaml"))
            .to_str()
            .unwrap()
            .to_owned()
    }

    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.server.base))
            .bearer_auth(ADMIN_TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    async fn save(&self, path: &str, mut settings: Value) {
        settings["available"] = json!({"on_your_laptop": true, "when_isolated": true});
        settings["auto_approve_tools"] = json!("echo");
        settings["init_timeout"] = json!("5");
        settings["request_timeout"] = json!("5");
        let response = self
            .post(
                "/v1/integration-save",
                json!({
                    "integr_config_path": path, "integr_values": settings,
                }),
            )
            .await;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "save {path}: {}",
            response.text().await.unwrap()
        );
    }

    async fn echo_tool(&self, config: &str, expected_server: &str) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let detail = self.wait_for_admitted(config).await;
            if let Some(echo) =
                detail["tools"].as_array().unwrap().iter().find(|tool| {
                    tool["name"] == "echo" && detail["status"]["status"] == "connected"
                })
            {
                assert_eq!(
                    detail["server_name"], expected_server,
                    "server detail: {detail}"
                );
                return echo["internal_name"].as_str().unwrap().to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "{config} did not publish echo: {detail}"
            );
            sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_for_admitted(&self, config: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let response = self
                .post("/v1/mcp/server/detail", json!({"config_path": config}))
                .await;
            let status = response.status();
            let body = response.text().await.unwrap();
            if status == reqwest::StatusCode::OK {
                return serde_json::from_str(&body).unwrap();
            }
            assert!(
                status == reqwest::StatusCode::NOT_FOUND && Instant::now() < deadline,
                "MCP config did not become admitted: {status}: {body}"
            );
            sleep(Duration::from_millis(25)).await;
        }
    }

    /// The server detail once its session is no longer connecting: a reload (such as a logout's)
    /// starts a new session as `connecting`, with no auth status yet, and only its probe decides
    /// the status a client then sees.
    async fn settled_detail(&self, config: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let detail = self.detail(config).await;
            if !matches!(
                detail["status"]["status"].as_str(),
                Some("connecting" | "reconnecting")
            ) {
                return detail;
            }
            assert!(
                Instant::now() < deadline,
                "{config} did not finish connecting: {detail}"
            );
            sleep(Duration::from_millis(25)).await;
        }
    }

    async fn detail_without_admin(&self, transport: Transport) -> reqwest::StatusCode {
        self.client
            .post(format!("{}/v1/mcp/server/detail", self.server.base))
            .json(&json!({"config_path": self.config(transport.config_name())}))
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn detail(&self, config: &str) -> Value {
        let response = self
            .post("/v1/mcp/server/detail", json!({"config_path": config}))
            .await;
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::OK, "server detail: {body}");
        serde_json::from_str(&body).unwrap()
    }

    async fn execute_echo(&self, tool: &str, input: &str) -> Value {
        let response = self
            .post(
                "/v1/tools-execute",
                json!({
                    "messages": [{"role": "assistant", "content": "", "tool_calls": [{
                        "id": "call_echo", "type": "function",
                        "function": {"name": tool, "arguments": json!({"text": input}).to_string()},
                    }]}],
                    "n_ctx": 16_384,
                    "maxgen": 128,
                    "subchat_tool_parameters": {},
                    "postprocess_parameters": {},
                    "model_name": "mcp-auth-fixture-no-model",
                    "chat_id": format!("echo-{input}"),
                }),
            )
            .await;
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "native tool execution: {body}"
        );
        serde_json::from_str(&body).unwrap()
    }

    async fn call_echo(&self, tool: &str, input: &str) {
        let result = self.execute_echo(tool, input).await;
        let message = result["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == "call_echo")
            .expect("native tool returned no correlated tool message");
        assert_eq!(
            message["tool_failed"], false,
            "native tool failed: {message}"
        );
        assert_eq!(
            message["mcp"]["status"], "success",
            "missing successful MCP result: {message}"
        );
        assert_eq!(message["mcp"]["tool"], "echo", "wrong MCP tool: {message}");
        assert!(
            message["content"]
                .to_string()
                .contains(&format!("echo: {input}")),
            "wrong tool result: {message}"
        );
    }
}

#[tokio::test]
async fn account_changes_are_live_and_private_to_each_engine() {
    use reqwest::StatusCode;

    let first = Engine::start().await;
    let second = Engine::start().await;
    assert!(!refact_lsp::test_mode::active());
    let transport = Transport::Http;
    assert_eq!(
        first.detail_without_admin(transport).await,
        StatusCode::FORBIDDEN
    );
    let path = first.dirs.path().join(".config/refact/multiuser.json");
    refact_auth_core::AccountStore::new(path)
        .unwrap()
        .bootstrap_first_admin("admin", "fixture-password")
        .unwrap();
    assert_eq!(
        first.detail_without_admin(transport).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        second.detail_without_admin(transport).await,
        StatusCode::FORBIDDEN
    );
    let restarted = first.restart().await;
    assert_eq!(
        restarted.detail_without_admin(transport).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(!refact_lsp::test_mode::active());
}

async fn static_auth(transport: Transport, auth: Auth) {
    let engine = Engine::start().await;
    let mcp = McpFixture::start(transport, auth);
    let config = engine.config(transport.config_name());
    assert_eq!(
        engine.detail_without_admin(transport).await,
        reqwest::StatusCode::FORBIDDEN
    );

    if auth != Auth::None {
        let denied = match transport {
            Transport::Http => engine
                .client
                .post(mcp.resource())
                .json(&json!({"jsonrpc":"2.0", "id":1, "method":"initialize"})),
            Transport::Sse => engine.client.get(mcp.resource()),
        }
        .send()
        .await
        .unwrap();
        assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    let mut settings = auth.settings();
    settings["url"] = json!(mcp.resource());
    engine.save(&config, settings).await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine.call_echo(&tool, "static-auth").await;
    for method in ["initialize", "tools/list", "tools/call"] {
        mcp.assert_accepted(method, auth.credential());
    }
    if transport == Transport::Sse {
        mcp.assert_accepted("sse/get", auth.credential());
    }
}

#[tokio::test]
async fn unauthenticated_http() {
    static_auth(Transport::Http, Auth::None).await;
}

#[tokio::test]
async fn custom_header_http() {
    static_auth(Transport::Http, Auth::Header).await;
}

#[tokio::test]
async fn bearer_http() {
    static_auth(Transport::Http, Auth::Bearer).await;
}

#[tokio::test]
async fn custom_header_legacy_sse() {
    static_auth(Transport::Sse, Auth::Header).await;
}

#[tokio::test]
async fn bearer_legacy_sse() {
    static_auth(Transport::Sse, Auth::Bearer).await;
}

#[tokio::test]
async fn unauthenticated_stdio() {
    let engine = Engine::start().await;
    let config = engine.config("mcp_auth_stdio");
    let command = std::path::Path::new(env!("CARGO_BIN_EXE_mcp_echo_server"));
    assert!(command.is_file(), "echo server binary is unavailable");
    engine
        .save(
            &config,
            json!({"command": format!("\"{}\"", command.display())}),
        )
        .await;
    let tool = engine.echo_tool(&config, "refact-mcp-echo-server").await;
    engine.call_echo(&tool, "stdio-no-auth").await;
}

#[tokio::test]
async fn stdio_falls_back_when_legacy_server_ignores_discovery() {
    let engine = Engine::start().await;
    let config = engine.config("mcp_legacy_silent_stdio");
    let command = std::path::Path::new(env!("CARGO_BIN_EXE_mcp_echo_server"));
    engine
        .save(
            &config,
            json!({"command": format!("\"{}\" --legacy-silent", command.display())}),
        )
        .await;
    let tool = engine.echo_tool(&config, "refact-mcp-echo-server").await;
    assert_eq!(
        engine.detail(&config).await["protocol_version"],
        "2024-11-05"
    );
    engine.call_echo(&tool, "legacy-silent-fallback").await;
}

async fn client_credentials(transport: Transport) {
    let engine = Engine::start().await;
    let mcp = McpFixture::start(transport, Auth::Machine);
    let config = engine.config(transport.config_name());
    engine
        .save(
            &config,
            json!({
                "url": mcp.resource(),
                "auth_type": "oauth2_client_credentials",
                "oauth2_token_url": mcp.url("/token"),
                "oauth2_client_id": "machine-client",
                "oauth2_client_secret": "machine-secret",
                "oauth2_scopes": "read,write",
            }),
        )
        .await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine.call_echo(&tool, "before-expiry").await;
    for method in ["initialize", "tools/list", "tools/call"] {
        mcp.assert_accepted(method, Some("Bearer machine-1"));
    }
    if transport == Transport::Sse {
        mcp.assert_accepted("sse/get", Some("Bearer machine-1"));
    }
    let first_expiry = mcp.assert_machine_grants(1);
    tokio::time::sleep_until(first_expiry).await;

    engine.call_echo(&tool, "after-expiry").await;
    engine.call_echo(&tool, "reuse-renewed-token").await;
    mcp.assert_accepted("tools/call", Some("Bearer machine-2"));
    mcp.assert_machine_grants(2);
    assert_eq!(
        mcp.accepted_count("initialize"),
        1,
        "renewal must not reinitialize the MCP session"
    );
    assert_eq!(
        mcp.accepted_count("tools/call"),
        3,
        "each explicit user call must execute once"
    );
    mcp.assert_no_denials();
}

#[tokio::test]
async fn client_credentials_renewal_http() {
    client_credentials(Transport::Http).await;
}

#[tokio::test]
async fn client_credentials_renewal_legacy_sse() {
    client_credentials(Transport::Sse).await;
}
