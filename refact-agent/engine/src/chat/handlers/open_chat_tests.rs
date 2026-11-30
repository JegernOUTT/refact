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

async fn create(app: &AppState, body: Value) -> (StatusCode, Value) {
    use tower::ServiceExt;
    let request = axum::http::Request::post("/v1/chats")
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

#[tokio::test]
async fn create_chat_publishes_and_updates_while_storage_and_archive_are_blocked() {
    use refact_runtime_api::event_bus::payload::ChatPersistenceState;
    use tokio::time::{Duration, timeout};

    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let writers = app.chat.sessions.3.block_writers().await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let archive = tokio::spawn(crate::chat::trajectory_archive::with_trajectory_mutation_lock(async {
        entered_tx.send(()).unwrap();
        release_rx.await.unwrap();
    }));
    let bound = Duration::from_secs(2);
    timeout(bound, entered_rx).await.unwrap().unwrap();

    let (status, created) = timeout(bound, create(&app, json!({
        "client_request_id": "correlation-only",
        "title": "Seeded ordinary chat",
        "seed": {"model": model, "mode": "ask", "temperature": 0.25},
    }))).await.expect("creation must not wait for storage or the archive lock");
    assert_eq!(status, StatusCode::OK, "{created}");
    let created: refact_chat_api::CreateChatResponse = serde_json::from_value(created).unwrap();
    assert_eq!(created.status, refact_chat_api::CreateChatStatus::Created);
    assert_eq!(created.client_request_id, "correlation-only");
    let chat_id = created.chat_id;
    assert_eq!(uuid::Uuid::parse_str(&chat_id).unwrap().get_version_num(), 4);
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
        let source = session.persistence_source.clone().expect("writer registered before reply");
        assert_eq!(source.status().live_version, session.trajectory_version);
        assert_eq!(source.status().state, ChatPersistenceState::Pending);
        assert!(session.trajectory_version > 0);
        (source, session.trajectory_version)
    };
    let expected = workspace.path().join(".refact/trajectories").join(&chat_id).join(format!("{chat_id}.json"));
    assert!(!expected.exists(), "writer capacity is blocked");

    let applied = timeout(bound, handle_v1_chat_command(State(app.clone()), Path(chat_id.clone()), json!({
        "type": "set_params_versioned",
        "client_request_id": "live-update",
        "mutation": {"expected_revision": created.settings_revision, "mutation_id": uuid::Uuid::new_v4(), "patch": {"temperature": 0.5}},
    }).to_string().into())).await.expect("live SetParams must not wait for storage").unwrap();
    let status = applied.status();
    let applied = hyper::body::to_bytes(applied.into_body()).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&applied));
    let updated_version = session.lock().await.trajectory_version;
    assert!(updated_version > initial_version);
    assert_eq!(source.status().live_version, updated_version);
    assert_eq!(session.lock().await.settings_revision(), created.settings_revision.checked_next().unwrap());

    session.lock().await.queue_processor_running.store(true, Ordering::SeqCst);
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
    timeout(bound, source.subscribe().wait_for(|status| status.saved_version == Some(latest)))
        .await.unwrap().unwrap();
    assert!(expected.is_file());
    let loaded = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), &chat_id)
        .await.expect("ordinary restore finds the fresh writer's snapshot");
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
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let writers = app.chat.sessions.3.block_writers().await;
    let (status, body) = create(&app, json!({"client_request_id": "correlation"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let created: refact_chat_api::CreateChatResponse = serde_json::from_value(body).unwrap();
    let session = app.chat.sessions.read().await[&created.chat_id].clone();
    let (path, source) = {
        let session = session.lock().await;
        (session.persistence_binding.as_ref().unwrap().0.clone(), session.persistence_source.clone().unwrap())
    };
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let external_snapshot = br#"{"untouched":true}"#;
    std::fs::write(&path, external_snapshot).unwrap();
    drop(writers);
    timeout(Duration::from_secs(2), source.subscribe().wait_for(|status| matches!(status.state, ChatPersistenceState::Failed { reason: ChatPersistenceFailure::SourceConflict })
    )).await.unwrap().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), external_snapshot);
    assert_eq!(session.lock().await.settings_revision(), created.settings_revision);
    assert!(session.lock().await.trajectory_dirty);
}

#[tokio::test]
async fn create_chat_rejects_unready_and_invalid_seed_without_publishing() {
    let (_workspace, app) = app_with_workspace().await;
    let (status, body) = create(&app, json!({"client_request_id":"before-publication"})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "chat_settings_not_ready");
    let model = seed_model(&app).await;
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    for (payload, expected) in [
        (json!({"client_request_id":"id", "chat_id":"client-cannot-supply-identity"}), StatusCode::BAD_REQUEST),
        (json!({"client_request_id":"permission", "seed":{"auto_approve_dangerous_commands":true}}), StatusCode::FORBIDDEN),
        (json!({"client_request_id":"bad-mode", "seed":{"model":model, "mode":"not-a-real-mode"}}), StatusCode::CONFLICT),
        (json!({"client_request_id":"bad-limit", "seed":{"model":model, "context_tokens_cap":65536}}), StatusCode::CONFLICT),
    ] {
        let (status, body) = create(&app, payload).await;
        assert_eq!(status, expected, "{body}");
    }
    assert!(app.chat.sessions.read().await.is_empty());
}

#[tokio::test]
async fn fresh_chat_ignores_non_mode_editor_save_but_not_mode_removal() {
    use crate::http::routers::v1::{client_state::refresh, customization_editor};
    use notify::{Event, EventKind};

    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let mode = "fresh-admission-mode";
    let mode_path = workspace.path().join(".refact/modes").join(format!("{mode}.yaml"));
    std::fs::create_dir_all(mode_path.parent().unwrap()).unwrap();
    std::fs::write(&mode_path, format!("schema_version: 1\nid: {mode}\n")).unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;

    let config = json!({"scope":"global",
        "config":{"schema_version":1,"id":"unrelated-agent"}});
    let response = customization_editor::handle_v1_customization_save(
        State(app.clone()), Path(("subagents".into(), "unrelated-agent".into())),
        config.to_string().into(),
    ).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let request = |id: &str| json!({"client_request_id":id,"seed":{"model":model,"mode":mode}});
    let (status, body) = create(&app, request("after-editor")).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    std::fs::remove_file(&mode_path).unwrap();
    crate::files_in_workspace::file_watcher_event(
        Event::new(EventKind::Remove(notify::event::RemoveKind::File)).add_path(mode_path),
        Arc::downgrade(&app.gcx),
    ).await;
    let (status, body) = create(&app, request("removed-mode-before-publication")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "chat_settings_not_ready");
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) = create(&app, request("removed-mode-after-publication")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
    assert_eq!(app.chat.sessions.read().await.len(), 1);
}

#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn fresh_chat_first_send_before_mode_worker_starts() {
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
    let (gcx, _shutdown) = crate::global_context::create_global_context(cache, config, cmdline).await;
    let app = AppState::from_gcx(gcx.clone()).await;
    let _ = crate::privacy::load_privacy_if_needed(gcx.clone()).await;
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
        assert!(messages.iter().any(|msg| {
            msg["role"] == "system" && msg["content"].to_string().contains("Governed by the workspace cold-start mode.")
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
                chat_endpoint: format!("http://{}/v1/chat/completions", listener.local_addr().unwrap()),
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
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    app.gcx.client_state_refresh.caps_changed();
    let legacy = app.gcx.caps_state.write().await;
    assert!(legacy.caps.is_none());

    let (hits, server) = crate::chat::generation_retry_tests::serve_statuses(
        listener,
        vec![(200, None, concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first reply\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ))],
    ).await;
    let _server = tokio_util::task::AbortOnDropHandle::new(server);
    let create_request = |request_id: &str| json!({
        "client_request_id": request_id,
        "title": "First Send with committed settings",
        "seed": {"model": model_id, "mode": "ask", "include_project_info": false,
                 "auto_enrichment_enabled": false},
    });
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
