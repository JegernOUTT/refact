//! Privacy tests that admit or remove workspaces through the LSP-like HTTP handlers, relocated
//! from `refact-lsp` (`privacy/scope_refusal_tests.rs` and `privacy.rs`).

use crate::files_correction::canonical_path;
use crate::privacy::scope_refusal_tests::{audit, denied, enable_rules, unavailable};
#[cfg(any(unix, windows))]
use crate::privacy::scope_refusal_tests::link_workspace_dir;
use crate::privacy::{reload_privacy, write_privacy_file};

#[tokio::test]
async fn corrupt_project_policy_is_admitted_and_refuses_only_that_project() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let broken = gcx.cache_dir.join("broken-project");
    let healthy = gcx.cache_dir.join("healthy-project");
    write_privacy_file(&broken.join(".refact/privacy.yaml"), "privacy_rules: [")
        .await
        .unwrap();
    write_privacy_file(
        &healthy.join(".refact/privacy.yaml"),
        "blocked: [secret.txt]\n",
    )
    .await
    .unwrap();
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let roots = [&broken, &healthy].map(|root| url::Url::from_directory_path(root).unwrap());
    let response = crate::http::routers::v1::lsp_like_handlers::handle_v1_lsp_initialize(
        axum::extract::State(app.clone()),
        serde_json::to_vec(&serde_json::json!({"project_roots": roots}))
            .unwrap()
            .into(),
    )
    .await
    .expect("LSP initialize must admit a project with a broken policy file");
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let admitted = gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clone();
    assert!(
        admitted.contains(&broken) && admitted.contains(&healthy),
        "{admitted:?}"
    );
    assert!(unavailable(audit(&gcx, &broken.join("notes.txt"))));
    audit(&gcx, &healthy.join("notes.txt")).unwrap();
    assert!(denied(audit(&gcx, &healthy.join("secret.txt"))));
    let status = crate::privacy::status::privacy_status_projection(&app);
    assert!(
        status
            .config_error
            .as_deref()
            .is_some_and(|error| error.contains("broken-project")),
        "{:?}",
        status.config_error
    );

    write_privacy_file(
        &broken.join(".refact/privacy.yaml"),
        "blocked: [other.txt]\n",
    )
    .await
    .unwrap();
    reload_privacy(gcx.clone()).await.unwrap();
    audit(&gcx, &broken.join("notes.txt")).unwrap();
    let status = crate::privacy::status::privacy_status_projection(&app);
    assert!(status.config_error.is_none(), "{:?}", status.config_error);
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn http_workspace_admission_rejects_managed_alias_without_loading_ordinary_policy() {
    use crate::http::routers::v1::lsp_like_handlers::{
        handle_v1_lsp_add_folder, handle_v1_lsp_initialize,
    };

    let gcx = crate::global_context::tests::make_test_gcx().await;
    enable_rules(&gcx, true).await;
    let ordinary = gcx.cache_dir.join("ordinary-project");
    let canonical_ordinary = canonical_path(ordinary.to_string_lossy().into_owned());
    let project_policy = canonical_ordinary.join(".refact/privacy.yaml");
    write_privacy_file(&project_policy, "blocked: [ordinary-secret.txt]\n")
        .await
        .unwrap();
    let secret = ordinary.join("ordinary-secret.txt");
    std::fs::write(&secret, "test").unwrap();
    let managed_alias = gcx.cache_dir.join("worktrees/0123456789abcdef/linked");
    link_workspace_dir(&ordinary, &managed_alias);
    let alias_uri = url::Url::from_directory_path(&managed_alias).unwrap();
    let app = axum::extract::State(crate::app_state::AppState::from_gcx(gcx.clone()).await);

    let response = handle_v1_lsp_initialize(
        app.clone(),
        serde_json::to_vec(&serde_json::json!({"project_roots": [&alias_uri]}))
            .unwrap()
            .into(),
    )
    .await;
    assert!(gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .is_empty());
    assert!(!gcx
        .privacy_policy_load
        .read()
        .unwrap()
        .project_paths
        .contains(&project_policy));
    audit(&gcx, &secret).expect("the destination project must not become a policy source");
    assert_eq!(
        response.unwrap_err().status_code,
        axum::http::StatusCode::BAD_REQUEST
    );

    let response = handle_v1_lsp_add_folder(
        app.clone(),
        serde_json::to_vec(&serde_json::json!({"uri": alias_uri}))
            .unwrap()
            .into(),
    )
    .await;
    assert!(gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .is_empty());
    assert_eq!(
        response.unwrap_err().status_code,
        axum::http::StatusCode::BAD_REQUEST
    );

    let ordinary_alias = gcx.cache_dir.join("ordinary-alias");
    link_workspace_dir(&ordinary, &ordinary_alias);
    let ordinary_uri = url::Url::from_directory_path(&ordinary_alias).unwrap();
    let response = handle_v1_lsp_initialize(
        app,
        serde_json::to_vec(&serde_json::json!({"project_roots": [ordinary_uri]}))
            .unwrap()
            .into(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(
        *gcx.documents_state.workspace_folders.lock().unwrap(),
        vec![canonical_ordinary]
    );
    assert!(denied(audit(&gcx, &secret)));
}

#[tokio::test]
async fn http_workspace_remove_withdraws_committed_project_rules_before_return() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let root = gcx.cache_dir.join("removed-workspace");
    crate::privacy::write_privacy_file(
        &root.join(".refact/privacy.yaml"),
        "blocked: [old-secret.txt]\n",
    )
    .await
    .unwrap();
    crate::privacy::change_workspace_roots(&gcx, |roots| {
        roots.push(root.clone());
        true
    })
    .await
    .unwrap();
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let uri = url::Url::from_directory_path(&root).unwrap();
    let response = crate::http::routers::v1::lsp_like_handlers::handle_v1_lsp_remove_folder(
        axum::extract::State(app),
        serde_json::to_vec(&serde_json::json!({"uri": uri.as_str()}))
            .unwrap()
            .into(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let snapshot = crate::privacy::filename_filter::committed(&gcx).unwrap();
    assert!(!snapshot.workspaces().contains(&root));
    assert!(!snapshot
        .policy
        .blocked
        .iter()
        .any(|pattern| pattern == "old-secret.txt"));
}
