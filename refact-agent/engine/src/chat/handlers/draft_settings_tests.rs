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
