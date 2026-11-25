use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::exec::{ExecOwnerMeta, ExecProcessId, ExecProcessSnapshot, ExecSpawnRequest, ExecStatus};
use crate::files_correction::{canonicalize_normalized_path, get_active_workspace_folder};

const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;

#[derive(Debug, Deserialize)]
pub struct ExecSpawnHttpRequest {
    pub command: Option<String>,
    pub argv: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub env: Option<HashMap<String, String>>,
    pub chat_id: Option<String>,
    #[serde(default = "default_true")]
    pub pty: bool,
    #[serde(default = "default_rows")]
    pub rows: u16,
    #[serde(default = "default_cols")]
    pub cols: u16,
    pub service_name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ExecSpawnHttpResponse {
    pub process_id: String,
    pub status: &'static str,
    pub command_preview: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct ExecAccessQuery {
    pub chat_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ExecKillHttpResponse {
    pub process_id: String,
    pub status: &'static str,
}

#[derive(Debug, Deserialize)]
pub struct ExecResizeRequest {
    pub rows: u16,
    pub cols: u16,
    pub chat_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExecStdinRequest {
    pub chars: String,
    pub chat_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ExecStdinResponse {
    pub process_id: String,
    pub status: &'static str,
    pub bytes_written: usize,
    pub since_seq: u64,
    pub next_seq: u64,
    pub latest_seq: u64,
}

fn default_true() -> bool {
    true
}

fn default_rows() -> u16 {
    DEFAULT_ROWS
}

fn default_cols() -> u16 {
    DEFAULT_COLS
}

fn exec_http_disabled() -> bool {
    // Daemon terminal_enabled policy is enforced at the proxy; this is the worker hard stop.
    std::env::var("REFACT_DISABLE_EXEC_HTTP")
        .map(|value| value == "1")
        .unwrap_or(false)
}

pub(crate) async fn active_workspace(app: &AppState) -> Result<PathBuf, ScratchError> {
    get_active_workspace_folder(app.gcx.clone())
        .await
        .map(canonicalize_normalized_path)
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::BAD_REQUEST,
                "no active workspace folder".to_string(),
            )
        })
}

pub(crate) async fn chat_worktree_workspace(
    app: &AppState,
    workspace: &FsPath,
    chat_id: Option<&str>,
    restore_session: bool,
) -> Result<Option<PathBuf>, ScratchError> {
    let Some(chat_id) = chat_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    if restore_session {
        match crate::chat::session_runtime::restore_session_if_trajectory_exists(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        {
            crate::chat::session_runtime::SessionRestore::Open => {}
            crate::chat::session_runtime::SessionRestore::NoTrajectory => return Ok(None),
            crate::chat::session_runtime::SessionRestore::Refused(error) => {
                return Err(error.into())
            }
        }
    }
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    let Some(session) = session else {
        return Ok(None);
    };
    let meta = {
        let session = session.lock().await;
        if session.closed {
            return Ok(None);
        }
        session.thread.worktree.clone()
    };
    let Some(meta) = meta.filter(|meta| meta.enforce) else {
        return Ok(None);
    };
    let unavailable = || {
        ScratchError::new(
            StatusCode::FORBIDDEN,
            "chat worktree is unavailable".to_string(),
        )
    };
    if canonicalize_normalized_path(meta.source_workspace_root.clone()) != workspace {
        return Err(unavailable());
    }
    let service = crate::worktrees::service::WorktreeService::new_async(
        app.paths.cache_dir.clone(),
        workspace.to_path_buf(),
    )
    .await
    .map_err(|_| unavailable())?;
    let validated = service
        .validate_worktree_meta_strict(&meta)
        .await
        .map_err(|_| unavailable())?;
    let sessions = app.chat.sessions.read().await;
    if !sessions
        .get(chat_id)
        .is_some_and(|current| std::sync::Arc::ptr_eq(current, &session))
    {
        return Err(unavailable());
    }
    let session = session.lock().await;
    if session.closed || session.thread.worktree.as_ref() != Some(&meta) {
        return Err(unavailable());
    }
    Ok(Some(canonicalize_normalized_path(validated.root)))
}

async fn authorize_process(
    app: &AppState,
    process_id: &ExecProcessId,
    chat_id: Option<&str>,
) -> Result<(ExecProcessSnapshot, PathBuf), ScratchError> {
    authorize_process_inner(app, process_id, chat_id, true).await
}

pub(crate) async fn authorize_process_inner(
    app: &AppState,
    process_id: &ExecProcessId,
    chat_id: Option<&str>,
    restore_session: bool,
) -> Result<(ExecProcessSnapshot, PathBuf), ScratchError> {
    let workspace = active_workspace(app).await?;
    let snapshot = app
        .runtime
        .exec_registry
        .get(process_id)
        .await
        .ok_or_else(|| process_access_error(format!("process not found: {process_id}")))?;
    if snapshot.meta.owner.chat_id.is_some() {
        app.runtime
            .exec_registry
            .authorize_process_access(process_id, chat_id.unwrap_or_default(), None)
            .await
            .map_err(process_access_error)?;
    }
    match app
        .runtime
        .exec_registry
        .authorize_process_access(process_id, "", Some(&workspace))
        .await
    {
        Ok(snapshot) => Ok((snapshot, workspace)),
        Err(error) => {
            if snapshot.meta.owner.chat_id.is_some() {
                if let Some(root) =
                    chat_worktree_workspace(app, &workspace, chat_id, restore_session)
                        .await
                        .ok()
                        .flatten()
                {
                    let snapshot = app
                        .runtime
                        .exec_registry
                        .authorize_process_access(process_id, "", Some(&root))
                        .await
                        .map_err(process_access_error)?;
                    return Ok((snapshot, root));
                }
            }
            Err(process_access_error(error))
        }
    }
}

fn process_access_error(message: String) -> ScratchError {
    let status = if message.starts_with("process not found:") {
        StatusCode::NOT_FOUND
    } else if message.starts_with("process access denied:") {
        StatusCode::FORBIDDEN
    } else {
        StatusCode::BAD_REQUEST
    };
    ScratchError::new(status, message)
}

fn command_from_request(request: &ExecSpawnHttpRequest) -> Result<String, ScratchError> {
    match (&request.command, &request.argv) {
        (Some(command), None) if !command.trim().is_empty() => Ok(command.clone()),
        (None, Some(argv)) if !argv.is_empty() && argv.iter().all(|part| !part.is_empty()) => {
            Ok(command_from_argv(argv))
        }
        (None, None) if request.pty => Ok(default_interactive_shell()),
        (Some(_), Some(_)) => Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "provide exactly one of command or argv".to_string(),
        )),
        _ => Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "provide exactly one non-empty command or argv".to_string(),
        )),
    }
}

#[cfg(target_os = "windows")]
fn default_interactive_shell() -> String {
    "powershell.exe".to_string()
}

#[cfg(not(target_os = "windows"))]
fn default_interactive_shell() -> String {
    let configured = std::env::var("SHELL").ok();
    resolve_unix_default_shell(configured.as_deref(), |candidate| {
        which::which(candidate).is_ok()
    })
}

#[cfg(not(target_os = "windows"))]
fn resolve_unix_default_shell(
    configured: Option<&str>,
    is_executable: impl Fn(&str) -> bool,
) -> String {
    if let Some(shell) = configured.filter(|shell| !shell.trim().is_empty()) {
        if is_executable(shell) {
            return shell_words::join([shell]);
        }
    }
    if is_executable("bash") {
        "bash -l".to_string()
    } else {
        "sh -l".to_string()
    }
}

#[cfg(not(target_os = "windows"))]
fn command_from_argv(argv: &[String]) -> String {
    shell_words::join(argv)
}

#[cfg(target_os = "windows")]
fn command_from_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|part| powershell_escape(part))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(target_os = "windows")]
fn powershell_escape(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn resolve_cwd(workspace: &FsPath, cwd: Option<&str>) -> Result<PathBuf, ScratchError> {
    let requested = cwd
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                workspace.join(path)
            }
        })
        .unwrap_or_else(|| workspace.to_path_buf());
    let cwd = canonicalize_normalized_path(requested);
    if !cwd.starts_with(workspace) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("cwd '{}' is outside the active workspace", cwd.display()),
        ));
    }
    if !cwd.is_dir() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            format!("cwd '{}' is not a directory", cwd.display()),
        ));
    }
    Ok(cwd)
}

pub async fn handle_v1_exec_spawn(
    State(app): State<AppState>,
    Json(request): Json<ExecSpawnHttpRequest>,
) -> Result<Json<ExecSpawnHttpResponse>, ScratchError> {
    if exec_http_disabled() {
        return Err(ScratchError::new(
            StatusCode::FORBIDDEN,
            "exec HTTP is disabled".to_string(),
        ));
    }
    if request.pty && (request.rows == 0 || request.cols == 0) {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "PTY rows and cols must be greater than zero".to_string(),
        ));
    }
    let command = command_from_request(&request)?;
    let workspace = active_workspace(&app).await?;
    let workspace = chat_worktree_workspace(&app, &workspace, request.chat_id.as_deref(), true)
        .await?
        .unwrap_or(workspace);
    let cwd = resolve_cwd(&workspace, request.cwd.as_deref())?;
    let owner = ExecOwnerMeta {
        chat_id: request.chat_id,
        tool_call_id: None,
        service_name: request.service_name.clone(),
        workspace: Some(workspace),
    };
    let spawn_request = if request.pty {
        ExecSpawnRequest::interactive(command)
    } else {
        ExecSpawnRequest::background(command)
    }
    .with_cwd(cwd)
    .with_env_map(request.env.unwrap_or_default())
    .with_tty(request.pty)
    .with_pty_size(request.rows, request.cols)
    .with_owner(owner);
    let result = app
        .runtime
        .exec_registry
        .spawn(spawn_request)
        .await
        .map_err(|message| ScratchError::new(StatusCode::BAD_REQUEST, message))?;
    Ok(Json(ExecSpawnHttpResponse {
        process_id: result.snapshot.meta.process_id.as_str().to_string(),
        status: status_label(&result.snapshot.status),
        command_preview: result.snapshot.meta.command,
    }))
}

pub async fn handle_v1_exec_kill(
    State(app): State<AppState>,
    Path(process_id): Path<String>,
    Query(query): Query<ExecAccessQuery>,
) -> Result<Json<ExecKillHttpResponse>, ScratchError> {
    let process_id = ExecProcessId(process_id);
    authorize_process(&app, &process_id, query.chat_id.as_deref()).await?;
    let snapshot = app
        .runtime
        .exec_registry
        .kill(&process_id)
        .await
        .map_err(|message| ScratchError::new(StatusCode::BAD_REQUEST, message))?;
    Ok(Json(ExecKillHttpResponse {
        process_id: process_id.as_str().to_string(),
        status: status_label(&snapshot.status),
    }))
}

pub async fn handle_v1_exec_resize(
    State(app): State<AppState>,
    Path(process_id): Path<String>,
    Json(request): Json<ExecResizeRequest>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let process_id = ExecProcessId(process_id);
    authorize_process(&app, &process_id, request.chat_id.as_deref()).await?;
    app.runtime
        .exec_registry
        .resize(&process_id, request.rows, request.cols)
        .await
        .map_err(|message| ScratchError::new(StatusCode::BAD_REQUEST, message))?;
    Ok(Json(json!({})))
}

pub async fn handle_v1_exec_stdin(
    State(app): State<AppState>,
    Path(process_id): Path<String>,
    Json(request): Json<ExecStdinRequest>,
) -> Result<Json<ExecStdinResponse>, ScratchError> {
    let process_id = ExecProcessId(process_id);
    authorize_process(&app, &process_id, request.chat_id.as_deref()).await?;
    let result = app
        .runtime
        .exec_registry
        .write_stdin(&process_id, &request.chars, 0)
        .await
        .map_err(|message| ScratchError::new(StatusCode::BAD_REQUEST, message))?;
    let snapshot = app
        .runtime
        .exec_registry
        .get(&process_id)
        .await
        .ok_or_else(|| ScratchError::new(StatusCode::NOT_FOUND, "process not found".to_string()))?;
    Ok(Json(ExecStdinResponse {
        process_id: process_id.as_str().to_string(),
        status: status_label(&snapshot.status),
        bytes_written: result.bytes_written,
        since_seq: result.read.since_seq,
        next_seq: result.read.next_seq,
        latest_seq: result.read.latest_seq,
    }))
}

fn status_label(status: &ExecStatus) -> &'static str {
    match status {
        ExecStatus::Starting => "starting",
        ExecStatus::Running => "running",
        ExecStatus::Exited {
            ..
        } => "exited",
        ExecStatus::SandboxLauncherFailed {
            ..
        } => "sandbox_launcher_failed",
        ExecStatus::Failed {
            ..
        } => "failed",
        ExecStatus::Killed => "killed",
        ExecStatus::TimedOut => "timed_out",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use hyper::body::{to_bytes, HttpBody};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::app_state::AppState;
    use crate::http::routers::make_refact_http_server;

    async fn test_app() -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        std::sync::Arc::get_mut(&mut gcx).unwrap().cmdline.http_host = Some("127.0.0.1".into());
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_path_buf()];
        (temp, AppState::from_gcx(gcx).await)
    }

    async fn json_response(router: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body()).await.unwrap();
        let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (status, json)
    }

    fn post_json(uri: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    #[serial_test::parallel(exec_http_env)]
    async fn spawn_requires_exactly_one_command_shape() {
        let (_temp, app) = test_app().await;
        let router = make_refact_http_server(app);

        let (status, _) = json_response(
            router.clone(),
            post_json(
                "/v1/exec/spawn",
                json!({ "command": "echo one", "argv": ["echo", "two"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = json_response(
            router,
            post_json(
                "/v1/exec/spawn",
                json!({ "command": null, "argv": null, "pty": false }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    #[serial_test::parallel(exec_http_env)]
    async fn refused_chat_open_is_propagated_and_never_falls_back_to_main_workspace() {
        let (temp, app) = test_app().await;
        let chat_id = "exec-refused-open";
        let dir = temp.path().join(".refact").join("trajectories");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{chat_id}.json")),
            json!({ "id": chat_id, "messages": [] }).to_string(),
        )
        .unwrap();
        app.runtime.tool_jobs.scopes.begin_shutdown();
        let router = make_refact_http_server(app.clone());

        let (status, body) = json_response(
            router,
            post_json(
                "/v1/exec/spawn",
                json!({ "command": "echo hi", "pty": false, "chat_id": chat_id }),
            ),
        )
        .await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        let listed = app
            .runtime
            .exec_registry
            .list(crate::exec::ExecProcessFilter {
                chat_id: Some(chat_id.to_string()),
                ..Default::default()
            })
            .await;
        assert!(listed.is_empty(), "nothing may run in the main workspace");
    }

    #[tokio::test]
    #[serial_test::parallel(exec_http_env)]
    async fn auth_matrix_spawn_rejects_cwd_outside_workspace() {
        let (_temp, app) = test_app().await;
        let outside = tempfile::tempdir().unwrap();
        let router = make_refact_http_server(app);

        let (status, json) = json_response(
            router,
            post_json(
                "/v1/exec/spawn",
                json!({ "command": "echo hi", "pty": false, "cwd": outside.path() }),
            ),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(json["detail"].as_str().is_some());
    }

    #[tokio::test]
    #[serial_test::serial(exec_http_env)]
    async fn auth_matrix_spawn_forbidden_when_exec_http_disabled() {
        let (_temp, app) = test_app().await;
        let router = make_refact_http_server(app);

        std::env::set_var("REFACT_DISABLE_EXEC_HTTP", "1");
        let result = json_response(
            router,
            post_json(
                "/v1/exec/spawn",
                json!({ "command": "echo hi", "pty": false }),
            ),
        )
        .await;
        std::env::remove_var("REFACT_DISABLE_EXEC_HTTP");

        let (status, json) = result;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(json["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("exec HTTP is disabled"));
    }

    fn bus_router(app: &AppState) -> axum::Router {
        make_refact_http_server(app.clone()).layer(axum::Extension(ConnectInfo(
            "127.0.0.1:1234".parse::<std::net::SocketAddr>().unwrap(),
        )))
    }

    struct Feed {
        body: axum::body::BoxBody,
        id: Value,
        project: Value,
        request_id: u64,
    }

    impl Feed {
        async fn open(router: &axum::Router) -> Self {
            let res = router
                .clone()
                .oneshot(Request::get("/v1/event-bus").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let mut body = res.into_body();
            let hello = Self::record(&mut body).await;
            assert_eq!(hello["type"], "hello");
            Self {
                body,
                id: hello["payload"]["connection_id"].clone(),
                project: hello["payload"]["identity"]["project_id"].clone(),
                request_id: 0,
            }
        }

        async fn record(body: &mut axum::body::BoxBody) -> Value {
            let bytes = tokio::time::timeout(Duration::from_secs(8), body.data())
                .await
                .expect("bus timeout")
                .expect("bus ended")
                .unwrap();
            serde_json::from_slice(bytes.strip_prefix(b"data:").expect("SSE data frame")).unwrap()
        }

        fn key(&self, chat: Option<&str>, process: Option<(&str, &str)>) -> Value {
            let mut scope = json!({"kind":"project", "project_id":self.project});
            if let Some(chat) = chat {
                scope["chat_id"] = json!(chat);
            }
            let topic = if let Some((id, mode)) = process {
                scope["resource_id"] = json!(id);
                scope["variant"] = json!(mode);
                "exec.process"
            } else {
                "exec.list"
            };
            json!({"topic":topic,"scope":scope})
        }

        async fn replace(
            &mut self,
            router: &axum::Router,
            keys: Vec<Value>,
        ) -> (StatusCode, Value) {
            self.request_id += 1;
            json_response(
                router.clone(),
                post_json(
                    "/v1/event-bus/control",
                    json!({
                        "connection_id":self.id,"request_id":self.request_id,"replace":keys,
                    }),
                ),
            )
            .await
        }

        async fn matching(&mut self, accept: impl Fn(&Value) -> bool) -> Value {
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let record = Self::record(&mut self.body).await;
                    if accept(&record) {
                        return record;
                    }
                }
            })
            .await
            .expect("expected matching exec bus record")
        }

        async fn next_non_heartbeat(&mut self) -> Value {
            self.matching(|record| record["type"] != "heartbeat").await
        }

        async fn snapshot(
            &mut self,
            router: &axum::Router,
            chat: Option<&str>,
            process: Option<(&str, &str)>,
        ) -> Value {
            self.snapshot_frame(router, chat, process).await["payload"].clone()
        }

        async fn snapshot_frame(
            &mut self,
            router: &axum::Router,
            chat: Option<&str>,
            process: Option<(&str, &str)>,
        ) -> Value {
            let key = self.key(chat, process);
            let (status, ack) = self.replace(router, vec![key.clone()]).await;
            assert_eq!(status, StatusCode::OK, "{ack}");
            let frame = self
                .matching(|record| {
                    record["scope"] == key["scope"]
                        && record["subscription_revision"] == ack["subscription_revision"]
                })
                .await;
            assert_eq!(frame["type"], "snapshot", "{frame}");
            frame
        }

        async fn rejects(
            &mut self,
            router: &axum::Router,
            chat: Option<&str>,
            process: (&str, &str),
            status: StatusCode,
            code: &str,
        ) {
            let got = self
                .replace(router, vec![self.key(chat, Some(process))])
                .await;
            assert_eq!(got, (status, json!({"code":code})));
            let request_id = self.request_id;
            self.matching(|r| {
                r["type"] == "topic_error"
                    && r["payload"]["code"] == code
                    && r["payload"]["request_id"] == request_id
            })
            .await;
        }
    }

    async fn open_chat(app: &AppState, id: &str, workspace: &std::path::Path) {
        let mut session = crate::chat::types::ChatSession::new(id.into());
        session.work_project_root = Some(crate::exec::types::normalize_workspace_path(workspace));
        app.chat.sessions.write().await.insert(
            id.into(),
            std::sync::Arc::new(tokio::sync::Mutex::new(session)),
        );
    }

    #[tokio::test]
    async fn retired_exec_routes_are_404() {
        let (_temp, app) = test_app().await;
        let router = bus_router(&app);
        for path in [
            "/v1/exec/list",
            "/v1/exec/example/read",
            "/v1/exec/example/subscribe",
        ] {
            let response = router
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::parallel(exec_http_env)]
    async fn exec_http_lifecycle_is_workspace_scoped() {
        let (_temp, app) = test_app().await;
        let router = bus_router(&app);
        let (status, spawned) = json_response(
            router.clone(),
            post_json(
                "/v1/exec/spawn",
                json!({"argv":["sh","-c","printf hello; sleep 30"],"pty":false}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let id = spawned["process_id"].as_str().unwrap();
        crate::event_bus::exec_topics::start(&app).await;
        let mut feed = Feed::open(&router).await;
        let list = feed.snapshot(&router, None, None).await;
        assert!(list["processes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["process_id"] == id));
        let read = feed.snapshot(&router, None, Some((id, "transcript"))).await;
        let contains_hello = |chunks: &Value| {
            chunks.as_array().is_some_and(|chunks| {
                chunks
                    .iter()
                    .any(|c| c["text"].as_str().unwrap().contains("hello"))
            })
        };
        if !contains_hello(&read["output"]["chunks"]) {
            feed.matching(|r| r["type"] == "delta" && contains_hello(&r["payload"]["chunks"]))
                .await;
        }
        let (status, killed) =
            json_response(router, post_json(&format!("/v1/exec/{id}/kill"), json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(killed["status"], "killed");
        feed.matching(|r| r["type"] == "delta" && r["payload"]["process"]["status"] == "killed")
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::parallel(exec_http_env)]
    async fn exec_http_spawn_and_bus_list_are_optionally_chat_scoped() {
        let (temp, app) = test_app().await;
        open_chat(&app, "chat-a", temp.path()).await;
        open_chat(&app, "chat-b", temp.path()).await;
        let router = bus_router(&app);
        let mut ids = Vec::new();
        for chat in [Some("chat-a"), None] {
            let (status, spawned) = json_response(
                router.clone(),
                post_json(
                    "/v1/exec/spawn",
                    json!({"command":"sleep 30","pty":false,"chat_id":chat}),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let id = crate::exec::ExecProcessId(spawned["process_id"].as_str().unwrap().to_owned());
            assert_eq!(
                app.runtime
                    .exec_registry
                    .get(&id)
                    .await
                    .unwrap()
                    .meta
                    .owner
                    .chat_id
                    .as_deref(),
                chat
            );
            ids.push(id);
        }
        crate::event_bus::exec_topics::start(&app).await;
        let mut feed = Feed::open(&router).await;
        for (chat, expected) in [
            (Some("chat-a"), vec![ids[0].as_str()]),
            (Some("chat-b"), vec![]),
            (None, vec![ids[0].as_str(), ids[1].as_str()]),
        ] {
            let list = feed.snapshot(&router, chat, None).await;
            let mut got = list["processes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["process_id"].as_str().unwrap())
                .collect::<Vec<_>>();
            let mut expected = expected;
            got.sort_unstable();
            expected.sort_unstable();
            assert_eq!(got, expected);
        }
        for (id, query) in ids.iter().zip(["?chat_id=chat-a", ""]) {
            let (status, _) = json_response(
                router.clone(),
                post_json(&format!("/v1/exec/{id}/kill{query}"), json!({})),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::parallel(exec_http_env)]
    async fn registered_chat_worktree_process_access_requires_trusted_attachment() {
        use crate::event_bus::hub::Partition;
        use crate::exec::{ExecMode, ExecProcessMeta};
        use crate::worktrees::service::WorktreeService;
        use crate::worktrees::types::CreateWorktreeRequest;
        use refact_runtime_api::event_bus::TopicKey;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let repo = git2::Repository::init(&source).unwrap();
        let tree = repo.index().unwrap().write_tree().unwrap();
        let signature = git2::Signature::now("Test", "test@example.com").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "initial",
            &repo.find_tree(tree).unwrap(),
            &[],
        )
        .unwrap();
        let cache = temp.path().join("cache");
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            temp.path().join("config"),
        )
        .await;
        std::sync::Arc::get_mut(&mut gcx).unwrap().cmdline.http_host = Some("127.0.0.1".into());
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        let app = AppState::from_gcx(gcx).await;
        let service = WorktreeService::new(cache, source.clone()).unwrap();
        let worktree = service
            .create_worktree(CreateWorktreeRequest {
                chat_id: Some("chat-a".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .worktree
            .meta;
        service
            .validate_worktree_meta_strict(&worktree)
            .await
            .unwrap();
        let mut session = crate::chat::types::ChatSession::new("chat-a".into());
        session.thread.worktree = Some(worktree.clone());
        session.work_project_root = Some(crate::exec::types::normalize_workspace_path(&source));
        let session = std::sync::Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert("chat-a".into(), session.clone());
        let owned = app
            .runtime
            .exec_registry
            .register(
                ExecProcessMeta::new(ExecMode::Background, "printf original-command".into())
                    .with_short_description("Friendly task title".into())
                    .with_chat_id("chat-a")
                    .with_workspace(worktree.root.clone()),
                1024,
            )
            .await;
        let foreign = tempfile::tempdir().unwrap();
        let forbidden = app
            .runtime
            .exec_registry
            .register(
                ExecProcessMeta::new(ExecMode::Background, "foreign".into())
                    .with_chat_id("chat-a")
                    .with_workspace(foreign.path().to_path_buf()),
                1024,
            )
            .await;
        let router = bus_router(&app);
        crate::event_bus::exec_topics::start(&app).await;
        let id = owned.meta.process_id.as_str();
        let foreign_id = forbidden.meta.process_id.as_str();
        let mut feed = Feed::open(&router).await;
        let snap = feed
            .snapshot(&router, Some("chat-a"), Some((id, "transcript")))
            .await;
        assert_eq!(snap["process"]["command"], "printf original-command");
        assert_eq!(snap["process"]["command_preview"], "Friendly task title");
        let list = feed.snapshot(&router, Some("chat-a"), None).await;
        assert_eq!(
            list["processes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["process_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [id]
        );
        for (chat, pid) in [
            (None, id),
            (Some("chat-b"), id),
            (Some("chat-a"), foreign_id),
        ] {
            feed.rejects(
                &router,
                chat,
                (pid, "transcript"),
                StatusCode::FORBIDDEN,
                "unauthorized",
            )
            .await;
        }
        session.lock().await.thread.worktree = None;
        feed.rejects(
            &router,
            Some("chat-a"),
            (id, "transcript"),
            StatusCode::FORBIDDEN,
            "unauthorized",
        )
        .await;
        session.lock().await.thread.worktree = Some(crate::worktrees::types::WorktreeMeta {
            root: foreign.path().to_path_buf(),
            ..worktree.clone()
        });
        feed.rejects(
            &router,
            Some("chat-a"),
            (foreign_id, "transcript"),
            StatusCode::FORBIDDEN,
            "unauthorized",
        )
        .await;
        session.lock().await.thread.worktree = Some(worktree);
        let previous = feed
            .snapshot_frame(&router, Some("chat-a"), Some((id, "transcript")))
            .await;
        assert_eq!(previous["subscription_revision"], 3);
        assert_eq!(previous["payload"]["process"]["process_id"], id);
        let key = feed.key(Some("chat-a"), Some((id, "transcript")));
        assert_eq!(previous["topic"], key["topic"]);
        let previous_epoch = previous["epoch"].as_str().unwrap();

        let saved = {
            let session = session.lock().await;
            crate::chat::trajectories::trajectory_snapshot_from_session(&session)
        };
        crate::chat::trajectories::save_trajectory_snapshot(app.gcx.clone(), saved)
            .await
            .unwrap();
        assert!(app.chat.sessions.write().await.remove("chat-a").is_some());
        feed.rejects(
            &router,
            Some("chat-a"),
            (id, "transcript"),
            StatusCode::FORBIDDEN,
            "unauthorized",
        )
        .await;
        assert!(
            !app.chat.sessions.read().await.contains_key("chat-a"),
            "subscription must not restore an evicted chat"
        );
        app.chat.workspace_changed_tx.send(()).unwrap();
        let revoked = feed.next_non_heartbeat().await;
        assert_eq!(revoked["type"], "topic_error", "{revoked}");
        assert_eq!(
            revoked["payload"],
            json!({"topic":key["topic"], "scope":key["scope"], "code":"not_found"})
        );
        assert!(matches!(
            crate::chat::session_runtime::restore_session_if_trajectory_exists(
                app.clone(),
                &app.chat.sessions,
                "chat-a"
            )
            .await,
            crate::chat::session_runtime::SessionRestore::Open
        ));
        app.chat.workspace_changed_tx.send(()).unwrap();
        let (status, ack) = feed.replace(&router, vec![key.clone()]).await;
        assert_eq!(status, StatusCode::OK, "{ack}");
        assert_eq!(
            ack,
            json!({"request_id":feed.request_id, "subscription_revision":4})
        );
        let stream_ack = feed.next_non_heartbeat().await;
        assert_eq!(stream_ack["type"], "subscription_ack", "{stream_ack}");
        assert_eq!(stream_ack["payload"], ack);
        let lane: TopicKey = serde_json::from_value(key.clone()).unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while app.gcx.event_bus.cursor(&Partition::Project, &lane).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("restored attachment must publish a fresh projection");
        let gap = feed.next_non_heartbeat().await;
        let snapshot = feed.next_non_heartbeat().await;
        for frame in [&gap, &snapshot] {
            assert_eq!(frame["topic"], key["topic"], "{frame}");
            assert_eq!(frame["scope"], key["scope"], "{frame}");
            assert_eq!(frame["subscription_revision"], 4, "{frame}");
            assert_eq!(frame["seq"], "0", "{frame}");
        }
        assert_eq!(gap["type"], "gap", "{gap}");
        assert_eq!(gap["payload"], json!({"reason":"epoch_changed"}));
        let new_epoch = gap["epoch"].as_str().unwrap();
        assert!(!new_epoch.is_empty());
        assert_ne!(new_epoch, previous_epoch);
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
        assert_eq!(snapshot["epoch"], new_epoch);
        assert_eq!(snapshot["payload"]["process"]["process_id"], id);
        assert_eq!(
            snapshot["payload"]["process"]["command"],
            "printf original-command"
        );

        let expected = service.load_registry().await.unwrap();
        let mut registry = expected.clone();
        registry.records.clear();
        service
            .compare_and_save_registry(&expected, &registry)
            .await
            .unwrap();
        feed.rejects(
            &router,
            Some("chat-a"),
            (id, "transcript"),
            StatusCode::FORBIDDEN,
            "unauthorized",
        )
        .await;
        let list = feed.snapshot_frame(&router, Some("chat-a"), None).await;
        assert_eq!(list["subscription_revision"], 5);
        assert_eq!(list["payload"]["processes"], json!([]));
    }

    #[tokio::test]
    async fn process_admission_honors_chat_without_weakening_workspace_scope() {
        let (temp, app) = test_app().await;
        open_chat(&app, "chat-a", temp.path()).await;
        open_chat(&app, "chat-b", temp.path()).await;
        let foreign = tempfile::tempdir().unwrap();
        let registry = &app.runtime.exec_registry;
        let mut ids = Vec::new();
        for (command, chat, ws) in [
            ("owned", Some("chat-a"), temp.path()),
            ("legacy", None, temp.path()),
            ("foreign", Some("chat-a"), foreign.path()),
        ] {
            let mut meta = crate::exec::ExecProcessMeta::new(
                crate::exec::ExecMode::Background,
                command.into(),
            )
            .with_workspace(ws.to_path_buf());
            if let Some(chat) = chat {
                meta = meta.with_chat_id(chat);
            }
            ids.push(registry.register(meta, 1024).await.meta.process_id);
        }
        let router = bus_router(&app);
        crate::event_bus::exec_topics::start(&app).await;
        let mut feed = Feed::open(&router).await;
        for variant in ["raw", "transcript"] {
            for (id, chat) in [(&ids[0], "chat-a"), (&ids[1], "chat-b")] {
                let snapshot = feed
                    .snapshot(&router, Some(chat), Some((id.as_str(), variant)))
                    .await;
                assert_eq!(snapshot["process"]["process_id"], id.as_str());
                assert_eq!(snapshot["output"]["mode"], "transcript");
            }
            for (id, chat) in [
                (&ids[0], None),
                (&ids[0], Some("chat-b")),
                (&ids[2], Some("chat-a")),
            ] {
                feed.rejects(
                    &router,
                    chat,
                    (id.as_str(), variant),
                    StatusCode::FORBIDDEN,
                    "unauthorized",
                )
                .await;
            }
            feed.rejects(
                &router,
                Some("chat-a"),
                ("unknown", variant),
                StatusCode::NOT_FOUND,
                "not_found",
            )
            .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::parallel(exec_http_env)]
    async fn process_stream_and_commands_honor_chat_ids() {
        let (temp, app) = test_app().await;
        open_chat(&app, "chat-a", temp.path()).await;
        let router = bus_router(&app);
        crate::event_bus::exec_topics::start(&app).await;
        let (status, spawned) = json_response(
            router.clone(),
            post_json(
                "/v1/exec/spawn",
                json!({"command":"read line", "pty":true,"chat_id":"chat-a"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let id = spawned["process_id"].as_str().unwrap();
        let mut feed = Feed::open(&router).await;
        for chat in [None, Some("chat-b")] {
            for mode in ["raw", "transcript"] {
                feed.rejects(
                    &router,
                    chat,
                    (id, mode),
                    StatusCode::FORBIDDEN,
                    "unauthorized",
                )
                .await;
            }
            for (route, payload) in [
                ("resize", json!({"rows":40,"cols":120,"chat_id":chat})),
                ("stdin", json!({"chars":"nope","chat_id":chat})),
                ("kill", json!({})),
            ] {
                let query = if route == "kill" && chat.is_some() {
                    "?chat_id=chat-b"
                } else {
                    ""
                };
                let (status, _) = json_response(
                    router.clone(),
                    post_json(&format!("/v1/exec/{id}/{route}{query}"), payload),
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN);
            }
        }
        assert_eq!(
            feed.snapshot(&router, Some("chat-a"), Some((id, "raw")))
                .await["process"]["process_id"],
            id
        );
        for (route, payload) in [
            ("resize", json!({"rows":40,"cols":120,"chat_id":"chat-a"})),
            ("stdin", json!({"chars":"hello","chat_id":"chat-a"})),
            ("kill?chat_id=chat-a", json!({})),
        ] {
            let (status, _) = json_response(
                router.clone(),
                post_json(&format!("/v1/exec/{id}/{route}"), payload),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        let status = feed
            .matching(|r| r["type"] == "delta" && r["payload"]["process"]["status"] == "killed")
            .await;
        assert_eq!(status["payload"]["process"]["process_id"], id);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::parallel(exec_http_env)]
    async fn tty_snapshot_uses_raw_byte_cursor_and_preserves_nonzero_exit() {
        let (_temp, app) = test_app().await;
        let router = bus_router(&app);
        let (status, spawned) = json_response(
            router.clone(),
            post_json(
                "/v1/exec/spawn",
                json!({"command":"printf 'x\\r\\ny\\r\\n'; exit 3","pty":true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let id = spawned["process_id"].as_str().unwrap();
        app.runtime
            .exec_registry
            .wait(&crate::exec::ExecProcessId(id.into()))
            .await
            .unwrap();
        crate::event_bus::exec_topics::start(&app).await;
        let mut feed = Feed::open(&router).await;
        let snapshot = feed.snapshot(&router, None, Some((id, "raw"))).await;
        let chunk = &snapshot["output"]["chunks"][0];
        assert!(chunk["text"].as_str().unwrap().contains("\r\n"));
        assert_eq!(chunk["seq"], 0);
        assert_eq!(chunk["offset"], snapshot["output"]["next"]);
        assert_eq!(chunk["offset"], chunk["text"].as_str().unwrap().len());
        let row = &snapshot["process"];
        assert_eq!(row["status"], "exited");
        assert_eq!(row["exit_code"], 3);
        assert!(row["ended_at_ms"].as_u64().unwrap() > 0);
        let list = feed.snapshot(&router, None, None).await;
        let row = list["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["process_id"] == id)
            .unwrap();
        assert_eq!(row["status"], "exited");
        assert_eq!(row["exit_code"], 3);
        assert!(row["ended_at_ms"].as_u64().unwrap() > 0);
    }
}
