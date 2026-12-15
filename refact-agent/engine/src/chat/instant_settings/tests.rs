use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::http::{Response, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use hyper::Body;
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

use super::*;
use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
use crate::chat::handlers::handle_v1_chat_command;
use crate::chat::trajectories::load_trajectory_for_chat;
use crate::llm::WireFormat;

const DEADLINE: Duration = Duration::from_secs(10);

#[tokio::test]
async fn legacy_set_params_rejects_every_ordinary_field_without_partial_apply() {
    let (_workspace, app) = app().await;
    let chat_id = "legacy-ordinary-refused";
    let session = insert(&app, fixture_session(chat_id)).await;
    let mut rx = session.lock().await.event_tx.subscribe();
    let before = session.lock().await.settings_revision();
    for field in crate::chat::versioned_settings::ORDINARY_FIELDS {
        let mut patch = json!({"title":"renamed", "auto_approve_editing_tools":true});
        patch[*field] = Value::Null;
        let response = set_params(&app, chat_id, &format!("legacy-{field}"), patch).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
        let body: Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(body["code"], "ordinary_settings_require_versioned_patch");
        assert_eq!(body["fields"], json!([field]));
        let ack = event(&mut rx).await;
        assert_eq!(ack["accepted"], false);
    }
    let session = session.lock().await;
    assert_eq!(session.settings_revision(), before);
    assert_eq!(session.thread.title, "Settings fixture");
    assert!(!session.thread.auto_approve_editing_tools);
    assert!(!session.trajectory_dirty);
}

async fn app() -> (tempfile::TempDir, AppState) {
    let workspace = crate::test_paths::tempdir();
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![workspace.path().to_path_buf()];
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    (workspace, app)
}

async fn insert(app: &AppState, session: ChatSession) -> Arc<Mutex<ChatSession>> {
    let chat_id = session.chat_id.clone();
    let session = Arc::new(Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id, session.clone());
    session
}

fn fixture_session(chat_id: &str) -> ChatSession {
    let mut session = ChatSession::new(chat_id.into());
    session.thread.title = "Settings fixture".into();
    session.thread.auto_compression_cap_pending = false;
    session
}

async fn command(app: &AppState, chat_id: &str, body: Value) -> Response<Body> {
    handle_v1_chat_command(
        State(app.clone()),
        Path(chat_id.into()),
        body.to_string().into(),
    )
    .await
    .unwrap()
}

async fn set_params(
    app: &AppState,
    chat_id: &str,
    request_id: &str,
    patch: Value,
) -> Response<Body> {
    command(
        app,
        chat_id,
        json!({"client_request_id": request_id, "type": "set_params", "patch": patch}),
    )
    .await
}

async fn response_json(response: Response<Body>) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap()).unwrap()
}

async fn raw_event(rx: &mut broadcast::Receiver<Arc<String>>) -> Value {
    let raw = timeout(DEADLINE, rx.recv()).await.unwrap().unwrap();
    serde_json::from_str(&raw).unwrap()
}

async fn event(rx: &mut broadcast::Receiver<Arc<String>>) -> Value {
    loop {
        let event = raw_event(rx).await;
        if event["type"] != "send_event" {
            return event;
        }
    }
}

async fn versioned_set(
    app: &AppState,
    chat_id: &str,
    request_id: &str,
    patch: Value,
) -> Response<Body> {
    let revision = app.chat.sessions.read().await[chat_id]
        .lock()
        .await
        .settings_revision();
    mutate(
        app,
        chat_id,
        request_id,
        mutation(revision, uuid::Uuid::new_v4(), patch),
    )
    .await
}

#[tokio::test]
async fn applies_and_deduplicates_with_writer_blocked_then_background_save_lands() {
    let (_workspace, app) = app().await;
    let chat_id = "instant-settings-blocked";
    let mut session = fixture_session(chat_id);
    session.add_message(ChatMessage::new("user".into(), "existing history".into()));
    let session = insert(&app, session).await;
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    let (mut rx, save_mutex, notify, before) = {
        let session = session.lock().await;
        (
            session.event_tx.subscribe(),
            session.trajectory_save_mutex.clone(),
            session.trajectory_commit_notify.clone(),
            session.trajectory_version,
        )
    };
    let writer_block = save_mutex.lock().await;
    let patch = json!({"temperature":0.5,"max_tokens":1000001});
    let base = session.lock().await.settings_revision();
    let edit = mutation(base, uuid::Uuid::new_v4(), patch.clone());
    let response = timeout(DEADLINE, mutate(&app, chat_id, "edit", edit.clone()))
        .await
        .expect("settings response must not wait for the trajectory writer");
    let response = response_json(response).await;
    assert_eq!(response["status"], "applied");
    let updated = raw_event(&mut rx).await;
    let applied = raw_event(&mut rx).await;
    let ack = raw_event(&mut rx).await;
    assert_eq!(updated["type"], "thread_updated");
    assert_eq!(updated["chat_id"], chat_id);
    assert_eq!(updated["temperature"], 0.5);
    assert_eq!(updated["max_tokens"], 1_000_000);
    assert_eq!(
        updated["settings_revision"],
        response["settings"]["result_revision"]
    );
    assert!(updated["settings_revision"].is_string());
    assert_eq!(applied["type"], "send_event");
    assert_eq!(applied["topic"], "chat.settings");
    assert_eq!(applied["event"]["kind"], "settings_applied");
    assert_eq!(
        applied["event"]["result_revision"],
        response["settings"]["result_revision"]
    );
    assert_eq!(applied["event"]["changed"], true);
    assert_eq!(ack["type"], "ack");
    assert_eq!(
        ack["seq"].as_str().unwrap().parse::<u64>().unwrap(),
        updated["seq"].as_str().unwrap().parse::<u64>().unwrap() + 2
    );
    assert_eq!(ack["client_request_id"], "edit");
    assert_eq!(ack["accepted"], true);
    assert_eq!(ack["result"], response);

    let replay = timeout(DEADLINE, mutate(&app, chat_id, "edit-retry", edit))
        .await
        .unwrap();
    let replay = response_json(replay).await;
    assert_eq!(replay["status"], "replayed");
    assert_eq!(
        replay["settings"]["result_revision"],
        response["settings"]["result_revision"]
    );
    let stale = mutate(
        &app,
        chat_id,
        "stale",
        mutation(base, uuid::Uuid::new_v4(), json!({"temperature":1.0})),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    {
        let session = session.lock().await;
        assert_eq!(session.thread.id, chat_id);
        assert_eq!(session.thread.temperature, Some(0.5));
        assert_eq!(session.thread.max_tokens, Some(1_000_000));
        assert_eq!(session.trajectory_version, before + 1);
        assert_eq!(session.trajectory_committed_version, before);
        assert!(session.trajectory_dirty);
    }

    drop(writer_block);
    timeout(DEADLINE, async {
        loop {
            let mut committed = Box::pin(notify.notified());
            committed.as_mut().enable();
            if session.lock().await.trajectory_committed_version == before + 1 {
                break;
            }
            committed.await;
        }
    })
    .await
    .expect("the edit must schedule its own background save");
    let saved = load_trajectory_for_chat(app.gcx.clone(), chat_id)
        .await
        .unwrap();
    assert_eq!(saved.thread.temperature, Some(0.5));
    assert_eq!(saved.thread.max_tokens, Some(1_000_000));
    assert_eq!(
        saved.messages[0].content.content_text_only(),
        "existing history"
    );
}

#[tokio::test]
async fn mixed_execution_policy_patch_applies_while_writer_is_held() {
    let (_workspace, app) = app().await;
    let chat_id = "instant-settings-mixed";
    let session = insert(&app, fixture_session(chat_id)).await;
    let (writer, path) = crate::chat::trajectories::hold_live_writer_for_test(&app, chat_id).await;
    let mut rx = session.lock().await.event_tx.subscribe();
    let response = timeout(
        DEADLINE,
        set_params(
            &app,
            chat_id,
            "policy",
            json!({"auto_approve_editing_tools":true}),
        ),
    )
    .await
    .unwrap();
    let updated = event(&mut rx).await;
    assert_eq!(updated["type"], "thread_updated");
    assert_eq!(event(&mut rx).await["result"], json!({"applied":true}));
    assert_eq!(
        response_json(response).await,
        json!({"status":"applied", "settings_revision":updated["settings_revision"]})
    );
    assert!(session.lock().await.thread.auto_approve_editing_tools);
    assert!(!path.exists());
    drop(writer);
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    assert!(
        load_trajectory_for_chat(app.gcx.clone(), chat_id)
            .await
            .unwrap()
            .thread
            .auto_approve_editing_tools
    );
}

fn mutation(revision: SettingsRevision, id: uuid::Uuid, patch: Value) -> Value {
    json!({"expected_revision":revision, "mutation_id":id, "patch":patch})
}

async fn mutate(app: &AppState, chat_id: &str, request: &str, mutation: Value) -> Response<Body> {
    command(
        app,
        chat_id,
        json!({
            "type":"set_params_versioned", "client_request_id":request, "mutation":mutation,
        }),
    )
    .await
}

#[tokio::test]
async fn versioned_settings_replay_does_not_republish_an_obsolete_patch() {
    let (_workspace, app) = app().await;
    let chat_id = "versioned-settings-replay";
    let session = insert(&app, fixture_session(chat_id)).await;
    let (before, mut rx, writer) = {
        let session = session.lock().await;
        let snapshot = serde_json::to_value(session.snapshot_without_messages()).unwrap();
        assert_eq!(snapshot["thread"]["model"], session.thread.model);
        (
            serde_json::from_value::<SettingsRevision>(snapshot["settings_revision"].clone())
                .unwrap(),
            session.event_tx.subscribe(),
            session.trajectory_save_mutex.clone(),
        )
    };
    let _blocked = writer.lock().await;
    let mutation_id = uuid::Uuid::new_v4();
    let first = mutation(before, mutation_id, json!({"temperature":0.5}));
    let applied = response_json(
        timeout(DEADLINE, mutate(&app, chat_id, "apply", first.clone()))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["settings"]["mutation_id"], json!(mutation_id));
    let revision = applied["settings"]["result_revision"].clone();
    assert_ne!(revision, json!(before));
    let updated = event(&mut rx).await;
    assert_eq!(updated["type"], "thread_updated");
    assert_eq!(updated["settings_revision"], revision);
    assert_eq!(updated["temperature"], 0.5);
    let ack = event(&mut rx).await;
    assert_eq!(ack["client_request_id"], "apply");
    assert_eq!(ack["result"], applied);

    let other =
        response_json(versioned_set(&app, chat_id, "other-tab", json!({"temperature":0.75})).await)
            .await;
    let updated = event(&mut rx).await;
    assert_eq!(
        updated["settings_revision"],
        other["settings"]["result_revision"]
    );
    assert_eq!(updated["temperature"], 0.75);
    assert_eq!(event(&mut rx).await["type"], "ack");

    let replay = response_json(mutate(&app, chat_id, "apply", first).await).await;
    assert_eq!(replay["status"], "replayed");
    assert_eq!(replay["settings"]["result_revision"], revision);
    assert_eq!(
        replay["settings"]["current_revision"],
        updated["settings_revision"]
    );
    let replayed = raw_event(&mut rx).await;
    assert_eq!(replayed["event"]["kind"], "settings_applied");
    assert_eq!(replayed["event"]["status"], "replayed");
    assert_eq!(replayed["event"]["changed"], false);
    assert_eq!(raw_event(&mut rx).await["type"], "ack");
    assert!(matches!(
        rx.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    assert_eq!(session.lock().await.thread.temperature, Some(0.75));
}

#[tokio::test]
async fn versioned_settings_reject_aba_and_a_prior_session_incarnation() {
    let (_workspace, app) = app().await;
    let chat_id = "versioned-settings-aba";
    let session = insert(&app, fixture_session(chat_id)).await;
    let (before, writer) = {
        let session = session.lock().await;
        (
            session.settings_revision(),
            session.trajectory_save_mutex.clone(),
        )
    };
    let _blocked = writer.lock().await;
    assert_eq!(
        versioned_set(&app, chat_id, "set", json!({"temperature":0.5}))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        versioned_set(&app, chat_id, "reset", json!({"temperature":null}))
            .await
            .status(),
        StatusCode::OK
    );
    let mut rx = session.lock().await.event_tx.subscribe();
    let stale = mutate(
        &app,
        chat_id,
        "stale",
        mutation(before, uuid::Uuid::new_v4(), json!({"max_tokens":7})),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let ack = event(&mut rx).await;
    assert_eq!(ack["client_request_id"], "stale");
    assert_eq!(ack["result"]["code"], "settings_conflict");
    assert_eq!(ack["result"]["reason"], "stale_revision");
    let before_reload = {
        let mut session = session.lock().await;
        assert_eq!(session.thread.max_tokens, None);
        let before = session.settings_revision();
        session.reset_settings_incarnation();
        before
    };
    let stale = mutate(
        &app,
        chat_id,
        "reopened",
        mutation(before_reload, uuid::Uuid::new_v4(), json!({"max_tokens":7})),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let ack = event(&mut rx).await;
    assert_eq!(ack["client_request_id"], "reopened");
    assert_eq!(ack["result"]["reason"], "wrong_incarnation");
    assert_eq!(session.lock().await.thread.max_tokens, None);
}

#[tokio::test]
async fn malformed_sends_are_refused_before_opening_a_session() {
    let (_workspace, app) = app().await;
    let chat_id = "send-refused-before-open";
    for body in [
        json!({"type":"user_message", "client_request_id":"", "content":"x"}),
        json!({"type":"user_message", "client_request_id":"bad\u{7}id", "content":"x"}),
        json!({"type":"user_message", "client_request_id":"c", "content":123}),
        json!({"type":"user_message", "client_request_id":"c", "content":"x", "client_message_id":""}),
    ] {
        let response = command(&app, chat_id, body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let payload: Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(payload["code"], "invalid_content");
    }
    assert!(!app.chat.sessions.read().await.contains_key(chat_id));
}

#[tokio::test]
async fn invalid_mixed_patches_reject_without_applying_the_sampling_edit() {
    let (_workspace, app) = app().await;
    let chat_id = "instant-settings-rejected";
    let session = insert(&app, fixture_session(chat_id)).await;
    let mut rx = session.lock().await.event_tx.subscribe();
    for (id, patch) in [
        (
            "ambiguous-scope",
            json!({"temperature":0.5,"worktree":null,"worktree_id":"other"}),
        ),
        (
            "bad-policy",
            json!({"temperature":0.5,"recovery_policy":42}),
        ),
        ("bad-policy-only", json!({"recovery_policy":42})),
    ] {
        let response = set_params(&app, chat_id, id, patch).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let ack = event(&mut rx).await;
        assert_eq!(ack["type"], "ack");
        assert_eq!(ack["client_request_id"], id);
        assert_eq!(ack["accepted"], false);
        let session = session.lock().await;
        assert_eq!(session.thread.temperature, None);
        assert!(!session.has_seen_request(id));
        assert!(!session.trajectory_dirty);
    }
}

async fn send(app: &AppState, chat_id: &str, id: &str, content: Value) -> Response<Body> {
    command(
        app,
        chat_id,
        json!({
            "type":"user_message", "client_request_id":id, "content":content,
            "suppress_auto_enrichment":true, "client_message_id":id,
        }),
    )
    .await
}

async fn install_fixture_caps(app: &AppState, endpoint: String) -> &'static str {
    install_fixture_caps_with_transport(app, endpoint, None).await
}

async fn install_fixture_caps_with_transport(
    app: &AppState,
    endpoint: String,
    transport: Option<&str>,
) -> &'static str {
    use refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER;

    let model_id = "test/instant-settings";
    let mut caps = CodeAssistantCaps::default();
    let mut base = BaseModelRecord {
        id: model_id.into(),
        name: "settings-fixture".into(),
        endpoint,
        wire_format: WireFormat::OpenaiChatCompletions,
        tokenizer: "fake".into(),
        n_ctx: 8192,
        ..Default::default()
    };
    if let Some(raw) = transport {
        base.wire_format = WireFormat::AnthropicMessages;
        base.extra_headers
            .insert(CLAUDE_TRANSPORT_HEADER.into(), raw.into());
    }
    caps.chat_models.insert(
        model_id.into(),
        Arc::new(ChatModelRecord {
            base,
            supports_temperature: true,
            ..Default::default()
        }),
    );
    caps.defaults.chat_default_model = model_id.into();
    crate::global_context::tests::install_stamped_caps(
        &app.gcx,
        Arc::new(caps),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .await;
    model_id
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn invalid_claude_transport_fails_the_reply_after_appending_the_send() {
    let (_workspace, app) = app().await;
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    for raw in [
        r#"{"backend":"bedrock","auth_token":"fixture-token"}"#,
        r#"{"backend":"bedrock","aws_region":"us-east-1","aws_profile":"fixture"}"#,
        r#"{"backend":"bedrock","aws_region":"us-east-1","aws_access_key_id":"fixture-id"}"#,
        r#"{"backend":"vertex","gcp_project":"fixture","gcp_region":"global"}"#,
        r#"{"backend":"vertex","auth_token":"fixture-token"}"#,
        r#"{"backend":"foundry","auth_token":"","api_key":""}"#,
        r#"{"backend":"foundry","auth_token":"  ","api_key":"fixture-key"}"#,
    ] {
        let config = serde_json::from_str(raw).unwrap();
        assert!(!guarded_claude_transport_allowed(&config), "{raw}");
    }

    for (i, (raw, expected_error)) in [
        (
            r#"{"backend":"foundry","auth_token":"","api_key":""}"#,
            "Managed cloud credentials",
        ),
        (
            r#"{"backend":"unknown","auth_token":"fixture-token"}"#,
            "Invalid internal Claude transport configuration",
        ),
        (
            r#"{"backend":"foundry","api_key":42}"#,
            "Invalid internal Claude transport configuration",
        ),
        (
            r#"{"backend":"foundry","backend":"custom","api_key":"fixture-key"}"#,
            "Invalid internal Claude transport configuration",
        ),
        (
            r#"{"backend":"foundry","api_key":"fixture-key""#,
            "Invalid internal Claude transport configuration",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let chat_id = format!("cloud-preparation-failure-{i}");
        let model_id =
            install_fixture_caps_with_transport(&app, "http://127.0.0.1:1".into(), Some(raw)).await;
        let mut initial = fixture_session(&chat_id);
        initial.thread.mode = "ask".into();
        initial.thread.model = model_id.into();
        initial.thread.include_project_info = false;
        initial.add_message(crate::chat::prompts::base_system_message());
        let session = insert(&app, initial).await;
        let mut rx = session.lock().await.subscribe();

        let id = "cloud-send";
        let prompt = "save this even if the reply cannot start";
        let response = send(&app, &chat_id, id, json!(prompt)).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let appended = event_matching(&mut rx, |evt| {
            evt["type"] == "message_added" && evt["message"]["role"] == "user"
        })
        .await;
        assert_eq!(appended["message"]["content"], prompt);
        let error = event_matching(&mut rx, |evt| {
            evt["type"] == "message_added" && evt["message"]["role"] == "error"
        })
        .await;
        assert!(
            error["message"]["content"]
                .to_string()
                .contains(expected_error),
            "{error}"
        );
        assert!(!error.to_string().contains("fixture-token"));
        let session = session.lock().await;
        assert!(session.has_seen_request(id));
        assert!(session.messages.iter().any(|message| {
            message.role == "user" && message.content.content_text_only() == prompt
        }));
    }
}

#[tokio::test]
async fn literal_bedrock_and_foundry_credentials_prepare_without_managed_lookup() {
    use refact_core::claude_backend::ClaudeTransportConfig;

    for (raw, header_name, expected) in [
        (
            r#"{"backend":"bedrock","aws_region":"us-east-1","auth_token":"fixture-token"}"#,
            "authorization",
            "Bearer fixture-token",
        ),
        (
            r#"{"backend":"bedrock","aws_region":"us-east-1","auth_token":"","aws_profile":"unused","aws_access_key_id":"fixture-id","aws_secret_access_key":"fixture-key"}"#,
            "authorization",
            "AWS4-HMAC-SHA256 Credential=fixture-id/",
        ),
        (
            r#"{"backend":"foundry","auth_token":"fixture-token"}"#,
            "authorization",
            "Bearer fixture-token",
        ),
        (
            r#"{"backend":"foundry","auth_token":"","api_key":"fixture-key"}"#,
            "api-key",
            "fixture-key",
        ),
    ] {
        let mut config: ClaudeTransportConfig = serde_json::from_str(raw).unwrap();
        config.base_url = Some("http://127.0.0.1:1".into());
        assert!(guarded_claude_transport_allowed(&config));
        let prepared = refact_claude_cloud::prepare_attempt(
            "http://127.0.0.1:1".into(),
            reqwest::header::HeaderMap::new(),
            json!({"model":"settings-fixture", "messages":[], "stream":true}),
            "settings-fixture",
            true,
            &config,
        )
        .await
        .unwrap();
        let credential = &prepared.headers[header_name];
        let value = credential.to_str().unwrap();
        if expected.starts_with("AWS4-HMAC-SHA256") {
            assert!(value.starts_with(expected));
        } else {
            assert_eq!(value, expected);
        }
        assert!(credential.is_sensitive());
    }
}

async fn fake_model(
    State(sent): State<mpsc::UnboundedSender<Value>>,
    Json(body): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], &'static str) {
    let _ = sent.send(body);
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ),
    )
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn plain_send_reaches_provider_and_keeps_follow_up_queued_until_reply_finishes() {
    let (_workspace, app) = app().await;
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    let chat_id = "versioned-send-loopback";
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let model_id = install_fixture_caps(&app, endpoint).await;
    let (sent, mut received) = mpsc::unbounded_channel();
    let (release_response, wait_response) = tokio::sync::oneshot::channel();
    let wait_response = Arc::new(std::sync::Mutex::new(Some(wait_response)));
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post({
                move |State(sent): State<mpsc::UnboundedSender<Value>>, Json(body): Json<Value>| {
                    let wait_response = wait_response.lock().unwrap().take();
                    async move {
                        let response = fake_model(State(sent), Json(body)).await;
                        if let Some(wait_response) = wait_response {
                            let _ = wait_response.await;
                        }
                        response
                    }
                }
            }),
        )
        .with_state(sent);
    let server = axum::Server::from_tcp(listener)
        .unwrap()
        .serve(router.into_make_service());
    let _server = AbortOnDropHandle::new(tokio::spawn(server));
    let mut initial = fixture_session(chat_id);
    initial.thread.mode = "ask".into();
    initial.thread.include_project_info = false;
    initial.thread.auto_compression_cap_pending = true;
    initial.add_message(crate::chat::prompts::base_system_message());
    let session = insert(&app, initial).await;
    let (blocked, path) = crate::chat::trajectories::hold_live_writer_for_test(&app, chat_id).await;
    let mut rx = session.lock().await.subscribe();
    assert_eq!(
        versioned_set(&app, chat_id, "sample", json!({"temperature":0.75}))
            .await
            .status(),
        StatusCode::OK
    );
    let response = send(
        &app,
        chat_id,
        "send-loopback",
        json!("hello plain send fixture"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = timeout(DEADLINE, received.recv()).await.unwrap().unwrap();
    assert_eq!(model_id, "test/instant-settings");
    assert_eq!(body["model"], "settings-fixture");
    assert_eq!(body["temperature"], 0.75);
    assert!(body["messages"]
        .to_string()
        .contains("hello plain send fixture"));
    {
        let session = session.lock().await;
        assert_eq!(session.commands_taken, 1);
        assert_eq!(session.thread.auto_compression_cap, Some(4_915));
        assert!(!session.thread.auto_compression_cap_pending);
        let settings = session.settings.lock().unwrap();
        assert!(settings.dispatched);
        assert!(settings.preparing.is_none());
        assert!(!settings.queued.contains_key("send-loopback"));
    }
    let second = timeout(
        DEADLINE,
        send(
            &app,
            chat_id,
            "send-after-dispatch",
            json!("queued during the first stream"),
        ),
    )
    .await
    .unwrap();
    assert_eq!(second.status(), StatusCode::ACCEPTED);
    {
        let session = session.lock().await;
        assert_eq!(session.command_queue.len(), 1);
        assert!(session.has_queued_settings_pin("send-after-dispatch"));
        assert!(!session
            .messages
            .iter()
            .any(|m| m.content.content_text_only() == "queued during the first stream"));
    }
    assert!(!path.exists());
    drop(blocked);
    release_response.send(()).unwrap();
    timeout(DEADLINE, async {
        loop {
            let evt = event(&mut rx).await;
            if evt["type"] == "message_added" && evt["message"]["role"] == "assistant" {
                assert_eq!(evt["message"]["content"], "done");
                break;
            }
        }
    })
    .await
    .unwrap();
    let second_body = timeout(DEADLINE, received.recv()).await.unwrap().unwrap();
    assert!(second_body["messages"]
        .to_string()
        .contains("queued during the first stream"));
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    let saved = load_trajectory_for_chat(app.gcx.clone(), chat_id)
        .await
        .unwrap();
    assert_eq!(saved.thread.temperature, Some(0.75));
    assert!(saved.messages.iter().any(|message| message
        .content
        .content_text_only()
        .contains("hello plain send fixture")));
}

#[tokio::test]
#[serial_test::serial(provider_pressure, coordination_metrics, runtime_settings)]
async fn queued_send_uses_current_settings_when_preparation_starts() {
    let (_workspace, app) = app().await;
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    let chat_id = "send-preparation-settings";
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    install_fixture_caps(&app, endpoint).await;
    let (sent, mut received) = mpsc::unbounded_channel();
    let router = Router::new()
        .route("/v1/chat/completions", post(fake_model))
        .with_state(sent);
    let server = axum::Server::from_tcp(listener)
        .unwrap()
        .serve(router.into_make_service());
    let _server = AbortOnDropHandle::new(tokio::spawn(server));
    let mut initial = fixture_session(chat_id);
    initial.thread.mode = "ask".into();
    initial.thread.include_project_info = false;
    initial.thread.temperature = Some(0.25);
    initial.add_message(crate::chat::prompts::base_system_message());
    let session = insert(&app, initial).await;
    let processor_running = {
        let session = session.lock().await;
        session
            .queue_processor_running
            .store(true, Ordering::Release);
        session.queue_processor_running.clone()
    };
    let response = send(&app, chat_id, "queued", json!("admitted at 0.25")).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(
        versioned_set(&app, chat_id, "other-client", json!({"temperature":0.75}))
            .await
            .status(),
        StatusCode::OK
    );
    let _processor = AbortOnDropHandle::new(tokio::spawn(
        crate::chat::queue::process_command_queue(app.clone(), session.clone(), processor_running),
    ));
    let body = timeout(DEADLINE, received.recv()).await.unwrap().unwrap();
    assert_eq!(
        body["temperature"], 0.75,
        "a queued Send uses settings current when preparation starts"
    );
    assert!(body["messages"].to_string().contains("admitted at 0.25"));
    assert_eq!(
        session.lock().await.thread.temperature,
        Some(0.75),
        "preparing this Send does not change the current preference"
    );
}

#[tokio::test]
async fn queued_send_survives_equal_cap_writes_and_cap_aba() {
    use crate::chat::queue::process_command_queue;

    let (_workspace, app) = app().await;
    install_fixture_caps(&app, "http://127.0.0.1:1".into()).await;
    for (case, initial_cap, values) in [
        ("equal", Some(6_000), vec![json!(6_000)]),
        ("null", None, vec![Value::Null]),
        ("aba", None, vec![json!(6_000), Value::Null]),
    ] {
        let chat_id = format!("versioned-cap-{case}");
        let mut initial = fixture_session(&chat_id);
        initial.thread.auto_compression_cap = initial_cap;
        initial.thread.auto_compression_cap_pending = initial_cap.is_none();
        let session = insert(&app, initial).await;
        let (revision, mut rx, running) = {
            let session = session.lock().await;
            session
                .queue_processor_running
                .store(true, Ordering::Release);
            (
                session.settings_revision(),
                session.subscribe(),
                session.queue_processor_running.clone(),
            )
        };
        let queued = send(
            &app,
            &chat_id,
            "cap-send",
            json!("queued with current compression settings"),
        )
        .await;
        assert_eq!(queued.status(), StatusCode::ACCEPTED);
        assert_eq!(
            versioned_set(
                &app,
                &chat_id,
                "invalid",
                json!({"auto_compression_cap":"invalid"})
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        for (index, cap) in values.into_iter().enumerate() {
            let request_id = format!("authorized-cap-{index}");
            assert_eq!(
                versioned_set(
                    &app,
                    &chat_id,
                    &request_id,
                    json!({"auto_compression_cap":cap})
                )
                .await
                .status(),
                StatusCode::OK
            );
        }
        {
            let session = session.lock().await;
            assert_eq!(session.thread.auto_compression_cap, initial_cap);
            assert_eq!(
                session.thread.auto_compression_cap_pending,
                initial_cap.is_none()
            );
            if case == "aba" {
                assert_ne!(
                    session.settings_revision(),
                    revision,
                    "real cap changes advance the revision"
                );
            } else {
                assert_eq!(
                    session.settings_revision(),
                    revision,
                    "a no-op cap write is not a new revision"
                );
            }
        }
        let _processor = AbortOnDropHandle::new(tokio::spawn(process_command_queue(
            app.clone(),
            session.clone(),
            running,
        )));
        let appended = event_matching(&mut rx, |evt| {
            evt["type"] == "message_added" && evt["message"]["role"] == "user"
        })
        .await;
        assert_eq!(
            appended["message"]["content"],
            "queued with current compression settings"
        );
    }
}

fn oversized_browser_snapshot() -> crate::chat::browser_context::BrowserContextSnapshot {
    use crate::chat::browser_context::{compute_context_size, BrowserContextSnapshot};
    let console = vec![refact_integrations::browser_types::ConsoleEntry {
        timestamp: 0.0,
        level: "log".into(),
        text: "fixture".repeat(20_000),
    }];
    BrowserContextSnapshot {
        url: "http://localhost/fixture".into(),
        title: "Fixture".into(),
        total_bytes: compute_context_size(&[], &console, &[], &[]),
        console,
        actions: vec![],
        network: vec![],
        mutations: vec![],
        page_changed: false,
    }
}

async fn event_matching(
    rx: &mut broadcast::Receiver<Arc<String>>,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    timeout(DEADLINE, async {
        loop {
            let evt = event(rx).await;
            if predicate(&evt) {
                return evt;
            }
        }
    })
    .await
    .unwrap()
}

async fn browser_decision(app: &AppState, chat_id: &str, request_id: &str, pending_id: &Value) {
    let response = command(
        app,
        chat_id,
        json!({
            "type":"browser_context_decision", "client_request_id":request_id,
            "pending_message_id":pending_id, "include_console":false, "include_screenshot":false,
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn browser_pin_reserves_during_both_off_lock_preparations_and_keeps_original_correlation() {
    use crate::chat::queue::{process_command_queue, BrowserSnapshotFixture, BROWSER_SNAPSHOT_FIXTURE};
    use tokio::sync::Notify;

    let (_workspace, app) = app().await;
    let chat_id = "versioned-browser-claimed";
    install_fixture_caps(&app, "http://127.0.0.1:1".into()).await;
    let mut initial = fixture_session(chat_id);
    initial.thread.browser_meta = Some(Default::default());
    let session = insert(&app, initial).await;
    let (mut rx, running) = {
        let session = session.lock().await;
        session
            .queue_processor_running
            .store(true, Ordering::Release);
        (session.subscribe(), session.queue_processor_running.clone())
    };
    assert_eq!(
        send(&app, chat_id, "guarded", json!("submit me"),)
            .await
            .status(),
        StatusCode::ACCEPTED
    );

    let (entered, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let browser = Arc::new(BrowserSnapshotFixture {
        snapshot: oversized_browser_snapshot,
        before_next_read: std::sync::Mutex::new(Some((entered.clone(), resume.clone()))),
    });
    let _processor = AbortOnDropHandle::new(tokio::spawn(BROWSER_SNAPSHOT_FIXTURE.scope(
        browser.clone(),
        process_command_queue(app.clone(), session.clone(), running),
    )));
    timeout(DEADLINE, entered.notified()).await.unwrap();
    {
        let session = session.lock().await;
        assert!(session.command_queue.is_empty());
        assert!(!session.has_queued_settings_pin("guarded"));
        let settings = session.settings.lock().unwrap();
        assert_eq!(
            settings.preparing_pin("guarded").unwrap().request_id,
            "guarded"
        );
    }
    let queued = send(
        &app,
        chat_id,
        "queued-during-user-prep",
        json!("queued behind"),
    )
    .await;
    assert_eq!(queued.status(), StatusCode::ACCEPTED);
    assert!(session
        .lock()
        .await
        .has_queued_settings_pin("queued-during-user-prep"));
    resume.notify_one();
    let parked = event_matching(&mut rx, |evt| evt["type"] == "browser_context_oversize").await;
    let descriptor = &parked["pending_message_id"];
    {
        let session = session.lock().await;
        let settings = session.settings.lock().unwrap();
        let (id, pin) = settings.browser.as_ref().unwrap();
        assert_eq!(descriptor.as_str().unwrap(), id);
        assert_eq!(pin.request_id, "guarded");
        assert!(settings.preparing.is_none());
    }

    let (entered, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *browser.before_next_read.lock().unwrap() = Some((entered.clone(), resume.clone()));
    browser_decision(&app, chat_id, "decision", descriptor).await;
    timeout(DEADLINE, entered.notified()).await.unwrap();
    {
        let session = session.lock().await;
        assert!(session.pending_browser_message.is_none());
        let settings = session.settings.lock().unwrap();
        assert!(settings.browser.is_none());
        assert_eq!(
            settings.preparing_pin("decision").unwrap().request_id,
            "guarded"
        );
    }
    let queued = send(
        &app,
        chat_id,
        "queued-during-decision-prep",
        json!("queued behind"),
    )
    .await;
    assert_eq!(queued.status(), StatusCode::ACCEPTED);
    assert_eq!(
        versioned_set(&app, chat_id, "change", json!({"temperature":0.75}))
            .await
            .status(),
        StatusCode::OK
    );
    resume.notify_one();
    let appended = event_matching(&mut rx, |evt| {
        assert!(
            !(evt["type"] == "ack"
                && evt["client_request_id"] == "guarded"
                && evt["accepted"] == false),
            "a later settings change must not refuse an admitted Send: {evt}"
        );
        evt["type"] == "message_added" && evt["message"]["role"] == "user"
    })
    .await;
    assert_eq!(appended["message"]["content"], "submit me");
    let session = session.lock().await;
    assert_eq!(session.thread.temperature, Some(0.75));
    assert_eq!(
        session
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .count(),
        1,
        "queued Sends are separate submissions, never merged into the resumed one"
    );
}

#[tokio::test]
async fn priority_send_replaces_exact_browser_descriptor_and_stale_decision_cannot_adopt_it() {
    use crate::chat::queue::{process_command_queue, BrowserSnapshotFixture, BROWSER_SNAPSHOT_FIXTURE};

    let (_workspace, app) = app().await;
    let chat_id = "versioned-browser-priority-replacement";
    install_fixture_caps(&app, "http://127.0.0.1:1".into()).await;
    let mut initial = fixture_session(chat_id);
    initial.thread.browser_meta = Some(Default::default());
    let session = insert(&app, initial).await;
    let (mut rx, running) = {
        let session = session.lock().await;
        session
            .queue_processor_running
            .store(true, Ordering::Release);
        (session.subscribe(), session.queue_processor_running.clone())
    };
    assert_eq!(
        send(&app, chat_id, "old-guarded", json!("must not be appended"),)
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    let _processor = AbortOnDropHandle::new(tokio::spawn(BROWSER_SNAPSHOT_FIXTURE.scope(
        Arc::new(BrowserSnapshotFixture {
            snapshot: oversized_browser_snapshot,
            before_next_read: Default::default(),
        }),
        process_command_queue(app.clone(), session.clone(), running),
    )));
    let parked = event_matching(&mut rx, |evt| evt["type"] == "browser_context_oversize").await;
    let old = &parked["pending_message_id"];
    let priority = command(
        &app,
        chat_id,
        json!({
            "type":"user_message", "client_request_id":"priority", "priority":true,
            "content":"replacement", "client_message_id":"replacement",
        }),
    )
    .await;
    assert_eq!(priority.status(), StatusCode::ACCEPTED);
    let mut old_settlements = Vec::new();
    let replacement = event_matching(&mut rx, |evt| {
        if evt["type"] == "ack"
            && evt["client_request_id"] == "old-guarded"
            && evt["accepted"] == false
        {
            old_settlements.push(evt.clone());
        }
        evt["type"] == "browser_context_oversize"
    })
    .await;
    let new = &replacement["pending_message_id"];
    assert_ne!(new, old);
    assert_eq!(old_settlements.len(), 1);
    assert_eq!(
        old_settlements[0]["result"]["code"],
        "browser_decision_replaced"
    );
    assert_eq!(&old_settlements[0]["result"]["pending_message_id"], old);

    browser_decision(&app, chat_id, "stale", old).await;
    let refused = event_matching(&mut rx, |evt| {
        assert!(
            !(evt["type"] == "ack"
                && evt["client_request_id"] == "old-guarded"
                && evt["accepted"] == false)
        );
        evt["type"] == "ack" && evt["client_request_id"] == "stale" && evt["accepted"] == false
    })
    .await;
    assert_eq!(
        refused["result"]["error"],
        "browser context decision is no longer current"
    );
    {
        let session = session.lock().await;
        let pending = session.pending_browser_message.as_ref().unwrap();
        assert_eq!(pending.pending_message_id, new.as_str().unwrap());
        assert_eq!(pending.content, "replacement");
        let settings = session.settings.lock().unwrap();
        let (parked, pin) = settings.browser.as_ref().unwrap();
        assert_eq!(parked, new.as_str().unwrap());
        assert_eq!(pin.request_id, "priority");
        drop(settings);
        assert!(session
            .messages
            .iter()
            .all(|message| message.role != "user"));
    }
    browser_decision(&app, chat_id, "current", new).await;
    let appended = event_matching(&mut rx, |evt| {
        assert!(
            !(evt["type"] == "ack"
                && evt["client_request_id"] == "old-guarded"
                && evt["accepted"] == false)
        );
        evt["type"] == "message_added" && evt["message"]["role"] == "user"
    })
    .await;
    assert_eq!(appended["message"]["content"], "replacement");
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn next_normal_send_uses_applied_temperature_before_write_can_commit() {
    let (_workspace, app) = app().await;
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    let chat_id = "instant-settings-follow-up";
    let model_id = "test/instant-settings";
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let (sent, mut received) = mpsc::unbounded_channel();
    let router = Router::new()
        .route("/v1/chat/completions", post(fake_model))
        .with_state(sent);
    let server = axum::Server::from_tcp(listener)
        .unwrap()
        .serve(router.into_make_service());
    let _server = AbortOnDropHandle::new(tokio::spawn(server));
    install_fixture_caps(&app, endpoint).await;
    let mut session = fixture_session(chat_id);
    session.thread.model = model_id.into();
    session.thread.mode = "ask".into();
    session.thread.include_project_info = false;
    session.add_message(crate::chat::prompts::base_system_message());
    let session = insert(&app, session).await;
    let (writer_block, path) =
        crate::chat::trajectories::hold_live_writer_for_test(&app, chat_id).await;
    let mut rx = session.lock().await.event_tx.subscribe();
    let settings = versioned_set(&app, chat_id, "sample", json!({"temperature":0.5}));
    let applied = response_json(timeout(DEADLINE, settings).await.unwrap()).await;
    assert_eq!(applied["status"], "applied");
    let prompt = send(&app, chat_id, "prompt", json!("Hello fixture"));
    assert_eq!(
        timeout(DEADLINE, prompt).await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    let provider_request = timeout(DEADLINE, received.recv())
        .await
        .expect("normal generation may not wait for the settings write")
        .unwrap();
    assert_eq!(provider_request["temperature"], 0.5);
    assert!(provider_request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| message["role"] == "user"
            && message["content"].to_string().contains("Hello fixture")));
    assert!(!path.exists());
    drop(writer_block);

    timeout(DEADLINE, async {
        loop {
            let event = event(&mut rx).await;
            if event["type"] == "message_added" && event["message"]["role"] == "assistant" {
                assert_eq!(event["message"]["content"], "done");
                break;
            }
        }
    })
    .await
    .expect("normal generation should append the mock assistant reply");
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    let saved = load_trajectory_for_chat(app.gcx.clone(), chat_id)
        .await
        .unwrap();
    assert_eq!(saved.thread.temperature, Some(0.5));
    assert!(saved.messages.iter().any(
        |message| message.role == "assistant" && message.content.content_text_only() == "done"
    ));
}

#[cfg(unix)]
const CRASH_ROOT: &str = "REFACT_TEST_CRASH_PERSISTENCE_ROOT";
#[cfg(unix)]
const CRASH_PROVIDER: &str = "REFACT_TEST_CRASH_PERSISTENCE_PROVIDER";
#[cfg(unix)]
const CRASH_CHAT: &str = "crash-unflushed-chat";

#[cfg(unix)]
async fn crash_test_app(root: &std::path::Path, provider: String) -> AppState {
    let app = AppState::from_gcx(
        crate::global_context::tests::make_test_gcx_with_dirs(
            root.join("cache"),
            root.join("config"),
        )
        .await,
    )
    .await;
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![root.to_path_buf()];
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
    install_fixture_caps(&app, provider).await;
    app
}

#[cfg(unix)]
#[tokio::test]
async fn chat_persistence_crash_child() {
    let Some(root) = std::env::var_os(CRASH_ROOT) else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let app = crash_test_app(&root, std::env::var(CRASH_PROVIDER).unwrap()).await;
    let session = crate::chat::session_runtime::get_or_create_session_with_trajectory(
        app.clone(),
        &app.chat.sessions,
        CRASH_CHAT,
    )
    .await
    .unwrap();
    let (_storage_lock, _) =
        crate::chat::trajectories::hold_live_writer_for_test(&app, CRASH_CHAT).await;
    let response = send(
        &app,
        CRASH_CHAT,
        "before-crash",
        json!("first provider effect"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(!session.lock().await.closed);
    std::future::pending::<()>().await;
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn chat_persistence_crash_does_not_replay_and_explicit_resend_dispatches_once() {
    let root = crate::test_paths::tempdir();
    let app = crash_test_app(root.path(), "http://127.0.0.1:1".into()).await;
    let mut seed = fixture_session(CRASH_CHAT);
    seed.thread.mode = "ask".into();
    seed.thread.model = "test/instant-settings".into();
    seed.thread.include_project_info = false;
    seed.thread.frozen_request_prefix = Some(crate::chat::trajectories::new_frozen_request_prefix(
        Some(crate::chat::prompts::BASE_SYSTEM_PROMPT.to_owned()),
        json!([]),
    ));
    seed.add_message(crate::chat::prompts::base_system_message());
    crate::chat::trajectories::save_trajectory_snapshot(
        app.gcx.clone(),
        crate::chat::trajectories::trajectory_snapshot_from_session(&seed),
    )
    .await
    .unwrap();
    let (storage_lock, path) =
        crate::chat::trajectories::hold_live_writer_for_test(&app, CRASH_CHAT).await;
    let before = tokio::fs::read(&path).await.unwrap();
    drop(storage_lock);
    drop(app);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let (sent, mut seen) = mpsc::unbounded_channel();
    let router = Router::new()
        .route("/v1/chat/completions", post(fake_model))
        .with_state(sent);
    let _server = AbortOnDropHandle::new(tokio::spawn(
        axum::Server::from_tcp(listener)
            .unwrap()
            .serve(router.into_make_service()),
    ));
    let child_filter = concat!(module_path!(), "::chat_persistence_crash_child");
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(child_filter.split_once("::").unwrap().1)
        .arg("--nocapture")
        .env(CRASH_ROOT, root.path())
        .env(CRASH_PROVIDER, &endpoint)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let body = tokio::select! {
        result = child.wait() => panic!("engine fixture exited before it dispatched: {result:?}"),
        body = timeout(DEADLINE, seen.recv()) => body.unwrap().unwrap(),
    };
    assert!(body["messages"]
        .to_string()
        .contains("first provider effect"));
    assert_eq!(
        tokio::fs::read(&path).await.unwrap(),
        before,
        "the child holds the backing lock after Open"
    );
    child.kill().await.unwrap();

    let app = crash_test_app(root.path(), endpoint).await;
    let owner = crate::chat::session_runtime::get_or_create_session_with_trajectory(
        app.clone(),
        &app.chat.sessions,
        CRASH_CHAT,
    )
    .await
    .unwrap();
    {
        let live = owner.lock().await;
        assert!(live.command_queue.is_empty());
        assert!(!live.has_seen_request("before-crash"));
        assert!(live.messages.iter().all(|message| message.role != "user"));
    }
    assert!(seen.try_recv().is_err());
    let retry = "explicit-retry";
    let result = send(&app, CRASH_CHAT, retry, json!("explicit retry effect")).await;
    assert_eq!(result.status(), StatusCode::ACCEPTED);
    let body = timeout(DEADLINE, seen.recv()).await.unwrap().unwrap();
    assert!(body["messages"]
        .to_string()
        .contains("explicit retry effect"));
    assert!(!body["messages"]
        .to_string()
        .contains("first provider effect"));
    let duplicate = send(&app, CRASH_CHAT, retry, json!("explicit retry effect")).await;
    assert_eq!(response_json(duplicate).await["status"], "duplicate");
    let changed = send(&app, CRASH_CHAT, retry, json!("changed retry")).await;
    assert_eq!(changed.status(), StatusCode::CONFLICT);
    crate::chat::trajectories::wait_live_writer_for_test(&app, &owner).await;
    assert!(seen.try_recv().is_err());
}
