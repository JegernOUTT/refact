//! Buddy draft tests that save through refact-server's extension and customization handlers,
//! relocated from `refact-lsp` (`buddy/tests.rs`; the handlers live here and Buddy in refact-buddy).
//! The Buddy service fixture is refact-buddy's (`buddy::test_fixture`).

use refact_buddy::buddy::slot::BuddySlotExt;
use refact_buddy::buddy::test_fixture::make_service;
use refact_buddy::buddy::types::DraftKind;

use crate::app_state::AppState;

/// refact-buddy's Buddy fixture, with this crate's server and runtimes installed, as the handlers
/// need.
async fn make_gcx_with_buddy() -> AppState {
    crate::install_for_tests();
    refact_buddy::buddy::test_fixture::make_gcx_with_buddy().await
}

async fn draft_exists(gcx: &AppState, id: &str) -> bool {
    let buddy_arc = gcx.buddy.buddy.service().clone();
    let lock = buddy_arc.lock().await;
    lock.as_ref()
        .and_then(|svc| svc.draft_store.get(id))
        .is_some()
}

async fn add_draft_to_gcx(gcx: &AppState, kind: DraftKind, title: &str, content: &str) -> String {
    let buddy_arc = gcx.buddy.buddy.service().clone();
    let mut lock = buddy_arc.lock().await;
    let svc = lock.as_mut().expect("buddy service must exist");
    svc.create_draft(kind, title.to_string(), content.to_string(), String::new())
        .expect("draft must be created")
        .id
}

#[tokio::test]
async fn ext_skill_save_with_command_draft_fails_and_keeps_draft() {
    use axum::extract::Path;
    use hyper::StatusCode;

    let app = make_gcx_with_buddy().await;
    let _gcx = app.gcx.clone();
    let draft_id = add_draft_to_gcx(
        &app,
        DraftKind::Command,
        "Command Draft",
        "---\ndescription: Command\n---\nBody",
    )
    .await;
    let body = serde_json::to_vec(&serde_json::json!({
        "raw_content": "---\nname: target_skill\ndescription: Target\n---\nBody",
        "draft_id": draft_id.clone(),
        "scope": "global"
    }))
    .unwrap();
    let response = crate::http::routers::v1::ext_management::handle_v1_ext_skill_put(
        axum::extract::State(app.clone()),
        Path("target_skill".to_string()),
        hyper::body::Bytes::from(body),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(draft_exists(&app, &draft_id).await);
}

#[tokio::test]
async fn ext_skill_save_with_mismatched_draft_target_keeps_draft() {
    use axum::extract::Path;
    use hyper::StatusCode;

    let app = make_gcx_with_buddy().await;
    let _gcx = app.gcx.clone();
    let draft_id = add_draft_to_gcx(
        &app,
        DraftKind::Skill,
        "Other Skill",
        "---\nname: other_skill\ndescription: Other\n---\nBody",
    )
    .await;
    let body = serde_json::to_vec(&serde_json::json!({
        "raw_content": "---\nname: target_skill\ndescription: Target\n---\nBody",

        "draft_id": draft_id.clone(),
        "scope": "global"
    }))
    .unwrap();
    let response = crate::http::routers::v1::ext_management::handle_v1_ext_skill_put(
        axum::extract::State(app.clone()),
        Path("target_skill".to_string()),
        hyper::body::Bytes::from(body),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(draft_exists(&app, &draft_id).await);
}

#[tokio::test]
async fn registry_validation_error_does_not_consume_draft() {
    use hyper::{Body, Request, StatusCode};
    use tower::ServiceExt;

    let directory = crate::test_paths::tempdir();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        directory.path().join("cache"),
        directory.path().join("config"),
    )
    .await;
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    *app.buddy.buddy.service().lock().await = Some(make_service());
    let _gcx = app.gcx.clone();
    let config_dir = app.paths.config_dir.clone();
    tokio::fs::create_dir_all(config_dir.join("modes"))
        .await
        .unwrap();
    tokio::fs::write(config_dir.join("modes/broken.yaml"), "schema_version: [")
        .await
        .unwrap();
    let draft_id = add_draft_to_gcx(
        &app,
        DraftKind::Mode,
        "Mode Draft",
        "schema_version: 1\nid: valid_mode\ntitle: Valid\nprompt: ok\n",
    )
    .await;
    let body = serde_json::to_vec(&serde_json::json!({
        "config": {
            "schema_version": 1,
            "id": "valid_mode",
            "title": "Valid",
            "prompt": "ok"
        },
        "scope": "global",
        "draft_id": draft_id.clone()
    }))
    .unwrap();
    let app_state = app.clone();
    let router = crate::http::routers::v1::make_v1_router(app_state.clone()).with_state(app_state);
    let response = router
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/customization/modes/valid_mode")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["ok"], false);
    assert!(draft_exists(&app, &draft_id).await);
}

#[tokio::test]
async fn concurrent_ext_atomic_writes_use_unique_temp_files() {
    let dir = crate::test_paths::tempdir();
    let path = dir.path().join("commands").join("same.md");
    let first = crate::http::routers::v1::ext_management::write_file_atomic(&path, "first");
    let second = crate::http::routers::v1::ext_management::write_file_atomic(&path, "second");
    let (a, b) = tokio::join!(first, second);
    assert!(a.is_ok());
    assert!(b.is_ok());
    let final_content = tokio::fs::read_to_string(&path).await.unwrap();
    assert!(final_content == "first" || final_content == "second");
    let mut entries = tokio::fs::read_dir(path.parent().unwrap()).await.unwrap();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(!name.ends_with(".tmp"));
    }
}
