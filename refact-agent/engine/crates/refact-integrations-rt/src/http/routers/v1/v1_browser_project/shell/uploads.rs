use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use refact_browser::shell::chooser::PendingChooser;
use refact_browser::shell::downloads::{files, valid_id};
use refact_browser::shell::events::now_ms;
use refact_browser::shell::uploads::{
    retired, Commit, CommitPlan, FileSpec, Retry, UploadError, CHUNK_BYTES, MAX_FILES,
};
use refact_browser::shell::{chooser, PromptError};
use refact_browser::tab_gate::{gate_use_label, GateUse};
use refact_browser::RuntimeOwnership;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;

use super::super::{
    blocking_within, scope, tab_by_id, RuntimeArc, TabFence, RENDERER_DEADLINE, UI_LOCK_WAIT,
};
use crate::app_state::AppState;
use crate::integrations::browser_runtime::project_browser::{find_project_runtime, ProjectBrowserScope};
use crate::integrations::browser_runtime::runtime_owner_record;

/// Contract §0: one `uploads/begin` carries up to 1000 file specs.
pub(super) const MAX_BEGIN_BODY: usize = 1024 * 1024;
/// How long a commit request waits for the commit it started or joined; the commit itself
/// keeps running when the request goes away.
const COMMIT_WAIT: Duration = Duration::from_secs(25);

pub(super) fn begin_routes() -> Router<AppState> {
    Router::new()
        .route("/uploads/begin", post(begin))
        .layer(DefaultBodyLimit::max(MAX_BEGIN_BODY))
}

pub(super) struct Current {
    pub(super) scope: ProjectBrowserScope,
    pub(super) runtime: Option<(String, RuntimeArc, Arc<RuntimeOwnership>)>,
}

pub(super) async fn current(app: &AppState) -> Result<Current, Response> {
    let scope = scope(app).await.map_err(super::scope_unavailable)?;
    let found = tokio::time::timeout(UI_LOCK_WAIT, find_project_runtime(app, &scope))
        .await
        .map_err(|_| runtime_busy())?;
    let runtime = found.and_then(|(id, runtime)| {
        let ownership = runtime_owner_record(&id).filter(|owner| owner.is_current_generation())?;
        Some((id, runtime, ownership))
    });
    Ok(Current {
        scope,
        runtime,
    })
}

pub(super) fn body<T: DeserializeOwned>(
    bytes: Result<Bytes, BytesRejection>,
) -> Result<T, Response> {
    let bytes = bytes.map_err(|rejection| {
        super::error(rejection.status(), "invalid_request", rejection.body_text())
    })?;
    super::parse(bytes)
}

fn begin_body(bytes: Result<Bytes, BytesRejection>) -> Result<BeginBody, Response> {
    let bytes = bytes.map_err(|rejection| {
        super::error(rejection.status(), "invalid_request", rejection.body_text())
    })?;
    if bytes.len() > MAX_BEGIN_BODY {
        return Err(super::error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "Request body exceeds 1 MiB",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            format!("Invalid JSON: {error}"),
        )
    })
}

pub(super) fn ids(ids: &[(&str, &str)]) -> Result<(), Response> {
    match ids.iter().find(|(_, id)| !valid_id(id)) {
        Some((name, _)) => Err(super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            format!("invalid {name}"),
        )),
        None => Ok(()),
    }
}

pub(super) fn stale_runtime() -> Response {
    super::error(
        StatusCode::CONFLICT,
        "stale_runtime",
        "the project browser was replaced; refresh its status",
    )
}

pub(super) fn runtime_busy() -> Response {
    super::error(
        StatusCode::SERVICE_UNAVAILABLE,
        "runtime_busy",
        "the project browser is busy with another operation; try again",
    )
}

/// The current runtime when it is `runtime_id` and still has `tab_id`.
pub(super) async fn tab_fence(
    app: &AppState,
    runtime_id: &str,
    tab_id: &str,
) -> Result<(RuntimeArc, Arc<RuntimeOwnership>), Response> {
    let Some((current_id, runtime, ownership)) = current(app).await?.runtime else {
        return Err(stale_runtime());
    };
    if current_id != runtime_id {
        return Err(stale_runtime());
    }
    let events = ownership.shell_events().ok_or_else(stale_runtime)?;
    if events.tab(tab_id).is_none() {
        return Err(super::error(
            StatusCode::GONE,
            "tab_gone",
            "stale tab_id: no such tab",
        ));
    }
    Ok((runtime, ownership))
}

pub(super) fn gate_busy(holder: GateUse, skipped: &str) -> Response {
    let actor = if holder == GateUse::Tool {
        "agent"
    } else {
        "user"
    };
    (
        StatusCode::CONFLICT,
        Json(json!({
            "detail": format!("this tab is busy with {}; {skipped}", gate_use_label(holder)),
            "code": "tab_busy",
            "holder": actor,
        })),
    )
        .into_response()
}

fn upload_error(error: UploadError) -> Response {
    match error {
        UploadError::NotFound => super::error(StatusCode::NOT_FOUND, "not_found", "no such upload"),
        UploadError::StalePrompt | UploadError::Committing => super::error(
            StatusCode::CONFLICT,
            "stale_prompt",
            "the file chooser is no longer waiting for these files",
        ),
        UploadError::TargetGone => target_gone(),
        UploadError::StaleRuntime => stale_runtime(),
        UploadError::Quota => super::error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "quota_exceeded",
            "the files exceed the browser's 2 GiB upload space",
        ),
        UploadError::Invalid(detail) => {
            super::error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", detail)
        }
        UploadError::BadOffset(expected) => (
            StatusCode::CONFLICT,
            Json(json!({
                "detail": format!("this file has {expected} bytes so far; continue from there"),
                "code": "bad_offset",
                "expected_offset": expected,
            })),
        )
            .into_response(),
        UploadError::Incomplete => super::error(
            StatusCode::CONFLICT,
            "upload_incomplete",
            "not every file was fully uploaded",
        ),
        UploadError::Io(detail) => super::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            format!("the upload could not be stored: {detail}"),
        ),
    }
}

fn target_gone() -> Response {
    super::error(
        StatusCode::GONE,
        "upload_target_gone",
        "the page no longer has the file field these files were for",
    )
}

fn joined<T>(result: Result<T, tokio::task::JoinError>) -> Result<T, Response> {
    result.map_err(|_| {
        super::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            "the upload task failed",
        )
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    runtime_id: String,
    tab_id: String,
    chooser_id: String,
}

pub(super) async fn cancel(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let post: CancelBody = match body(bytes) {
        Ok(post) => post,
        Err(response) => return response,
    };
    if let Err(response) = ids(&[
        ("runtime_id", post.runtime_id.as_str()),
        ("tab_id", post.tab_id.as_str()),
        ("chooser_id", post.chooser_id.as_str()),
    ]) {
        return response;
    }
    let ownership = match tab_fence(&app, &post.runtime_id, &post.tab_id).await {
        Ok((_, ownership)) => ownership,
        Err(response) => return response,
    };
    match blocking_within(RENDERER_DEADLINE, || {
        chooser::cancel(&ownership, &post.tab_id, &post.chooser_id)
    }) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(PromptError::Stale) => upload_error(UploadError::StalePrompt),
        Err(PromptError::Failed(detail)) => {
            super::error(StatusCode::BAD_GATEWAY, "browser_error", detail)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BeginBody {
    runtime_id: String,
    tab_id: String,
    chooser_id: String,
    files: Vec<FileSpec>,
}

pub(super) async fn begin(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let post = match begin_body(bytes) {
        Ok(post) => post,
        Err(response) => return response,
    };
    if let Err(response) = ids(&[
        ("runtime_id", post.runtime_id.as_str()),
        ("tab_id", post.tab_id.as_str()),
        ("chooser_id", post.chooser_id.as_str()),
    ]) {
        return response;
    }
    if post.files.is_empty() || post.files.len() > MAX_FILES {
        return upload_error(UploadError::Invalid(format!(
            "an upload has 1 to {MAX_FILES} files"
        )));
    }
    let ownership = match tab_fence(&app, &post.runtime_id, &post.tab_id).await {
        Ok((_, ownership)) => ownership,
        Err(response) => return response,
    };
    let Some(files) = files(&ownership) else {
        return stale_runtime();
    };
    let (Some(pending), Some(root)) = (
        files
            .choosers()
            .pending(&post.tab_id, &post.chooser_id, ownership.connection_epoch()),
        files.staging_root(),
    ) else {
        return upload_error(UploadError::StalePrompt);
    };
    let begun = tokio::task::spawn_blocking(move || {
        ownership
            .shell_files()
            .uploads()
            .begin(&root, &pending, &post.files, now_ms())
    })
    .await;
    match joined(begun) {
        Ok(Ok(begun)) => Json(json!({
            "upload_id": begun.upload_id,
            "chunk_bytes": begun.chunk_bytes,
            "max_total_bytes": begun.max_total_bytes,
        }))
        .into_response(),
        Ok(Err(error)) => upload_error(error),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ChunkQuery {
    upload_id: String,
    index: usize,
    offset: u64,
}

pub(super) async fn chunk(
    State(app): State<AppState>,
    query: Result<Query<ChunkQuery>, QueryRejection>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => {
            return super::error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_request",
                rejection.body_text(),
            )
        }
    };
    let data = match bytes {
        Ok(data) if data.len() as u64 <= CHUNK_BYTES => data,
        Ok(_) => {
            return super::error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request",
                "a chunk is at most 4 MiB",
            )
        }
        Err(rejection) => {
            return super::error(rejection.status(), "invalid_request", rejection.body_text())
        }
    };
    let ownership = match upload_owner(&app, &query.upload_id).await {
        Ok((_, ownership)) => ownership,
        Err(response) => return response,
    };
    let received = tokio::task::spawn_blocking(move || {
        ownership
            .shell_files()
            .uploads()
            .chunk(&query.upload_id, query.index, query.offset, &data)
    })
    .await;
    match joined(received) {
        Ok(Ok(received)) => Json(json!({"received_bytes": received})).into_response(),
        Ok(Err(error)) => upload_error(error),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadBody {
    upload_id: String,
}

/// The runtime holding the upload; an upload of a stopped or replaced runtime is stale.
async fn upload_owner(
    app: &AppState,
    upload_id: &str,
) -> Result<(RuntimeArc, Arc<RuntimeOwnership>), Response> {
    ids(&[("upload_id", upload_id)])?;
    if let Some((_, runtime, ownership)) = current(app).await?.runtime {
        if files(&ownership).is_some_and(|files| files.uploads().knows(upload_id)) {
            return Ok((runtime, ownership));
        }
    }
    Err(if retired(upload_id) {
        stale_runtime()
    } else {
        upload_error(UploadError::NotFound)
    })
}

/// One commit per upload runs on its own task: a request that goes away does not stop it,
/// and every concurrent or later request for the same commit gets its outcome.
pub(super) async fn commit(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let post: UploadBody = match body(bytes) {
        Ok(post) => post,
        Err(response) => return response,
    };
    let (runtime, ownership) = match upload_owner(&app, &post.upload_id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let uploads = ownership.shell_files().uploads();
    let plan = match uploads.prepare_commit(&post.upload_id, now_ms()) {
        Ok(plan) => Some(plan),
        Err(UploadError::Committing) => None,
        Err(error) => return upload_error(error),
    };
    let (Some(mut outcome), Some(count)) = (
        uploads.commit_outcome(&post.upload_id),
        uploads.file_count(&post.upload_id),
    ) else {
        return upload_error(UploadError::NotFound);
    };
    if let Some(plan) = plan {
        let task = tokio::spawn(run_commit(runtime, ownership.clone(), plan));
        uploads.adopt_commit(&post.upload_id, task);
    }
    let waited = tokio::time::timeout(COMMIT_WAIT, async {
        outcome
            .wait_for(Option::is_some)
            .await
            .map(|outcome| outcome.clone())
    })
    .await;
    match waited {
        Ok(Ok(Some(outcome))) => commit_response(outcome, count),
        Ok(Ok(None)) | Ok(Err(_)) => stale_runtime(),
        Err(_) => super::error(
            StatusCode::SERVICE_UNAVAILABLE,
            "runtime_busy",
            "the browser is still setting the files; retry to wait for the result",
        ),
    }
}

fn commit_response(outcome: Commit, files: usize) -> Response {
    match outcome {
        Commit::Done => Json(json!({"ok": true, "files": files})).into_response(),
        Commit::Gone => target_gone(),
        Commit::StaleRuntime => stale_runtime(),
        Commit::Retry(Retry::TabBusy {
            agent,
        }) => gate_busy(
            if agent { GateUse::Tool } else { GateUse::Input },
            "the files were not set",
        ),
        Commit::Retry(Retry::RuntimeBusy) => runtime_busy(),
        Commit::Retry(Retry::Browser(detail)) => super::error(
            StatusCode::BAD_GATEWAY,
            "browser_error",
            format!("the browser did not confirm the files; they may have been set: {detail}"),
        ),
    }
}

async fn run_commit(runtime: RuntimeArc, ownership: Arc<RuntimeOwnership>, plan: CommitPlan) {
    let outcome = set_files(&runtime, &ownership, &plan).await;
    ownership
        .shell_files()
        .uploads()
        .finish_commit(&plan.upload_id, outcome.clone(), now_ms());
    tokio::task::block_in_place(|| match outcome {
        Commit::Done => chooser::committed(&ownership, &plan.tab_id, &plan.chooser_id),
        Commit::Gone => chooser::target_gone(&ownership, &plan.tab_id, &plan.chooser_id),
        Commit::StaleRuntime | Commit::Retry(_) => {}
    });
}

/// The chooser that is still waiting for this upload, in the frame it opened in.
fn waiting_chooser(ownership: &RuntimeOwnership, plan: &CommitPlan) -> Option<PendingChooser> {
    files(ownership)?
        .choosers()
        .pending(&plan.tab_id, &plan.chooser_id, plan.epoch)
        .filter(|pending| pending.frame_id == plan.frame_id)
}

async fn set_files(
    runtime: &RuntimeArc,
    ownership: &Arc<RuntimeOwnership>,
    plan: &CommitPlan,
) -> Commit {
    if !ownership.is_current_generation() {
        return Commit::StaleRuntime;
    }
    if !ownership.is_connection_epoch(plan.epoch) || waiting_chooser(ownership, plan).is_none() {
        return Commit::Gone;
    }
    let (tab, gate, fence) = {
        let Ok(mut rt) = tokio::time::timeout(UI_LOCK_WAIT, runtime.lock()).await else {
            return if ownership.is_current_generation() {
                Commit::Retry(Retry::RuntimeBusy)
            } else {
                Commit::StaleRuntime
            };
        };
        if !Arc::ptr_eq(&rt.ownership, ownership) || !ownership.is_current_generation() {
            return Commit::StaleRuntime;
        }
        let Some(tab) = tab_by_id(&rt, &plan.tab_id) else {
            return Commit::Gone;
        };
        let gate = rt.tab_gate(&plan.tab_id);
        let fence = TabFence::new(&rt, tab.clone());
        (tab, gate, fence)
    };
    let guard = match blocking_within(RENDERER_DEADLINE, || {
        gate.acquire(GateUse::Input, Instant::now() + RENDERER_DEADLINE)
    }) {
        Ok(guard) => guard,
        Err(holder) => {
            return Commit::Retry(Retry::TabBusy {
                agent: holder == GateUse::Tool,
            })
        }
    };
    match fence.lock(runtime, "; the files were not set").await {
        Ok(mut rt) => rt.touch(),
        Err(error) if error.status_code == StatusCode::GONE => return Commit::Gone,
        Err(_) if !ownership.is_current_generation() => return Commit::StaleRuntime,
        Err(_) if !ownership.is_connection_epoch(plan.epoch) => return Commit::Gone,
        Err(_) => return Commit::Retry(Retry::RuntimeBusy),
    }
    let Some(pending) = waiting_chooser(ownership, plan) else {
        return Commit::Gone;
    };
    let Some(input) = pending.object_id else {
        return Commit::Gone;
    };
    let result = blocking_within(RENDERER_DEADLINE, || {
        chooser::set_input_files(&tab, &pending.route, &input, &plan.paths)
    });
    drop(guard);
    match result {
        Ok(true) => Commit::Done,
        Ok(false) => Commit::Gone,
        Err(error) if input_is_gone(&error) => Commit::Gone,
        Err(error) => Commit::Retry(Retry::Browser(refact_core::string_utils::redact_sensitive(
            &error,
        ))),
    }
}

fn input_is_gone(message: &str) -> bool {
    [
        "No node",
        "Could not find node",
        "Could not find object",
        "Cannot find context",
        "not a file input",
        "Node is detached",
        "No frame for given id found",
        "Session with given id not found",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

pub(super) async fn abort(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let post: UploadBody = match body(bytes) {
        Ok(post) => post,
        Err(response) => return response,
    };
    let ownership = match upload_owner(&app, &post.upload_id).await {
        Ok((_, ownership)) => ownership,
        Err(response) => return response,
    };
    let aborted = tokio::task::spawn_blocking(move || {
        ownership.shell_files().uploads().abort(&post.upload_id)
    })
    .await;
    match joined(aborted) {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(error)) => upload_error(error),
        Err(response) => response,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    use axum::extract::ConnectInfo;
    use axum::http::{header, Method, Request};
    use hyper::body::{to_bytes, HttpBody};
    use hyper::Body;
    use serde_json::Value;
    use tower::ServiceExt;

    use crate::integrations::browser_runtime::project_browser::{
        ensure_project_runtime, stop_project_runtime,
    };

    pub(in crate::http::routers::v1::v1_browser_project::shell) struct Harness {
        pub(in crate::http::routers::v1::v1_browser_project::shell) app: AppState,
        router: axum::Router,
        pub(in crate::http::routers::v1::v1_browser_project::shell) scope: ProjectBrowserScope,
        pub(in crate::http::routers::v1::v1_browser_project::shell) project: tempfile::TempDir,
        cache: tempfile::TempDir,
        _config: tempfile::TempDir,
    }

    impl Harness {
        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn new() -> Self {
            let cache = tempfile::tempdir().unwrap();
            let config = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                cache.path().to_path_buf(),
                config.path().to_path_buf(),
            )
            .await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
            let app = AppState::from_gcx(gcx).await;
            let router = crate::http::routers::make_refact_http_server(app.clone());
            let scope = ProjectBrowserScope::from_source_root(project.path()).unwrap();
            Self {
                app,
                router,
                scope,
                project,
                cache,
                _config: config,
            }
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) fn profile(&self) -> PathBuf {
            self.scope.profile_dir(self.cache.path())
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn send(
            &self,
            method: Method,
            path: &str,
            headers: &[(&str, &str)],
            body: Body,
        ) -> Response {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, "127.0.0.1:8463")
                .extension(ConnectInfo(
                    "127.0.0.1:62841".parse::<std::net::SocketAddr>().unwrap(),
                ));
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            self.router
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap()
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn post(
            &self,
            path: &str,
            body: Value,
        ) -> (StatusCode, Value) {
            let response = self
                .send(
                    Method::POST,
                    path,
                    &[("content-type", "application/json")],
                    Body::from(body.to_string()),
                )
                .await;
            json_of(response).await
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn chunk(
            &self,
            upload_id: &str,
            index: usize,
            offset: u64,
            data: &'static [u8],
        ) -> (StatusCode, Value) {
            let path = format!(
                "/v1/browser/project/uploads/chunk?upload_id={upload_id}&index={index}&offset={offset}"
            );
            let response = self
                .send(
                    Method::POST,
                    &path,
                    &[("content-type", "application/octet-stream")],
                    Body::from(data),
                )
                .await;
            json_of(response).await
        }
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) async fn json_of(
        response: Response,
    ) -> (StatusCode, Value) {
        let status = response.status();
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .map(|value| value.to_str().unwrap()),
            Some("no-store")
        );
        let bytes = to_bytes(response.into_body()).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn staged_uploads_and_user_download_copies_are_outside_the_agents_upload_roots() {
        let harness = Harness::new().await;
        let profile = harness.profile();
        let staged = profile
            .join("artifacts")
            .join("runtime")
            .join("uploads")
            .join("upload")
            .join("0")
            .join("secret.txt");
        let copy = refact_browser::shell::downloads::downloads_root(&profile)
            .join("runtime")
            .join("download");
        let inside = harness.project.path().join("inside.txt");
        for path in [&staged, &copy, &inside] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let gcx = harness.app.gcx.clone();
        let allowed = |path: PathBuf| {
            let gcx = gcx.clone();
            async move {
                crate::files_correction::check_if_its_inside_a_workspace_or_config(gcx, &path)
                    .await
                    .is_ok()
            }
        };
        assert!(allowed(inside).await, "the check accepts workspace files");
        assert!(
            !allowed(staged).await,
            "staged uploads must stay out of agent uploads"
        );
        assert!(
            !allowed(copy).await,
            "user download copies must stay out of agent uploads"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn upload_routes_answer_with_contract_codes_without_a_runtime() {
        let harness = Harness::new().await;
        let begin = json!({
            "runtime_id": "runtime", "tab_id": "tab", "chooser_id": "chooser",
            "files": [{"name": "a.txt", "size": 1, "type": "text/plain"}],
        });
        let (status, body) = harness
            .post("/v1/browser/project/uploads/begin", begin.clone())
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_runtime"))
        );
        let mut unknown = begin.clone();
        unknown["extra"] = json!(1);
        let (status, body) = harness
            .post("/v1/browser/project/uploads/begin", unknown)
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"))
        );
        let mut bad_id = begin.clone();
        bad_id["chooser_id"] = json!("../chooser");
        let (status, body) = harness
            .post("/v1/browser/project/uploads/begin", bad_id)
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"))
        );
        let mut no_files = begin.clone();
        no_files["files"] = json!([]);
        let (status, _) = harness
            .post("/v1/browser/project/uploads/begin", no_files)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, body) = harness.chunk("upload", 0, 0, b"abc").await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );
        let response = harness
            .send(
                Method::POST,
                "/v1/browser/project/uploads/chunk?upload_id=upload&index=0",
                &[],
                Body::from("x"),
            )
            .await;
        let (status, body) = json_of(response).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"))
        );
        let oversized = vec![0u8; (CHUNK_BYTES + 1) as usize];
        let response = harness
            .send(
                Method::POST,
                "/v1/browser/project/uploads/chunk?upload_id=upload&index=0&offset=0",
                &[],
                Body::from(oversized),
            )
            .await;
        let (status, body) = json_of(response).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, Some("invalid_request"))
        );
        for route in ["commit", "abort"] {
            let (status, body) = harness
                .post(
                    &format!("/v1/browser/project/uploads/{route}"),
                    json!({"upload_id": "upload"}),
                )
                .await;
            assert_eq!(
                (status, body["code"].as_str()),
                (StatusCode::NOT_FOUND, Some("not_found")),
                "{route}"
            );
        }
        let (status, body) = harness
            .post(
                "/v1/browser/project/chooser/cancel",
                json!({"runtime_id": "runtime", "tab_id": "tab", "chooser_id": "chooser"}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_runtime"))
        );
    }

    #[test]
    fn bad_offsets_name_the_expected_offset_in_the_body() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (status, body) = runtime.block_on(async {
            let response = upload_error(UploadError::BadOffset(42));
            let status = response.status();
            let bytes = to_bytes(response.into_body()).await.unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        });
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "bad_offset");
        assert_eq!(body["expected_offset"], 42);
        assert!(input_is_gone(
            "DOM.setFileInputFiles: No node with given id found"
        ));
        assert!(!input_is_gone("DOM.setFileInputFiles: deadline exceeded"));
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) struct Live {
        pub(in crate::http::routers::v1::v1_browser_project::shell) harness: Harness,
        pub(in crate::http::routers::v1::v1_browser_project::shell) runtime_id: String,
        pub(in crate::http::routers::v1::v1_browser_project::shell) runtime: RuntimeArc,
        pub(in crate::http::routers::v1::v1_browser_project::shell) events: Events,
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) struct Events {
        body: axum::body::BoxBody,
        buffer: String,
        pub(in crate::http::routers::v1::v1_browser_project::shell) seen: Vec<Value>,
    }

    impl Events {
        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn until(
            &mut self,
            what: &str,
            matches: impl Fn(&Value) -> bool,
        ) -> Value {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                while let Some(end) = self.buffer.find("\n\n") {
                    let frame = self.buffer[..end].to_owned();
                    self.buffer.drain(..end + 2);
                    let Some(data) = frame.lines().find_map(|line| line.strip_prefix("data: "))
                    else {
                        continue;
                    };
                    let event: Value = serde_json::from_str(data).unwrap();
                    self.seen.push(event.clone());
                    if matches(&event) {
                        return event;
                    }
                }
                let chunk = tokio::time::timeout_at(deadline, self.body.data())
                    .await
                    .unwrap_or_else(|_| panic!("no {what} event; saw {:#?}", self.seen))
                    .expect("the event stream ended")
                    .unwrap();
                self.buffer.push_str(std::str::from_utf8(&chunk).unwrap());
            }
        }
    }

    impl Live {
        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn start() -> Self {
            assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
            let harness = Harness::new().await;
            let ensured = ensure_project_runtime(
                &harness.app,
                &harness.scope,
                crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
                Instant::now() + Duration::from_secs(60),
            )
            .await
            .unwrap();
            let response = harness
                .send(
                    Method::POST,
                    "/v1/browser/project/events/subscribe",
                    &[("content-type", "application/json")],
                    Body::from("{}"),
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            let mut events = Events {
                body: response.into_body(),
                buffer: String::new(),
                seen: Vec::new(),
            };
            events
                .until("snapshot", |event| event["type"] == "snapshot")
                .await;
            Self {
                runtime_id: ensured.runtime_id.clone(),
                runtime: ensured.runtime.clone(),
                events,
                harness,
            }
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn open_tab(
            &mut self,
            url: &str,
        ) -> String {
            let (status, body) = self
                .harness
                .post("/v1/browser/project/tab", json!({"op": "new", "url": url}))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let tab_id = body["new_tab_id"].as_str().unwrap().to_owned();
            self.events
                .until("tab_created", |event| {
                    event["type"] == "tab_created" && event["tab"]["tab_id"] == tab_id.as_str()
                })
                .await;
            self.wait_for(
                &tab_id,
                &format!("location.href === {url:?} && document.readyState === 'complete'"),
            )
            .await;
            tab_id
        }

        /// The tab without the runtime lock, which an agent batch may hold.
        pub(in crate::http::routers::v1::v1_browser_project::shell) fn page(
            &self,
            tab_id: &str,
        ) -> Arc<headless_chrome::Tab> {
            let owner = runtime_owner_record(&self.runtime_id).expect("the runtime is registered");
            files(&owner)
                .and_then(|files| files.tab(tab_id))
                .expect("the tab is open")
        }

        /// Evaluates in the page's main world; `gesture` grants the user activation that
        /// opening a file chooser needs.
        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn eval(
            &self,
            tab_id: &str,
            expression: &str,
            gesture: bool,
        ) -> Value {
            let tab = self.page(tab_id);
            let expression = expression.to_owned();
            tokio::task::spawn_blocking(move || {
                let _deadline = headless_chrome::browser::transport::CommandDeadlineGuard::new(
                    Instant::now() + Duration::from_secs(10),
                );
                tab.call_method(headless_chrome::protocol::cdp::Runtime::Evaluate {
                    expression,
                    object_group: None,
                    include_command_line_api: None,
                    silent: None,
                    context_id: None,
                    return_by_value: Some(true),
                    generate_preview: None,
                    user_gesture: Some(gesture),
                    await_promise: Some(true),
                    throw_on_side_effect: None,
                    timeout: None,
                    disable_breaks: None,
                    repl_mode: None,
                    allow_unsafe_eval_blocked_by_csp: None,
                    unique_context_id: None,
                    serialization_options: None,
                })
                .unwrap()
                .result
                .value
                .unwrap_or(Value::Null)
            })
            .await
            .unwrap()
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn wait_for(
            &self,
            tab_id: &str,
            condition: &str,
        ) -> Value {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let value = self.eval(tab_id, &format!("(() => {{ try {{ return {condition}; }} catch (e) {{ return null; }} }})()"), false).await;
                if !matches!(value, Value::Null | Value::Bool(false)) {
                    return value;
                }
                assert!(
                    Instant::now() < deadline,
                    "page condition never held: {condition}"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        pub(in crate::http::routers::v1::v1_browser_project::shell) async fn stop(self) -> Harness {
            let Live {
                harness,
                runtime,
                events,
                ..
            } = self;
            drop((events, runtime));
            assert!(stop_project_runtime(&harness.app, &harness.scope).await);
            harness
        }
    }

    /// Serves the shell fixtures plus download endpoints for the real-Chrome tests.
    pub(in crate::http::routers::v1::v1_browser_project::shell) async fn fixture_server(
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::routing::get;
        fn fixture(name: &str) -> String {
            std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../tests")
                    .join("browser_fixtures")
                    .join(name),
            )
            .unwrap()
        }
        fn attachment(name: &'static str, body: &'static str) -> Response {
            (
                [
                    (header::CONTENT_TYPE, "text/plain"),
                    (header::CONTENT_DISPOSITION, name),
                ],
                body,
            )
                .into_response()
        }
        let upload = fixture("shell-upload.html");
        let download = fixture("shell-download.html");
        let app = axum::Router::new()
            .route(
                "/upload",
                get(move || async move { axum::response::Html(upload) }),
            )
            .route(
                "/download",
                get(move || async move { axum::response::Html(download) }),
            )
            .route(
                "/files/user.txt",
                get(|| async {
                    attachment(
                        "attachment; filename=\"user report.txt\"",
                        "user download body\n",
                    )
                }),
            )
            .route(
                "/files/agent.txt",
                get(|| async {
                    attachment(
                        "attachment; filename=\"agent.txt\"",
                        "agent download body\n",
                    )
                }),
            )
            .route(
                "/files/late.txt",
                get(|| async {
                    let stream = async_stream::stream! {
                        yield Ok::<_, std::io::Error>(Bytes::from_static(b"late "));
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        yield Ok::<_, std::io::Error>(Bytes::from_static(b"download\n"));
                    };
                    (
                        [
                            (header::CONTENT_TYPE, "text/plain"),
                            (
                                header::CONTENT_DISPOSITION,
                                "attachment; filename=\"late.txt\"",
                            ),
                        ],
                        axum::body::StreamBody::new(stream),
                    )
                        .into_response()
                }),
            )
            .route(
                "/files/popup.txt",
                get(|| async {
                    attachment(
                        "attachment; filename=\"popup.txt\"",
                        "popup download body\n",
                    )
                }),
            )
            .route(
                "/files/slow.bin",
                get(|| async {
                    let stream = async_stream::stream! {
                        yield Ok::<_, std::io::Error>(Bytes::from_static(b"first part"));
                        tokio::time::sleep(Duration::from_secs(120)).await;
                    };
                    (
                        [
                            (header::CONTENT_TYPE, "application/octet-stream"),
                            (
                                header::CONTENT_DISPOSITION,
                                "attachment; filename=\"slow.bin\"",
                            ),
                        ],
                        axum::body::StreamBody::new(stream),
                    )
                        .into_response()
                }),
            )
            .route(
                "/files/cookie",
                get(|headers: axum::http::HeaderMap| async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("no cookie")
                        .to_owned();
                    ([(header::CONTENT_TYPE, "text/plain")], cookie).into_response()
                }),
            );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let server = tokio::spawn(async move {
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(app.into_make_service())
                .await
                .unwrap();
        });
        (base, server)
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) async fn agent_upload(
        live: &Live,
        tab: &str,
        path: &std::path::Path,
    ) -> String {
        use crate::integrations::browser_controller::execute_request_with_project_chat;
        use crate::integrations::browser_models::parse_browser_action_request;
        let request = parse_browser_action_request(json!({
            "target": {"type": "id", "id": tab},
            "page_context": "none",
            "steps": [{"action": "set_input_files", "locator": {"by": "css", "value": "#many"}, "paths": [path.to_string_lossy()]}],
        }))
        .unwrap();
        execute_request_with_project_chat(
            live.runtime.clone(),
            request,
            &refact_core::image_policy::ImagePolicy::default(),
            live.harness.app.gcx.clone(),
            Some("chat-a"),
        )
        .await
        .expect_err("the agent's upload roots exclude engine-held user files")
    }

    async fn begin_upload(
        live: &Live,
        tab_id: &str,
        chooser_id: &str,
        files: Value,
    ) -> (StatusCode, Value) {
        live.harness
            .post(
                "/v1/browser/project/uploads/begin",
                json!({"runtime_id": live.runtime_id, "tab_id": tab_id, "chooser_id": chooser_id, "files": files}),
            )
            .await
    }

    async fn open_chooser(live: &mut Live, tab_id: &str, input: &str) -> Value {
        live.eval(
            tab_id,
            &format!("document.getElementById('{input}').click()"),
            true,
        )
        .await;
        let tab = tab_id.to_owned();
        let opened = live
            .events
            .until("file_chooser_opened", |event| {
                event["type"] == "file_chooser_opened" && event["tab_id"] == tab.as_str()
            })
            .await;
        opened["chooser"].clone()
    }

    async fn closed_by(live: &mut Live, chooser_id: &str) -> String {
        let chooser = chooser_id.to_owned();
        let closed = live
            .events
            .until("file_chooser_closed", |event| {
                event["type"] == "file_chooser_closed" && event["chooser_id"] == chooser.as_str()
            })
            .await;
        closed["by"].as_str().unwrap().to_owned()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_user_choosers_receive_uploaded_files_and_folders() {
        let mut live = Live::start().await;
        let (base, server) = fixture_server().await;
        let tab = live.open_tab(&format!("{base}/upload")).await;

        let chooser = open_chooser(&mut live, &tab, "many").await;
        assert_eq!(chooser["mode"], "multiple");
        assert_eq!(chooser["directory"], false);
        assert_eq!(chooser["frame_origin"], base.as_str());
        let chooser_id = chooser["chooser_id"].as_str().unwrap();
        let (status, begun) = begin_upload(
            &live,
            &tab,
            chooser_id,
            json!([{"name": "notes.txt", "size": 11, "type": "text/plain"}, {"name": "../empty.bin", "size": 0}]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{begun}");
        assert_eq!(begun["chunk_bytes"], 4 * 1024 * 1024);
        assert_eq!(begun["max_total_bytes"], 2u64 * 1024 * 1024 * 1024);
        let upload = begun["upload_id"].as_str().unwrap();
        assert_eq!(
            live.harness.chunk(upload, 0, 0, b"hello").await,
            (StatusCode::OK, json!({"received_bytes": 5}))
        );
        let (status, body) = live.harness.chunk(upload, 0, 0, b"hello").await;
        assert_eq!(
            (
                status,
                body["code"].as_str(),
                body["expected_offset"].as_u64()
            ),
            (StatusCode::CONFLICT, Some("bad_offset"), Some(5))
        );
        let (status, body) = live
            .harness
            .post(
                "/v1/browser/project/uploads/commit",
                json!({"upload_id": upload}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("upload_incomplete"))
        );
        assert_eq!(
            live.harness.chunk(upload, 0, 5, b" world").await,
            (StatusCode::OK, json!({"received_bytes": 11}))
        );
        assert_eq!(
            live.harness.chunk(upload, 1, 0, b"").await,
            (StatusCode::OK, json!({"received_bytes": 0}))
        );
        let (status, body) = live
            .harness
            .post(
                "/v1/browser/project/uploads/commit",
                json!({"upload_id": upload}),
            )
            .await;
        assert_eq!(
            (status, body),
            (StatusCode::OK, json!({"ok": true, "files": 2}))
        );
        assert_eq!(closed_by(&mut live, chooser_id).await, "user");
        let page = live
            .wait_for(
                &tab,
                "window.__uploads.many && JSON.stringify(window.__uploads.many)",
            )
            .await;
        assert_eq!(
            serde_json::from_str::<Value>(page.as_str().unwrap()).unwrap(),
            json!([
                {"name": "empty.bin", "size": 0, "path": "", "text": ""},
                {"name": "notes.txt", "size": 11, "path": "", "text": "hello world"},
            ])
        );
        let (status, body) = live
            .harness
            .post(
                "/v1/browser/project/uploads/commit",
                json!({"upload_id": upload}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_prompt"))
        );
        let staged = live
            .harness
            .profile()
            .join("artifacts")
            .join(&live.runtime_id)
            .join("uploads")
            .join(upload)
            .join("0")
            .join("notes.txt");
        assert_eq!(std::fs::read(&staged).unwrap(), b"hello world");
        let refused = agent_upload(&live, &tab, &staged).await;
        assert!(
            refused.contains("Upload path is not allowed"),
            "the agent must not upload the user's staged files: {refused}"
        );

        let chooser = open_chooser(&mut live, &tab, "folder").await;
        assert_eq!(
            (chooser["directory"].as_bool(), chooser["mode"].as_str()),
            (Some(true), Some("multiple"))
        );
        let chooser_id = chooser["chooser_id"].as_str().unwrap();
        let (status, begun) = begin_upload(
            &live,
            &tab,
            chooser_id,
            json!([
                {"name": "a.txt", "size": 1, "relative_path": "photos/a.txt"},
                {"name": "b.txt", "size": 2, "relative_path": "photos/sub/b.txt"},
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{begun}");
        let upload = begun["upload_id"].as_str().unwrap();
        live.harness.chunk(upload, 0, 0, b"A").await;
        live.harness.chunk(upload, 1, 0, b"BB").await;
        let (status, body) = live
            .harness
            .post(
                "/v1/browser/project/uploads/commit",
                json!({"upload_id": upload}),
            )
            .await;
        assert_eq!(
            (status, body),
            (StatusCode::OK, json!({"ok": true, "files": 2}))
        );
        let page = live
            .wait_for(
                &tab,
                "window.__uploads.folder && JSON.stringify(window.__uploads.folder)",
            )
            .await;
        assert_eq!(
            serde_json::from_str::<Value>(page.as_str().unwrap()).unwrap(),
            json!([
                {"name": "a.txt", "size": 1, "path": "photos/a.txt", "text": "A"},
                {"name": "b.txt", "size": 2, "path": "photos/sub/b.txt", "text": "BB"},
            ])
        );

        let chooser = open_chooser(&mut live, &tab, "one").await;
        assert_eq!(chooser["mode"], "single");
        assert_eq!(chooser["accept"], json!(["image/*", ".txt"]));
        let chooser_id = chooser["chooser_id"].as_str().unwrap();
        let (status, body) = begin_upload(
            &live,
            &tab,
            chooser_id,
            json!([{"name": "a", "size": 1}, {"name": "b", "size": 1}]),
        )
        .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"))
        );
        let cancel =
            json!({"runtime_id": live.runtime_id, "tab_id": tab, "chooser_id": chooser_id});
        assert_eq!(
            live.harness
                .post("/v1/browser/project/chooser/cancel", cancel.clone())
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
        assert_eq!(closed_by(&mut live, chooser_id).await, "cancel");
        let (status, body) = live
            .harness
            .post("/v1/browser/project/chooser/cancel", cancel)
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_prompt"))
        );
        let (status, body) =
            begin_upload(&live, &tab, chooser_id, json!([{"name": "a", "size": 1}])).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_prompt"))
        );

        let chooser = open_chooser(&mut live, &tab, "many").await;
        let chooser_id = chooser["chooser_id"].as_str().unwrap();
        let (_, begun) = begin_upload(
            &live,
            &tab,
            chooser_id,
            json!([{"name": "late.txt", "size": 4}]),
        )
        .await;
        let upload = begun["upload_id"].as_str().unwrap();
        live.harness.chunk(upload, 0, 0, b"la").await;
        let (status, _) = live
            .harness
            .post(
                "/v1/browser/project/navigate",
                json!({"url": format!("{base}/upload?again"), "tab_id": tab}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(closed_by(&mut live, chooser_id).await, "navigation");
        let (status, body) = live.harness.chunk(upload, 0, 2, b"te").await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::GONE, Some("upload_target_gone"))
        );
        let (status, body) = live
            .harness
            .post(
                "/v1/browser/project/uploads/commit",
                json!({"upload_id": upload}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::GONE, Some("upload_target_gone"))
        );
        assert_eq!(
            live.harness
                .post(
                    "/v1/browser/project/uploads/abort",
                    json!({"upload_id": upload})
                )
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
        let staging = live
            .harness
            .profile()
            .join("artifacts")
            .join(&live.runtime_id)
            .join("uploads");
        assert!(!staging.join(upload).exists());
        server.abort();
        live.stop().await;
        eventually("runtime stop deletes staged uploads", || !staging.exists()).await;
    }

    /// The runtime is released on a detached thread after `stop_project_runtime`.
    pub(in crate::http::routers::v1::v1_browser_project::shell) async fn eventually(
        what: &str,
        done: impl Fn() -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_an_armed_agent_chooser_still_goes_to_the_agent() {
        use crate::integrations::browser_controller::execute_request_with_project_chat;
        use crate::integrations::browser_models::parse_browser_action_request;
        let mut live = Live::start().await;
        let (base, server) = fixture_server().await;
        let tab = live.open_tab(&format!("{base}/upload")).await;
        let file = live.harness.project.path().join("agent-upload.txt");
        std::fs::write(&file, "agent file").unwrap();
        let request = parse_browser_action_request(json!({
            "target": {"type": "id", "id": tab},
            "page_context": "none",
            "steps": [
                {"action": "expect_file_chooser", "paths": [file.to_string_lossy()]},
                {"action": "click", "locator": {"by": "css", "value": "#many"}},
            ],
        }))
        .unwrap();
        let report = execute_request_with_project_chat(
            live.runtime.clone(),
            request,
            &refact_core::image_policy::ImagePolicy::default(),
            live.harness.app.gcx.clone(),
            Some("chat-a"),
        )
        .await
        .unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(report.uploads.len(), 1);
        assert_eq!(report.uploads[0].source, "file_chooser");
        let page = live
            .wait_for(
                &tab,
                "window.__uploads.many && JSON.stringify(window.__uploads.many)",
            )
            .await;
        assert_eq!(
            serde_json::from_str::<Value>(page.as_str().unwrap()).unwrap(),
            json!([{"name": "agent-upload.txt", "size": 10, "path": "", "text": "agent file"}])
        );
        let chooser = open_chooser(&mut live, &tab, "one").await;
        assert!(
            live.events
                .seen
                .iter()
                .filter(|event| event["type"] == "file_chooser_opened")
                .count()
                == 1,
            "only the user's chooser is offered: {:#?}",
            live.events.seen
        );
        let cancel = json!({"runtime_id": live.runtime_id, "tab_id": tab, "chooser_id": chooser["chooser_id"]});
        assert_eq!(
            live.harness
                .post("/v1/browser/project/chooser/cancel", cancel)
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
        server.abort();
        live.stop().await;
    }

    const COMMIT: &str = "/v1/browser/project/uploads/commit";

    fn folder_of(chars: usize) -> String {
        let segment = "d".repeat(250);
        let mut folder = Vec::new();
        let mut left = chars;
        while left > 0 {
            let take = left.min(250);
            folder.push(segment[..take].to_owned());
            left -= take;
        }
        folder.join("/")
    }

    fn file_specs(count: usize, name_chars: usize, folder_chars: usize) -> Vec<Value> {
        let folder = folder_of(folder_chars);
        (0..count)
            .map(|index| {
                let name = format!("{index:04}-{}", "n".repeat(name_chars));
                json!({
                    "name": name,
                    "size": 123_456,
                    "type": "image/jpeg",
                    "relative_path": format!("Holiday photos/{folder}/{name}"),
                })
            })
            .collect()
    }

    async fn begin_raw(harness: &Harness, files: Vec<Value>) -> (usize, StatusCode, Value) {
        let body = serde_json::to_vec(&json!({
            "runtime_id": "runtime", "tab_id": "tab", "chooser_id": "chooser", "files": files,
        }))
        .unwrap();
        let size = body.len();
        let response = harness
            .send(
                Method::POST,
                "/v1/browser/project/uploads/begin",
                &[("content-type", "application/json")],
                Body::from(body),
            )
            .await;
        let (status, value) = json_of(response).await;
        (size, status, value)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_thousand_file_begin_fits_and_only_a_body_over_one_mib_is_refused() {
        let harness = Harness::new().await;
        for (name_chars, folder_chars, smallest, largest) in [
            (6, 20, 64 * 1024, 200 * 1024),
            (200, 500, 900 * 1024, 1024 * 1024),
        ] {
            let (size, status, body) =
                begin_raw(&harness, file_specs(MAX_FILES, name_chars, folder_chars)).await;
            assert!((smallest..=largest).contains(&size), "{size} bytes");
            assert_eq!(
                (status, body["code"].as_str()),
                (StatusCode::CONFLICT, Some("stale_runtime")),
                "a {size}-byte begin must reach the runtime check"
            );
        }
        let (size, status, body) = begin_raw(&harness, file_specs(MAX_FILES, 250, 900)).await;
        assert!(size > 1024 * 1024, "{size} bytes");
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, Some("invalid_request"))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_four_mib_chunk_passes_the_router_limit() {
        let harness = Harness::new().await;
        let path = "/v1/browser/project/uploads/chunk?upload_id=upload&index=0&offset=0";
        let send = |bytes: usize| {
            harness.send(
                Method::POST,
                path,
                &[("content-type", "application/octet-stream")],
                Body::from(vec![7u8; bytes]),
            )
        };
        let (status, body) = json_of(send(CHUNK_BYTES as usize).await).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );
        let (status, body) = json_of(send(CHUNK_BYTES as usize + 1).await).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, Some("invalid_request"))
        );
    }

    async fn staged(
        live: &mut Live,
        tab: &str,
        input: &str,
        name: &str,
        data: &'static [u8],
    ) -> (String, String) {
        let chooser = open_chooser(live, tab, input).await;
        let chooser_id = chooser["chooser_id"].as_str().unwrap().to_owned();
        let (status, begun) = begin_upload(
            live,
            tab,
            &chooser_id,
            json!([{"name": name, "size": data.len()}]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{begun}");
        let upload = begun["upload_id"].as_str().unwrap().to_owned();
        assert_eq!(
            live.harness.chunk(&upload, 0, 0, data).await,
            (StatusCode::OK, json!({"received_bytes": data.len()}))
        );
        (chooser_id, upload)
    }

    async fn cancel_chooser(live: &Live, tab: &str, chooser: &Value) {
        assert_eq!(
            live.harness
                .post(
                    "/v1/browser/project/chooser/cancel",
                    json!({"runtime_id": live.runtime_id, "tab_id": tab, "chooser_id": chooser["chooser_id"]}),
                )
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_a_commit_outlives_its_request_and_concurrent_commits_share_it() {
        let mut live = Live::start().await;
        let (base, server) = fixture_server().await;
        let tab = live.open_tab(&format!("{base}/upload")).await;
        let done = (StatusCode::OK, json!({"ok": true, "files": 1}));

        let (chooser_id, upload) = staged(&mut live, &tab, "many", "late.txt", b"late").await;
        let commit = json!({"upload_id": upload});
        let held = live.runtime.clone().lock_owned().await;
        let dropped = tokio::time::timeout(
            Duration::from_millis(300),
            live.harness.post(COMMIT, commit.clone()),
        )
        .await;
        assert!(
            dropped.is_err(),
            "the commit must still wait for the runtime"
        );
        let release = async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(held);
        };
        let ((first, second), ()) = tokio::join!(
            async {
                tokio::join!(
                    live.harness.post(COMMIT, commit.clone()),
                    live.harness.post(COMMIT, commit.clone())
                )
            },
            release
        );
        assert_eq!(first, done, "a commit joins the one already running");
        assert_eq!(second, done, "a commit joins the one already running");
        assert_eq!(closed_by(&mut live, &chooser_id).await, "user");
        let page = live
            .wait_for(
                &tab,
                "window.__uploads.many && JSON.stringify(window.__uploads.many)",
            )
            .await;
        assert_eq!(
            serde_json::from_str::<Value>(page.as_str().unwrap()).unwrap(),
            json!([{"name": "late.txt", "size": 4, "path": "", "text": "late"}])
        );
        let (status, body) = live.harness.post(COMMIT, commit.clone()).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_prompt"))
        );

        let (_, busy) = staged(&mut live, &tab, "one", "busy.txt", b"b").await;
        let busy = json!({"upload_id": busy});
        let held = live.runtime.clone().lock_owned().await;
        let (status, body) = live.harness.post(COMMIT, busy.clone()).await;
        drop(held);
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, Some("runtime_busy")),
            "a runtime lock timeout is not gate contention"
        );
        assert_eq!(live.harness.post(COMMIT, busy).await, done);

        let (_, orphan) = staged(&mut live, &tab, "many", "orphan.txt", b"o").await;
        server.abort();
        let harness = live.stop().await;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let (status, body) = harness.chunk(&orphan, 0, 1, b"").await;
            if (status, body["code"].as_str()) == (StatusCode::CONFLICT, Some("stale_runtime")) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "a chunk for a stopped runtime's upload: {status} {body}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let (status, body) = harness.post(COMMIT, json!({"upload_id": orphan})).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_runtime"))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_a_commit_never_reports_files_set_on_a_vanished_input() {
        let mut live = Live::start().await;
        let (base, server) = fixture_server().await;
        let tab = live.open_tab(&format!("{base}/upload")).await;
        let gone = |(status, body): &(StatusCode, Value)| {
            (*status, body["code"].as_str()) == (StatusCode::GONE, Some("upload_target_gone"))
        };

        let (chooser_id, removed) = staged(&mut live, &tab, "one", "gone.txt", b"gone").await;
        live.eval(&tab, "document.getElementById('one').remove()", false)
            .await;
        let first = live
            .harness
            .post(COMMIT, json!({"upload_id": removed}))
            .await;
        assert!(gone(&first), "{first:?}");
        let retried = live
            .harness
            .post(COMMIT, json!({"upload_id": removed}))
            .await;
        assert!(gone(&retried), "a retry repeats the failure: {retried:?}");
        assert_eq!(closed_by(&mut live, &chooser_id).await, "cancel");

        let (chooser_id, moved) = staged(&mut live, &tab, "many", "moved.txt", b"moved").await;
        let page = live.page(&tab);
        let other_site = format!("{}/upload", base.replace("127.0.0.1", "localhost"));
        let held = live.runtime.clone().lock_owned().await;
        let navigate = async move {
            tokio::task::spawn_blocking(move || {
                page.navigate_to(&other_site).unwrap();
                page.wait_until_navigated().unwrap();
            })
            .await
            .unwrap();
            drop(held);
        };
        let (committed, ()) = tokio::join!(
            live.harness.post(COMMIT, json!({"upload_id": moved})),
            navigate
        );
        assert!(gone(&committed), "{committed:?}");
        assert_eq!(closed_by(&mut live, &chooser_id).await, "navigation");
        let uploads = live
            .wait_for(
                &tab,
                "document.readyState === 'complete' && location.hostname === 'localhost' && JSON.stringify(window.__uploads)",
            )
            .await;
        assert_eq!(
            uploads,
            json!("{}"),
            "the next page's input must not get the files"
        );
        server.abort();
        live.stop().await;
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) fn agent_batch(
        live: &Live,
        tab: &str,
        steps: Value,
    ) -> tokio::task::JoinHandle<crate::integrations::browser_models::ExecutionReport> {
        agent_batch_as(live, tab, "chat-a", steps)
    }

    pub(in crate::http::routers::v1::v1_browser_project::shell) fn agent_batch_as(
        live: &Live,
        tab: &str,
        chat: &'static str,
        steps: Value,
    ) -> tokio::task::JoinHandle<crate::integrations::browser_models::ExecutionReport> {
        use crate::integrations::browser_controller::execute_request_with_project_chat;
        use crate::integrations::browser_models::parse_browser_action_request;
        let request = parse_browser_action_request(json!({
            "target": {"type": "id", "id": tab},
            "page_context": "none",
            "steps": steps,
        }))
        .unwrap();
        let runtime = live.runtime.clone();
        let gcx = live.harness.app.gcx.clone();
        tokio::spawn(async move {
            let policy = refact_core::image_policy::ImagePolicy::default();
            execute_request_with_project_chat(runtime, request, &policy, gcx, Some(chat))
                .await
                .unwrap()
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_an_agent_arm_takes_no_user_chooser_from_another_tab_or_a_later_batch() {
        let mut live = Live::start().await;
        let (base, server) = fixture_server().await;
        let tab_a = live.open_tab(&format!("{base}/upload")).await;
        let tab_b = live.open_tab(&format!("{base}/upload")).await;
        let file = live.harness.project.path().join("agent-upload.txt");
        std::fs::write(&file, "agent file").unwrap();
        let arm = json!({"action": "expect_file_chooser", "paths": [file.to_string_lossy()]});

        let armed_only = agent_batch(&live, &tab_a, json!([arm.clone()]))
            .await
            .unwrap();
        assert!(armed_only.ok, "{armed_only:?}");
        let after_batch = open_chooser(&mut live, &tab_a, "one").await;
        cancel_chooser(&live, &tab_a, &after_batch).await;

        let batch = agent_batch(
            &live,
            &tab_a,
            json!([
                arm,
                {"action": "wait_for_function", "expression": "() => window.__go === true", "timeout_ms": 20000},
                {"action": "click", "locator": {"by": "css", "value": "#many"}},
            ]),
        );
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let foreign = open_chooser(&mut live, &tab_b, "one").await;
        cancel_chooser(&live, &tab_b, &foreign).await;
        live.eval(&tab_a, "window.__go = true", false).await;
        let report = batch.await.unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(report.uploads.len(), 1);
        let page = live
            .wait_for(
                &tab_a,
                "window.__uploads.many && JSON.stringify(window.__uploads.many)",
            )
            .await;
        assert_eq!(
            serde_json::from_str::<Value>(page.as_str().unwrap()).unwrap(),
            json!([{"name": "agent-upload.txt", "size": 10, "path": "", "text": "agent file"}])
        );
        let offered: Vec<&Value> = live
            .events
            .seen
            .iter()
            .filter(|event| event["type"] == "file_chooser_opened")
            .collect();
        assert_eq!(
            offered.len(),
            2,
            "only the user's two choosers are offered: {offered:#?}"
        );
        server.abort();
        live.stop().await;
    }
}
