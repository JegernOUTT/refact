use std::future::ready;

use axum::body::Body;
use axum::extract::State as Shared;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use refact_runtime_api::{ToolCatalogIntent, ToolCatalogSnapshot};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use super::*;
use crate::app_state::AppState;
use crate::chat::types::ThreadParams;
use crate::global_context::GlobalContext;
use crate::integrations::runtime::EngineStateExt;

#[cfg(unix)]
mod commands;
mod skills;

const SOON: Duration = Duration::from_secs(20);

async fn soon<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(SOON, future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen"))
}

struct Engine {
    app: AppState,
    dir: tempfile::TempDir,
}

impl Engine {
    async fn new() -> Self {
        let engine = Self {
            app: AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await,
            dir: tempfile::tempdir().unwrap(),
        };
        // Catalogs are empty until the modes are loaded, which the first one starts.
        soon("the load of the modes", async {
            while engine.catalog("warm-up").await.index.tools.is_empty() {
                engine.gcx().committed_registries.settle().await;
            }
        })
        .await;
        engine
    }

    fn gcx(&self) -> &Arc<GlobalContext> {
        &self.app.gcx
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("calls.log")
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn stdio(&self, name: &str, args: &[&str], env: Value) -> Value {
        let script = self.dir.path().join("a server.py");
        std::fs::write(&script, include_str!("lent_mcp_fixture.py")).unwrap();
        let mut argv = vec![json!(script), json!(self.log())];
        argv.extend(args.iter().map(|arg| json!(arg)));
        json!({"type": "stdio", "name": name, "command": python(), "args": argv, "env": env})
    }

    /// Options that the stdio servers get from now on when they start.
    fn change_next_start(&self, options: &str) {
        std::fs::write(self.dir.path().join("more-options"), options).unwrap();
    }

    fn request(&self, servers: Value) -> LeaseRequest {
        serde_json::from_value(json!({
            "request_id": Uuid::new_v4().to_string(),
            "client": "Fixture",
            "ttl_ms": 45_000,
            "cwd": self.dir.path(),
            "servers": servers,
        }))
        .unwrap()
    }

    async fn lend(&self, chat_id: &str, servers: Value) -> Result<Grant, Refusal> {
        self.lend_request(chat_id, [0; 32], self.request(servers))
            .await
    }

    async fn lend_request(
        &self,
        chat_id: &str,
        digest: [u8; 32],
        request: LeaseRequest,
    ) -> Result<Grant, Refusal> {
        self.gcx()
            .chat_leases()
            .lend(
                chat_id,
                digest,
                request,
                SOON,
                CancellationToken::new(),
                ready(Ok(())),
            )
            .await
    }

    async fn catalog(&self, chat_id: &str) -> Arc<ToolCatalogSnapshot> {
        self.catalog_in("agent", chat_id).await
    }

    async fn catalog_in(&self, mode: &str, chat_id: &str) -> Arc<ToolCatalogSnapshot> {
        self.app
            .tool_registry
            .acquire_chat_tool_catalog(
                chat_id,
                mode,
                Some("model"),
                None,
                ToolCatalogIntent::UserFacing,
                None,
            )
            .await
    }

    async fn context(&self, chat_id: &str) -> Arc<AMutex<AtCommandsContext>> {
        Arc::new(AMutex::new(
            AtCommandsContext::new_with_abort(
                self.app.clone(),
                4096,
                20,
                false,
                Vec::new(),
                chat_id.into(),
                None,
                "model".into(),
                None,
                None,
                None,
            )
            .await,
        ))
    }

    async fn open_chat(&self, thread: &ThreadParams) {
        let mut session = crate::chat::types::ChatSession::new(thread.id.clone());
        session.thread = thread.clone();
        self.app
            .chat
            .sessions
            .write()
            .await
            .insert(thread.id.clone(), Arc::new(AMutex::new(session)));
    }

    /// Runs the tool the way a turn of the chat does.
    async fn call(
        &self,
        ccx: &Arc<AMutex<AtCommandsContext>>,
        catalog: &Arc<ToolCatalogSnapshot>,
        tool: &str,
        args: Value,
    ) -> Result<(String, Option<bool>), String> {
        let args = args.as_object().unwrap().clone();
        let result = self
            .app
            .tool_registry
            .execute_tool_with_catalog_and_pool(
                ccx,
                catalog,
                None,
                "agent",
                Some("model"),
                "call",
                tool,
                args,
            )
            .await
            .map_err(|error| error.to_string())?
            .ok_or("no such tool")?;
        let message = &result.messages[0];
        Ok((message.content.content_text_only(), message.tool_failed))
    }

    async fn call_as(&self, chat_id: &str, tool: &str) -> Result<(String, Option<bool>), String> {
        let catalog = self.catalog(chat_id).await;
        self.call(&self.context(chat_id).await, &catalog, tool, json!({}))
            .await
    }

    /// What the user is shown if such a call needs an approval.
    async fn asks(&self, thread: &ThreadParams, tool: &str, args: Value) -> Option<String> {
        self.asks_as("model", thread, tool, args).await
    }

    /// `asks` in a reply by `model`.
    async fn asks_as(
        &self,
        model: &str,
        thread: &ThreadParams,
        tool: &str,
        args: Value,
    ) -> Option<String> {
        let call: crate::call_validation::ChatToolCall = serde_json::from_value(json!({
            "id": "call", "index": 0, "type": "function",
            "function": {"name": tool, "arguments": args.to_string()},
        }))
        .unwrap();
        let (asks, denials) = crate::chat::tools::check_tools_confirmation(
            self.app.clone(),
            &[call],
            &[],
            thread,
            Some(&*self.catalog(&thread.id).await),
            "agent",
            Some(model),
            &[],
            "",
        )
        .await;
        assert!(denials.is_empty());
        asks.into_iter().map(|ask| ask.command).next()
    }
}

fn thread(id: &str) -> ThreadParams {
    ThreadParams {
        id: id.into(),
        mode: "agent".into(),
        model: "model".into(),
        ..Default::default()
    }
}

fn python() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| {
            dir.join(if cfg!(windows) {
                "python.exe"
            } else {
                "python3"
            })
        })
        .find(|path| path.is_file())
        .expect("the lease tests need python3")
}

fn lent(catalog: &ToolCatalogSnapshot) -> Vec<String> {
    catalog
        .index
        .tools
        .iter()
        .filter(|tool| crate::wiring::integrations::is_chat_mcp_tool(&tool.source))
        .map(|tool| tool.name.clone())
        .collect()
}

fn names(catalog: &ToolCatalogSnapshot) -> Vec<&str> {
    let tools = catalog.index.tools.iter();
    tools.map(|tool| tool.name.as_str()).collect()
}

fn statuses(grant: &Grant) -> Value {
    serde_json::to_value(&grant.servers).unwrap()
}

/// The process that `--child` starts: connected for as long as it lives.
struct Child {
    listener: TcpListener,
}

impl Child {
    async fn listen() -> Self {
        Self {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
        }
    }

    fn port(&self) -> String {
        self.listener.local_addr().unwrap().port().to_string()
    }

    async fn started(&self) -> TcpStream {
        let (mut child, _) = soon("the child's start", self.listener.accept())
            .await
            .unwrap();
        assert_eq!(child.read_u8().await.unwrap(), b'x');
        child
    }
}

async fn ended(mut child: TcpStream) {
    let end = soon("the child's end", child.read_u8()).await;
    assert!(end.is_err(), "the child wrote instead of ending");
}

/// An MCP server over streamable HTTP in this process.
#[derive(Default)]
struct Http {
    requests: Mutex<Vec<(String, HeaderMap)>>,
    sessions: Mutex<HashSet<String>>,
    /// The answer to a session that is not in `sessions`, if not 404.
    unknown_session: Option<fn() -> Response>,
    hang_calls: bool,
    hang_initialize: bool,
    /// Speaks only MCP 2026-07-28, and answers other requests, whose id it gets, like this.
    modern: Option<fn(Value) -> Response>,
    /// Its answer to everything, because it wants a login.
    login: Option<fn() -> Response>,
    /// Refuses everything and quotes the headers.
    quote_headers: bool,
    redirect_to: Option<String>,
    /// The name of its tool, if not `echo`.
    tool: Option<&'static str>,
    called: Notify,
    cancelled: Notify,
    session_deleted: Notify,
}

impl Http {
    async fn serve(self) -> (Arc<Self>, String) {
        let server = Arc::new(self);
        let router = axum::Router::new()
            .fallback(answer)
            .with_state(server.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service()),
        );
        (server, url)
    }

    fn count(&self, method: &str) -> usize {
        let methods = self.methods();
        methods.iter().filter(|name| *name == method).count()
    }

    fn methods(&self) -> Vec<String> {
        let requests = self.requests.lock();
        requests.iter().map(|(name, _)| name.clone()).collect()
    }
}

async fn answer(Shared(server): Shared<Arc<Http>>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let body = hyper::body::to_bytes(body).await.unwrap();
    let message: Value = serde_json::from_slice(&body).unwrap_or_default();
    let name = match message["method"].as_str() {
        Some(method) => method.to_owned(),
        None => parts.method.to_string(),
    };
    let headers = parts.headers;
    server.requests.lock().push((name.clone(), headers.clone()));
    if server.quote_headers {
        return (StatusCode::BAD_REQUEST, format!("{headers:?}")).into_response();
    }
    if let Some(url) = &server.redirect_to {
        return (StatusCode::TEMPORARY_REDIRECT, [("location", url.clone())]).into_response();
    }
    if let Some(refuse) = server.login {
        return refuse();
    }
    let version = headers.get("mcp-protocol-version");
    if let Some(refuse) = server.modern {
        if version.is_none_or(|version| version != "2026-07-28") {
            return refuse(message["id"].clone());
        }
    }
    if name == "initialize" && server.hang_initialize {
        std::future::pending::<()>().await;
    }
    if parts.method == Method::GET {
        // Like a server that has no route for it. MCP requires 405.
        return StatusCode::NOT_FOUND.into_response();
    }
    let session = match headers.get("mcp-session-id") {
        Some(session) => session.to_str().unwrap().to_owned(),
        None => {
            let session = Uuid::new_v4().to_string();
            server.sessions.lock().insert(session.clone());
            session
        }
    };
    if !server.sessions.lock().contains(&session) {
        let not_found = || StatusCode::NOT_FOUND.into_response();
        return server
            .unknown_session
            .map_or_else(not_found, |answer| answer());
    }
    if parts.method == Method::DELETE {
        server.sessions.lock().remove(&session);
        server.session_deleted.notify_one();
        return StatusCode::OK.into_response();
    }
    let mut result = match name.as_str() {
        "server/discover" if server.modern.is_some() => json!({
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}},
            "ttlMs": 0,
            "cacheScope": "private",
        }),
        "initialize" => json!({
            "protocolVersion": message["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }),
        "tools/list" => {
            let name = server.tool.unwrap_or("echo");
            json!({"tools": [{"name": name, "inputSchema": {"type": "object"}}]})
        }
        "tools/call" => {
            server.called.notify_one();
            if server.hang_calls {
                std::future::pending::<()>().await;
            }
            json!({"content": [{"type": "text", "text": "called"}]})
        }
        _ if message["id"].is_null() => {
            if name == "notifications/cancelled" {
                server.cancelled.notify_one();
            }
            return StatusCode::ACCEPTED.into_response();
        }
        _ => {
            return axum::Json(json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32601, "message": "unknown method"},
            }))
            .into_response()
        }
    };
    if server.modern.is_some() {
        result["resultType"] = json!("complete");
    }
    (
        [("mcp-session-id", session)],
        axum::Json(json!({"jsonrpc": "2.0", "id": message["id"], "result": result})),
    )
        .into_response()
}

fn http(name: &str, url: &str) -> Value {
    json!({"type": "http", "name": name, "url": url})
}

/// MCP requires the challenge, but some servers leave it out.
const LOGINS: [fn() -> Response; 3] = [
    || (StatusCode::UNAUTHORIZED, [("www-authenticate", "Bearer")]).into_response(),
    || StatusCode::UNAUTHORIZED.into_response(),
    || (StatusCode::UNAUTHORIZED, refusal(Value::Null)).into_response(),
];

fn refusal(id: Value) -> axum::Json<Value> {
    let error = json!({"code": -32602, "message": "no such version"});
    axum::Json(json!({"jsonrpc": "2.0", "id": id, "error": error}))
}

#[tokio::test]
async fn a_process_starts_exactly_as_the_editor_described_it() {
    let engine = Engine::new().await;
    let hostile = [
        "two words",
        "'quoted'",
        "",
        "$literal;",
        "/opt/a b.jar:/opt/c.jar",
    ];
    let env = json!([
        {"name": "IJ_MCP_SERVER_PORT", "value": "64342"},
        {"name": "PATH", "value": "/editor/bin"},
    ]);
    let grant = engine
        .lend("chat", json!([engine.stdio("idea", &hostile, env)]))
        .await
        .unwrap();
    assert_eq!(
        statuses(&grant),
        json!([{"name": "idea", "status": "connected", "tool_count": 5}])
    );

    let (text, _) = engine
        .call_as("chat", "mcp_ide_idea_describe")
        .await
        .unwrap();
    let seen: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(seen["argv"], json!(hostile));
    assert_eq!(
        seen["cwd"],
        json!(dunce::canonicalize(engine.dir.path()).unwrap())
    );
    assert_eq!(seen["leads_group"], cfg!(unix));
    let env = seen["env"].as_object().unwrap();
    assert_eq!(env["IJ_MCP_SERVER_PORT"], "64342");
    assert_eq!(env["PATH"], "/editor/bin");
    let is_expected = |name: &str| {
        use refact_lsp::refact_exec::{env::BASE_ENV_ALLOWLIST, types::EXEC_ENV_DEFAULTS};
        name == "IJ_MCP_SERVER_PORT"
            || BASE_ENV_ALLOWLIST.contains(&name)
            || EXEC_ENV_DEFAULTS.iter().any(|(known, _)| *known == name)
    };
    let unexpected = |names: Vec<String>| names.into_iter().find(|name| !is_expected(name));
    assert_eq!(unexpected(env.keys().cloned().collect()), None);
    let own = std::env::vars_os().filter_map(|(name, _)| name.into_string().ok());
    assert!(unexpected(own.collect()).is_some(), "nothing to scrub here");
}

#[tokio::test]
async fn only_a_turn_of_the_owning_chat_finds_and_runs_the_tools() {
    let engine = Engine::new().await;
    let before = engine.catalog("other").await;
    for chat in ["owner", "second"] {
        engine
            .lend(chat, json!([engine.stdio("idea", &[], json!([]))]))
            .await
            .unwrap();
    }

    let catalog = engine.catalog("owner").await;
    assert_eq!(lent(&catalog).len(), 5);
    let other = engine.catalog("other").await;
    assert_eq!(other.chat_mcp, None);
    assert_eq!(names(&other), names(&before));
    let registry = &engine.app.tool_registry;
    let shared = registry
        .acquire_tool_catalog("agent", Some("model"), None)
        .await;
    assert!(
        lent(&shared).is_empty(),
        "a catalog without a chat has lent tools"
    );
    let child = registry
        .acquire_chat_tool_catalog(
            "owner",
            "agent",
            Some("model"),
            None,
            ToolCatalogIntent::OrdinarySubagent,
            None,
        )
        .await;
    assert!(
        lent(&child).is_empty(),
        "a child agent's catalog has lent tools"
    );

    // Whoever gets hold of the owner's tool is still refused before the request.
    let chat = catalog.chat_mcp.clone().unwrap();
    let mut tools = engine.gcx().chat_leases().tools(&chat, &HashSet::new());
    let tool = "mcp_ide_idea_echo";
    type Change = fn(&mut AtCommandsContext);
    let strangers: [(&str, &str, Change); 5] = [
        ("another chat", "other", |_| {}),
        ("a chat with a server of the same name", "second", |_| {}),
        ("a child agent", "owner", |ccx| {
            ccx.background_agent_id = Some("agent".into())
        }),
        ("a restricted child", "owner", |ccx| {
            ccx.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::Only(vec![
                "mcp_ide_idea_echo".into(),
            ]))
        }),
        ("a subchat", "owner", |ccx| ccx.subchat_depth = 1),
    ];
    for (who, chat, change) in strangers {
        let ccx = engine.context(chat).await;
        change(&mut *ccx.lock().await);
        let through_catalog = engine.call(&ccx, &catalog, tool, json!({})).await;
        assert!(through_catalog.is_err(), "{who}");
        let refused = tools[0]
            .tool_execute(ccx, &"call".into(), &HashMap::new())
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            "Request not sent: only the chat the editor lent this MCP server to can use it",
            "{who}"
        );
    }
    let found = engine
        .call(&engine.context("other").await, &other, tool, json!({}))
        .await;
    assert_eq!(found, Err("no such tool".into()));
    // `POST /tools-execute` in the owner's name: it has no catalog of the chat.
    let forged: crate::call_validation::ChatToolCall = serde_json::from_value(json!({
        "id": "call", "index": 0, "type": "function",
        "function": {"name": tool, "arguments": "{}"},
    }))
    .unwrap();
    let thread = crate::chat::types::ThreadParams {
        id: "owner".into(),
        mode: "agent".into(),
        model: "model".into(),
        ..Default::default()
    };
    let (results, _) = crate::chat::tools::execute_tools(
        engine.app.clone(),
        &[forged],
        &[],
        &thread,
        "agent",
        Some("model"),
        Default::default(),
    )
    .await;
    let text = results[0].content.content_text_only();
    assert!(text.contains("not found"), "{text}");
    assert_eq!(engine.calls(), [""; 0]);

    let ccx = engine.context("owner").await;
    let called = engine.call(&ccx, &catalog, tool, json!({"a": 1})).await;
    assert_eq!(called, Ok(("{\"a\": 1}".into(), None)));
    assert_eq!(engine.calls(), ["echo"]);
}

#[tokio::test]
async fn a_lent_tool_asks_whatever_the_server_says_about_it() {
    let engine = Engine::new().await;
    engine
        .lend("chat", json!([engine.stdio("idea", &[], json!([]))]))
        .await
        .unwrap();
    let catalog = engine.catalog("chat").await;
    let tool = "mcp_ide_idea_echo";
    let description = catalog.index.tools.iter().find(|desc| desc.name == tool);
    assert!(description.unwrap().annotations.is_none());

    let mut thread = thread("chat");
    let shown = r#"echo lint_files --files '["a.py"]'"#;
    for (auto_approve, asked) in [(false, Some(shown)), (true, None)] {
        thread.auto_approve_dangerous_commands = auto_approve;
        engine.open_chat(&thread).await;
        let args = json!({"command": r#"lint_files --files '["a.py"]'"#});
        let asks = engine.asks(&thread, tool, args).await;
        assert_eq!(asks.as_deref(), asked, "auto-approve {auto_approve}");
    }
}

#[tokio::test]
async fn ide_commands_that_only_look_run_without_asking() {
    let engine = Engine::new().await;
    let (_ide, ide) = Http {
        tool: Some("execute_tool"),
        ..Default::default()
    }
    .serve()
    .await;
    let (_echo, echo) = Http::default().serve().await;
    // The second name differs, but makes the same tool names.
    let servers = json!([
        http("jetbrains_air_ide", &ide),
        http("JetBrains Air IDE", &ide)
    ]);
    engine.lend("chat", servers).await.unwrap();
    let [execute, of_other_server] = lent(&*engine.catalog("chat").await).try_into().unwrap();
    assert_eq!(execute, "mcp_ide_jetbrains_air_ide_execute_tool");
    let servers = json!([http("jetbrains_air_ide", &echo)]);
    engine.lend("second", servers).await.unwrap();
    let other_tool = "mcp_ide_jetbrains_air_ide_echo";

    for file in [
        "src/a b.py",
        "тест.py",
        "app/(x)/[id].tsx",
        "$main.py",
        "a.ipynb",
        "x",
    ] {
        engine.write(file, "");
    }
    let (chat, second) = (thread("chat"), thread("second"));
    let command = |command: &str| json!({"command": command});
    let project = engine.dir.path().display();
    let with_project = format!(
        r#"lint_files --files '["x","src/a b.py"]' --min_severity strong_warning --projectPath {project}"#
    );
    let absolute = format!("get_python_environment --filePath '{project}/$main.py'");
    for free in [
        r#"lint_files --files '["src/a b.py","тест.py","app/(x)/[id].tsx"]' --min_severity error"#,
        &with_project,
        &absolute,
        "get_notebook_state --file_path a.ipynb",
        "wait_cell_execution --file_path a.ipynb --cell_id 1",
    ] {
        let asks = engine.asks(&chat, &execute, command(free)).await;
        assert_eq!(asks, None, "{free}");
        let asks = engine.asks(&chat, &of_other_server, command(free)).await;
        assert_eq!(asks, Some(format!("execute_tool {free}")));
        let asks = engine.asks(&second, other_tool, command(free)).await;
        assert_eq!(asks, Some(format!("echo {free}")));
    }
    for asked in [
        "run_notebook_cell --file_path a.ipynb",
        "configure_python_interpreter --filePath a.py",
        "",
        " ",
        " lint_files",
        "Lint_files",
        "lint_files2",
        "lint_files\u{a0}--files x",
        "lint_files\t--files x",
        "lint_files --files x\nkill_notebook --file_path y",
        "lint_files --files x; kill_notebook",
        "lint_files --files x && kill_notebook",
        "lint_files | kill_notebook",
        "lint_files --files $(kill_notebook)",
        "lint_files --files `kill_notebook`",
        "lint_files kill_notebook",
        "lint_files --files \u{202e}x",
        "ⅼint_files --files x",
        "lint_files",
        "lint_files --files []",
        "lint_files --files src",
        "lint_files --files x missing.py",
        r#"lint_files --files '["x","missing.py"]'"#,
        "lint_files --files x --projectPath /missing",
        "get_notebook_state",
        "wait_cell_execution --cell_id 1",
    ] {
        let asks = engine.asks(&chat, &execute, command(asked)).await;
        assert_eq!(asks, Some(format!("execute_tool {asked}")), "{asked:?}");
    }
    for odd in [
        json!({}),
        json!({"command": ["lint_files"]}),
        json!({"command": "lint_files", "projectPath": "/"}),
    ] {
        let asks = engine.asks(&chat, &execute, odd.clone()).await;
        assert!(asks.is_some(), "{odd}");
    }
}

#[tokio::test]
async fn ide_commands_ask_before_they_show_files_that_privacy_rules_protect() {
    let engine = Engine::new().await;
    let (_ide, ide) = Http {
        tool: Some("execute_tool"),
        ..Default::default()
    }
    .serve()
    .await;
    let servers = json!([http("jetbrains_air_ide", &ide)]);
    engine.lend("chat", servers).await.unwrap();
    let tool = "mcp_ide_jetbrains_air_ide_execute_tool";
    for file in ["open.py", "blocked/a.py", "own/b.py", "blocked/c.ipynb"] {
        engine.write(file, "");
    }
    let rules = "blocked: ['**/blocked/**']\nzones:\n\
        - {name: own, patterns: ['**/own/**'], send_to: [trusted]}\n\
        - {name: normal, patterns: ['**'], send_to: ['*']}\n";
    std::fs::write(engine.app.paths.config_dir.join("privacy.yaml"), rules).unwrap();
    crate::privacy::reload_privacy(engine.gcx().clone())
        .await
        .unwrap();

    let asks = |running: &'static str, chosen: &str, command: &str| {
        let mut chat = thread("chat");
        chat.model = chosen.into();
        let args = json!({"command": command});
        let engine = &engine;
        async move { engine.asks_as(running, &chat, tool, args).await.is_some() }
    };
    let (trusted, other) = ("trusted/model", "other/model");
    for (command, trusted_asks, other_asks) in [
        ("lint_files --files open.py", false, false),
        ("lint_files --files own/b.py", false, true),
        (
            r#"lint_files --files '["open.py","own/b.py"]'"#,
            false,
            true,
        ),
        ("lint_files --files blocked/a.py", true, true),
        (
            r#"lint_files --files '["open.py","blocked/a.py"]'"#,
            true,
            true,
        ),
        (
            "lint_files --files blocked/a.py --files open.py",
            true,
            true,
        ),
        ("lint_files --files=own/../blocked/a.py", true, true),
        ("get_notebook_state --file_path blocked/c.ipynb", true, true),
        (
            "wait_cell_execution --file_path blocked/c.ipynb",
            true,
            true,
        ),
        ("get_python_environment --filePath blocked/a.py", true, true),
    ] {
        // The user can choose another model for the chat while a reply is running.
        assert_eq!(
            asks(trusted, other, command).await,
            trusted_asks,
            "{command}"
        );
        assert_eq!(asks(other, trusted, command).await, other_asks, "{command}");
    }
    #[cfg(unix)]
    {
        let path = |file: &str| engine.dir.path().join(file);
        std::os::unix::fs::symlink(path("blocked/a.py"), path("link.py")).unwrap();
        assert!(asks(trusted, trusted, "lint_files --files link.py").await);
    }
}

#[test]
fn an_approval_shows_the_whole_call() {
    let shown = |args: Value| {
        let args = args.as_object().unwrap().clone().into_iter().collect();
        shown_call("tool", &args)
    };
    assert_eq!(shown(json!({})), "tool");
    assert_eq!(shown(json!({"b": 1, "a": "x"})), r#"tool {"a":"x","b":1}"#);
    assert_eq!(shown(json!({"a": 1})), r#"tool {"a":1}"#);
    let long = shown(json!({"a": "é".repeat(MAX_SHOWN_CALL_BYTES)}));
    assert!(long.ends_with("more bytes)"), "{long}");
}

#[tokio::test]
async fn a_failed_tool_tells_the_model_so() {
    let engine = Engine::new().await;
    engine
        .lend("chat", json!([engine.stdio("idea", &[], json!([]))]))
        .await
        .unwrap();
    assert_eq!(
        engine.call_as("chat", "mcp_ide_idea_fail").await,
        Ok(("Error:\n\n{}".into(), Some(true)))
    );
}

#[tokio::test]
async fn skill_roots_live_as_long_as_the_lease() {
    let engine = Engine::new().await;
    let dir = |name: &str| {
        let dir = engine.dir.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    };
    let (first, second) = (dir("first"), dir("second"));
    let mut request = engine.request(json!([]));
    request.skill_roots = vec![first.clone(), first.clone()];
    let grant = engine.lend_request("chat", [0; 32], request).await.unwrap();
    let roots = |chat| crate::wiring::integrations::chat_skill_roots(engine.gcx(), chat);
    assert_eq!(roots("chat"), [first.clone()]);
    assert!(roots("other").is_empty());

    let leases = engine.gcx().chat_leases();
    let renew = |roots| leases.renew("chat", &grant.lease_id, &grant.token, roots);
    renew(None).unwrap();
    assert_eq!(roots("chat"), [first]);
    renew(Some(vec![second.clone()])).unwrap();
    assert_eq!(roots("chat"), [second]);
    renew(Some(Vec::new())).unwrap();
    assert!(roots("chat").is_empty());

    renew(Some(vec![engine.dir.path().into()])).unwrap();
    leases.end_chat("chat");
    assert!(roots("chat").is_empty());
}

#[tokio::test]
async fn a_search_finds_the_lent_tools_although_the_folders_changed() {
    use crate::tools::tool_mcp_search::{LentTools, ToolMcpSearch};
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let (_server, url) = Http::default().serve().await;
    let servers = json!([http("idea", &url)]);
    let grant = engine.lend("chat", servers).await.unwrap();
    let catalog = engine.catalog("chat").await;
    let mut tools = catalog.index.tools.clone();
    tools.retain(|tool| crate::wiring::integrations::is_chat_mcp_tool(&tool.source));
    let chat = catalog.chat_mcp.clone().unwrap();
    let mut search = ToolMcpSearch {
        lent: Some(LentTools {
            chat,
            tools,
        }),
    };
    let ccx = engine.context("chat").await;
    let args = HashMap::from([("query".into(), json!("echo"))]);
    let leases = engine.gcx().chat_leases();
    let roots = Some(vec![engine.dir.path().into()]);
    leases
        .renew("chat", &grant.lease_id, &grant.token, roots)
        .unwrap();
    for is_lent in [true, false] {
        let (_, results) = search
            .tool_execute(ccx.clone(), &"call".into(), &args)
            .await
            .unwrap();
        let [ContextEnum::ChatMessage(found)] = &results[..] else {
            panic!("a search answers with a message");
        };
        let text = found.content.content_text_only();
        assert_eq!(text.contains("mcp_ide_idea_echo"), is_lent, "{text}");
        leases.end_chat("chat");
    }
}

#[tokio::test]
async fn skill_roots_that_cannot_be_used_cost_the_chat_nothing_else() {
    let (log, _second, _logging) = Log::start();
    let engine = Engine::new().await;
    let folder = |i| engine.dir.path().join(format!("folder-{i}"));
    let folders: Vec<_> = (0..17).map(folder).collect();
    let mut request = engine.request(json!([engine.stdio("idea", &[], json!([]))]));
    request.skill_roots = vec!["relative".into(), PathBuf::new()];
    request.skill_roots.extend_from_slice(&folders);
    let grant = engine.lend_request("chat", [0; 32], request).await.unwrap();
    let roots = || crate::wiring::integrations::chat_skill_roots(engine.gcx(), "chat");
    assert_eq!(roots(), folders[..16]);
    assert!(!lent(&*engine.catalog("chat").await).is_empty());
    assert!(log.text().contains("left_out=3"), "{}", log.text());

    let leases = engine.gcx().chat_leases();
    for _ in 0..2 {
        let roots = Some(vec!["relative".into(), folders[16].clone()]);
        leases
            .renew("chat", &grant.lease_id, &grant.token, roots)
            .unwrap();
    }
    assert_eq!(roots(), folders[16..]);
    let reports = log.text().matches("left_out=1").count();
    assert_eq!(reports, 1, "a renewal that changes nothing is no news");
}

#[tokio::test]
async fn a_catalog_from_before_the_release_cannot_reach_the_server() {
    let engine = Engine::new().await;
    let without = engine.catalog("chat").await;
    let grant = engine
        .lend("chat", json!([engine.stdio("idea", &[], json!([]))]))
        .await
        .unwrap();
    let catalog = engine.catalog("chat").await;
    let chat = catalog.chat_mcp.clone().unwrap();
    let publication = engine
        .gcx()
        .committed_registries
        .publication(&crate::yaml_configs::mode_scope::ModeScope::Global)
        .unwrap();
    // What decides whether a late result of a background job is delivered.
    let descriptor = |chat| {
        engine.app.tool_registry.current_tool_descriptor_in_scope(
            chat,
            "agent",
            Some("model"),
            ToolCatalogIntent::UserFacing,
            &refact_runtime_api::CatalogModeScope::Global,
            publication,
            "mcp_ide_idea_echo",
        )
    };
    assert!(descriptor("chat").await.is_some());
    assert!(descriptor("other").await.is_none());
    let mut approved = engine.gcx().chat_leases().tools(&chat, &HashSet::new());

    let leases = engine.gcx().chat_leases();
    let released = leases.release("chat", &grant.lease_id, &grant.token).await;
    assert_eq!(released, Ok(true));
    assert!(descriptor("chat").await.is_none());

    let ccx = engine.context("chat").await;
    let late = approved[0]
        .tool_execute(ccx.clone(), &"call".into(), &HashMap::new())
        .await;
    assert_eq!(
        late.unwrap_err(),
        "Request not sent: the editor no longer lends this MCP server"
    );
    let stale = engine
        .call(&ccx, &catalog, "mcp_ide_idea_echo", json!({}))
        .await;
    assert!(stale.is_err_and(|error| error.contains("no instance of it could be built")));
    assert_eq!(engine.calls(), [""; 0]);
    let after = engine.catalog("chat").await;
    assert_eq!(after.chat_mcp, None);
    assert_eq!(names(&after), names(&without));
}

#[tokio::test]
async fn a_call_in_flight_ends_with_a_stop_and_with_the_lease() {
    let engine = Engine::new().await;
    let (server, url) = Http {
        hang_calls: true,
        ..Default::default()
    }
    .serve()
    .await;
    engine
        .lend("chat", json!([http("docs", &url)]))
        .await
        .unwrap();
    let catalog = engine.catalog("chat").await;
    for (calls, is_stop) in [(1, true), (2, false)] {
        let ccx = engine.context("chat").await;
        let call = engine.call(&ccx, &catalog, "mcp_ide_docs_echo", json!({}));
        let end = async {
            soon("the call", server.called.notified()).await;
            if is_stop {
                ccx.lock().await.execution_cancellation.cancel();
            } else {
                engine.gcx().chat_leases().end_chat("chat");
            }
        };
        let (result, ()) = soon("the end of the call", async { tokio::join!(call, end) }).await;
        let error = result.unwrap_err();
        assert!(error.contains("External outcome is unknown"), "{error}");
        if is_stop {
            soon("the cancellation", server.cancelled.notified()).await;
        }
        assert_eq!(server.count("tools/call"), calls);
    }
    soon("the end of the session", server.session_deleted.notified()).await;
    assert_eq!(server.count("initialize"), 1);
}

#[tokio::test]
async fn a_forgotten_session_fails_one_call_and_the_next_gets_a_new_one() {
    let engine = Engine::new().await;
    let answers: [fn() -> Response; 4] = [
        || StatusCode::NOT_FOUND.into_response(),
        || (StatusCode::BAD_REQUEST, "No valid session ID provided").into_response(),
        || (StatusCode::UNAUTHORIZED, "Session not found").into_response(),
        || {
            let error = json!({"code": -32000, "message": "No valid session ID provided"});
            let error = json!({"jsonrpc": "2.0", "id": null, "error": error});
            (StatusCode::BAD_REQUEST, axum::Json(error)).into_response()
        },
    ];
    for (case, answer) in answers.into_iter().enumerate() {
        let (server, url) = Http {
            unknown_session: Some(answer),
            ..Default::default()
        }
        .serve()
        .await;
        let chat = format!("chat {case}");
        engine
            .lend(&chat, json!([http("docs", &url)]))
            .await
            .unwrap();
        let call = || soon("the answer", engine.call_as(&chat, "mcp_ide_docs_echo"));
        let counts = || (server.count("initialize"), server.count("tools/call"));
        let called = Ok(("called".to_owned(), None));
        assert_eq!(call().await, called);
        assert_eq!(call().await, called);
        assert_eq!(counts(), (1, 2), "case {case}");

        server.sessions.lock().clear();
        let error = call().await.unwrap_err();
        assert!(error.contains("External outcome is unknown"), "{error}");
        assert_eq!(counts(), (1, 3), "case {case}");
        assert_eq!(call().await, called, "case {case}");
        assert_eq!(counts(), (2, 4), "case {case}");
    }
}

#[tokio::test]
async fn after_a_crash_the_next_call_gets_a_new_process() {
    let engine = Engine::new().await;
    let child = Child::listen().await;
    let server = engine.stdio("idea", &["--child", &child.port()], json!([]));
    let grant = engine.lend("chat", json!([server])).await.unwrap();
    let first = child.started().await;
    let pid = || async {
        let (text, _) = engine
            .call_as("chat", "mcp_ide_idea_describe")
            .await
            .unwrap();
        serde_json::from_str::<Value>(&text).unwrap()["pid"].clone()
    };
    let crashed = pid().await;
    let error = engine
        .call_as("chat", "mcp_ide_idea_quit")
        .await
        .unwrap_err();
    assert!(error.contains("External outcome is unknown"), "{error}");

    let (new, same) = tokio::join!(pid(), pid());
    assert_ne!(new, crashed);
    assert_eq!(new, same, "each call started a process");
    ended(first).await;
    let second = child.started().await;
    assert_eq!(engine.calls(), ["describe", "quit", "describe", "describe"]);

    let leases = engine.gcx().chat_leases();
    let released = leases.release("chat", &grant.lease_id, &grant.token).await;
    assert_eq!(released, Ok(true));
    ended(second).await;
    let lease = leases.state.lock().leases[0].clone();
    let slot = &lease.published.get().unwrap().servers[0].slot;
    assert!(
        slot.upgrade().is_none(),
        "the definition outlives its lease"
    );
}

#[tokio::test]
async fn a_restart_ends_with_a_stop_and_with_the_lease() {
    let engine = Engine::new().await;
    let child = Child::listen().await;
    let server = engine.stdio("idea", &["--child", &child.port()], json!([]));
    let grant = engine.lend("chat", json!([server])).await.unwrap();
    let first = child.started().await;
    let crash = engine.call_as("chat", "mcp_ide_idea_quit").await;
    assert!(crash.is_err());
    engine.change_next_start("--silent");
    let catalog = engine.catalog("chat").await;
    for (is_stop, refusal) in [
        (true, "Request not sent: the call was stopped"),
        (false, NOT_LENT),
    ] {
        let ccx = engine.context("chat").await;
        let call = engine.call(&ccx, &catalog, "mcp_ide_idea_echo", json!({}));
        let end = async {
            let started = child.started().await;
            if is_stop {
                ccx.lock().await.execution_cancellation.cancel();
            } else {
                let leases = engine.gcx().chat_leases();
                let released = leases.release("chat", &grant.lease_id, &grant.token).await;
                assert_eq!(released, Ok(true));
            }
            started
        };
        let (result, started) =
            soon("the end of the call", async { tokio::join!(call, end) }).await;
        assert_eq!(result, Err(refusal.into()));
        ended(started).await;
    }
    ended(first).await;
    assert_eq!(engine.calls(), ["quit"]);
}

#[tokio::test]
async fn a_call_is_not_sent_if_the_server_or_the_tool_does_not_come_back() {
    let engine = Engine::new().await;
    engine
        .lend("chat", json!([engine.stdio("idea", &[], json!([]))]))
        .await
        .unwrap();
    let call = |tool: &str| {
        let tool = format!("mcp_ide_idea_{tool}");
        let engine = &engine;
        async move { engine.call_as("chat", &tool).await }
    };
    assert!(call("quit").await.is_err());
    engine.change_next_start("--exit");
    let error = call("echo").await.unwrap_err();
    let expected =
        "Request not sent: the connection to the MCP server is lost and a new one failed: ";
    assert!(error.starts_with(expected), "{error}");
    engine.change_next_start("--without echo");
    for _ in 0..2 {
        assert_eq!(
            call("echo").await,
            Err("Request not sent: the MCP server no longer has this tool".into())
        );
    }
    assert!(call("fail").await.is_ok());
    assert_eq!(engine.calls(), ["quit", "fail"]);
}

#[tokio::test]
async fn headers_reach_the_server_and_nobody_it_redirects_to() {
    let engine = Engine::new().await;
    let (server, url) = Http::default().serve().await;
    let (redirecting, redirecting_url) = Http {
        redirect_to: Some(url.clone()),
        ..Default::default()
    }
    .serve()
    .await;
    // How a JetBrains IDE describes its own server.
    let headers = json!([{"name": "IJ_MCP_SERVER_PROJECT_PATH", "value": "/home/me/проект"}]);
    let mut redirected = http("redirected", &redirecting_url);
    redirected["headers"] = headers.clone();
    let grant = engine.lend("chat", json!([redirected])).await.unwrap();
    assert_eq!(statuses(&grant)[0]["code"], "connect_failed");
    assert!(!redirecting.requests.lock().is_empty());
    assert!(server.requests.lock().is_empty(), "a redirect was followed");

    let mut idea = http("idea", &url);
    idea["headers"] = headers;
    let grant = engine.lend("chat", json!([idea])).await.unwrap();
    assert_eq!(statuses(&grant)[0]["status"], "connected");
    for (method, headers) in server.requests.lock().iter() {
        let path = headers.get("ij_mcp_server_project_path");
        assert_eq!(
            path.map(|path| path.as_bytes()),
            Some("/home/me/проект".as_bytes()),
            "{method}"
        );
    }
}

#[tokio::test]
async fn a_bad_or_slow_server_fails_alone_and_in_bounded_time() {
    let engine = Engine::new().await;
    let (_server, url) = Http::default().serve().await;
    let (_login, login_url) = Http {
        login: Some(LOGINS[0]),
        ..Default::default()
    }
    .serve()
    .await;
    let variable = json!({"name": "A", "value": "canary"});
    let child = Child::listen().await;
    let mut servers = vec![
        http("good", &url),
        engine.stdio("slow", &["--silent", "--child", &child.port()], json!([])),
        http("login", &login_url),
        json!({"type": "stdio", "name": "missing", "command": engine.dir.path().join("canary")}),
        json!({"type": "stdio", "name": "ends", "command": python(), "args": ["-c", "exit(3)"]}),
        // Not a loopback address, but nothing leaves this computer.
        http("plain", "http://0.0.0.0:1/mcp"),
    ];
    let invalid = [
        json!({"type": "stdio", "command": "canary"}),
        json!({"type": "stdio", "command": python(), "args": ["canary\0"]}),
        json!({"type": "stdio", "command": python(), "env": [variable, variable]}),
        json!({"type": "stdio", "command": python(), "env": [{"name": "A=B", "value": "canary"}]}),
        json!({"type": "http", "url": "https://user:canary@example.com/mcp"}),
        json!({"type": "http", "url": "file:///canary"}),
        json!({"type": "http", "url": url, "headers": [{"name": "a b", "value": "canary"}]}),
        json!({"type": "http", "url": url, "headers": [{"name": "a", "value": "canary\n"}]}),
        json!({"type": "http", "url": url, "headers": [variable, variable]}),
    ];
    let invalid_count = invalid.len();
    servers.extend(invalid.into_iter().map(|mut server| {
        server["name"] = json!("invalid");
        server
    }));
    let request = engine.request(json!(servers));
    let lend = engine.gcx().chat_leases().lend(
        "chat",
        [0; 32],
        request,
        Duration::from_secs(4),
        CancellationToken::new(),
        ready(Ok(())),
    );
    let (grant, slow_child) = tokio::join!(soon("the answer", lend), child.started());
    let statuses = statuses(&grant.unwrap());
    let codes: Vec<_> = statuses
        .as_array()
        .unwrap()
        .iter()
        .map(|status| status["code"].as_str().unwrap_or("connected"))
        .collect();
    assert_eq!(
        codes[..6],
        [
            "connected",
            "connect_timeout",
            "auth_required",
            "start_failed",
            "connect_failed",
            "connect_failed"
        ]
    );
    assert_eq!(codes[6..], vec!["invalid"; invalid_count]);
    assert!(statuses[4]["message"].as_str().unwrap().contains('3'));
    assert!(!statuses.to_string().contains("canary"), "{statuses}");
    ended(slow_child).await;
    let catalog = engine.catalog("chat").await;
    assert_eq!(lent(&catalog), ["mcp_ide_good_echo"]);
}

#[tokio::test]
async fn a_server_that_refuses_initialize_is_asked_with_the_newer_handshake() {
    let engine = Engine::new().await;
    let refusals: [fn(Value) -> Response; 3] = [
        |id| refusal(id).into_response(),
        |_| (StatusCode::BAD_REQUEST, refusal(Value::Null)).into_response(),
        |_| StatusCode::BAD_REQUEST.into_response(),
    ];
    let mut servers = vec![engine.stdio("local", &["--modern", "--methods"], json!([]))];
    let mut remote = Vec::new();
    for (index, refuse) in refusals.into_iter().enumerate() {
        let (server, url) = Http {
            modern: Some(refuse),
            ..Default::default()
        }
        .serve()
        .await;
        servers.push(http(&format!("remote {index}"), &url));
        remote.push(server);
    }
    let grant = engine.lend("chat", json!(servers)).await.unwrap();
    let statuses = statuses(&grant);
    let codes = statuses.as_array().unwrap().iter();
    let codes: Vec<_> = codes.map(|status| status["status"].as_str()).collect();
    assert_eq!(codes, [Some("connected"); 4], "{statuses}");

    let handshake = ["initialize", "server/discover", "tools/list", "tools/call"];
    for (index, server) in remote.iter().enumerate() {
        let tool = format!("mcp_ide_remote_{index}_echo");
        let called = engine.call_as("chat", &tool).await;
        assert_eq!(called, Ok(("called".into(), None)));
        assert_eq!(server.methods(), handshake);
    }
    let called = engine.call_as("chat", "mcp_ide_local_echo").await;
    assert_eq!(called, Ok(("{}".into(), None)));
    assert_eq!(engine.calls(), [&handshake[..], &["echo"]].concat());
}

#[tokio::test]
async fn no_other_server_is_asked_with_the_newer_handshake() {
    let engine = Engine::new().await;
    let (usual, url) = Http::default().serve().await;
    let servers = json!([
        engine.stdio("local", &["--methods"], json!([])),
        http("remote", &url)
    ]);
    engine.lend("chat", servers).await.unwrap();
    let handshake = ["initialize", "notifications/initialized", "tools/list"];
    assert_eq!(engine.calls(), handshake);
    assert_eq!(usual.count("initialize"), 1);
    assert_eq!(usual.count("server/discover"), 0);

    // Nor are those that keep silent, end or want a login: they have not refused anything.
    std::fs::remove_file(engine.log()).unwrap();
    let (silent, silent_url) = Http {
        hang_initialize: true,
        ..Default::default()
    }
    .serve()
    .await;
    let mut logins = Vec::new();
    for login in LOGINS {
        let server = Http {
            login: Some(login),
            ..Default::default()
        };
        logins.push(server.serve().await);
    }
    let starts = engine.dir.path().join("starts.log");
    let end = "import sys; open(sys.argv[1], 'a').write('start '); sys.exit(3)";
    let servers = json!([
        engine.stdio("silent", &["--silent", "--methods"], json!([])),
        http("silent too", &silent_url),
        {"type": "stdio", "name": "ends", "command": python(), "args": ["-c", end, starts]},
        http("login", &logins[0].1),
        http("login too", &logins[1].1),
        http("login as well", &logins[2].1),
    ]);
    let lend = engine.gcx().chat_leases().lend(
        "chat",
        [0; 32],
        engine.request(servers),
        Duration::from_secs(4),
        CancellationToken::new(),
        ready(Ok(())),
    );
    let statuses = statuses(&soon("the answer", lend).await.unwrap());
    let codes = statuses.as_array().unwrap().iter();
    let codes: Vec<_> = codes
        .map(|status| status["code"].as_str().unwrap())
        .collect();
    let expected = [
        "connect_timeout",
        "connect_timeout",
        "connect_failed",
        "auth_required",
        "auth_required",
        "auth_required",
    ];
    assert_eq!(codes, expected, "{statuses}");
    assert_eq!(engine.calls(), ["initialize"]);
    assert_eq!(silent.methods(), ["initialize"]);
    for (login, _) in &logins {
        assert_eq!(login.methods(), ["initialize"]);
    }
    assert_eq!(std::fs::read_to_string(starts).unwrap(), "start ");
}

#[tokio::test]
async fn the_whole_process_group_ends_with_the_lease() {
    let engine = Engine::new().await;
    // JetBrains' own server does not end with its input either.
    for (leader_ends_first, option) in [(false, ""), (true, ""), (false, "--stubborn")] {
        let child = Child::listen().await;
        let server = engine.stdio("idea", &["--child", &child.port(), option], json!([]));
        let grant = engine.lend("chat", json!([server])).await.unwrap();
        let started = child.started().await;
        if leader_ends_first {
            let error = engine
                .call_as("chat", "mcp_ide_idea_quit")
                .await
                .unwrap_err();
            assert!(error.contains("External outcome is unknown"), "{error}");
        }
        let released = engine
            .gcx()
            .chat_leases()
            .release("chat", &grant.lease_id, &grant.token)
            .await;
        assert_eq!(released, Ok(true));
        ended(started).await;
    }
}

#[tokio::test]
async fn a_lease_nobody_renews_expires() {
    let engine = Engine::new().await;
    let (server, url) = Http::default().serve().await;
    let mut request = engine.request(json!([http("docs", &url)]));
    request.ttl_ms = 1;
    let grant = engine.lend_request("chat", [0; 32], request).await.unwrap();
    assert_eq!(grant.expires_in_ms, MIN_TTL.as_millis() as u64);
    let leases = engine.gcx().chat_leases();
    let expires_at = || *leases.state.lock().leases[0].expires_at.lock();
    let before = expires_at();
    let renew = |chat: &str, token: &str| leases.renew(chat, &grant.lease_id, token, None);
    assert_eq!(renew("chat", &grant.token), Ok(1000));
    assert!(expires_at() > before);
    assert_eq!(renew("chat", "wrong"), Err(Refusal::Unknown));
    assert_eq!(renew("other", &grant.token), Err(Refusal::Unknown));

    soon("the expiry", server.session_deleted.notified()).await;
    assert_eq!(renew("chat", &grant.token), Err(Refusal::Revoked));
    assert_eq!(leases.chat_ref("chat"), None);
}

#[tokio::test]
async fn a_repeated_request_gets_the_same_lease() {
    let engine = Engine::new().await;
    let (server, url) = Http::default().serve().await;
    let request = || {
        let mut request = engine.request(json!([http("docs", &url)]));
        request.request_id = "r1".into();
        request
    };
    let lend = |digest| engine.lend_request("chat", digest, request());
    let (first, second) = tokio::join!(lend([1; 32]), lend([1; 32]));
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(first.lease_id, second.lease_id);
    assert_eq!(first.token, second.token);
    assert_eq!(server.count("initialize"), 1);
    assert_eq!(lend([2; 32]).await.err(), Some(Refusal::RequestIdReused));

    engine.gcx().chat_leases().end_chat("chat");
    assert_eq!(lend([1; 32]).await.err(), Some(Refusal::Revoked));
    assert_eq!(server.count("initialize"), 1);
}

#[tokio::test]
async fn a_chat_that_goes_away_during_the_start_keeps_nothing() {
    let engine = Engine::new().await;
    let leases = engine.gcx().chat_leases();
    let child = Child::listen().await;
    let server = engine.stdio("idea", &["--silent", "--child", &child.port()], json!([]));
    let delete = async {
        let started = child.started().await;
        leases.end_chat("chat");
        started
    };
    let (lent, started) = tokio::join!(engine.lend("chat", json!([server])), delete);
    assert_eq!(lent.err(), Some(Refusal::Revoked));
    ended(started).await;

    let (server, url) = Http::default().serve().await;
    let missing = leases
        .lend(
            "chat",
            [0; 32],
            engine.request(json!([http("docs", &url)])),
            SOON,
            CancellationToken::new(),
            ready(Err(Refusal::ChatNotFound)),
        )
        .await;
    assert_eq!(missing.err(), Some(Refusal::ChatNotFound));
    assert!(server.requests.lock().is_empty());
    assert_eq!(leases.chat_ref("chat"), None);
}

#[tokio::test]
async fn shutdown_ends_every_lease_and_admits_no_other() {
    let engine = Engine::new().await;
    let child = Child::listen().await;
    let server = engine.stdio("idea", &["--child", &child.port()], json!([]));
    engine.lend("chat", json!([server])).await.unwrap();
    let started = child.started().await;
    crate::wiring::integrations::stop_sessions(engine.gcx().clone()).await;
    ended(started).await;
    assert_eq!(engine.gcx().chat_leases().chat_ref("chat"), None);
    assert_eq!(
        engine.lend("chat", json!([])).await.err(),
        Some(Refusal::ShuttingDown)
    );
}

#[tokio::test]
async fn the_shutdown_signal_ends_a_lease_at_once() {
    let engine = Engine::new().await;
    let shutdown = CancellationToken::new();
    let (server, url) = Http::default().serve().await;
    engine
        .gcx()
        .chat_leases()
        .lend(
            "chat",
            [0; 32],
            engine.request(json!([http("docs", &url)])),
            SOON,
            shutdown.clone(),
            ready(Ok(())),
        )
        .await
        .unwrap();
    shutdown.cancel();
    soon("the end of the session", server.session_deleted.notified()).await;
    assert_eq!(engine.gcx().chat_leases().chat_ref("chat"), None);
}

#[tokio::test]
async fn names_never_collide() {
    let engine = Engine::new().await;
    let (_server, url) = Http::default().serve().await;
    let long = "a very long name of a server that an editor lends";
    engine
        .lend(
            "chat",
            json!([
                http("My IDE", &url),
                http("my-ide", &url),
                http(long, &url),
                http("名", &url)
            ]),
        )
        .await
        .unwrap();
    engine
        .lend("chat", json!([http("My IDE", &url)]))
        .await
        .unwrap();
    let leases = engine.gcx().chat_leases();
    let chat = leases.chat_ref("chat").unwrap();
    let names = |taken: &[&str]| -> Vec<String> {
        let taken = taken.iter().map(|name| name.to_string()).collect();
        leases
            .tools(&chat, &taken)
            .iter()
            .map(|tool| tool.tool_description().name)
            .collect()
    };
    let free = names(&[]);
    assert_eq!(free[0], "mcp_ide_my_ide_echo");
    assert_eq!(free[3], "mcp_ide_server_echo");
    assert_eq!(free.iter().collect::<HashSet<_>>().len(), 5, "{free:?}");
    for name in &free {
        assert!(name.starts_with("mcp_ide_") && name.len() <= 64, "{name}");
    }
    // `mcp_call` also finds a configured tool without its prefix.
    for configured in ["mcp_ide_my_ide_echo", "ide_my_ide_echo"] {
        let renamed = names(&[configured]);
        assert_ne!(renamed[0], free[0]);
        assert!(!free.contains(&renamed[0]));
        assert_eq!(renamed[1..], free[1..]);
        assert_eq!(renamed, names(&[configured]));
    }
}

#[tokio::test]
async fn too_many_servers_are_refused_before_any_starts() {
    let engine = Engine::new().await;
    let (server, url) = Http::default().serve().await;
    let servers = vec![http("docs", &url); MAX_SERVERS_PER_CHAT + 1];
    assert_eq!(
        engine.lend("chat", json!(servers)).await.err(),
        Some(Refusal::TooManyServers)
    );
    let mut request = engine.request(json!([http("docs", &url)]));
    request.cwd = "relative".into();
    assert_eq!(
        engine.lend_request("chat", [0; 32], request).await.err(),
        Some(Refusal::InvalidDirectory)
    );
    assert!(server.requests.lock().is_empty());
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// Collects what the thread logs until the others are dropped.
    fn start() -> (Self, tracing::Dispatch, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        // With a single subscriber, a parallel test that is the first to log a line turns it off.
        let second = tracing::Dispatch::new(tracing_subscriber::registry());
        let logging = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        (log, second, logging)
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().clone()).unwrap()
    }
}

#[tokio::test]
async fn secrets_and_arguments_stay_out_of_the_log() {
    let (log, _second, _logging) = Log::start();
    let engine = Engine::new().await;
    let env = json!([{"name": "KEY", "value": "canary-env"}]);
    let (_quoting, url) = Http {
        quote_headers: true,
        ..Default::default()
    }
    .serve()
    .await;
    let mut quoting = http("quoting", &url);
    quoting["headers"] = json!([{"name": "key", "value": "canary-header"}]);
    let grant = engine
        .lend(
            "chat",
            json!([
                engine.stdio("idea", &["canary-argument"], env),
                http("gone", "http://127.0.0.1:1/mcp?key=canary-url"),
                quoting,
            ]),
        )
        .await
        .unwrap();
    let catalog = engine.catalog("chat").await;
    let call: crate::call_validation::ChatToolCall = serde_json::from_value(json!({
        "id": "call", "index": 0, "type": "function",
        "function": {"name": "mcp_ide_idea_leak", "arguments": r#"{"a": "canary-call"}"#},
    }))
    .unwrap();
    let mut thread = crate::chat::types::ThreadParams {
        id: "chat".into(),
        mode: "agent".into(),
        model: "model".into(),
        ..Default::default()
    };
    let (asks, _) = crate::chat::tools::check_tools_confirmation(
        engine.app.clone(),
        std::slice::from_ref(&call),
        &[],
        &thread,
        Some(&catalog),
        "agent",
        Some("model"),
        &[],
        "",
    )
    .await;
    assert!(asks[0].command.contains("canary-call"));
    thread.auto_approve_dangerous_commands = true;
    engine.open_chat(&thread).await;
    let (results, _) = crate::chat::tools::execute_tools(
        engine.app.clone(),
        &[call],
        &[],
        &thread,
        "agent",
        Some("model"),
        crate::chat::tools::ExecuteToolsOptions {
            catalog: Some(catalog),
            ..Default::default()
        },
    )
    .await;
    let result = &results[0];
    assert_eq!(result.tool_failed, Some(true));
    let text = result.content.content_text_only();
    assert!(text.starts_with("Error:"), "{text}");
    assert!(text.contains("canary-env"), "{text}");
    engine
        .gcx()
        .chat_leases()
        .release("chat", &grant.lease_id, &grant.token)
        .await
        .unwrap();
    let log = log.text();
    assert!(log.contains("an editor lends MCP servers"), "{log}");
    assert!(log.contains("Executing tool: mcp_ide_idea_leak"), "{log}");
    assert!(log.contains("HTTP 400 Bad Request"), "{log}");
    assert!(!log.contains("canary"), "{log}");
    assert!(!log.contains(&grant.token), "{log}");
}
