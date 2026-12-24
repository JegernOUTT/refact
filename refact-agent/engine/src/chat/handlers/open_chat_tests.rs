use super::*;
use crate::event_bus_core::admission::Admission;
use refact_runtime_api::event_bus::{ControlRequest, Topic};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};
// Shared with the tests whose bodies `open_chat_buddy_fixture` keeps for refact-buddy.
use super::open_chat_buddy_fixture::{app_with_workspace, create_at, open, seed_model};

async fn thread_admission(app: &AppState, chat_id: &str) -> Admission {
    let request = ControlRequest {
        connection_id: "open-chat-test".into(),
        request_id: 1,
        replace: None,
        reset: Some(vec![crate::event_bus_core::chat_key(
            &app.gcx,
            Topic::ChatThread,
            chat_id,
        )]),
    };
    let project = crate::event_bus_core::project_id(&app.gcx).to_owned();
    crate::event_bus_core::admission::admission(app, &request, &project, &BTreeSet::new())
        .await
        .remove(chat_id)
        .expect("the chat id is part of the admission result")
}

#[tokio::test]
async fn reconnect_open_requires_the_current_worker_and_an_existing_chat() {
    let (_workspace, app) = app_with_workspace().await;
    let id = uuid::Uuid::new_v4().to_string();
    let uri = format!("/v1/chats/{id}/commands");
    let request = json!({
        "type": "open_chat", "client_request_id": "resume",
        "resume_worker": app.gcx.event_bus_instance_id,
    });
    for seed in [None, Some(json!({"mode": "agent"}))] {
        let mut malformed = request.clone();
        malformed["resume_worker"] = Value::Null;
        if let Some(seed) = seed {
            malformed["seed"] = seed;
        }
        assert_eq!(
            create_at(&app, &uri, malformed).await.0,
            StatusCode::BAD_REQUEST
        );
        assert!(app.chat.sessions.committed_session(&id).is_none());
        assert_eq!(thread_admission(&app, &id).await, Admission::Hidden);
    }
    let mut stale = request.clone();
    stale["resume_worker"] = json!("previous-worker");
    let (status, error) = create_at(&app, &uri, stale.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["code"], "worker_changed");
    let (status, error) = create_at(&app, &uri, request.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
    assert_eq!(error["code"], "chat_not_found");
    let mut seeded = request.clone();
    seeded["seed"] = json!({"mode": "agent"});
    assert_eq!(
        create_at(&app, &uri, seeded).await.0,
        StatusCode::BAD_REQUEST
    );
    assert!(app.chat.sessions.committed_session(&id).is_none());
    assert_eq!(thread_admission(&app, &id).await, Admission::Hidden);
    let thread = ThreadParams {
        id: id.clone(),
        title: "Persisted".into(),
        ..Default::default()
    };
    let messages = [ChatMessage::new("user".into(), "original".into())];
    crate::chat::trajectories::save_trajectory_as(app.gcx.clone(), &thread, &messages).await;
    assert_eq!(create_at(&app, &uri, stale).await.0, StatusCode::CONFLICT);
    assert!(app.chat.sessions.committed_session(&id).is_none());
    let (status, receipt) = create_at(&app, &uri, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["status"], "existing");
    assert_eq!(receipt["client_request_id"], "resume");
    assert_eq!(thread_admission(&app, &id).await, Admission::Visible);
    let session = app.chat.sessions.committed_session(&id).unwrap();
    assert_eq!(create_at(&app, &uri, request).await.1, receipt);
    assert!(Arc::ptr_eq(
        &session,
        &app.chat.sessions.committed_session(&id).unwrap()
    ));
    let session = session.lock().await;
    assert_eq!(session.messages.len(), 1);
    assert_eq!(session.messages[0].content.content_text_only(), "original");
    assert_eq!(
        receipt["settings_revision"],
        json!(session.settings_revision())
    );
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
        let session = session.lock().await;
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

async fn create(app: &AppState, body: Value) -> (StatusCode, Value) {
    create_at(app, "/v1/chats", body).await
}

#[tokio::test]
async fn skill_activation_new_review_is_pinned_before_create_returns() {
    let (_workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let endpoint = "/v1/review-chats";
    let (status, _) = create_at(
        &app,
        endpoint,
        json!({
            "client_request_id": "forged-review-policy", "seed": {"mode": "task_planner"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) =
        create_at(&app, endpoint, json!({"client_request_id": "new-review"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["chat_id"].as_str().unwrap();
    let live = app.chat.sessions.read().await[id].clone();
    let live = live.lock().await;
    assert_eq!(
        live.thread.primary_skill(),
        Some("builtin:workflow:refact-workflow-review")
    );
    assert!(live.thread.task_meta.is_none());
    assert_eq!(live.thread.model, model);
    assert_eq!(
        live.thread.generation_baseline.as_ref().unwrap().model,
        model
    );
}

#[tokio::test]
async fn new_review_opens_with_an_unavailable_default_and_accepts_a_model_choice() {
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};
    use refact_core::provider_types::ProviderDefaults;

    let (workspace, app) = app_with_workspace().await;
    configure_local_test_models(&app.gcx, "http://127.0.0.1:1/v1/chat/completions".into()).await;
    let mut defaults = ProviderDefaults::default();
    defaults.chat.model = Some("test/missing".into());
    defaults.save(&app.gcx.config_dir).await.unwrap();
    publish_startup_local_chat_caps(&app.gcx).await;

    let (status, body) = create(&app, json!({"client_request_id": "ordinary-send"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "draft_model_unavailable");
    assert!(body["error"].as_str().unwrap().contains("test/missing"));

    let (status, body) = create_at(
        &app,
        "/v1/review-chats",
        json!({"client_request_id": "open-review"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "created");
    assert_eq!(body["client_request_id"], "open-review");
    let id = body["chat_id"].as_str().unwrap();
    let session = app.chat.sessions.committed_session(id).unwrap();
    {
        let live = session.lock().await;
        assert_eq!(live.work_project_root.as_deref(), Some(workspace.path()));
        assert_eq!(live.thread.mode, "review");
        assert_eq!(
            live.thread.primary_skill(),
            Some("builtin:workflow:refact-workflow-review")
        );
        assert!(live.thread.model.is_empty());
        assert!(live.thread.generation_baseline.is_none());
        assert!(live.thread.auto_compression_cap_pending);
        assert!(live.messages.is_empty());
        assert!(live.command_queue.is_empty());
    }
    wait_until_saved(&app, &body).await;
    let (status, changed) = create_at(
        &app,
        &format!("/v1/chats/{id}/commands"),
        json!({
            "type": "set_params_versioned", "client_request_id": "choose-model",
            "mutation": {
                "expected_revision": body["settings_revision"],
                "mutation_id": uuid::Uuid::new_v4(), "patch": {"model": "test/second"},
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let live = session.lock().await;
    assert_eq!(live.thread.model, "test/second");
    assert_eq!(
        live.thread.generation_baseline.as_ref().unwrap().model,
        "test/second"
    );
    assert_eq!(live.thread.mode, "review");
}

#[tokio::test]
async fn new_review_does_not_bind_a_default_disabled_since_publication() {
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};

    let (_workspace, app) = app_with_workspace().await;
    configure_local_test_models(&app.gcx, "http://127.0.0.1:1/v1/chat/completions".into()).await;
    publish_startup_local_chat_caps(&app.gcx).await;
    app.gcx
        .providers
        .write()
        .await
        .get_mut_for_model_selection("test")
        .unwrap()
        .set_model_enabled("first", false);
    let (status, body) = create(&app, json!({
        "client_request_id": "explicit-model", "seed": {"mode": "review", "model": "test/first"},
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "draft_model_unavailable");
    let (status, body) = create_at(
        &app,
        "/v1/review-chats",
        json!({"client_request_id": "open-review"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let live = app
        .chat
        .sessions
        .committed_session(body["chat_id"].as_str().unwrap())
        .unwrap();
    let live = live.lock().await;
    assert!(live.thread.model.is_empty());
    assert!(live.thread.generation_baseline.is_none());
}

#[tokio::test]
async fn new_review_uses_a_default_that_becomes_available_before_first_send() {
    use crate::chat::generation_test_support::workflow_test_provider;
    use crate::global_context::tests::install_stamped_caps;

    let (_workspace, app) = app_with_workspace().await;
    install_stamped_caps(&app.gcx, Arc::new(Default::default()), 0).await;
    let (status, body) = create_at(
        &app,
        "/v1/review-chats",
        json!({"client_request_id": "no-default", "title": "Review before setup"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["chat_id"].as_str().unwrap();
    let session = app.chat.sessions.committed_session(id).unwrap();
    assert!(session.lock().await.thread.model.is_empty());

    let provider = AbortOnDropHandle::new(workflow_test_provider(&app, true).await);
    let (status, sent) = create_at(
        &app,
        &format!("/v1/chats/{id}/commands"),
        json!({
            "type": "user_message", "client_request_id": "review-send",
            "content": "Review the current changes", "suppress_auto_enrichment": true,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let wire = tokio::time::timeout(std::time::Duration::from_secs(15), provider)
        .await
        .expect("first Review message reaches the newly configured provider")
        .unwrap();
    let request: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(request["model"], "review-iteration");
    assert!(wire.contains("Review the current changes"));
    assert_eq!(
        wire.matches("You run a code review beside a visual Review workspace")
            .count(),
        1
    );
}

#[tokio::test]
async fn create_chat_publishes_and_updates_while_storage_and_archive_are_blocked() {
    use refact_runtime_api::event_bus::payload::ChatPersistenceState;
    use tokio::time::{Duration, timeout};

    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let writers = app.chat.sessions.3.block_writers().await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let archive = tokio::spawn(
        crate::chat::trajectory_archive::with_trajectory_mutation_lock(async {
            entered_tx.send(()).unwrap();
            release_rx.await.unwrap();
        }),
    );
    let bound = Duration::from_secs(2);
    timeout(bound, entered_rx).await.unwrap().unwrap();

    let (status, created) = timeout(
        bound,
        create(
            &app,
            json!({
                "client_request_id": "correlation-only",
                "title": "Seeded ordinary chat",
                "seed": {"model": model, "mode": "ask", "temperature": 0.25},
            }),
        ),
    )
    .await
    .expect("creation must not wait for storage or the archive lock");
    assert_eq!(status, StatusCode::OK, "{created}");
    let created: refact_chat_api::CreateChatResponse = serde_json::from_value(created).unwrap();
    assert_eq!(created.status, refact_chat_api::CreateChatStatus::Created);
    assert_eq!(created.client_request_id, "correlation-only");
    let chat_id = created.chat_id;
    assert_eq!(
        uuid::Uuid::parse_str(&chat_id).unwrap().get_version_num(),
        4
    );
    assert_eq!(thread_admission(&app, &chat_id).await, Admission::Visible);
    let session = app.chat.sessions.read().await[&chat_id].clone();
    let (source, initial_version) = {
        let session = session.lock().await;
        assert_eq!(session.thread.id, chat_id);
        assert_eq!(session.thread.title, "Seeded ordinary chat");
        assert_eq!(session.thread.model, model);
        assert_eq!(session.thread.mode, "ask");
        assert_eq!(session.thread.temperature, Some(0.25));
        assert_eq!(session.settings_revision(), created.settings_revision);
        assert!(session.trajectory_dirty);
        let source = session
            .persistence_source
            .clone()
            .expect("writer registered before reply");
        assert_eq!(source.status().live_version, session.trajectory_version);
        assert_eq!(source.status().state, ChatPersistenceState::Pending);
        assert!(session.trajectory_version > 0);
        (source, session.trajectory_version)
    };
    let expected = workspace
        .path()
        .join(".refact/trajectories")
        .join(&chat_id)
        .join(format!("{chat_id}.json"));
    assert!(!expected.exists(), "writer capacity is blocked");

    let applied = timeout(bound, handle_v1_chat_command(State(app.clone()), Path(chat_id.clone()), json!({
        "type": "set_params_versioned",
        "client_request_id": "live-update",
        "mutation": {"expected_revision": created.settings_revision, "mutation_id": uuid::Uuid::new_v4(), "patch": {"temperature": 0.5}},
    }).to_string().into())).await.expect("live SetParams must not wait for storage").unwrap();
    let status = applied.status();
    let applied = hyper::body::to_bytes(applied.into_body()).await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&applied)
    );
    let updated_version = session.lock().await.trajectory_version;
    assert!(updated_version > initial_version);
    assert_eq!(source.status().live_version, updated_version);
    assert_eq!(
        session.lock().await.settings_revision(),
        created.settings_revision.checked_next().unwrap()
    );

    session
        .lock()
        .await
        .queue_processor_running
        .store(true, Ordering::SeqCst);
    let queued = timeout(bound, handle_v1_chat_command(State(app.clone()), Path(chat_id.clone()), json!({
        "type": "user_message", "client_request_id": "first-send", "content": "hello from the new chat",
    }).to_string().into())).await.expect("first Send must not wait for storage").unwrap();
    assert_eq!(queued.status(), StatusCode::ACCEPTED);
    assert!(session.lock().await.has_queued_settings_pin("first-send"));
    let latest = session.lock().await.trajectory_version;
    assert!(latest > updated_version);
    assert_eq!(source.status().live_version, latest);

    release_tx.send(()).unwrap();
    archive.await.unwrap();
    drop(writers);
    timeout(
        bound,
        source
            .subscribe()
            .wait_for(|status| status.saved_version == Some(latest)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(expected.is_file());
    let loaded = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), &chat_id)
        .await
        .expect("ordinary restore finds the fresh writer's snapshot");
    assert_eq!(loaded.thread.title, "Seeded ordinary chat");
    assert_eq!(loaded.thread.mode, "ask");
    assert_eq!(loaded.thread.temperature, Some(0.5));
}

#[tokio::test]
async fn create_chat_reports_async_conflict_without_overwriting_destination() {
    use refact_runtime_api::event_bus::payload::{ChatPersistenceFailure, ChatPersistenceState};
    use tokio::time::{Duration, timeout};

    let (_workspace, app) = app_with_workspace().await;
    seed_model(&app).await;
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let writers = app.chat.sessions.3.block_writers().await;
    let (status, body) = create(&app, json!({"client_request_id": "correlation"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let created: refact_chat_api::CreateChatResponse = serde_json::from_value(body).unwrap();
    let session = app.chat.sessions.read().await[&created.chat_id].clone();
    let (path, source) = {
        let session = session.lock().await;
        (
            session.persistence_binding.as_ref().unwrap().0.clone(),
            session.persistence_source.clone().unwrap(),
        )
    };
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let external_snapshot = br#"{"untouched":true}"#;
    std::fs::write(&path, external_snapshot).unwrap();
    drop(writers);
    timeout(
        Duration::from_secs(2),
        source.subscribe().wait_for(|status| {
            matches!(
                status.state,
                ChatPersistenceState::Failed {
                    reason: ChatPersistenceFailure::SourceConflict
                }
            )
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), external_snapshot);
    assert_eq!(
        session.lock().await.settings_revision(),
        created.settings_revision
    );
    assert!(session.lock().await.trajectory_dirty);
}

#[tokio::test]
async fn cold_create_never_loads_project_modes_and_recovers_on_publication() {
    use crate::client_state::refresh::{self, MODE_LOAD_COUNT};
    use std::cell::Cell;

    let (root, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let dir = root.path().join(".refact/modes");
    overfill_modes_dir(&dir);
    let shipped = json!({"client_request_id":"shipped","seed":{"model":model}});
    let (status, body) = MODE_LOAD_COUNT
        .scope(Cell::new(0), async {
            let result = create(&app, shipped).await;
            assert_eq!(MODE_LOAD_COUNT.with(Cell::get), 0);
            result
        })
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    refresh::publish_current_modes_for_test(&app.gcx).await;
    assert!(app
        .gcx
        .client_state_refresh
        .modes_refresh_error(Some(&root.path().to_path_buf()))
        .is_some());
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("repaired.yaml"),
        "schema_version: 1\nid: repaired\n",
    )
    .unwrap();
    app.gcx.client_state_refresh.modes_changed();
    let custom = |id| json!({"client_request_id":id,"seed":{"model":model,"mode":"repaired"}});
    let (status, body) = create(&app, custom("not-yet-published")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(&app, custom("published")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(app
        .gcx
        .client_state_refresh
        .modes_refresh_error(Some(&root.path().to_path_buf()))
        .is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn x1_r3_project_defaults_follow_symlinks_but_ignore_fifos() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    for layout in ["directory", "file", "fifo"] {
        let root = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let config = root.path().join(".refact");
        let source = target.path().join("model_defaults.yaml");
        std::fs::write(&source, "chat:\n  model: test/second\n").unwrap();
        if layout == "directory" {
            symlink(target.path(), &config).unwrap();
        } else {
            std::fs::create_dir(&config).unwrap();
            let entry = config.join("model_defaults.yaml");
            if layout == "file" {
                symlink(&source, &entry).unwrap();
            } else {
                let name = std::ffi::CString::new(entry.as_os_str().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            }
        }
        let defaults = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            crate::caps::load_project_defaults(Some(root.path())),
        )
        .await
        .expect("defaults reader must not block opening a FIFO");
        let expected = (layout != "fifo").then_some("test/second");
        assert_eq!(
            defaults
                .chat
                .as_ref()
                .and_then(|slot| slot.model.as_deref()),
            expected,
            "{layout}"
        );
    }
}

#[tokio::test]
async fn x1_r3_create_does_not_reuse_modes_after_effective_secondary_changes() {
    let (missing, app) = app_with_workspace().await;
    let missing = missing.keep();
    std::fs::remove_dir(&missing).unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    for (root, mode) in [(first.path(), "mode-b"), (second.path(), "mode-c")] {
        let dir = root.join(".refact/modes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{mode}.yaml")),
            format!("schema_version: 1\nid: {mode}\n"),
        )
        .unwrap();
    }
    let switch = |root: &std::path::Path| {
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![missing.clone(), root.to_owned()];
    };
    switch(first.path());
    let model = seed_model(&app).await;
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    switch(second.path());
    let (status, body) = create(
        &app,
        json!({
            "client_request_id":"unpublished-effective-root","seed":{"model":model,"mode":"mode-c"},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"new-effective-root","seed":{"model":model,"mode":"mode-c"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = app
        .chat
        .sessions
        .committed_session(body["chat_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(session.lock().await.thread.mode, "mode-c");
}

#[tokio::test]
async fn x1_r2_create_uses_caps_published_before_the_commit() {
    use crate::chat::session_runtime::BEFORE_FRESH_CHAT_COMMIT;
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};

    let (_workspace, app) = app_with_workspace().await;
    configure_local_test_models(&app.gcx, "http://127.0.0.1:1/v1/chat/completions".into()).await;
    publish_startup_local_chat_caps(&app.gcx).await;
    let (status, body) = BEFORE_FRESH_CHAT_COMMIT
        .scope(
            crate::global_context::tests::republish_test_default_on_create,
            create(&app, json!({"client_request_id":"reseed-on-commit"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = app
        .chat
        .sessions
        .committed_session(body["chat_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(session.lock().await.thread.model, "test/second");
}

#[tokio::test]
async fn x1_r2_cold_create_publishes_despite_invalidation_and_held_discovery() {
    use crate::global_context::{AFTER_STARTUP_CAPS_PROBE, tests::configure_local_test_models};

    let (_workspace, app) = app_with_workspace().await;
    configure_local_test_models(&app.gcx, "http://127.0.0.1:1/v1/chat/completions".into()).await;
    let discovery = app.gcx.caps_state.read().await.reading_lock.clone();
    let _held = discovery.lock().await;
    assert!(app.gcx.published_chat_caps.load().is_none());
    let result = AFTER_STARTUP_CAPS_PROBE.scope(
        |gcx| gcx.client_state_refresh.caps_changed(),
        create(&app, json!({"client_request_id":"cold-create"})),
    );
    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(5), result)
        .await
        .expect("cold create must not wait for discovery");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(app.gcx.published_chat_caps.load().is_some());
}

#[tokio::test]
async fn x1_r2_missing_primary_defaults_do_not_leak_into_effective_secondary() {
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};
    use refact_core::provider_types::{ModelTypeDefaults, ProjectModelDefaults};

    let (first, app) = app_with_workspace().await;
    let first = first.keep();
    let second = tempfile::tempdir().unwrap();
    let modes = second.path().join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    std::fs::write(modes.join("second.yaml"), "schema_version: 1\nid: second\n").unwrap();
    configure_local_test_models(&app.gcx, "http://127.0.0.1:1/v1/chat/completions".into()).await;
    ProjectModelDefaults {
        chat: Some(ModelTypeDefaults {
            model: Some("test/second".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
    .save(&first)
    .await
    .unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() =
        vec![first.clone(), second.path().to_owned()];
    publish_startup_local_chat_caps(&app.gcx).await;
    let published = app.gcx.published_chat_caps.load_full().unwrap();
    assert_eq!(published.caps.defaults.chat_default_model, "test/second");
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let draft_id = uuid::Uuid::new_v4().to_string();
    let preview = handle_v1_chat_command(
        State(app.clone()),
        Path(draft_id.clone()),
        json!({"type":"resolve_draft_settings","client_request_id":"primary-preview",
            "patch":{"code_mode_enabled":false}})
        .to_string()
        .into(),
    )
    .await
    .unwrap();
    assert_eq!(preview.status(), StatusCode::OK);
    let preview: Value =
        serde_json::from_slice(&hyper::body::to_bytes(preview.into_body()).await.unwrap()).unwrap();
    assert_eq!(preview["settings"]["model"], "test/second");
    assert_eq!(preview["settings"]["code_mode_enabled"], true);
    std::fs::remove_dir_all(&first).unwrap();
    let secondary = dunce::canonicalize(second.path()).unwrap();
    let (status, body) = create(
        &app,
        json!({
            "client_request_id":"shipped-secondary","seed":{"mode":"ask","code_mode_enabled":false},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shipped = app
        .chat
        .sessions
        .committed_session(body["chat_id"].as_str().unwrap())
        .unwrap();
    let baseline = {
        let session = shipped.lock().await;
        assert_eq!(session.thread.mode, "ask");
        assert_eq!(session.thread.code_mode_enabled, Some(true));
        assert_eq!(session.thread.model, "test/first");
        assert_eq!(
            session.work_project_root.as_deref(),
            Some(secondary.as_path())
        );
        let policy = session
            .settings
            .lock()
            .unwrap()
            .fresh_modes
            .clone()
            .unwrap();
        assert_eq!(policy.effective_project_root.as_ref(), Some(&secondary));
        policy
    };
    let request = |id| json!({"client_request_id":id,"seed":{"mode":"second"}});
    let (status, body) = create(&app, request("unpublished-secondary")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(&app, request("effective-secondary")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = app
        .chat
        .sessions
        .committed_session(body["chat_id"].as_str().unwrap())
        .unwrap();
    let session = session.lock().await;
    assert_eq!(session.thread.mode, "second");
    assert_eq!(session.thread.model, "test/first");
    assert_eq!(
        session.work_project_root.as_deref(),
        Some(secondary.as_path())
    );
    let policy = session
        .settings
        .lock()
        .unwrap()
        .fresh_modes
        .clone()
        .unwrap();
    assert_eq!(policy.effective_project_root.as_ref(), Some(&secondary));
    assert_ne!(policy.policy_id, baseline.policy_id);
    drop(session);
    let send = handle_v1_chat_command(
        State(app.clone()),
        Path(draft_id),
        json!({"type":"user_message","client_request_id":"send","content":"hello",
               "draft_settings_token":preview["draft_settings_token"]})
        .to_string()
        .into(),
    )
    .await
    .unwrap();
    assert_eq!(send.status(), StatusCode::CONFLICT);
    let refusal: Value =
        serde_json::from_slice(&hyper::body::to_bytes(send.into_body()).await.unwrap()).unwrap();
    assert_eq!(refusal["code"], "draft_settings_stale");
}

#[tokio::test]
async fn x1_create_publishes_local_inputs_on_cold_start() {
    let (_workspace, app) = app_with_workspace().await;
    crate::global_context::tests::configure_local_test_models(
        &app.gcx,
        "http://127.0.0.1:1/v1/chat/completions".into(),
    )
    .await;
    assert!(app.gcx.published_chat_caps.load().is_none());
    assert!(app.gcx.client_state_refresh.fresh_chat_modes().is_none());
    let (status, body) = create(&app, json!({"client_request_id":"cold-create"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn create_uses_current_root_defaults_and_only_committed_custom_modes() {
    use crate::chat::generation_retry_tests::serve_statuses;
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};
    use crate::client_state::refresh;
    use refact_core::provider_types::{ModelTypeDefaults, ProjectModelDefaults};

    let (first, app) = app_with_workspace().await;
    let second = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    configure_local_test_models(&app.gcx, endpoint).await;
    for (root, id, model, temperature) in [
        (first.path(), "first-mode", "test/first", 0.2),
        (second.path(), "second-mode", "test/second", 0.7),
    ] {
        let directory = root.join(".refact/modes");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join(format!("{id}.yaml")),
            format!("schema_version: 1\nid: {id}\n"),
        )
        .unwrap();
        ProjectModelDefaults {
            chat: Some(ModelTypeDefaults {
                model: Some(model.into()),
                temperature: Some(temperature),
                ..Default::default()
            }),
            ..Default::default()
        }
        .save(root)
        .await
        .unwrap();
    }
    publish_startup_local_chat_caps(&app.gcx).await;
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let committed = app.gcx.published_chat_caps.load_full().unwrap();
    assert_eq!(committed.caps.user_defaults.chat.temperature, Some(0.2));
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![second.path().to_owned()];
    app.gcx.client_state_refresh.workspace_changed(&app.gcx);

    let request = |id: &str, mode: &str| json!({"client_request_id":id,"seed":{"mode":mode}});
    let (status, body) = create(&app, request("cold-custom", "second-mode")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(&app, request("second-root", "second-mode")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chat_id = body["chat_id"].as_str().unwrap();
    let session = app.chat.sessions.committed_session(chat_id).unwrap();
    let thread = session.lock().await.thread.clone();
    assert_eq!(thread.model, "test/second");
    assert_eq!(thread.mode, "second-mode");
    assert_eq!(thread.generation_baseline.unwrap().temperature, Some(0.7));
    let (status, refused) = create(&app, request("removed-mode", "first-mode")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "mode_unavailable");
    assert!(Arc::ptr_eq(
        &committed,
        &app.gcx.published_chat_caps.load_full().unwrap()
    ));
    let (hits, provider) = serve_statuses(listener, vec![(200, None, "data: [DONE]\n\n")]).await;
    let mut provider = tokio_util::task::AbortOnDropHandle::new(provider);
    let response = handle_v1_chat_command(
        State(app.clone()),
        Path(chat_id.into()),
        json!({"type":"user_message", "client_request_id":"first-send", "content":"hello",
               "suppress_auto_enrichment":true})
        .to_string()
        .into(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    tokio::time::timeout(std::time::Duration::from_secs(10), &mut provider)
        .await
        .expect("first turn must reach the provider")
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn x1_create_ignores_modes_error_committed_for_previous_root() {
    use crate::client_state::refresh;

    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    overfill_modes_dir(&workspace.path().join(".refact/modes"));
    refresh::publish_current_modes_for_test(&app.gcx).await;
    assert!(app
        .gcx
        .client_state_refresh
        .fresh_chat_modes()
        .unwrap()
        .is_err());
    let second = tempfile::tempdir().unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![second.path().to_owned()];
    let (status, body) = create(
        &app,
        json!({"client_request_id":"other-root","seed":{"mode":"ask","model":model}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn create_chat_rejects_invalid_seed_without_publishing() {
    let (_workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    for (payload, expected) in [
        (
            json!({"client_request_id":"id", "chat_id":"client-cannot-supply-identity"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"client_request_id":"permission", "seed":{"auto_approve_dangerous_commands":true}}),
            StatusCode::FORBIDDEN,
        ),
        (
            json!({"client_request_id":"bad-mode", "seed":{"model":model, "mode":"not-a-real-mode"}}),
            StatusCode::CONFLICT,
        ),
        (
            json!({"client_request_id":"bad-limit", "seed":{"model":model, "context_tokens_cap":65536}}),
            StatusCode::CONFLICT,
        ),
    ] {
        let (status, body) = create(&app, payload).await;
        assert_eq!(status, expected, "{body}");
    }
    assert!(app.chat.sessions.read().await.is_empty());
}

fn overfill_modes_dir(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    for index in 0..1025 {
        std::fs::write(
            dir.join(format!("filler-{index:04}.yaml")),
            "schema_version: 1\n",
        )
        .unwrap();
    }
}

#[tokio::test]
async fn fresh_chat_uses_committed_modes_while_a_republish_is_pending() {
    use crate::client_state::refresh;
    let (_workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    refresh::publish_current_modes_for_test(&app.gcx).await;
    app.gcx.client_state_refresh.modes_changed();
    let (status, body) = create(
        &app,
        json!({"client_request_id":"pending","seed":{"model":model,"mode":"ask"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn fresh_chat_refuses_a_removed_mode_once_modes_are_republished() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let mode = "removed-later-mode";
    let mode_path = workspace
        .path()
        .join(".refact/modes")
        .join(format!("{mode}.yaml"));
    std::fs::create_dir_all(mode_path.parent().unwrap()).unwrap();
    std::fs::write(&mode_path, format!("schema_version: 1\nid: {mode}\n")).unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    std::fs::remove_file(&mode_path).unwrap();
    crate::yaml_configs::customization_registry::invalidate_customization_caches(&app.gcx, true);
    let request = |id: &str| json!({"client_request_id":id,"seed":{"model":model,"mode":mode}});
    let (status, body) = create(&app, request("committed")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(&app, request("republished")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
}

#[tokio::test]
async fn failed_mode_reload_keeps_the_last_committed_modes() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let mode = "kept-mode";
    let modes_dir = workspace.path().join(".refact/modes");
    std::fs::create_dir_all(&modes_dir).unwrap();
    std::fs::write(
        modes_dir.join(format!("{mode}.yaml")),
        format!("schema_version: 1\nid: {mode}\n"),
    )
    .unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let committed = app
        .gcx
        .client_state_refresh
        .committed_chat_modes(Some(&root))
        .unwrap();
    overfill_modes_dir(&modes_dir);
    app.gcx.client_state_refresh.workspace_changed(&app.gcx);
    refresh::publish_current_modes_for_test(&app.gcx).await;
    assert!(app.gcx.client_state_refresh.modes_publication_pending());
    assert!(Arc::ptr_eq(
        &committed,
        &app.gcx
            .client_state_refresh
            .committed_chat_modes(Some(&root))
            .unwrap()
    ));
    assert!(app
        .gcx
        .client_state_refresh
        .modes_refresh_error(Some(&root))
        .unwrap()
        .contains("entry limit"));
    let (status, body) = create(
        &app,
        json!({"client_request_id":"kept","seed":{"model":model,"mode":mode}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn unreadable_modes_do_not_make_an_explicit_unknown_custom_mode_available() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    overfill_modes_dir(&workspace.path().join(".refact/modes"));
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"unreadable","seed":{"model":model,"mode":"unknown-custom"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
}

#[tokio::test]
async fn failed_mode_reload_for_another_root_does_not_keep_the_previous_root_modes() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let dir = workspace.path().join(".refact/modes");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("foreign.yaml"), "schema_version: 1\nid: foreign\n").unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let other = tempfile::tempdir().unwrap();
    overfill_modes_dir(&other.path().join(".refact/modes"));
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![other.path().to_path_buf()];
    seed_model(&app).await;
    app.gcx.client_state_refresh.modes_changed();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"other-root-unreadable","seed":{"model":model,"mode":"foreign"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
    assert!(app.chat.sessions.read().await.is_empty());
}

async fn wait_until_saved(app: &AppState, body: &Value) {
    let session = app
        .chat
        .sessions
        .committed_session(body["chat_id"].as_str().unwrap())
        .unwrap();
    {
        let session = session.lock().await;
        assert!(
            session.persistence_binding.is_some() && session.persistence_source.is_some(),
            "Create must bind the chat's writer"
        );
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        super::super::trajectories::wait_live_writer_for_test(app, &session),
    )
    .await
    .expect("the new chat must be stored");
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_project_config_gets_a_specific_storage_refusal() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(elsewhere.path().join("modes")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), workspace.path().join(".refact")).unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"linked","seed":{"model":model,"mode":"ask"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "chat_storage_unavailable");
    assert!(app.chat.sessions.read().await.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_project_modes_directory_is_followed() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(
        elsewhere.path().join("linked-mode.yaml"),
        "schema_version: 1\nid: linked-mode\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.path().join(".refact")).unwrap();
    std::os::unix::fs::symlink(
        elsewhere.path(),
        workspace.path().join(".refact").join("modes"),
    )
    .unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"linked","seed":{"model":model,"mode":"linked-mode"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_until_saved(&app, &body).await;
}

#[tokio::test]
async fn regular_file_project_config_gets_a_specific_storage_refusal() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    std::fs::write(workspace.path().join(".refact"), "not a directory").unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"file","seed":{"model":model,"mode":"ask"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "chat_storage_unavailable");
}

#[tokio::test]
async fn regular_file_modes_leaf_does_not_block_fresh_chats() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    std::fs::create_dir_all(workspace.path().join(".refact")).unwrap();
    std::fs::write(
        workspace.path().join(".refact").join("modes"),
        "not a directory",
    )
    .unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"modes-file","seed":{"model":model,"mode":"ask"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn trajectories_file_gets_a_specific_storage_refusal() {
    use crate::client_state::refresh;
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    std::fs::create_dir_all(workspace.path().join(".refact")).unwrap();
    std::fs::write(
        workspace.path().join(".refact").join("trajectories"),
        "not a directory",
    )
    .unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"leaf","seed":{"model":model,"mode":"ask"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "chat_storage_unavailable");
    assert!(app.chat.sessions.read().await.is_empty());
}

#[tokio::test]
async fn global_trajectories_file_gets_a_specific_storage_refusal() {
    use crate::client_state::refresh;
    let gcx = crate::global_context::tests::make_test_gcx().await;
    std::fs::write(gcx.config_dir.join("trajectories"), "not a directory").unwrap();
    let app = AppState::from_gcx(gcx).await;
    app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clear();
    let model = seed_model(&app).await;
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"global-leaf","seed":{"model":model,"mode":"ask"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "chat_storage_unavailable");
    assert!(app.chat.sessions.read().await.is_empty());
}

#[tokio::test]
async fn fresh_chat_never_binds_another_workspace_modes() {
    use crate::client_state::refresh;
    let (_workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let other = tempfile::tempdir().unwrap();
    let other_root =
        crate::files_correction::canonicalize_normalized_path(other.path().to_path_buf());
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![other.path().to_path_buf()];
    let (status, body) = create(
        &app,
        json!({"client_request_id":"other-root","seed":{"model":model,"mode":"ask"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = app
        .chat
        .sessions
        .committed_session(body["chat_id"].as_str().unwrap())
        .unwrap();
    let destination = session
        .lock()
        .await
        .persistence_binding
        .as_ref()
        .unwrap()
        .0
        .clone();
    assert!(
        destination.starts_with(&other_root),
        "{}",
        destination.display()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_global_config_does_not_block_fresh_chats() {
    use crate::client_state::refresh;
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real-config");
    std::fs::create_dir_all(real.join("modes")).unwrap();
    std::fs::write(
        real.join("modes/global-linked.yaml"),
        "schema_version: 1\nid: global-linked\n",
    )
    .unwrap();
    let link = dir.path().join("config");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let gcx =
        crate::global_context::tests::make_test_gcx_with_dirs(dir.path().join("cache"), link).await;
    let app = AppState::from_gcx(gcx).await;
    let workspace = tempfile::tempdir().unwrap();
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![workspace.path().to_path_buf()];
    let model = seed_model(&app).await;
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(
        &app,
        json!({"client_request_id":"global","seed":{"model":model,"mode":"global-linked"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_until_saved(&app, &body).await;
}

async fn project_mode_app(
    mode: &str,
) -> (
    tempfile::TempDir,
    AppState,
    &'static str,
    std::path::PathBuf,
) {
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let root =
        crate::files_correction::canonicalize_normalized_path(workspace.path().to_path_buf());
    let modes = root.join(".refact").join("modes");
    std::fs::create_dir_all(&modes).unwrap();
    std::fs::write(
        modes.join(format!("{mode}.yaml")),
        format!("schema_version: 1\nid: {mode}\n"),
    )
    .unwrap();
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    (workspace, app, model, root)
}

async fn deliver(app: &AppState, events: Vec<notify::Event>) {
    for event in events {
        crate::files_in_workspace::file_watcher_event(event, Arc::downgrade(&app.gcx)).await;
    }
}

async fn create_with_mode(
    app: &AppState,
    model: &str,
    mode: &str,
    id: &str,
) -> (StatusCode, Value) {
    create(
        app,
        json!({"client_request_id":id,"seed":{"model":model,"mode":mode}}),
    )
    .await
}

#[tokio::test]
async fn project_config_moves_and_restores_refresh_modes_for_every_event_shape() {
    use crate::client_state::refresh;
    use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
    use notify::{Event, EventKind};

    let mode = "moved-project-mode";
    let renamed = |kind: RenameMode| Event::new(EventKind::Modify(ModifyKind::Name(kind)));
    for shape in ["both", "from-to", "any", "remove-create"] {
        let (_workspace, app, model, root) = project_mode_app(mode).await;
        let config = root.join(".refact");
        let moved = root.join("moved-config");
        let pending = || app.gcx.client_state_refresh.modes_publication_pending();
        std::fs::rename(&config, &moved).unwrap();
        let away = match shape {
            "both" => vec![renamed(RenameMode::Both)
                .add_path(config.clone())
                .add_path(moved.clone())],
            "from-to" => vec![
                renamed(RenameMode::From).add_path(config.clone()),
                renamed(RenameMode::To).add_path(moved.clone()),
            ],
            "any" => vec![renamed(RenameMode::Any).add_path(config.clone())],
            _ => vec![Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(config.clone())],
        };
        assert!(!pending(), "{shape}");
        deliver(&app, away).await;
        assert!(
            pending(),
            "{shape}: moving the project config away must refresh modes"
        );
        refresh::publish_current_modes_for_test(&app.gcx).await;
        let (status, body) = create_with_mode(&app, model, mode, "away").await;
        assert_eq!(status, StatusCode::CONFLICT, "{shape}: {body}");
        assert_eq!(body["code"], "mode_unavailable", "{shape}");

        std::fs::rename(&moved, &config).unwrap();
        let back = match shape {
            "both" => vec![renamed(RenameMode::Both)
                .add_path(moved.clone())
                .add_path(config.clone())],
            "from-to" => vec![
                renamed(RenameMode::From).add_path(moved.clone()),
                renamed(RenameMode::To).add_path(config.clone()),
            ],
            "any" => vec![renamed(RenameMode::Any).add_path(config.clone())],
            _ => vec![Event::new(EventKind::Create(CreateKind::Folder)).add_path(config.clone())],
        };
        deliver(&app, back).await;
        assert!(
            pending(),
            "{shape}: restoring the project config must refresh modes"
        );
        refresh::publish_current_modes_for_test(&app.gcx).await;
        let (status, body) = create_with_mode(&app, model, mode, "restored").await;
        assert_eq!(status, StatusCode::OK, "{shape}: {body}");
    }
}

#[tokio::test]
async fn project_config_removal_counts_even_after_an_empty_config_is_recreated() {
    use crate::client_state::refresh;
    use notify::event::{ModifyKind, RemoveKind, RenameMode};
    use notify::{Event, EventKind};

    let mode = "recreated-project-mode";
    let renamed = |kind: RenameMode| Event::new(EventKind::Modify(ModifyKind::Name(kind)));
    for shape in ["both", "from", "any", "remove"] {
        let (_workspace, app, model, root) = project_mode_app(mode).await;
        let config = root.join(".refact");
        let moved = root.join("moved-config");
        std::fs::rename(&config, &moved).unwrap();
        std::fs::create_dir_all(config.join("trajectories")).unwrap();
        let away = match shape {
            "both" => renamed(RenameMode::Both)
                .add_path(config.clone())
                .add_path(moved.clone()),
            "from" => renamed(RenameMode::From).add_path(config.clone()),
            "any" => renamed(RenameMode::Any).add_path(config.clone()),
            _ => Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(config.clone()),
        };
        assert!(
            !app.gcx.client_state_refresh.modes_publication_pending(),
            "{shape}"
        );
        deliver(&app, vec![away]).await;
        assert!(
            app.gcx.client_state_refresh.modes_publication_pending(),
            "{shape}: removing the configured project config must refresh modes"
        );
        refresh::publish_current_modes_for_test(&app.gcx).await;
        let (status, body) = create_with_mode(&app, model, mode, "recreated").await;
        assert_eq!(status, StatusCode::CONFLICT, "{shape}: {body}");
        assert_eq!(body["code"], "mode_unavailable", "{shape}");
    }
}

#[tokio::test]
async fn unrelated_config_directory_changes_never_fail_fresh_chats() {
    use crate::client_state::refresh;
    use notify::event::{ModifyKind, RemoveKind, RenameMode};
    use notify::{Event, EventKind};
    use std::sync::atomic::Ordering;

    let (workspace, app) = app_with_workspace().await;
    let secondary = tempfile::tempdir().unwrap();
    let secondary_root =
        crate::files_correction::canonicalize_normalized_path(secondary.path().to_path_buf());
    app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .push(secondary_root.clone());
    let model = seed_model(&app).await;
    let root =
        crate::files_correction::canonicalize_normalized_path(workspace.path().to_path_buf());
    std::fs::create_dir_all(root.join(".refact").join("trajectories")).unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let customization = || {
        app.gcx
            .tool_catalog_generations
            .customization
            .load(Ordering::Acquire)
    };
    let pending = || app.gcx.client_state_refresh.modes_publication_pending();
    let renamed = |from: std::path::PathBuf, to: std::path::PathBuf| {
        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(from)
            .add_path(to)
    };

    let before = customization();
    deliver(
        &app,
        vec![
            Event::new(EventKind::Create(notify::event::CreateKind::Folder))
                .add_path(root.join(".refact")),
        ],
    )
    .await;
    assert_eq!(
        customization(),
        before,
        "a .refact holding only engine state is not configuration"
    );
    assert!(!pending());

    let nested = root.join("nested").join(".refact");
    std::fs::create_dir_all(&nested).unwrap();
    let before = customization();
    deliver(
        &app,
        vec![renamed(nested, root.join("nested").join("moved-config"))],
    )
    .await;
    assert_eq!(
        customization(),
        before,
        "a nested .refact is not project configuration"
    );
    assert!(!pending());

    let created = |path: &std::path::Path, content: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
        Event::new(EventKind::Create(notify::event::CreateKind::File)).add_path(path.to_path_buf())
    };
    let neutral = root
        .join(".refact")
        .join("tasks")
        .join("modes")
        .join("plan.md");
    let nested_mode = root
        .join("nested")
        .join(".refact")
        .join("modes")
        .join("nested.yaml");
    let before = customization();
    deliver(
        &app,
        vec![
            created(&neutral, "notes\n"),
            created(&nested_mode, "schema_version: 1\nid: nested\n"),
        ],
    )
    .await;
    assert_eq!(
        customization(),
        before,
        "registry names outside a root's registry are not configuration"
    );
    assert!(!pending());

    let governing_mode = root.join(".refact").join("modes").join("governing.yaml");
    let before = customization();
    deliver(
        &app,
        vec![created(
            &governing_mode,
            "schema_version: 1\nid: governing\n",
        )],
    )
    .await;
    assert!(
        customization() > before,
        "a governing mode edit refreshes the live registry"
    );
    assert!(
        pending(),
        "a governing mode edit refreshes fresh-chat modes"
    );
    refresh::publish_current_modes_for_test(&app.gcx).await;

    let before = customization();
    deliver(
        &app,
        vec![Event::new(EventKind::Remove(RemoveKind::Folder))
            .add_path(secondary_root.join(".refact"))],
    )
    .await;
    assert!(
        customization() > before,
        "a secondary root's .refact refreshes the live registry"
    );
    assert!(!pending(), "secondary roots never govern fresh chats");

    let secondary_mode = secondary_root
        .join(".refact")
        .join("modes")
        .join("secondary.yaml");
    std::fs::create_dir_all(secondary_mode.parent().unwrap()).unwrap();
    std::fs::write(&secondary_mode, "schema_version: 1\nid: secondary\n").unwrap();
    let before = customization();
    deliver(
        &app,
        vec![
            Event::new(EventKind::Create(notify::event::CreateKind::File)).add_path(secondary_mode),
        ],
    )
    .await;
    assert!(
        customization() > before,
        "a secondary root's mode edit refreshes the live registry"
    );
    assert!(
        !pending(),
        "a secondary root's mode edit never governs fresh chats"
    );

    let moved = root.join("moved-config");
    std::fs::rename(root.join(".refact"), &moved).unwrap();
    deliver(&app, vec![renamed(root.join(".refact"), moved)]).await;
    assert!(pending());
    let (status, body) = create_with_mode(&app, model, "ask", "content-neutral").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn one_rename_of_the_governing_config_into_a_secondary_registry_refreshes_modes() {
    use crate::client_state::refresh;
    use notify::event::{ModifyKind, RenameMode};
    use notify::{Event, EventKind};

    let (workspace, app) = app_with_workspace().await;
    let secondary = tempfile::tempdir().unwrap();
    let secondary_root =
        crate::files_correction::canonicalize_normalized_path(secondary.path().to_path_buf());
    app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .push(secondary_root.clone());
    seed_model(&app).await;
    let root =
        crate::files_correction::canonicalize_normalized_path(workspace.path().to_path_buf());
    std::fs::create_dir_all(root.join(".refact").join("modes")).unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    assert!(!app.gcx.client_state_refresh.modes_publication_pending());
    let stash = secondary_root
        .join(".refact")
        .join("modes")
        .join("stash.yaml");
    std::fs::create_dir_all(stash.parent().unwrap()).unwrap();
    std::fs::rename(root.join(".refact"), &stash).unwrap();
    deliver(
        &app,
        vec![
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(root.join(".refact"))
                .add_path(stash),
        ],
    )
    .await;
    assert!(
        app.gcx.client_state_refresh.modes_publication_pending(),
        "the governing config moved away"
    );
}

#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn fresh_chat_first_send_with_committed_custom_mode_before_mode_worker_starts() {
    use clap::Parser;
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config = dir.path().join("config");
    let cache = dir.path().join("cache");
    let mode_dir = workspace.join(".refact/modes");
    let provider_dir = config.join("providers.d");
    std::fs::create_dir_all(&mode_dir).unwrap();
    std::fs::create_dir_all(&provider_dir).unwrap();
    std::fs::write(config.join("privacy.yaml"), "{}\n").unwrap();
    std::fs::create_dir(&cache).unwrap();
    std::fs::write(
        mode_dir.join("cold-mode.yaml"),
        "schema_version: 1\nid: cold-mode\nprompt: Governed by the workspace cold-start mode.\n",
    )
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::fs::write(
        provider_dir.join("cold-provider.yaml"),
        format!(
            "base_provider: custom\nenabled: true\nchat_endpoint: http://{}/v1/chat/completions\n\
             enabled_models: [cold-send]\ncustom_models:\n  cold-send:\n    n_ctx: 65536\n    tokenizer: fake\n    max_output_tokens: 2048\n",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let cmdline = crate::global_context::CommandLine::try_parse_from([
        "cold-mode-test",
        "--no-scheduler",
        "--workspace-folder",
        workspace.to_str().unwrap(),
    ])
    .unwrap();
    let (gcx, _shutdown) = crate::global_context::create_global_context(cache, config, cmdline)
        .await
        .unwrap();
    let app = AppState::from_gcx(gcx.clone()).await;
    crate::privacy::initialize_privacy(gcx.clone())
        .await
        .unwrap();
    assert!(gcx.caps_state.read().await.caps.is_none());

    let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = crate::chat::generation_retry_tests::read_provider_request(&mut socket).await;
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cold reply\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        serde_json::from_slice::<Value>(&request).unwrap()
    }));

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (status, body) = create(&app, json!({
            "client_request_id": "cold-create",
            "seed": {"model": "cold-provider/cold-send", "mode": "cold-mode",
                     "include_project_info": false, "auto_enrichment_enabled": false},
        })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let created: refact_chat_api::CreateChatResponse = serde_json::from_value(body).unwrap();
        let session = app.chat.sessions.committed_session(&created.chat_id).unwrap();
        let mut events = {
            let session = session.lock().await;
            assert_eq!(session.thread.mode, "cold-mode");
            assert_eq!(session.settings_revision(), created.settings_revision);
            assert_eq!(session.work_project_root, Some(dunce::canonicalize(&workspace).unwrap()));
            session.subscribe()
        };
        let reply = handle_v1_chat_command(
            State(app), Path(created.chat_id), json!({
                "type": "user_message", "client_request_id": "cold-send", "content": "cold question",
            }).to_string().into(),
        ).await.unwrap();
        assert_eq!(reply.status(), StatusCode::ACCEPTED);
        let wire = server.await.unwrap();
        assert_eq!(wire["model"], "cold-send");
        let messages = wire["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], crate::chat::prompts::BASE_SYSTEM_PROMPT);
        assert!(messages.iter().any(|msg| {
            msg["role"] == "user" && msg["content"] == "Governed by the workspace cold-start mode."
        }), "{wire}");
        assert!(messages.iter().any(|msg| {
            msg["role"] == "user" && msg["content"].to_string().contains("cold question")
        }), "{wire}");
        loop {
            let raw = events.recv().await.unwrap();
            if let ChatEvent::MessageAdded { message, .. } =
                serde_json::from_str::<EventEnvelope>(&raw).unwrap().event
            {
                assert_ne!(message.role, "error", "{}", message.content.content_text_only());
                if message.role == "assistant" {
                    assert_eq!(message.content.content_text_only(), "cold reply");
                    break;
                }
            }
        }
    }).await.expect("canonical Create and first Send must not need a background mode worker");
    gcx.tool_jobs.shutdown().await;
}

#[tokio::test]
async fn fresh_chat_survives_other_model_edits_but_not_disabling_its_model() {
    let (_workspace, app) = app_with_workspace().await;
    let provider_id = "fresh-chat-provider";
    let model_id = "fresh-chat-provider/selected";
    app.gcx.providers.write().await.add(Box::new(
        crate::providers::instance::ProviderInstance::from_inner(
            provider_id,
            Box::new(crate::providers::custom::CustomProvider {
                enabled: true,
                chat_endpoint: "https://provider.invalid/v1/chat/completions".into(),
                enabled_models: vec!["selected".into(), "other".into()],
                custom_models: std::collections::HashMap::from([
                    ("selected".into(), Default::default()),
                    ("other".into(), Default::default()),
                ]),
                ..Default::default()
            }),
        ),
    ));
    crate::global_context::publish_startup_local_chat_caps(&app.gcx).await;
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let request = |request_id: &str| {
        json!({
            "client_request_id": request_id,
            "seed": {"model": model_id, "mode": "ask"},
        })
    };
    // Published caps were captured before these edits to another model of the provider.
    {
        let mut registry = app.gcx.providers.write().await;
        registry
            .get_mut_for_model_selection(provider_id)
            .unwrap()
            .set_model_enabled("other", false);
        registry
            .get_mut(provider_id)
            .unwrap()
            .add_custom_model("unrelated".into(), Default::default());
    }
    let (status, body) = create(&app, request("after-other-model-edits")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sessions = app.chat.sessions.read().await.len();

    app.gcx
        .providers
        .write()
        .await
        .get_mut_for_model_selection(provider_id)
        .unwrap()
        .set_model_enabled("selected", false);
    let (status, body) = create(&app, request("after-disabling-the-model")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "draft_model_unavailable", "{body}");
    assert!(body.to_string().contains(model_id), "{body}");
    assert_eq!(
        app.chat.sessions.read().await.len(),
        sessions,
        "a refused chat was inserted"
    );
}

async fn g_send_admission(app: &AppState, chat_id: &str, request_id: &str) -> (StatusCode, Value) {
    use tower::ServiceExt;

    let request = axum::http::Request::post(format!("/v1/chats/{chat_id}/commands"))
        .header("content-type", "application/json")
        .body(Body::from(json!({
            "type": "user_message", "client_request_id": request_id, "content": "Check mode authority",
        }).to_string())).unwrap();
    let response = crate::http::routers::make_refact_http_server(app.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn g_admitted_custom_chat() -> (
    tempfile::TempDir,
    AppState,
    String,
    Arc<crate::client_state::refresh::FreshChatModes>,
) {
    use crate::client_state::refresh;

    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let dir = workspace.path().join(".refact/modes");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("g-local.yaml"),
        "schema_version: 1\nid: g-local\nprompt: Project A policy\n",
    )
    .unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let policy = app
        .gcx
        .client_state_refresh
        .committed_project_modes(Some(&root))
        .unwrap();
    let (status, body) = create(
        &app,
        json!({
            "client_request_id": "g-boundary-create", "seed": {"model": model, "mode": "g-local"},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["chat_id"].as_str().unwrap().to_owned();
    let live = app.chat.sessions.committed_session(&id).unwrap();
    live.lock()
        .await
        .queue_processor_running
        .store(true, Ordering::SeqCst);
    let (status, body) = g_send_admission(&app, &id, "initial").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    {
        let session = live.lock().await;
        let settings = session.settings.lock().unwrap();
        assert!(settings.fresh_modes.is_none());
        assert!(Arc::ptr_eq(
            settings.queued["initial"].committed_modes.as_ref().unwrap(),
            &policy
        ));
    }
    (workspace, app, id, policy)
}

#[tokio::test]
async fn g_later_send_retains_custom_policy_when_only_foreign_publication_is_current() {
    use crate::client_state::refresh;

    let (workspace, app, id, policy_a) = g_admitted_custom_chat().await;
    let foreign = tempfile::tempdir().unwrap();
    let root_b = dunce::canonicalize(foreign.path()).unwrap();
    let modes_b = root_b.join(".refact/modes");
    std::fs::create_dir_all(&modes_b).unwrap();
    std::fs::write(
        modes_b.join("g-local.yaml"),
        "schema_version: 1\nid: g-local\nprompt: Foreign B policy\n",
    )
    .unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root_b.clone()];
    app.gcx.client_state_refresh.modes_changed();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let policy_b = app
        .gcx
        .client_state_refresh
        .committed_project_modes(Some(&root_b))
        .unwrap();
    assert_eq!(
        policy_b.registry.modes["g-local"].prompt,
        "Foreign B policy"
    );
    assert!(app
        .gcx
        .client_state_refresh
        .committed_project_modes(policy_a.effective_project_root.as_ref())
        .is_none());

    let root_a = dunce::canonicalize(workspace.path()).unwrap();
    overfill_modes_dir(&root_a.join(".refact/modes"));
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root_a.clone()];
    app.gcx.client_state_refresh.modes_changed();
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let release = tokio_util::sync::CancellationToken::new();
    let worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let gcx = app.gcx.clone();
        let release = release.clone();
        refresh::MODE_PUBLICATION_GATE.scope((entered_tx, release), async move {
            refresh::publish_current_modes_for_test(&gcx).await;
        })
    }));
    entered_rx.recv().await.unwrap();
    let reads = app.gcx.client_state_refresh.legacy_modes_load_count();
    let (status, body) = g_send_admission(&app, &id, "retain-a").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    {
        let live = app.chat.sessions.committed_session(&id).unwrap();
        let session = live.lock().await;
        let settings = session.settings.lock().unwrap();
        let queued = settings.queued["retain-a"]
            .committed_modes
            .as_ref()
            .unwrap();
        assert_eq!(queued.effective_project_root.as_ref(), Some(&root_a));
        assert_eq!(queued.storage_root, root_a);
        assert!(!Arc::ptr_eq(queued, &policy_b));
        assert_eq!(queued.registry.modes["g-local"].prompt, "Project A policy");
    }
    assert_eq!(
        app.gcx.client_state_refresh.legacy_modes_load_count(),
        reads
    );
    release.cancel();
    worker.await.unwrap();
    assert!(app
        .gcx
        .client_state_refresh
        .modes_refresh_error(Some(&root_a))
        .is_some());
}

#[tokio::test]
async fn g_later_send_rebinds_shipped_policy_when_session_project_root_changes() {
    let (_workspace, app, id, policy_a) = g_admitted_custom_chat().await;
    app.gcx.committed_registries.settle().await;
    let next = tempfile::tempdir().unwrap();
    let root_b = dunce::canonicalize(next.path()).unwrap();
    assert!(app
        .gcx
        .client_state_refresh
        .committed_chat_modes(Some(&root_b))
        .is_none());
    {
        let cache = app.gcx.project_registry_cache.read().unwrap();
        assert!(cache.get(&policy_a.storage_root).is_some());
        assert!(cache.get(&root_b).is_none());
    }
    let live = app.chat.sessions.committed_session(&id).unwrap();
    {
        // Exercise the admission fence with a changed trusted binding, not a request-supplied root.
        let mut session = live.lock().await;
        session.work_project_root = Some(root_b.clone());
        session.thread.mode = "ask".into();
    }
    let reads = app.gcx.client_state_refresh.legacy_modes_load_count();
    let (status, body) = g_send_admission(&app, &id, "new-root").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let session = live.lock().await;
    let settings = session.settings.lock().unwrap();
    let queued = settings.queued["new-root"]
        .committed_modes
        .as_ref()
        .unwrap();
    assert!(!Arc::ptr_eq(queued, &policy_a));
    assert_eq!(queued.effective_project_root.as_ref(), Some(&root_b));
    assert_eq!(queued.storage_root, root_b);
    assert!(queued.registry.modes.contains_key("ask"));
    assert!(!queued.registry.modes.contains_key("g-local"));
    assert!(Arc::ptr_eq(
        settings.queued["initial"].committed_modes.as_ref().unwrap(),
        &policy_a
    ));
    assert_eq!(
        app.gcx.client_state_refresh.legacy_modes_load_count(),
        reads
    );
    assert!(app
        .gcx
        .project_registry_cache
        .read()
        .unwrap()
        .get(&root_b)
        .is_none());
}

#[tokio::test]
async fn g_later_send_refuses_custom_mode_removed_by_same_root_republication() {
    use crate::client_state::refresh;

    let (workspace, app, id, policy_a) = g_admitted_custom_chat().await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let custom = root.join(".refact/modes/g-local.yaml");
    std::fs::remove_file(&custom).unwrap();
    app.gcx.client_state_refresh.modes_changed();
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let current = app
        .gcx
        .client_state_refresh
        .committed_project_modes(Some(&root))
        .unwrap();
    assert!(!Arc::ptr_eq(&policy_a, &current));
    assert!(!current.registry.modes.contains_key("g-local"));
    // An unpublished repair cannot authorize a new Send.
    std::fs::write(custom, "schema_version: 1\nid: g-local\n").unwrap();
    app.gcx.client_state_refresh.modes_changed();
    let reads = app.gcx.client_state_refresh.legacy_modes_load_count();
    let (status, body) = g_send_admission(&app, &id, "removed-custom").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
    let live = app.chat.sessions.committed_session(&id).unwrap();
    let session = live.lock().await;
    let settings = session.settings.lock().unwrap();
    assert!(!settings.queued.contains_key("removed-custom"));
    assert_eq!(settings.queued.len(), 1);
    assert!(Arc::ptr_eq(
        settings.queued["initial"].committed_modes.as_ref().unwrap(),
        &policy_a
    ));
    assert_eq!(
        app.gcx.client_state_refresh.legacy_modes_load_count(),
        reads
    );
}

#[tokio::test]
async fn g_first_send_uses_shipped_policy_while_cold_modes_fail() {
    use crate::client_state::refresh;
    use tokio::io::AsyncWriteExt;
    use tower::ServiceExt;

    let (workspace, app) = app_with_workspace().await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let modes_dir = root.join(".refact/modes");
    overfill_modes_dir(&modes_dir);
    let held =
        crate::yaml_configs::customization_registry::tests::hold_registry_loads(&app.gcx, &root);
    assert!(app.gcx.client_state_refresh.fresh_chat_modes().is_none());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    app.gcx.providers.write().await.add(Box::new(
        crate::providers::instance::ProviderInstance::from_inner(
            "g-provider",
            Box::new(crate::providers::custom::CustomProvider {
                enabled: true,
                chat_endpoint: format!(
                    "http://{}/v1/chat/completions",
                    listener.local_addr().unwrap()
                ),
                enabled_models: vec!["first-send".into()],
                custom_models: std::collections::HashMap::from([(
                    "first-send".into(),
                    refact_core::provider_types::CustomModelConfig {
                        n_ctx: Some(65_536),
                        tokenizer: Some("fake".into()),
                        max_output_tokens: Some(2048),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }),
        ),
    ));
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    crate::global_context::publish_startup_local_chat_caps(&app.gcx).await;

    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let release = tokio_util::sync::CancellationToken::new();
    let refresh = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let gcx = app.gcx.clone();
        let release = release.clone();
        refresh::MODE_PUBLICATION_GATE.scope((entered_tx, release), async move {
            refresh::publish_current_modes_for_test(&gcx).await
        })
    }));
    entered_rx.recv().await.unwrap();

    let (status, body) = create(&app, json!({
        "client_request_id": "g-create",
        "seed": {"model": "g-provider/first-send", "mode": "ask", "auto_enrichment_enabled": false},
    })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "Create must not depend on the failed refresh: {body}"
    );
    let created: refact_chat_api::CreateChatResponse = serde_json::from_value(body).unwrap();
    let live = app
        .chat
        .sessions
        .committed_session(&created.chat_id)
        .unwrap();
    let mut events = live.lock().await.subscribe();
    let response = crate::http::routers::make_refact_http_server(app.clone()).oneshot(
        axum::http::Request::post(format!("/v1/chats/{}/commands", created.chat_id))
            .header("content-type", "application/json")
            .body(Body::from(json!({
                "type": "user_message", "client_request_id": "g-send", "content": "g first question",
            }).to_string())).unwrap(),
    ).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let provider = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = crate::chat::generation_retry_tests::read_provider_request(&mut socket).await;
        let wire: Value = serde_json::from_slice(&request).unwrap();
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"g first reply\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        socket.write_all(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
        wire
    };
    let rejection = async {
        loop {
            let raw = events.recv().await.unwrap();
            if let ChatEvent::MessageAdded {
                message, ..
            } = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event
            {
                assert_ne!(
                    message.role,
                    "error",
                    "{}",
                    message.content.content_text_only()
                );
            }
        }
    };
    let wire = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::select! { wire = provider => wire, _ = rejection => unreachable!() }
    })
    .await
    .expect("the provider must receive Send while both mode loaders are held");
    assert_eq!(wire["model"], "first-send");
    let messages = wire["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(
        messages[0]["content"],
        crate::chat::prompts::BASE_SYSTEM_PROMPT
    );
    assert!(
        messages.iter().any(|msg| {
            msg["role"] == "user"
                && msg["content"].as_str().is_some_and(|text| {
                    text.contains("Today your job is to answer questions directly and concisely.")
                })
        }),
        "{wire}"
    );
    assert!(
        messages.iter().any(|msg| {
            msg["role"] == "user" && msg["content"].to_string().contains("g first question")
        }),
        "{wire}"
    );
    assert!(app.gcx.client_state_refresh.fresh_chat_modes().is_none());
    release.cancel();
    refresh.await.unwrap();
    held.close();
    let diagnostic = app
        .gcx
        .client_state_refresh
        .modes_refresh_error(Some(&root))
        .unwrap();
    assert!(app
        .gcx
        .client_state_refresh
        .fresh_chat_modes()
        .unwrap()
        .is_err());
    assert_eq!(
        diagnostic
            .strip_suffix(": config directory exceeds entry limit")
            .map(Path::new),
        Some(modes_dir.as_path()),
        "{diagnostic}"
    );
    app.gcx.tool_jobs.shutdown().await;
}

#[tokio::test]
async fn g_queued_send_rebinds_policy_without_rewriting_sent_history() {
    use crate::client_state::refresh;
    use tokio::io::AsyncWriteExt;
    use tower::ServiceExt;

    let (workspace, app) = app_with_workspace().await;
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let modes = root.join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    let path = modes.join("g-pinned.yaml");
    let publish = |prompt, tool| {
        std::fs::write(
            &path,
            format!("schema_version: 1\nid: g-pinned\nprompt: {prompt}\ntools: [{tool}]\n",),
        )
        .unwrap();
        app.gcx.client_state_refresh.modes_changed();
        refresh::publish_current_modes_for_test(&app.gcx)
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    app.gcx.providers.write().await.add(Box::new(
        crate::providers::instance::ProviderInstance::from_inner(
            "g-race",
            Box::new(crate::providers::custom::CustomProvider {
                enabled: true,
                chat_endpoint: format!(
                    "http://{}/v1/chat/completions",
                    listener.local_addr().unwrap()
                ),
                enabled_models: vec!["same-model".into()],
                custom_models: std::collections::HashMap::from([(
                    "same-model".into(),
                    refact_core::provider_types::CustomModelConfig {
                        n_ctx: Some(65_536),
                        tokenizer: Some("fake".into()),
                        supports_tools: Some(true),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }),
        ),
    ));
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    crate::global_context::publish_startup_local_chat_caps(&app.gcx).await;
    publish("Pinned prompt A", "set_trajectory_label").await;
    let policy_a = app
        .gcx
        .client_state_refresh
        .committed_chat_modes(Some(&root))
        .unwrap();
    let (status, body) = create(&app, json!({
        "client_request_id": "g-race-create",
        "seed": {"model": "g-race/same-model", "mode": "g-pinned",
                 "auto_enrichment_enabled": false, "include_project_info": false, "code_mode_enabled": false},
    })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let chat_id = body["chat_id"].as_str().unwrap();
    let live = app.chat.sessions.committed_session(chat_id).unwrap();
    let mut events = live.lock().await.subscribe();
    publish("Current prompt B", "web_search").await;
    let policy_b = app
        .gcx
        .client_state_refresh
        .committed_chat_modes(Some(&root))
        .unwrap();
    assert_ne!(policy_a.policy_id, policy_b.policy_id);
    let send = |id, content| {
        crate::http::routers::make_refact_http_server(app.clone()).oneshot(
            axum::http::Request::post(format!("/v1/chats/{chat_id}/commands"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"type":"user_message","client_request_id":id,"content":content})
                        .to_string(),
                ))
                .unwrap(),
        )
    };
    async fn provider_request(
        listener: &tokio::net::TcpListener,
    ) -> (tokio::net::TcpStream, Value) {
        let (mut socket, _) = listener.accept().await.unwrap();
        let bytes = crate::chat::generation_retry_tests::read_provider_request(&mut socket).await;
        (socket, serde_json::from_slice(&bytes).unwrap())
    }
    let prior_events = async {
        loop {
            let raw = events.recv().await.unwrap();
            match serde_json::from_str::<EventEnvelope>(&raw).unwrap().event {
                ChatEvent::MessageAdded {
                    message, ..
                } if message.role == "error" => {
                    panic!("{}", message.content.content_text_only());
                }
                ChatEvent::PauseRequired {
                    reasons, ..
                } => panic!("unexpected pause: {reasons:?}"),
                _ => {}
            }
        }
    };
    assert_eq!(
        send("g-race-first", "first queued question")
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    let (mut first, first_wire) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! { wire = provider_request(&listener) => wire, _ = prior_events => unreachable!() }
    }).await.expect("first Send reaches the provider");
    let first_messages = first_wire["messages"].as_array().unwrap();
    assert_eq!(first_messages[0]["role"], "system");
    assert_eq!(
        first_messages[0]["content"],
        super::super::prompts::BASE_SYSTEM_PROMPT
    );
    assert!(
        first_messages.iter().any(|message| {
            message["role"] == "user" && message["content"] == "Current prompt B"
        }),
        "{first_wire}"
    );
    assert!(!first_wire["messages"]
        .to_string()
        .contains("Pinned prompt A"));
    assert_eq!(
        first_wire["tools"],
        json!(crate::tools::tools_list::provider_tool_specs(true))
    );
    let checkpoint = {
        let session = live.lock().await;
        assert!(Arc::ptr_eq(
            &session.committed_dispatch_modes().unwrap(),
            &policy_b
        ));
        let tools = &session.tool_catalog.as_ref().unwrap().index.tools;
        assert!(tools.iter().any(|tool| tool.name == "web_search"));
        assert!(!tools.iter().any(|tool| tool.name == "set_trajectory_label"));
        session.thread.sent_provider_history.clone().unwrap()
    };
    let foreground_reads = app.gcx.client_state_refresh.legacy_modes_load_count();
    assert_eq!(
        send("g-race-next", "second queued question")
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    publish("Published prompt C", "get_goal").await;
    let policy_c = app
        .gcx
        .client_state_refresh
        .committed_chat_modes(Some(&root))
        .unwrap();
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let release = tokio_util::sync::CancellationToken::new();
    let held_refresh = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
        let gcx = app.gcx.clone();
        let release = release.clone();
        refresh::MODE_PUBLICATION_GATE.scope((entered_tx, release), async move {
            refresh::publish_current_modes_for_test(&gcx).await;
        })
    }));
    entered_rx.recv().await.unwrap();
    assert_eq!(
        send("g-race-third", "third queued question")
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    {
        let session = live.lock().await;
        let settings = session.settings.lock().unwrap();
        let b = settings.queued["g-race-next"]
            .committed_modes
            .as_ref()
            .expect("second admission must pin B before dispatch");
        let c = settings.queued["g-race-third"]
            .committed_modes
            .as_ref()
            .expect("third admission must separately pin C before dispatch");
        assert!(Arc::ptr_eq(b, &policy_b));
        assert!(Arc::ptr_eq(c, &policy_c));
        assert!(!Arc::ptr_eq(b, c));
    }
    let failure = "{\"error\":{\"message\":\"g first request refused\"}}";
    first.write_all(format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{failure}",
        failure.len(),
    ).as_bytes()).await.unwrap();
    drop(first);
    let (second, second_wire) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider_request(&listener),
    )
    .await
    .expect("second Send reaches the provider without rewriting history");
    let second_messages = second_wire["messages"].as_array().unwrap();
    assert!(
        second_messages.starts_with(first_messages),
        "sent prefix changed: {second_wire}"
    );
    assert_eq!(second_wire["tools"], first_wire["tools"]);
    let suffix = &second_messages[first_messages.len()..];
    assert!(
        suffix.iter().any(|message| {
            message["role"] == "user" && message["content"] == "second queued question"
        }),
        "{suffix:?}"
    );
    assert!(!second_wire["messages"]
        .to_string()
        .contains("third queued question"));
    assert!(!second_wire["messages"]
        .to_string()
        .contains("Published prompt C"));
    {
        let session = live.lock().await;
        assert!(session.runtime.pause_reasons.is_empty());
        assert_eq!(
            session.command_queue.front().unwrap().client_request_id,
            "g-race-third"
        );
        assert!(Arc::ptr_eq(
            &session.committed_dispatch_modes().unwrap(),
            &policy_c
        ));
        let tools = &session.tool_catalog.as_ref().unwrap().index.tools;
        assert!(tools.iter().any(|tool| tool.name == "get_goal"));
        assert!(!tools.iter().any(|tool| tool.name == "web_search"));
        assert!(!tools.iter().any(|tool| tool.name == "set_trajectory_label"));
        let next = session.thread.sent_provider_history.as_ref().unwrap();
        assert!(next.len > checkpoint.len);
    }
    assert_eq!(
        app.gcx.client_state_refresh.legacy_modes_load_count(),
        foreground_reads
    );
    app.gcx.shutdown.cancel();
    drop(second);
    release.cancel();
    held_refresh.await.unwrap();
    app.gcx.tool_jobs.shutdown().await;
}

/// Lets one chat's title generation wait for the test's provider instead of the short test
/// deadline, for as long as the guard lives.
struct TitleWaitsForProvider(String);

impl TitleWaitsForProvider {
    fn register(chat_id: &str) -> Self {
        super::super::trajectories::TITLE_GENERATION_WAITS_FOR_PROVIDER
            .lock()
            .unwrap()
            .push(chat_id.to_owned());
        Self(chat_id.to_owned())
    }
}

impl Drop for TitleWaitsForProvider {
    fn drop(&mut self) {
        super::super::trajectories::TITLE_GENERATION_WAITS_FOR_PROVIDER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|id| id != &self.0);
    }
}

#[tokio::test]
async fn g_restored_first_send_uses_its_scope_without_mode_reads() {
    use crate::client_state::refresh;
    use tokio::io::AsyncWriteExt;
    use tower::ServiceExt;

    for opened in [true, false] {
        let (workspace, app) = app_with_workspace().await;
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        crate::global_context::tests::configure_local_test_models(
            &app.gcx,
            format!(
                "http://{}/v1/chat/completions",
                listener.local_addr().unwrap()
            ),
        )
        .await;
        *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        crate::global_context::publish_startup_local_chat_caps(&app.gcx).await;
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            caps,
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let id = uuid::Uuid::new_v4().to_string();
        // The loop below answers the title request whenever it arrives.
        let _title_waits = opened.then(|| TitleWaitsForProvider::register(&id));
        super::super::trajectories::save_trajectory_as_checked(
            app.gcx.clone(),
            &ThreadParams {
                id: id.clone(),
                model: "test/first".into(),
                mode: "ask".into(),
                include_project_info: false,
                auto_enrichment_enabled: Some(false),
                code_mode_enabled: Some(true),
                ..Default::default()
            },
            &[],
        )
        .await
        .unwrap();
        if opened {
            let (status, body) = open(&app, &id, "restore-first").await.unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "existing");
        } else {
            assert!(app.chat.sessions.committed_session(&id).is_none());
        }

        // The target has no committed project policy. A foreign publication must not replace it.
        let foreign = tempfile::tempdir().unwrap();
        if opened {
            let modes = foreign.path().join(".refact/modes");
            std::fs::create_dir_all(&modes).unwrap();
            std::fs::write(
                modes.join("ask.yaml"),
                "schema_version: 1\nid: ask\nprompt: Foreign prompt\n",
            )
            .unwrap();
            *app.gcx.documents_state.workspace_folders.lock().unwrap() =
                vec![foreign.path().to_owned()];
            refresh::publish_current_modes_for_test(&app.gcx).await;
            *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            app.gcx.client_state_refresh.modes_changed();
        }
        assert!(app
            .gcx
            .client_state_refresh
            .committed_chat_modes(Some(&root))
            .is_none());
        // A matching cached title config is usable; its foreign counterpart is not.
        let title_registry = |template: &str| {
            let mut registry = crate::yaml_configs::customization_types::ProjectRegistry::default();
            let row = serde_yaml::from_str(&format!("schema_version: 1\nid: title_generation\nsubchat:\n  model: test/second\n  n_ctx: 32768\n  max_new_tokens: 64\nmessages:\n  user_template: {template}\n")).unwrap();
            registry.subagents.insert("title_generation".into(), row);
            registry
        };
        if opened {
            app.gcx
                .project_registry_cache
                .write()
                .unwrap()
                .insert(root.clone(), title_registry("Same root title instructions"));
            app.gcx.project_registry_cache.write().unwrap().insert(
                foreign.path().to_owned(),
                title_registry("Foreign title instructions"),
            );
        }
        overfill_modes_dir(&root.join(".refact/modes"));
        let held = crate::yaml_configs::customization_registry::tests::hold_registry_loads(
            &app.gcx, &root,
        );
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = tokio_util::sync::CancellationToken::new();
        let worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn({
            let gcx = app.gcx.clone();
            let release = release.clone();
            refresh::MODE_PUBLICATION_GATE.scope((entered_tx, release), async move {
                refresh::publish_current_modes_for_test(&gcx).await;
            })
        }));
        entered_rx.recv().await.unwrap();
        let response = crate::http::routers::make_refact_http_server(app.clone())
            .oneshot(
                axum::http::Request::post(format!("/v1/chats/{id}/commands"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"type":"user_message", "client_request_id":"restored-send",
                    "content":"Restored ordinary question"})
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let live = app.chat.sessions.committed_session(&id).unwrap();
        let mut seen_prompt = false;
        let mut seen_title = false;
        // The engine waits for the title answer as long as the provider fixture may take
        // (`trajectories::TITLE_GENERATION_PROVIDER_BOUND`); the same diagnostic bound covers each
        // request's accept and read here, so a stalled request fails instead of hanging.
        let bound = super::super::trajectories::TITLE_GENERATION_PROVIDER_BOUND;
        while !seen_prompt || (opened && !seen_title) {
            let (mut socket, _) = tokio::time::timeout(bound, listener.accept())
                .await
                .unwrap_or_else(|_| panic!("provider did not receive both requests: opened={opened}, chat={seen_prompt}, title={seen_title}"))
                .unwrap();
            let bytes = tokio::time::timeout(
                bound,
                super::super::generation_retry_tests::read_provider_request(&mut socket),
            )
            .await
            .unwrap_or_else(|_| panic!("a provider request did not arrive in full: opened={opened}, chat={seen_prompt}, title={seen_title}"));
            let wire: Value = serde_json::from_slice(&bytes).unwrap();
            let messages = wire["messages"].to_string();
            match wire["model"].as_str() {
                Some("first") => {
                    assert!(!seen_prompt);
                    assert!(
                        messages.contains(
                            "Today your job is to answer questions directly and concisely."
                        ),
                        "{wire}"
                    );
                    assert!(messages.contains("Restored ordinary question"), "{wire}");
                    assert!(!messages.contains("Foreign prompt"), "{wire}");
                    let session = live.lock().await;
                    let policy = session.committed_dispatch_modes().unwrap();
                    assert_eq!(policy.effective_project_root.as_ref(), Some(&root));
                    seen_prompt = true;
                }
                Some("second") if opened => {
                    assert!(!seen_title);
                    assert!(messages.contains("Same root title instructions"), "{wire}");
                    assert!(!messages.contains("Foreign title instructions"), "{wire}");
                    seen_title = true;
                }
                _ => panic!("unexpected provider request: {wire}"),
            }
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Restored reply\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
        assert!(app
            .gcx
            .client_state_refresh
            .modes_refresh_error(Some(&root))
            .is_none());
        release.cancel();
        worker.await.unwrap();
        held.close();
        assert!(app
            .gcx
            .client_state_refresh
            .modes_refresh_error(Some(&root))
            .unwrap()
            .contains("entry limit"));
        app.gcx.tool_jobs.shutdown().await;
    }
}

#[tokio::test]
async fn g_implicit_restore_refuses_unpublished_custom_mode() {
    use tower::ServiceExt;

    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let id = uuid::Uuid::new_v4().to_string();
    let modes = workspace.path().join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    std::fs::write(
        modes.join("unpublished.yaml"),
        "schema_version: 1\nid: unpublished\n",
    )
    .unwrap();
    super::super::trajectories::save_trajectory_as_checked(
        app.gcx.clone(),
        &ThreadParams {
            id: id.clone(),
            model: model.into(),
            mode: "unpublished".into(),
            ..Default::default()
        },
        &[],
    )
    .await
    .unwrap();
    let reads = app.gcx.client_state_refresh.legacy_modes_load_count();
    let response = crate::http::routers::make_refact_http_server(app.clone())
        .oneshot(
            axum::http::Request::post(format!("/v1/chats/{id}/commands"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"type":"user_message", "client_request_id":"unavailable-send",
                "content":"Do not route under another policy"})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value =
        serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
            .unwrap();
    assert_eq!(body["code"], "mode_unavailable");
    assert_eq!(
        app.gcx.client_state_refresh.legacy_modes_load_count(),
        reads
    );
    let live = app.chat.sessions.committed_session(&id).unwrap();
    let session = live.lock().await;
    assert!(session.messages.is_empty());
    assert!(session.settings.lock().unwrap().queued.is_empty());
}

#[tokio::test]
async fn fresh_chat_first_send_uses_committed_caps_during_legacy_refresh() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let (workspace, app) = app_with_workspace().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider_id = "new-chat-provider";
    let model_id = "new-chat-provider/first-send";
    app.gcx.providers.write().await.add(Box::new(
        crate::providers::instance::ProviderInstance::from_inner(
            provider_id,
            Box::new(crate::providers::custom::CustomProvider {
                enabled: true,
                chat_endpoint: format!(
                    "http://{}/v1/chat/completions",
                    listener.local_addr().unwrap()
                ),
                enabled_models: vec!["first-send".into()],
                custom_models: std::collections::HashMap::from([(
                    "first-send".into(),
                    refact_core::provider_types::CustomModelConfig {
                        n_ctx: Some(65_536),
                        tokenizer: Some("fake".into()),
                        max_output_tokens: Some(2048),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }),
        ),
    ));
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    crate::global_context::publish_startup_local_chat_caps(&app.gcx).await;
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    app.gcx.client_state_refresh.caps_changed();
    let legacy = app.gcx.caps_state.write().await;
    assert!(legacy.caps.is_none());

    let (hits, server) = crate::chat::generation_retry_tests::serve_statuses(
        listener,
        vec![(
            200,
            None,
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first reply\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
        )],
    )
    .await;
    let _server = tokio_util::task::AbortOnDropHandle::new(server);
    let create_request = |request_id: &str| {
        json!({
            "client_request_id": request_id,
            "title": "First Send with committed settings",
            "seed": {"model": model_id, "mode": "ask", "include_project_info": false,
                     "auto_enrichment_enabled": false},
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let (status, body) = create(&app, create_request("create")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let created: refact_chat_api::CreateChatResponse = serde_json::from_value(body).unwrap();
        let live = app.chat.sessions.committed_session(&created.chat_id).unwrap();
        let mut events = {
            let session = live.lock().await;
            assert_eq!(session.thread.model, model_id);
            assert_eq!(session.thread.mode, "ask");
            assert_eq!(session.settings_revision(), created.settings_revision);
            assert_eq!(session.work_project_root, Some(dunce::canonicalize(workspace.path()).unwrap()));
            assert!(session.persistence_source.is_some());
            session.subscribe()
        };
        let response = handle_v1_chat_command(
            State(app.clone()), Path(created.chat_id), json!({
                "type": "user_message", "client_request_id": "first-send", "content": "first question",
            }).to_string().into(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        loop {
            let raw = events.recv().await.unwrap();
            if let ChatEvent::MessageAdded { message, .. } =
                serde_json::from_str::<EventEnvelope>(&raw).unwrap().event
            {
                assert_ne!(message.role, "error", "{}", message.content.content_text_only());
                if message.role == "assistant" {
                    assert_eq!(message.content.content_text_only(), "first reply");
                    break;
                }
            }
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(app.gcx.providers.write().await.remove(provider_id).is_some());
        let (status, body) = create(&app, create_request("removed-model")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "draft_model_unavailable");
        assert_eq!(app.chat.sessions.read().await.len(), 1);
    }).await.expect("creation and first Send must proceed with the legacy caps writer held");
    drop(legacy);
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
    let (workspace, app) = app_with_workspace().await;
    crate::yaml_configs::customization_registry::tests::commit_project_registry(
        &app.gcx,
        workspace.path(),
    )
    .await;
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
    let (workspace, app) = app_with_workspace().await;
    crate::yaml_configs::customization_registry::tests::commit_project_registry(
        &app.gcx,
        workspace.path(),
    )
    .await;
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
