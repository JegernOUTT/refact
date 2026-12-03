use super::*;
use serde_json::{Value, json};
use uuid::Uuid;

async fn command(app: &AppState, chat_id: &str, payload: Value) -> (StatusCode, Value) {
    let response = handle_v1_chat_command(State(app.clone()), Path(chat_id.into()), payload.to_string().into()).await.unwrap();
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn fixture() -> (tempfile::TempDir, AppState) {
    let workspace = tempfile::tempdir().unwrap();
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    *app.workspace.documents_state.workspace_folders.lock().unwrap() = vec![workspace.path().to_owned()];
    (workspace, app)
}

async fn install_caps(app: &AppState, configured: &str, max_tokens: usize, temperature: f32, top_p: f32) {
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.defaults.chat_default_model = configured.into();
    caps.defaults.chat_model_2 = "test/second".into();
    caps.user_defaults.chat.max_new_tokens = Some(max_tokens);
    caps.user_defaults.chat.temperature = Some(temperature);
    caps.user_defaults.chat.top_p = Some(top_p);
    caps.user_defaults.chat_model_2.max_new_tokens = Some(3072);
    caps.user_defaults.chat_model_2.temperature = Some(0.5);
    {
        use crate::providers::{custom::CustomProvider, instance::ProviderInstance};
        let mut providers = app.model.providers.write().await;
        if providers.get("test").is_none() {
            providers.add(Box::new(ProviderInstance::from_inner(
                "test",
                Box::new(CustomProvider { enabled: true, enabled_models: vec!["first".into(), "second".into()], ..Default::default() }),
            )));
        }
    }
    for name in ["test/first", "test/second"] {
        caps.chat_models.insert(name.into(), Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: name.into(), name: name.into(), enabled: true, n_ctx: 32_768,
                endpoint: "http://127.0.0.1:1/v1/chat/completions".into(),
                wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                tokenizer: "fake".into(), ..Default::default()
            },
            max_output_tokens: Some(8192), ..Default::default()
        }));
    }
    crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()).await;
}

async fn preview(app: &AppState, chat_id: &str, delta: Value) -> (StatusCode, Value) {
    let mut request = json!({"type":"resolve_draft_settings", "client_request_id":"preview"});
    request.as_object_mut().unwrap().extend(delta.as_object().unwrap().clone());
    command(app, chat_id, request).await
}

#[tokio::test]
async fn draft_preview_uses_committed_caps_with_legacy_and_provider_writers_held() {
    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let legacy = app.gcx.caps_state.write().await;
    let registry = app.gcx.providers.write().await;
    let (status, body) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        preview(&app, &Uuid::new_v4().to_string(), json!({"model":"test/first"})),
    ).await.expect("draft settings must not wait for model refresh");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settings"]["model"], "test/first");
    assert_eq!(body["settings"]["max_tokens"], 2048);
    assert!(body["draft_settings_token"].is_string());
    drop(registry);
    drop(legacy);
}

#[tokio::test]
async fn preview_does_not_open_and_first_send_uses_confirmed_defaults() {
    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, resolved) = preview(&app, &id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert!(!app.chat.sessions.read().await.contains_key(&id));
    assert!(crate::chat::trajectories::find_trajectory_or_buddy_path(app.gcx.clone(), &id).await.is_none());
    assert_eq!(resolved["settings"]["model"], "test/first");
    assert_eq!(resolved["settings"]["max_tokens"], 2048);
    assert_eq!(resolved["settings"]["temperature"], 0.25);
    assert_eq!(resolved["settings"]["top_p"], 0.75);
    let (_, alternate) = preview(&app, &id, json!({"draft_settings_token":resolved["draft_settings_token"], "patch":{"max_tokens":1024}})).await;
    let store = &app.gcx.draft_settings;
    let token = resolved["draft_settings_token"].as_str().unwrap();
    let alternate = alternate["draft_settings_token"].as_str().unwrap();
    assert!(store.get(&id, alternate).is_ok());

    install_caps(&app, "test/second", 4096, 0.9, 0.1).await;
    let send = json!({"type":"user_message", "client_request_id":"send", "content":"hello", "draft_settings_token":resolved["draft_settings_token"]});
    let refresh_lock = app.gcx.caps_state.read().await.reading_lock.clone();
    let refresh = refresh_lock.lock().await;
    let (status, ack) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        command(&app, &id, send.clone()),
    )
    .await
    .expect("draft admission must not wait for a capability refresh");
    drop(refresh);
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    assert!(store.get(&id, token).is_err());
    assert!(store.get(&id, alternate).is_err());
    let session = app.chat.sessions.read().await[&id].clone();
    let thread = session.lock().await.thread.clone();
    assert_eq!(thread.model, "test/first");
    let caps = app.gcx.caps_state.read().await.caps.clone().unwrap();
    let actual = crate::chat::prepare::sampling_parameters_for_thread(&caps.user_defaults, &caps.defaults, &thread, &thread.model);
    assert_eq!(actual.max_new_tokens, 2048);
    assert_eq!(actual.temperature, Some(0.25));
    assert_eq!(actual.top_p, Some(0.75));
    let (status, duplicate) = command(&app, &id, send).await;
    assert_eq!(status, StatusCode::OK, "{duplicate}");
    assert_eq!(duplicate["status"], "duplicate");
}

#[tokio::test]
async fn x1_draft_send_survives_unrelated_model_republication() {
    x1_send_draft_after_republication(false).await;
}

#[tokio::test]
async fn x1_draft_send_survives_selected_provider_metadata_republication() {
    x1_send_draft_after_republication(true).await;
}

async fn x1_send_draft_after_republication(selected_provider_changed: bool) {
    use crate::chat::generation_retry_tests::serve_statuses;
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};

    let (_workspace, app) = fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
    configure_local_test_models(&app.gcx, endpoint).await;
    publish_startup_local_chat_caps(&app.gcx).await;
    let id = Uuid::new_v4().to_string();
    let (status, resolved) = preview(&app, &id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    let original = app.gcx.published_chat_caps.load_full().unwrap();
    let mut caps = (*original.caps).clone();
    if selected_provider_changed {
        Arc::make_mut(caps.chat_models.get_mut("test/first").unwrap()).selected_provider =
            Some("new-label".into());
    } else {
        Arc::make_mut(caps.chat_models.get_mut("test/second").unwrap()).base.n_ctx += 1;
    }
    crate::global_context::tests::install_stamped_caps(
        &app.gcx,
        Arc::new(caps),
        std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
    )
    .await;
    let (hits, provider) = serve_statuses(listener, vec![(200, None, "data: [DONE]\n\n")]).await;
    let mut provider = tokio_util::task::AbortOnDropHandle::new(provider);
    let (status, ack) = command(&app, &id, json!({
        "type":"user_message", "client_request_id":"send", "content":"hello",
        "draft_settings_token":resolved["draft_settings_token"], "suppress_auto_enrichment":true,
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    tokio::time::timeout(std::time::Duration::from_secs(10), &mut provider)
        .await
        .expect("draft send must reach the pinned provider")
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn x1_draft_uses_current_root_and_refuses_removed_root_receipts() {
    use crate::chat::generation_retry_tests::serve_statuses;
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};
    use refact_core::provider_types::{ModelTypeDefaults, ProjectModelDefaults};

    let (_workspace, app) = fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
    configure_local_test_models(&app.gcx, endpoint).await;
    publish_startup_local_chat_caps(&app.gcx).await;
    let old_id = Uuid::new_v4().to_string();
    let (status, old) = preview(&app, &old_id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{old}");
    let second = tempfile::tempdir().unwrap();
    let modes = second.path().join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    std::fs::write(modes.join("second-mode.yaml"), "schema_version: 1\nid: second-mode\n")
        .unwrap();
    ProjectModelDefaults {
        chat: Some(ModelTypeDefaults { model: Some("test/second".into()), ..Default::default() }),
        ..Default::default()
    }
    .save(second.path())
    .await
    .unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![second.path().to_owned()];
    app.gcx.client_state_refresh.workspace_changed(&app.gcx);
    let new_id = Uuid::new_v4().to_string();
    let (status, new) = preview(&app, &new_id, json!({"mode":"second-mode"})).await;
    assert_eq!(status, StatusCode::OK, "{new}");
    assert_eq!(new["settings"]["model"], "test/second");
    let send = |receipt: Value| json!({
        "type":"user_message", "client_request_id":"send", "content":"hello",
        "draft_settings_token":receipt["draft_settings_token"], "suppress_auto_enrichment":true,
    });
    let (status, refused) = command(&app, &old_id, send(old)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "draft_settings_stale");
    assert!(app.chat.sessions.committed_session(&old_id).is_none());
    let (hits, provider) = serve_statuses(listener, vec![(200, None, "data: [DONE]\n\n")]).await;
    let mut provider = tokio_util::task::AbortOnDropHandle::new(provider);
    let (status, accepted) = command(&app, &new_id, send(new)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    tokio::time::timeout(std::time::Duration::from_secs(10), &mut provider)
        .await
        .expect("draft under the current root must reach the provider")
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn x1_set_params_uses_current_root_baseline_without_caps_republication() {
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};
    use refact_core::provider_types::{ModelTypeDefaults, ProjectModelDefaults};

    let (first, app) = fixture().await;
    let second = tempfile::tempdir().unwrap();
    configure_local_test_models(&app.gcx, "http://127.0.0.1:1/v1/chat/completions".into()).await;
    for (root, temperature) in [(first.path(), 0.2), (second.path(), 0.7)] {
        ProjectModelDefaults {
            chat: Some(ModelTypeDefaults {
                model: Some("test/second".into()),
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
    let published = app.gcx.published_chat_caps.load_full().unwrap();
    assert_eq!(published.caps.user_defaults.chat.temperature, Some(0.2));
    let id = Uuid::new_v4().to_string();
    let (status, opened) = command(
        &app,
        &id,
        json!({"type":"open_chat", "client_request_id":"open", "seed":{"model":"test/first"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    assert_eq!(app.chat.sessions.read().await[&id].lock().await.thread.model, "test/first");
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![second.path().to_owned()];
    app.gcx.client_state_refresh.workspace_changed(&app.gcx);
    let (status, changed) = command(&app, &id, json!({
        "type":"set_params_versioned", "client_request_id":"switch",
        "mutation":{"expected_revision":opened["settings_revision"],
                    "mutation_id":Uuid::new_v4(), "patch":{"model":"test/second"}},
    })).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let session = app.chat.sessions.read().await[&id].clone();
    let thread = &session.lock().await.thread;
    assert_eq!(thread.model, "test/second");
    assert_eq!(thread.generation_baseline.as_ref().unwrap().temperature, Some(0.7));
    assert!(Arc::ptr_eq(&published, &app.gcx.published_chat_caps.load_full().unwrap()));
}

async fn x1b_scope_fixture() -> (tempfile::TempDir, tempfile::TempDir, AppState) {
    let (first, app) = fixture().await;
    let second = tempfile::tempdir().unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() =
        vec![first.path().to_owned(), second.path().to_owned()];
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    (first, second, app)
}

fn x1b_publish_replacement_root_hook(
    app: &AppState,
    second: &std::path::Path,
    boundary: &'static str,
    caps_only: bool,
) -> Box<dyn Fn(&'static str) -> futures::future::BoxFuture<'static, ()> + Send + Sync> {
    use crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test;

    let gcx = app.gcx.clone();
    let second = second.to_owned();
    Box::new(move |phase| {
        let (gcx, second) = (gcx.clone(), second.clone());
        Box::pin(async move {
            if phase != boundary {
                return;
            }
            let expected = dunce::canonicalize(&second).unwrap();
            // A pending trajectory writer can recreate the first directory if we delete it.
            let original = std::mem::replace(
                &mut *gcx.documents_state.workspace_folders.lock().unwrap(),
                vec![second],
            );
            if caps_only {
                let caps = gcx.published_chat_caps.load_full().unwrap().caps.clone();
                crate::global_context::tests::install_stamped_caps(&gcx, caps, 0).await;
                let published = gcx.published_chat_caps.load_full().unwrap();
                assert_eq!(published.effective_project_root(), Some(expected.as_path()));
            } else {
                publish_current_modes_for_test(&gcx).await;
                gcx.client_state_refresh.fresh_chat_modes_for_root(Some(&expected))
                    .expect("replacement modes must be committed")
                    .expect("replacement modes must load successfully");
            }
            // The final check must reject the publication, not the raw folder list.
            *gcx.documents_state.workspace_folders.lock().unwrap() = original;
        })
    })
}

#[tokio::test]
async fn x1b_draft_admission_observes_published_replacement() {
    x1b_draft_boundary("admit", false).await;
}

#[tokio::test]
async fn x1b_draft_insertion_observes_published_replacement() {
    x1b_draft_boundary("insert", false).await;
}

#[tokio::test]
async fn x1b_draft_issuance_observes_published_replacement() {
    x1b_draft_boundary("issue", false).await;
}

#[tokio::test]
async fn x1c_draft_admission_observes_caps_only_replacement() {
    x1b_draft_boundary("admit", true).await;
}

#[tokio::test]
async fn x1c_draft_insertion_observes_caps_only_replacement() {
    x1b_draft_boundary("insert", true).await;
}

#[tokio::test]
async fn x1c_draft_issuance_observes_caps_only_replacement() {
    x1b_draft_boundary("issue", true).await;
}

async fn x1b_draft_boundary(boundary: &'static str, caps_only: bool) {
    use crate::http::routers::v1::client_state::refresh::BEFORE_SCOPE_COMMIT;

    let (_first, second, app) = x1b_scope_fixture().await;
    let id = Uuid::new_v4().to_string();
    let hook = x1b_publish_replacement_root_hook(&app, second.path(), boundary, caps_only);
    let (status, body) = if boundary == "issue" {
        BEFORE_SCOPE_COMMIT.scope(hook, preview(&app, &id, json!({"mode":"ask"}))).await
    } else {
        let (status, receipt) = preview(&app, &id, json!({"mode":"ask"})).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let (sessions, chat_id) = (app.chat.sessions.clone(), id.clone());
        let hook = Box::new(move |phase: &'static str| -> futures::future::BoxFuture<'static, ()> {
            let (sessions, chat_id) = (sessions.clone(), chat_id.clone());
            let publish = hook(phase);
            Box::pin(async move {
                if phase == "admit" && boundary == "admit" {
                    let session = sessions.committed_session(&chat_id).unwrap();
                    // No processor can drain an erroneous enqueue before the assertions.
                    session.lock().await.queue_processor_running.store(true, Ordering::SeqCst);
                }
                publish.await;
            })
        });
        BEFORE_SCOPE_COMMIT.scope(hook, command(&app, &id, json!({
            "type":"user_message", "client_request_id":"send", "content":"hello",
            "draft_settings_token":receipt["draft_settings_token"],
        }))).await
    };
    assert_eq!(status, StatusCode::CONFLICT, "{boundary}: {body}");
    assert_eq!(body["code"], "draft_settings_stale");
    if boundary != "admit" {
        assert!(app.chat.sessions.committed_session(&id).is_none());
    } else {
        let session = app.chat.sessions.committed_session(&id).unwrap();
        let session = session.lock().await;
        assert!(session.messages.is_empty());
        assert!(session.command_queue.is_empty());
        assert!(!session.has_queued_settings_pin("send"));
        assert!(session.settings.lock().unwrap().sends.receipt("send").is_none());
    }
}

#[tokio::test]
async fn x1c_issuance_uses_publication_at_final_probe() {
    use crate::http::routers::v1::client_state::refresh::{
        BEFORE_SCOPE_COMMIT, publish_current_modes_for_test,
    };

    let (first, _second, app) = x1b_scope_fixture().await;
    let gcx = app.gcx.clone();
    let first = first.path().to_owned();
    let hook = Box::new(move |phase| {
        let (gcx, first) = (gcx.clone(), first.clone());
        let future: futures::future::BoxFuture<'static, ()> = Box::pin(async move {
            if phase == "issue-defaults" {
                std::fs::remove_dir_all(&first).unwrap();
                publish_current_modes_for_test(&gcx).await;
                std::fs::create_dir(&first).unwrap();
            }
        });
        future
    });
    let id = Uuid::new_v4().to_string();
    let (status, body) = BEFORE_SCOPE_COMMIT
        .scope(hook, preview(&app, &id, json!({"mode":"ask"})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn x1c_draft_refuses_modes_error_from_a_replacement_root() {
    use crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test;

    let (first, second, app) = x1b_scope_fixture().await;
    let send_id = Uuid::new_v4().to_string();
    let resolve_id = Uuid::new_v4().to_string();
    let (status, send) = preview(&app, &send_id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{send}");
    let (status, resolve) = preview(&app, &resolve_id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{resolve}");
    std::fs::remove_dir_all(first.path()).unwrap();
    let modes = second.path().join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    for index in 0..1025 {
        std::fs::write(modes.join(format!("{index}.yaml")), "{}\n").unwrap();
    }
    publish_current_modes_for_test(&app.gcx).await;
    let (status, opened) = command(&app, &send_id, json!({
        "type":"user_message", "client_request_id":"send", "content":"hello",
        "draft_settings_token":send["draft_settings_token"],
    })).await;
    let (resolved_status, resolved) = preview(&app, &resolve_id, json!({
        "mode":"ask", "draft_settings_token":resolve["draft_settings_token"],
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{opened}");
    assert_eq!(resolved_status, StatusCode::CONFLICT, "{resolved}");
    assert_eq!((opened["code"].as_str(), resolved["code"].as_str()),
               (Some("draft_settings_stale"), Some("draft_settings_stale")));
}

#[tokio::test]
async fn x1c_same_root_caps_publication_keeps_admission_valid() {
    use crate::http::routers::v1::client_state::refresh::BEFORE_SCOPE_COMMIT;

    let (_first, _second, app) = x1b_scope_fixture().await;
    let id = Uuid::new_v4().to_string();
    let (status, receipt) = preview(&app, &id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let gcx = app.gcx.clone();
    let (status, body) = BEFORE_SCOPE_COMMIT.scope(
        Box::new(move |phase| {
            let gcx = gcx.clone();
            Box::pin(async move {
                if phase == "admit" {
                    let caps = gcx.published_chat_caps.load_full().unwrap().caps.clone();
                    crate::global_context::tests::install_stamped_caps(&gcx, caps, 0).await;
                }
            })
        }),
        command(&app, &id, json!({
            "type":"user_message", "client_request_id":"send", "content":"hello",
            "draft_settings_token":receipt["draft_settings_token"],
        })),
    ).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn x1b_set_params_refuses_published_effective_root_replacement() {
    x1b_set_params_scope(false, false).await;
}

#[tokio::test]
async fn x1b_set_params_accepts_raw_only_root_change() {
    x1b_set_params_scope(true, false).await;
}

#[tokio::test]
async fn x1c_set_params_refuses_caps_only_replacement() {
    x1b_set_params_scope(false, true).await;
}

async fn x1b_set_params_scope(raw_only: bool, caps_only: bool) {
    use crate::http::routers::v1::client_state::refresh::{
        BEFORE_SCOPE_COMMIT, publish_current_modes_for_test,
    };

    let (first, second, app) = x1b_scope_fixture().await;
    if raw_only {
        std::fs::remove_dir_all(first.path()).unwrap();
        publish_current_modes_for_test(&app.gcx).await;
    }
    let id = Uuid::new_v4().to_string();
    let (status, opened) = command(&app, &id, json!({
        "type":"open_chat", "client_request_id":"open", "seed":{"model":"test/first"},
    })).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let hook = if raw_only {
        let gcx = app.gcx.clone();
        let second = second.path().to_owned();
        let hook: Box<dyn Fn(&'static str) -> futures::future::BoxFuture<'static, ()> + Send + Sync> =
            Box::new(move |phase| {
                let (gcx, second) = (gcx.clone(), second.clone());
                Box::pin(async move {
                    if phase == "set-params" {
                        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![second];
                        publish_current_modes_for_test(&gcx).await;
                    }
                })
            });
        hook
    } else {
        x1b_publish_replacement_root_hook(&app, second.path(), "set-params", caps_only)
    };
    let (status, body) = BEFORE_SCOPE_COMMIT.scope(hook, command(&app, &id, json!({
        "type":"set_params_versioned", "client_request_id":"switch",
        "mutation":{"expected_revision":opened["settings_revision"],
                    "mutation_id":Uuid::new_v4(), "patch":{"model":"test/second"}},
    }))).await;
    let session = app.chat.sessions.committed_session(&id).unwrap();
    let session = session.lock().await;
    if raw_only {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(session.thread.model, "test/second");
    } else {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["reason"], "model_configuration_changed");
        assert_eq!(session.thread.model, "test/first");
    }
}

#[tokio::test]
async fn x1d_set_params_accepts_same_root_modes_during_folder_aba() {
    use crate::http::routers::v1::client_state::refresh::{
        BEFORE_SCOPE_COMMIT, publish_current_modes_for_test,
    };

    let (first, _second, app) = x1b_scope_fixture().await;
    let third = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4().to_string();
    let opened = x1d_open_for_model_switch(&app, &id).await;
    let gcx = app.gcx.clone();
    let changed = vec![first.path().to_owned(), third.path().to_owned()];
    let (status, body) = BEFORE_SCOPE_COMMIT.scope(
        Box::new(move |phase| {
            let (gcx, changed) = (gcx.clone(), changed.clone());
            Box::pin(async move {
                assert_eq!(phase, "set-params");
                let probed = std::mem::replace(
                    &mut *gcx.documents_state.workspace_folders.lock().unwrap(), changed,
                );
                publish_current_modes_for_test(&gcx).await;
                *gcx.documents_state.workspace_folders.lock().unwrap() = probed;
            })
        }),
        command(&app, &id, x1d_model_switch(&opened["settings_revision"], "test/second")),
    ).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "applied");
    let session = app.chat.sessions.committed_session(&id).unwrap();
    assert_eq!(session.lock().await.thread.model, "test/second");
}

async fn x1d_open_for_model_switch(app: &AppState, id: &str) -> Value {
    let (status, opened) = command(app, id, json!({
        "type":"open_chat", "client_request_id":"open", "seed":{"model":"test/first"},
    })).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    opened
}

fn x1d_model_switch(revision: &Value, model: &str) -> Value {
    json!({
        "type":"set_params_versioned", "client_request_id":Uuid::new_v4(),
        "mutation":{"expected_revision":revision, "mutation_id":Uuid::new_v4(),
                    "patch":{"model":model}},
    })
}

fn x1d_unsanitized_history() -> Vec<ChatMessage> {
    vec![
        ChatMessage::new("user".into(), "question".into()),
        ChatMessage {
            reasoning_content: Some("old model reasoning".into()),
            ..ChatMessage::new("assistant".into(), "answer".into())
        },
    ]
}

#[tokio::test]
async fn x1d_history_applied_model_switch_sanitizes_history() {
    let (_first, _second, app) = x1b_scope_fixture().await;
    let id = Uuid::new_v4().to_string();
    let opened = x1d_open_for_model_switch(&app, &id).await;
    let session = app.chat.sessions.committed_session(&id).unwrap();
    let mut expected = x1d_unsanitized_history();
    session.lock().await.messages = expected.clone();
    expected[1].reasoning_content = None;

    let (status, body) = command(&app, &id, x1d_model_switch(&opened["settings_revision"], "test/second")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "applied");
    let session = session.lock().await;
    assert_eq!(session.thread.model, "test/second");
    assert_eq!(json!(session.messages), json!(expected), "applied switch must install sanitized history");
}

#[tokio::test]
async fn x1d_history_replayed_model_switch_preserves_history() {
    let (_first, _second, app) = x1b_scope_fixture().await;
    let id = Uuid::new_v4().to_string();
    let opened = x1d_open_for_model_switch(&app, &id).await;
    let switch = x1d_model_switch(&opened["settings_revision"], "test/second");
    let (status, switched) = command(&app, &id, switch.clone()).await;
    assert_eq!(status, StatusCode::OK, "{switched}");
    assert_eq!(switched["status"], "applied");
    let (status, switched_back) = command(&app, &id, x1d_model_switch(
        &switched["settings"]["current_revision"], "test/first",
    )).await;
    assert_eq!(status, StatusCode::OK, "{switched_back}");
    assert_eq!(switched_back["status"], "applied");
    let session = app.chat.sessions.committed_session(&id).unwrap();
    let history = x1d_unsanitized_history();
    // Replaying now stages a switch again; a no-op replay would not stage sanitized messages.
    session.lock().await.messages = history.clone();

    let (status, body) = command(&app, &id, switch).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "replayed");
    let session = session.lock().await;
    assert_eq!(session.thread.model, "test/first");
    assert_eq!(json!(session.messages), json!(history), "replayed switch must not install staged history");
}

#[tokio::test]
async fn x1d_history_refused_model_switch_preserves_history() {
    use crate::http::routers::v1::client_state::refresh::BEFORE_SCOPE_COMMIT;

    let (_first, second, app) = x1b_scope_fixture().await;
    let id = Uuid::new_v4().to_string();
    let opened = x1d_open_for_model_switch(&app, &id).await;
    let session = app.chat.sessions.committed_session(&id).unwrap();
    let history = x1d_unsanitized_history();
    session.lock().await.messages = history.clone();

    let (status, body) = BEFORE_SCOPE_COMMIT.scope(
        x1b_publish_replacement_root_hook(&app, second.path(), "set-params", false),
        command(&app, &id, x1d_model_switch(&opened["settings_revision"], "test/second")),
    ).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "model_configuration_changed");
    let session = session.lock().await;
    assert_eq!(session.thread.model, "test/first");
    assert_eq!(json!(session.messages), json!(history), "refused switch must not install staged history");
}

#[tokio::test]
async fn x1_r4_draft_session_binds_the_validated_root_after_aba() {
    use crate::chat::session_runtime::DRAFT_OPEN_SCOPE_HOOK;

    let (primary, app) = fixture().await;
    let secondary = tempfile::tempdir().unwrap();
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, body) = preview(&app, &id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let roots = app.gcx.documents_state.workspace_folders.clone();
    let first = primary.path().to_owned();
    let second = secondary.path().to_owned();
    let (status, accepted) = DRAFT_OPEN_SCOPE_HOOK.scope(
        Box::new(move |before_activation| {
            *roots.lock().unwrap() = vec![if before_activation { first.clone() } else { second.clone() }];
        }),
        command(&app, &id, json!({
            "type":"user_message","client_request_id":"send","content":"hello",
            "draft_settings_token":body["draft_settings_token"],
        })),
    ).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let session = app.chat.sessions.committed_session(&id).unwrap();
    let expected = dunce::canonicalize(primary.path()).unwrap();
    assert_eq!(session.lock().await.work_project_root.as_ref(), Some(&expected));
}

#[tokio::test]
async fn x1_r4_draft_accepts_raw_folder_change_with_same_effective_root() {
    let (_workspace, app) = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let effective = directory.path().to_owned();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() =
        vec![effective.join("missing"), effective.clone()];
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, body) = preview(&app, &id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![effective];
    let (status, accepted) = command(&app, &id, json!({
        "type":"user_message","client_request_id":"send","content":"hello",
        "draft_settings_token":body["draft_settings_token"],
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
}

#[tokio::test]
async fn x1_r4_draft_insertion_probes_before_trajectory_mutation_scope() {
    use crate::chat::session_runtime::DRAFT_INSERT_PROBE_LOCK_HELD;
    use std::cell::Cell;

    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, body) = preview(&app, &id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    DRAFT_INSERT_PROBE_LOCK_HELD.scope(Cell::new(None), async {
        let (status, accepted) = command(&app, &id, json!({
            "type":"user_message","client_request_id":"send","content":"hello",
            "draft_settings_token":body["draft_settings_token"],
        })).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        assert_eq!(DRAFT_INSERT_PROBE_LOCK_HELD.with(Cell::get), Some(false));
    }).await;
}

#[tokio::test]
async fn x1_r3_draft_reports_unreadable_modes_on_return_to_its_root() {
    use crate::http::routers::v1::client_state::refresh::{MODE_LOAD_COUNT, publish_current_modes_for_test};
    use std::cell::Cell;

    let (primary, app) = fixture().await;
    let secondary = tempfile::tempdir().unwrap();
    let set_root = |root: &std::path::Path| {
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_owned()];
    };
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, body) = preview(&app, &id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    set_root(secondary.path());
    publish_current_modes_for_test(&app.gcx).await;
    set_root(primary.path());
    let dir = primary.path().join(".refact/modes");
    std::fs::create_dir_all(&dir).unwrap();
    for index in 0..1025 {
        std::fs::write(dir.join(format!("{index}.yaml")), "{}\n").unwrap();
    }
    let (status, response, reads) = MODE_LOAD_COUNT.scope(Cell::new(0), async {
        let (status, response) = command(&app, &id, json!({
            "type":"user_message", "client_request_id":"send", "content":"hello",
            "draft_settings_token":body["draft_settings_token"],
        })).await;
        (status, response, MODE_LOAD_COUNT.with(Cell::get))
    }).await;
    assert_eq!(reads, 1);
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(response["code"], "chat_modes_unreadable");
}

#[tokio::test]
async fn x1_r3_alternate_root_drafts_share_one_caps_projection() {
    let (_primary, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let other = tempfile::tempdir().unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![other.path().to_owned()];
    let mut receipts = Vec::new();
    for _ in 0..8 {
        let id = Uuid::new_v4().to_string();
        let (status, body) = preview(&app, &id, json!({"mode":"ask"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        receipts.push(app.gcx.draft_settings.get(&id, body["draft_settings_token"].as_str().unwrap()).unwrap());
    }
    assert!(receipts.iter().all(|receipt| Arc::ptr_eq(&receipts[0].caps, &receipt.caps)));
}

#[tokio::test]
async fn x1_r3_receipt_refuses_effective_root_replacement() {
    let (primary, app) = fixture().await;
    let primary = primary.keep();
    let secondary = tempfile::tempdir().unwrap();
    let workspace = || vec![primary.clone(), secondary.path().to_owned()];
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = workspace();
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, body) = preview(&app, &id, json!({"mode":"ask"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    std::fs::remove_dir_all(&primary).unwrap();
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, response) = command(&app, &id, json!({
        "type":"user_message", "client_request_id":"send", "content":"hello",
        "draft_settings_token":body["draft_settings_token"],
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(response["code"], "draft_settings_stale");
    assert!(app.chat.sessions.committed_session(&id).is_none());
}

#[tokio::test]
async fn x1_r2_set_params_accepts_equivalent_publications() {
    x1_r2_set_params_during_publication(false, StatusCode::OK).await;
}

#[tokio::test]
async fn x1_r2_set_params_refuses_selected_model_change() {
    x1_r2_set_params_during_publication(true, StatusCode::CONFLICT).await;
}

async fn x1_r2_set_params_during_publication(change: bool, expected: StatusCode) {
    use crate::global_context::tests::republish_test_caps;

    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, opened) = command(&app, &id, json!({
        "type":"open_chat", "client_request_id":"open", "seed":{"model":"test/first"},
    })).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    thread_local! { static ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
    ATTEMPTS.set(0);
    let hook: fn(&crate::global_context::GlobalContext) = if change {
        |gcx| {
            ATTEMPTS.set(ATTEMPTS.get() + 1);
            republish_test_caps(gcx, true);
        }
    } else {
        |gcx| republish_test_caps(gcx, false)
    };
    let (status, body) = AFTER_VERSIONED_SETTINGS_STAGE.scope(hook, command(&app, &id, json!({
        "type":"set_params_versioned", "client_request_id":"switch",
        "mutation":{"expected_revision":opened["settings_revision"],
                    "mutation_id":Uuid::new_v4(), "patch":{"model":"test/second"}},
    }))).await;
    assert_eq!(status, expected, "{body}");
    let session = app.chat.sessions.committed_session(&id).unwrap();
    assert_eq!(session.lock().await.thread.model, if change { "test/first" } else { "test/second" });
    if change {
        assert_eq!(ATTEMPTS.get(), 1);
        assert_eq!(body["reason"], "model_configuration_changed");
    }
}

#[tokio::test]
async fn x1_r2_draft_sends_on_return_to_its_root() {
    use crate::chat::generation_retry_tests::serve_statuses;
    use crate::global_context::{publish_startup_local_chat_caps, tests::configure_local_test_models};
    use crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test;

    let (first, app) = fixture().await;
    let second = tempfile::tempdir().unwrap();
    for (root, name) in [(first.path(), "root-a"), (second.path(), "root-b")] {
        let modes = root.join(".refact/modes");
        std::fs::create_dir_all(&modes).unwrap();
        std::fs::write(modes.join(format!("{name}.yaml")), format!("schema_version: 1\nid: {name}\n"))
            .unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
    configure_local_test_models(&app.gcx, endpoint).await;
    publish_startup_local_chat_caps(&app.gcx).await;
    let root_a_chat = Uuid::new_v4().to_string();
    let root_b_chat = Uuid::new_v4().to_string();
    let switch_root = |root: &std::path::Path| {
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_owned()];
        app.gcx.client_state_refresh.workspace_changed(&app.gcx);
    };
    let (status, draft_a) = preview(&app, &root_a_chat, json!({"mode":"root-a"})).await;
    assert_eq!(status, StatusCode::OK, "{draft_a}");
    switch_root(second.path());
    publish_current_modes_for_test(&app.gcx).await;
    let (status, draft_b) = preview(&app, &root_b_chat, json!({"mode":"root-b"})).await;
    assert_eq!(status, StatusCode::OK, "{draft_b}");
    switch_root(first.path());
    let send = |receipt: Value| json!({
        "type":"user_message", "client_request_id":"send", "content":"hello",
        "draft_settings_token":receipt["draft_settings_token"], "suppress_auto_enrichment":true,
    });
    let (status, refused) = command(&app, &root_b_chat, send(draft_b)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "draft_settings_stale");
    let (hits, provider) = serve_statuses(listener, vec![(200, None, "data: [DONE]\n\n")]).await;
    let mut provider = tokio_util::task::AbortOnDropHandle::new(provider);
    let (status, body) = command(&app, &root_a_chat, send(draft_a)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    tokio::time::timeout(std::time::Duration::from_secs(10), &mut provider)
        .await.expect("draft under A must reach the provider").unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let session = app.chat.sessions.committed_session(&root_a_chat).unwrap();
    assert_eq!(session.lock().await.thread.mode, "root-a");
}

#[tokio::test]
async fn x1_set_params_accepts_unchanged_caps_despite_generation_churn() {
    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, opened) = command(
        &app,
        &id,
        json!({"type":"open_chat", "client_request_id":"open"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let (status, switched) = AFTER_VERSIONED_SETTINGS_STAGE.scope(
        |gcx| gcx.client_state_refresh.caps_changed(),
        command(&app, &id, json!({
            "type":"set_params_versioned", "client_request_id":"switch",
            "mutation":{"expected_revision":opened["settings_revision"],
                        "mutation_id":Uuid::new_v4(), "patch":{"model":"test/second"}},
        })),
    ).await;
    assert_eq!(status, StatusCode::OK, "{switched}");
    let session = app.chat.sessions.read().await[&id].clone();
    assert_eq!(session.lock().await.thread.model, "test/second");
}

#[tokio::test]
async fn retired_receipt_arc_cannot_recreate_removed_session() {
    use crate::chat::draft_settings::DraftAdmission;
    use crate::chat::session_runtime::{SessionOpenError, open_draft_send_session};

    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, resolved) = preview(&app, &id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    let token = resolved["draft_settings_token"].as_str().unwrap();
    let receipt = app.gcx.draft_settings.get(&id, token).unwrap();

    let (status, opened) = command(&app, &id, json!({"type":"open_chat", "client_request_id":"open"})).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let removed = app.chat.sessions.write().await.remove(&id).unwrap();
    removed.lock().await.close_event_channel();
    assert!(crate::chat::trajectories::find_trajectory_or_buddy_path(app.gcx.clone(), &id).await.is_none());

    let stale = open_draft_send_session(app.clone(), &id, DraftAdmission {
        receipt, digest: [0; 32], request_id: "replay".into(),
    }).await;
    assert!(matches!(stale, Err(SessionOpenError::DraftStale)));
    assert!(!app.chat.sessions.read().await.contains_key(&id));
}

#[tokio::test]
async fn recorded_first_send_keeps_enrichment_intent_after_ui_flip() {
    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, resolved) = preview(&app, &id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    let receipt = app.gcx.draft_settings.get(&id, resolved["draft_settings_token"].as_str().unwrap()).unwrap();
    let mut session = ChatSession::new(id);
    session.thread = receipt.thread.clone();
    let revision = session.settings_revision();
    let mut pin = instant_settings::SendPin::admit(&session, "first", [0; 32]);
    pin.settings.draft_receipt = Some(receipt);
    session.append_admitted_input(refact_core::chat_types::ChatMessage::new("user".into(), "hello".into()));

    let request: refact_chat_api::SettingsMutationRequest = serde_json::from_value(json!({
        "expected_revision":revision, "mutation_id":Uuid::new_v4(), "patch":{"auto_enrichment_enabled":false}
    })).unwrap();
    let mutation = instant_settings::normalize_mutation(&request).unwrap();
    let staged = instant_settings::StagedSettings { base:revision, model:None, mode:None };
    instant_settings::apply_versioned_locked(&mut session, &mutation, &staged).unwrap();
    let caps = app.gcx.caps_state.read().await.caps.clone().unwrap();
    let mut drifted = pin.clone();
    pin.refresh_before_preparation(&session, Ok(caps.clone()));
    assert!(pin.caps_error.is_none());
    session.attach_send_dispatch(pin);
    assert_eq!(session.thread.auto_enrichment_enabled, Some(false));
    assert_eq!(session.turn_auto_enrichment_enabled(), Some(true));

    session.thread.temperature = Some(0.91);
    drifted.refresh_before_preparation(&session, Ok(caps));
    assert!(drifted.caps_error.is_some());
}

#[tokio::test]
async fn unavailable_default_and_cross_chat_token_do_not_create_sessions() {
    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/missing", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, unavailable) = preview(&app, &id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(unavailable["code"], "draft_model_unavailable");
    // A model still present in the snapshot is rejected if its live provider was removed.
    app.model.providers.write().await.remove("test");
    let (status, removed) = preview(&app, &id, json!({"model":"test/first"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(removed["code"], "draft_model_unavailable");
    install_caps(&app, "test/missing", 2048, 0.25, 0.75).await;
    let (_, denied) = preview(&app, &id, json!({"model":"test/first", "patch":{"top_p":0.1}})).await;
    assert_eq!(denied["code"], "settings_field_not_allowed");
    let (status, resolved) = preview(&app, &id, json!({"model":"test/first"})).await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    let other = Uuid::new_v4().to_string();
    let (status, stale) = command(&app, &other, json!({"type":"user_message", "client_request_id":"send", "content":"hello", "draft_settings_token":resolved["draft_settings_token"]})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(stale["code"], "draft_settings_stale");
    let live = app.chat.sessions.read().await;
    assert!(!live.contains_key(&id));
    assert!(!live.contains_key(&other));
}

#[tokio::test]
async fn draft_model_switch_resets_generation_only_and_null_max_restores_baseline() {
    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let (status, first) = preview(&app, &id, json!({"patch":{"temperature":0.75, "max_tokens":1024,"include_project_info":false}})).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, reset) = preview(&app, &id, json!({"draft_settings_token":first["draft_settings_token"], "patch":{"max_tokens":null}})).await;
    assert_eq!(status, StatusCode::OK, "{reset}");
    assert_eq!(reset["settings"]["max_tokens"], 2048);
    assert_eq!(reset["settings"]["temperature"], 0.75);
    let (status, switched) = preview(&app, &id, json!({"draft_settings_token":reset["draft_settings_token"], "patch":{"model":"test/second"}})).await;
    assert_eq!(status, StatusCode::OK, "{switched}");
    assert_eq!(switched["settings"]["temperature"], 0.5);
    assert_eq!(switched["settings"]["max_tokens"], 3072);
    assert_eq!(switched["settings"]["include_project_info"], false);
}

#[tokio::test]
async fn legacy_trajectory_captures_baseline_only_after_versioned_model_switch() {
    let (_workspace, app) = fixture().await;
    install_caps(&app, "test/first", 2048, 0.25, 0.75).await;
    let id = Uuid::new_v4().to_string();
    let mut thread = ThreadParams { id:id.clone(), model:"test/first".into(), temperature:Some(0.75), max_tokens:Some(1024), ..Default::default() };
    crate::chat::trajectories::save_trajectory_as(app.gcx.clone(), &thread, &[]).await;
    let (status, opened) = command(&app, &id, json!({"type":"open_chat", "client_request_id":"open"})).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let session = app.chat.sessions.read().await[&id].clone();
    assert!(session.lock().await.thread.generation_baseline.is_none());
    let (status, switched) = command(&app, &id, json!({"type":"set_params_versioned", "client_request_id":"switch", "mutation":{"expected_revision":opened["settings_revision"], "mutation_id":Uuid::new_v4(), "patch":{"model":"test/second"}}})).await;
    assert_eq!(status, StatusCode::OK, "{switched}");
    thread = session.lock().await.thread.clone();
    assert!(thread.temperature.is_none());
    assert!(thread.max_tokens.is_none());
    assert_eq!(thread.generation_baseline.as_ref().unwrap().max_tokens, 3072);
    // Use a separate ID for a true disk-only round trip; the live trajectory writer remains authoritative for the original ID.
    thread.id = Uuid::new_v4().to_string();
    crate::chat::trajectories::save_trajectory_as(app.gcx.clone(), &thread, &[]).await;
    let loaded = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), &thread.id).await.unwrap();
    assert_eq!(loaded.thread.generation_baseline, thread.generation_baseline);
}
