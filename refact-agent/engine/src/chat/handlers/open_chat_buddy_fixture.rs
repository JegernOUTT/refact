//! Open-chat tests of Buddy's conversations, which reach the chat command API through Buddy's
//! routes: `refact-buddy`'s tests run these bodies with Buddy installed. The helpers are shared
//! with `open_chat_tests.rs`.

use super::*;
use serde_json::{json, Value};

pub async fn app_with_workspace() -> (tempfile::TempDir, AppState) {
    // Canonical, like the roots production keys its state by (macOS: /var -> /private/var).
    let workspace = crate::test_paths::tempdir();
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![workspace.path().to_path_buf()];
    (workspace, app)
}

pub(super) async fn open(
    app: &AppState,
    chat_id: &str,
    request_id: &str,
) -> Result<(StatusCode, Value), ScratchError> {
    let body = json!({"type": "open_chat", "client_request_id": request_id});
    let response = handle_v1_chat_command(
        State(app.clone()),
        Path(chat_id.to_owned()),
        body.to_string().into(),
    )
    .await?;
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    Ok((status, serde_json::from_slice(&body).unwrap()))
}

pub async fn seed_model(app: &AppState) -> &'static str {
    let id = "test/open-chat";
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.defaults.chat_default_model = id.into();
    caps.chat_models.insert(
        id.into(),
        Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: id.into(),
                enabled: true,
                n_ctx: 32_768,
                ..Default::default()
            },
            ..Default::default()
        }),
    );
    crate::global_context::tests::install_stamped_caps(
        &app.gcx,
        Arc::new(caps),
        std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
    )
    .await;
    id
}

pub async fn create_at(app: &AppState, uri: &str, body: Value) -> (StatusCode, Value) {
    use tower::ServiceExt;
    let request = axum::http::Request::post(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = crate::http::routers::make_refact_http_server(app.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

pub async fn buddy_ledger_projection_preserves_live_writer_pin_and_rejects_competing_write() {
    use crate::chat::trajectories;

    let (workspace, app) = app_with_workspace().await;
    seed_model(&app).await;
    let (status, body) = create_at(
        &app,
        "/v1/buddy/conversations",
        json!({"title": "Buddy persistence regression"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chat_id = body["chat_id"].as_str().unwrap();
    let path = workspace
        .path()
        .join(".refact/buddy/chats/conversations")
        .join(format!("{chat_id}.json"));
    let initial = tokio::fs::read(&path).await.unwrap();
    assert_eq!(
        open(&app, chat_id, "buddy-open").await.unwrap().0,
        StatusCode::OK
    );
    let session = app.chat.sessions.read().await[chat_id].clone();
    assert!(session.lock().await.persistence_source.is_some());

    // Exercise the full projection used by Buddy's ConversationsChanged event
    // after Open has pinned the file, independent of event scheduling.
    let rows = refact_buddy_core::conversation_ledger::list_all_buddy_conversations(
        workspace.path(),
        None,
    )
    .await;
    assert!(rows.iter().any(|row| row.id == chat_id));
    assert_eq!(tokio::fs::read(&path).await.unwrap(), initial);

    let expected = [("user", "a Buddy question"), ("assistant", "a Buddy reply")];
    {
        let mut live = session.lock().await;
        for (role, text) in expected {
            live.add_message(ChatMessage::new(role.into(), text.into()));
        }
    }
    trajectories::wait_live_writer_for_test(&app, &session).await;
    let loaded = trajectories::load_trajectory_for_chat(app.gcx.clone(), chat_id)
        .await
        .unwrap();
    // The loader names the file by its canonical path, and the temp workspace can sit under a
    // symlink (macOS: /var -> /private/var): compare the files, not the spellings.
    assert_eq!(
        dunce::canonicalize(&loaded.source_path).unwrap(),
        dunce::canonicalize(&path).unwrap()
    );
    let rows: Vec<_> = loaded
        .messages
        .iter()
        .map(|row| (row.role.as_str(), row.content.content_text_only()))
        .collect();
    assert_eq!(rows, expected.map(|(role, text)| (role, text.to_owned())));

    // An independent writer now replaces the same valid Buddy source under
    // its lock. The still-live owner must reject the unrecognized bytes.
    let mut external: Value =
        serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
    external["title"] = json!("Independent writer's title");
    let external = serde_json::to_vec(&external).unwrap();
    let tmp = path.with_extension("competitor.tmp");
    tokio::fs::write(&tmp, &external).await.unwrap();
    trajectories::atomic_write_file(&tmp, &path).await.unwrap();
    session.lock().await.add_message(ChatMessage::new(
        "assistant".into(),
        "must not overwrite the competing source".into(),
    ));
    trajectories::wait_live_writer_conflict_for_test(&session).await;
    assert_eq!(tokio::fs::read(&path).await.unwrap(), external);
}

pub async fn buddy_setup_create_projects_and_reopens_its_canonical_trajectory() {
    use refact_buddy_core::conversation_ledger;
    use crate::chat::trajectories;

    let (workspace, app) = app_with_workspace().await;
    let (status, body) = create_at(
        &app,
        "/v1/buddy/conversations/setup",
        json!({"flow": "setup_mcp", "title": "Setup persistence regression"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chat_id = body["chat_id"].as_str().unwrap();
    assert_eq!(body["kind"], "setup");
    assert_eq!(body["flow"], "setup_mcp");
    assert_eq!(body["badge"], "MCP Setup");
    assert_eq!(body["title"], "Setup persistence regression");
    let path = workspace
        .path()
        .join(".refact/buddy/chats/conversations")
        .join(format!("{chat_id}.json"));
    let bytes = tokio::fs::read(&path).await.unwrap();
    let disk: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(disk["id"], chat_id);
    assert!(disk.get("chat_id").is_none());
    assert_eq!(disk["mode"], "setup_mcp");
    assert_eq!(disk["buddy_meta"]["is_buddy_chat"], true);
    assert_eq!(disk["buddy_meta"]["buddy_chat_kind"], "setup");
    assert!(disk["buddy_meta"]["workflow_id"].is_null());

    for entries in [
        conversation_ledger::list_all_buddy_conversations(workspace.path(), None).await,
        conversation_ledger::list_recent_buddy_conversations(workspace.path(), 1).await,
    ] {
        let row = entries.iter().find(|row| row.id == chat_id).unwrap();
        assert_eq!(row.kind, "setup");
        assert_eq!(row.flow.as_deref(), Some("setup_mcp"));
        assert_eq!(row.badge.as_deref(), Some("MCP Setup"));
        assert_eq!(row.title, "Setup persistence regression");
    }
    assert_eq!(
        open(&app, chat_id, "setup-first-open").await.unwrap().0,
        StatusCode::OK
    );
    assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
    app.gcx.shutdown.cancel();
    trajectories::flush_all_trajectories(app.clone())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);

    let (_, restarted_app) = app_with_workspace().await;
    *restarted_app
        .workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![workspace.path().to_owned()];
    assert_eq!(
        open(&restarted_app, chat_id, "setup-cold-open")
            .await
            .unwrap()
            .0,
        StatusCode::OK
    );
    let reopened = restarted_app.chat.sessions.read().await[chat_id].clone();
    let live = reopened.lock().await;
    assert_eq!(live.thread.mode, "setup_mcp");
    let meta = live.thread.buddy_meta.as_ref().unwrap();
    assert!(meta.is_buddy_chat);
    assert_eq!(meta.buddy_chat_kind, "setup");
    assert!(meta.workflow_id.is_none());
    assert!(live.messages.is_empty());
    assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
}
