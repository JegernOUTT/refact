//! Worktrees that somebody else created, through the routes that editors and the web UI use.

use std::path::{Path, PathBuf};

use axum::Router;
use hyper::StatusCode;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::worktrees::service::WorktreeService;

struct Fixture {
    _temp: tempfile::TempDir,
    router: Router,
    gcx: std::sync::Arc<crate::global_context::GlobalContext>,
    source: PathBuf,
    tree: PathBuf,
}

fn git(cwd: &Path, args: &[&str]) -> String {
    crate::worktrees::git::run_git(cwd, args).unwrap()
}

impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let top = dunce::canonicalize(temp.path()).unwrap();
        let (source, tree) = (top.join("repo"), top.join("editor").join("robin"));
        std::fs::create_dir_all(source.join("src")).unwrap();
        std::fs::write(source.join("src/main.py"), "1\n").unwrap();
        git(&source, &["init", "-b", "main"]);
        git(&source, &["config", "core.autocrlf", "false"]);
        git(&source, &["config", "user.name", "Test"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "initial"]);
        let path = tree.to_str().unwrap();
        git(&source, &["worktree", "add", "-b", "air/robin", path]);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            top.join("cache"),
            top.join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        *gcx.documents_state.workspace_vcs_roots.lock().unwrap() = vec![source.clone()];
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        Self {
            _temp: temp,
            router: crate::http::routers::make_refact_http_server(app),
            gcx,
            source,
            tree,
        }
    }

    async fn send(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let request = hyper::Request::builder()
            .method(method)
            .uri(format!("/v1{uri}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        (
            status,
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"error": text})),
        )
    }

    async fn adopt(&self) -> String {
        let (status, worktree) = self
            .send("POST", "/worktrees/adopt", json!({"root": self.tree}))
            .await;
        assert_eq!(status, StatusCode::OK, "{worktree}");
        worktree["id"].as_str().unwrap().to_owned()
    }

    fn state(&self) -> [String; 3] {
        [
            git(&self.tree, &["status", "--porcelain", "--ignored"]),
            git(&self.source, &["worktree", "list", "--porcelain"]),
            git(&self.source, &["for-each-ref"]),
        ]
    }
}

fn encoded(path: &Path) -> String {
    url::form_urlencoded::byte_serialize(path.to_str().unwrap().as_bytes()).collect()
}

#[tokio::test]
async fn a_linked_worktree_is_adopted_once_and_nothing_else_is() {
    let f = Fixture::new().await;
    let before = f.state();
    let id = f.adopt().await;
    let uri = format!(
        "/worktrees/adopt?source_workspace_root={}",
        encoded(&f.source)
    );
    let inside = json!({"root": f.tree.join("src")});
    let (status, worktree) = f.send("POST", &uri, inside).await;
    assert_eq!(status, StatusCode::OK, "{worktree}");
    assert_eq!(
        (&worktree["id"], &worktree["kind"]),
        (&json!(id), &json!("adopted"))
    );
    assert_eq!(worktree["root"], json!(f.tree));
    let service = WorktreeService::new(f.gcx.cache_dir.clone(), f.source.clone()).unwrap();
    assert_eq!(service.load_registry().await.unwrap().records.len(), 1);

    let elsewhere = format!(
        "/worktrees/adopt?source_workspace_root={}",
        encoded(&f.tree)
    );
    let root = |path: PathBuf| json!({ "root": path });
    for (uri, body, expected, reason) in [
        (
            uri.as_str(),
            root(f.source.clone()),
            StatusCode::CONFLICT,
            "not in a linked Git worktree",
        ),
        (
            uri.as_str(),
            root(f.tree.with_file_name("wren")),
            StatusCode::NOT_FOUND,
            "does not exist",
        ),
        (
            elsewhere.as_str(),
            root(f.tree.clone()),
            StatusCode::BAD_REQUEST,
            "not a workspace directory",
        ),
        (
            uri.as_str(),
            json!({"root": f.tree, "force": true}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown field",
        ),
    ] {
        let (status, answer) = f.send("POST", uri, body).await;
        assert_eq!(status, expected, "{answer}");
        assert!(
            answer["error"].as_str().unwrap().contains(reason),
            "{answer}"
        );
    }
    assert_eq!(f.state(), before);
}

#[tokio::test]
async fn no_button_removes_merges_or_updates_an_adopted_worktree() {
    let f = Fixture::new().await;
    let id = f.adopt().await;
    std::fs::write(f.tree.join("src/main.py"), "2\n").unwrap();
    std::fs::write(f.tree.join("notes.md"), "draft\n").unwrap();
    let before = f.state();
    let head = git(&f.tree, &["rev-parse", "HEAD"]).trim().to_owned();
    let step =
        |action: &str| json!({"action": action, "operation_id": "x", "expected_revision": 1});
    for (method, path, body) in [
        (
            "DELETE",
            "?delete_branch=true&force_referenced=true",
            Value::Null,
        ),
        (
            "POST",
            "/merge",
            json!({"generate_commit_message": true, "delete_after_merge": true}),
        ),
        (
            "POST",
            "/sync",
            json!({
                "action": "start", "target_branch": "main", "checkpoint": true,
                "expected_source_head": head, "expected_target_head": head,
            }),
        ),
        (
            "POST",
            "/sync",
            json!({"action": "recover", "expected_journal_digest": "x"}),
        ),
        ("POST", "/sync", step("continue")),
        ("POST", "/sync", step("abort")),
    ] {
        let uri = format!("/worktrees/{id}{path}");
        let (status, answer) = f.send(method, &uri, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}: {answer}");
        let reason = answer["error"].as_str().unwrap();
        assert!(reason.contains("did not create"), "{body}: {reason}");
        assert_eq!(f.state(), before, "{body}");
    }
    let cleanup = json!({
        "ids": [id], "min_age_hours": 0, "clean_only": false,
        "allow_shared": true, "delete_branches": true,
    });
    let (status, cleaned) = f.send("POST", "/worktrees/cleanup", cleanup).await;
    assert_eq!(status, StatusCode::OK, "{cleaned}");
    assert_eq!(cleaned["deleted"], json!([]));
    assert_eq!(cleaned["skipped"][0]["reason"], "not_created_by_refact");
    assert_eq!(f.state(), before);
}

#[tokio::test]
async fn the_panels_show_an_adopted_worktree_and_no_other() {
    let f = Fixture::new().await;
    std::fs::write(f.tree.join("notes.md"), "draft\n").unwrap();
    let status_of = |root: &Path| format!("/git/status?root={}", encoded(root));
    let listing = |path: PathBuf| {
        let gcx = f.gcx.clone();
        async move { crate::event_bus::workspace_topics::listing_path(&gcx, &path).await }
    };
    let (status, _) = f.send("GET", &status_of(&f.tree), Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(listing(f.tree.join("src")).await.is_err());

    f.adopt().await;
    let (status, answer) = f.send("GET", &status_of(&f.tree), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["roots"][0]["root"], json!(f.tree));
    assert!(answer.to_string().contains("notes.md"), "{answer}");
    assert_eq!(
        listing(f.tree.join("src")).await.unwrap(),
        f.tree.join("src")
    );
}
