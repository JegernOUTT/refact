use super::*;
use crate::event_bus::adapters::Admission;
use refact_runtime_api::event_bus::{ControlRequest, Topic};
use serde_json::{json, Value};
use std::collections::BTreeSet;

async fn app_with_workspace() -> (tempfile::TempDir, AppState) {
    let workspace = tempfile::tempdir().unwrap();
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![workspace.path().to_path_buf()];
    (workspace, app)
}

async fn open(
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

async fn thread_admission(app: &AppState, chat_id: &str) -> Admission {
    let request = ControlRequest {
        connection_id: "open-chat-test".into(),
        request_id: 1,
        replace: None,
        reset: Some(vec![crate::event_bus::chat_key(
            &app.gcx,
            Topic::ChatThread,
            chat_id,
        )]),
    };
    let project = crate::event_bus::project_id(&app.gcx).to_owned();
    crate::event_bus::adapters::admission(app, &request, &project, &BTreeSet::new())
        .await
        .remove(chat_id)
        .expect("the chat id is part of the admission result")
}

#[tokio::test]
async fn open_chat_restores_a_chat_that_exists_only_on_disk() {
    let (_workspace, app) = app_with_workspace().await;
    let chat_id = uuid::Uuid::new_v4().to_string();
    let thread = ThreadParams {
        id: chat_id.clone(),
        title: "On disk".into(),
        ..Default::default()
    };
    let messages = vec![ChatMessage::new("user".into(), "persisted question".into())];
    crate::chat::trajectories::save_trajectory_as(app.gcx.clone(), &thread, &messages).await;
    assert!(app.chat.sessions.read().await.get(&chat_id).is_none());
    assert_eq!(thread_admission(&app, &chat_id).await, Admission::Hidden);

    let (status, body) = open(&app, &chat_id, "open-1").await.unwrap();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "existing");
    assert_eq!(body["client_request_id"], "open-1");
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(&chat_id)
        .cloned()
        .expect("open_chat makes the persisted chat live");
    {
        let session = session.lock().await;
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "persisted question"
        );
        assert_eq!(
            body["settings_revision"],
            json!(session.settings_revision())
        );
        assert_eq!(
            body["incarnation"],
            json!(session.settings_revision().incarnation().to_string())
        );
    }
    assert_eq!(thread_admission(&app, &chat_id).await, Admission::Visible);
}

#[tokio::test]
async fn opening_a_live_chat_again_changes_nothing() {
    let (_workspace, app) = app_with_workspace().await;
    let chat_id = uuid::Uuid::new_v4().to_string();
    let (status, first) = open(&app, &chat_id, "open-1").await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["status"], "created");
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(&chat_id)
        .cloned()
        .unwrap();
    let (mut events, version) = {
        let mut session = session.lock().await;
        (session.subscribe(), session.trajectory_version)
    };

    let (status, second) = open(&app, &chat_id, "open-2").await.unwrap();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["status"], "existing");
    assert_eq!(second["settings_revision"], first["settings_revision"]);
    let current = app
        .chat
        .sessions
        .read()
        .await
        .get(&chat_id)
        .cloned()
        .unwrap();
    assert!(
        Arc::ptr_eq(&current, &session),
        "a second open must not replace the live session"
    );
    {
        let session = session.lock().await;
        assert_eq!(session.trajectory_version, version);
        assert!(session.command_queue.is_empty());
        assert!(session.messages.is_empty());
    }
    assert!(
        matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ),
        "open_chat emits no chat events"
    );
    assert!(
        crate::chat::trajectories::find_trajectory_path(app.gcx.clone(), &chat_id)
            .await
            .is_none(),
        "opening an empty chat writes no trajectory"
    );
}

#[tokio::test]
async fn open_chat_refuses_unsafe_ids_without_creating_sessions() {
    let (_workspace, app) = app_with_workspace().await;
    let before = app.chat.sessions.read().await.len();
    for chat_id in ["", "../escape", "bad/segment", "line\nbreak"] {
        let error = open(&app, chat_id, "open")
            .await
            .expect_err("unsafe chat id must be refused");
        assert_eq!(error.status_code, StatusCode::BAD_REQUEST, "{chat_id:?}");
    }
    let chat_id = uuid::Uuid::new_v4().to_string();
    let (status, _) = open(&app, &chat_id, "bad\u{7}request").await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(app.chat.sessions.read().await.get(&chat_id).is_none());
    assert_eq!(app.chat.sessions.read().await.len(), before);
}

async fn seed_model(app: &AppState) -> &'static str {
    let id = "test/open-chat";
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        id.into(),
        Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: id.into(),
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

async fn seeded_open(app: &AppState, id: &str, request: &str, seed: Value) -> Value {
    let body = json!({"type": "open_chat", "client_request_id": request, "seed": seed});
    let response = handle_v1_chat_command(
        State(app.clone()),
        Path(id.to_owned()),
        body.to_string().into(),
    )
    .await
    .unwrap();
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
            .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn fresh_seeded_open_applies_model_mode_and_revision() {
    let (_workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let id = uuid::Uuid::new_v4().to_string();
    let opened = seeded_open(&app, &id, "first", json!({"model": model, "mode": "ask"})).await;

    assert_eq!(opened["status"], "created");
    let sessions = app.chat.sessions.read().await;
    let session = sessions[&id].lock().await;
    assert_eq!(session.thread.model, model);
    assert_eq!(session.thread.mode, "ask");
    let revision = session.settings_revision();
    assert_ne!(
        revision,
        refact_chat_api::versioned_settings::SettingsRevision::initial(revision.incarnation())
    );
    assert_eq!(opened["settings_revision"], json!(revision));
}

#[tokio::test]
async fn second_seeded_open_cannot_change_live_settings() {
    let (_workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let id = uuid::Uuid::new_v4().to_string();
    let first = seeded_open(&app, &id, "first", json!({"model": model, "mode": "ask"})).await;
    let session = app.chat.sessions.read().await[&id].clone();
    let (seq, mut stream) = {
        let locked = session.lock().await;
        (locked.event_seq, locked.subscribe())
    };
    let second = seeded_open(&app, &id, "second", json!({"mode": "explore"})).await;
    assert_eq!(second["status"], "existing");
    assert_eq!(second["settings_revision"], first["settings_revision"]);
    let locked = session.lock().await;
    assert_eq!(locked.thread.model, model);
    assert_eq!(locked.thread.mode, "ask");
    assert_eq!(locked.event_seq, seq);
    assert!(matches!(
        stream.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn racing_seeded_opens_apply_exactly_one_seed() {
    let (_workspace, app) = app_with_workspace().await;
    let id = uuid::Uuid::new_v4().to_string();
    let hook = crate::chat::session_runtime::restore_init_hook::install(&id);
    let mut first = Box::pin(seeded_open(&app, &id, "first", json!({"temperature": 0.1})));
    tokio::select! {
        _ = hook.inserted.notified() => {},
        _ = &mut first => panic!("first open returned before the insertion hook"),
    }
    let mut second = Box::pin(seeded_open(
        &app,
        &id,
        "second",
        json!({"temperature": 0.9}),
    ));
    assert!(futures::poll!(&mut second).is_pending());
    hook.release.notify_one();
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first["status"], "created");
    assert_eq!(second["status"], "existing");
    assert_eq!(first["settings_revision"], second["settings_revision"]);
    assert_eq!(
        app.chat.sessions.read().await[&id]
            .lock()
            .await
            .thread
            .temperature,
        Some(0.1)
    );
}

#[tokio::test]
async fn seeded_open_leaves_disk_only_settings_intact() {
    let (_workspace, app) = app_with_workspace().await;
    let id = uuid::Uuid::new_v4().to_string();
    let thread = ThreadParams {
        id: id.clone(),
        model: "disk/model".into(),
        mode: "ask".into(),
        ..Default::default()
    };
    crate::chat::trajectories::save_trajectory_as(app.gcx.clone(), &thread, &[]).await;
    assert!(!app.chat.sessions.read().await.contains_key(&id));
    let opened = seeded_open(&app, &id, "first", json!({"mode": "explore"})).await;
    assert_eq!(opened["status"], "existing");
    let sessions = app.chat.sessions.read().await;
    let session = sessions[&id].lock().await;
    assert_eq!(session.thread.model, "disk/model");
    assert_eq!(session.thread.mode, "ask");
    let revision = session.settings_revision();
    assert_eq!(
        revision,
        refact_chat_api::versioned_settings::SettingsRevision::initial(revision.incarnation())
    );
    assert_eq!(opened["settings_revision"], json!(revision));
}
