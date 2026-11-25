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
use crate::chat::trajectories::{load_trajectory_for_chat};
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

async fn command(app: &AppState, chat_id: &str, mut body: Value) -> Response<Body> {
    if body["type"] == "user_message_versioned" {
        let owner = app.chat.sessions.read().await.get(chat_id).cloned();
        if let (Some(owner), Some(nonce)) = (owner, body["client_request_id"].as_str()) {
            if !nonce.contains('.') {
                let window = owner.lock().await.send_admission_window();
                body["client_request_id"] = json!(format!("{window}.{nonce}"));
            }
        }
    }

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

async fn send_event(rx: &mut broadcast::Receiver<Arc<String>>) -> Value {
    loop {
        let event = raw_event(rx).await;
        if event["type"] == "send_event" {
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
    let response = timeout(DEADLINE, set_params(&app, chat_id, "policy", json!({"auto_approve_editing_tools":true}))).await.unwrap();
    let updated = event(&mut rx).await;
    assert_eq!(updated["type"], "thread_updated");
    assert_eq!(event(&mut rx).await["result"], json!({"applied":true}));
    assert_eq!(response_json(response).await, json!({"status":"applied", "settings_revision":updated["settings_revision"]}));
    assert!(session.lock().await.thread.auto_approve_editing_tools);
    assert!(!path.exists());
    drop(writer);
    crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
    assert!(load_trajectory_for_chat(app.gcx.clone(), chat_id).await.unwrap().thread.auto_approve_editing_tools);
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
async fn legacy_and_malformed_sends_are_refused_before_opening_a_session() {
    let (_workspace, app) = app().await;
    let chat_id = "send-refused-before-open";
    let revision = SettingsRevision::initial(SettingsIncarnation::fresh());
    let patch = mutation(revision, uuid::Uuid::new_v4(), json!({"temperature":0.75}));
    for legacy in [
        json!({"type":"user_message", "client_request_id":"legacy", "content":"must not run"}),
        json!({"type":"user_message", "client_request_id":"legacy", "content":"must not run", "priority":true}),
        json!({"type":"user_message", "client_request_id":"legacy", "content":"x", "settings":{"revision":revision}}),
    ] {
        let response = command(&app, chat_id, legacy).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(body["code"], "legacy_send_removed");
    }
    for settings in [
        json!({"revision":revision,"pending_patch":patch}),
        json!({}),
        Value::Null,
    ] {
        let response = command(
            &app,
            chat_id,
            json!({
                "type":"user_message_versioned", "client_request_id":"malformed-send",
                "content":"must not run", "settings":settings,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    for (body, code) in [
        (
            json!({"type":"user_message_versioned", "client_request_id":"", "content":"x", "settings":{"revision":revision}}),
            "invalid_content",
        ),
        (
            json!({"type":"user_message_versioned", "client_request_id":"bad\u{7}id", "content":"x", "settings":{"revision":revision}}),
            "invalid_content",
        ),
        (
            json!({"type":"user_message_versioned", "client_request_id":"c", "content":123, "settings":{"revision":revision}}),
            "invalid_content",
        ),
        (
            json!({"type":"user_message_versioned", "client_request_id":"c", "content":"x", "client_message_id":"", "settings":{"revision":revision}}),
            "invalid_content",
        ),
        (
            json!({"type":"user_message_versioned", "client_request_id":"c", "content":"x",
            "settings":{"pending_patch":mutation(revision, uuid::Uuid::new_v4(), json!({"worktree":null}))}}),
            "settings_field_not_allowed",
        ),
        (
            json!({"type":"user_message_versioned", "client_request_id":"c", "content":"x",
            "settings":{"pending_patch":mutation(revision, uuid::Uuid::new_v4(), json!({"model":7}))}}),
            "invalid_settings_patch",
        ),
    ] {
        let response = command(&app, chat_id, body).await;
        assert!(response.status().is_client_error());
        let payload: Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(payload["code"], code);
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

async fn enabled_send(
    app: &AppState,
    chat_id: &str,
    id: &str,
    content: Value,
    settings: Value,
) -> Response<Body> {
    enabled_send_with_app_context(app, chat_id, id, content, settings, vec![]).await
}

async fn enabled_send_with_app_context(
    app: &AppState,
    chat_id: &str,
    id: &str,
    content: Value,
    settings: Value,
    app_context_ids: Vec<String>,
) -> Response<Body> {
    let mut body = json!({
        "type":"user_message_versioned", "client_request_id":id, "content":content,
        "suppress_auto_enrichment":true, "client_message_id":id, "settings":settings,
    });
    if !app_context_ids.is_empty() {
        body["app_context_ids"] = json!(app_context_ids);
    }
    command(app, chat_id, body).await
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
async fn compound_send_orders_live_settings_before_queue_and_ack_in_both_arrival_orders() {
    let (_workspace, app) = app().await;
    install_fixture_caps(&app, "http://127.0.0.1:1".into()).await;
    for standalone_first in [false, true] {
        let chat_id = if standalone_first {
            "versioned-standalone-first"
        } else {
            "versioned-send-first"
        };
        let session = insert(&app, fixture_session(chat_id)).await;
        let (revision, writer, mut rx) = {
            let session = session.lock().await;
            session
                .queue_processor_running
                .store(true, Ordering::Release);
            (
                session.settings_revision(),
                session.trajectory_save_mutex.clone(),
                session.subscribe(),
            )
        };
        let _writer_block = writer.lock().await;
        let edit = mutation(revision, uuid::Uuid::new_v4(), json!({"temperature":0.75}));
        if standalone_first {
            assert_eq!(
                mutate(&app, chat_id, "edit", edit.clone()).await.status(),
                StatusCode::OK
            );
            assert_eq!(event(&mut rx).await["type"], "thread_updated");
            assert_eq!(event(&mut rx).await["type"], "ack");
        }
        let send = timeout(
            DEADLINE,
            enabled_send(
                &app,
                chat_id,
                "send",
                json!("hello"),
                json!({"pending_patch": edit}),
            ),
        )
        .await
        .unwrap();
        assert_eq!(send.status(), StatusCode::ACCEPTED);
        let body: Value =
            serde_json::from_slice(&hyper::body::to_bytes(send.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(body["status"], "queued");
        assert_eq!(
            body["settings"]["status"],
            if standalone_first {
                "replayed"
            } else {
                "applied"
            }
        );
        if !standalone_first {
            let updated = event(&mut rx).await;
            assert_eq!(updated["type"], "thread_updated");
            assert_eq!(updated["settings_revision"], body["settings_revision"]);
        }
        assert_eq!(event(&mut rx).await["type"], "queue_updated");
        let ack = event(&mut rx).await;
        assert_eq!(ack["client_request_id"], body["client_request_id"]);
        assert_eq!(ack["result"], body);
        let duplicate = enabled_send(
            &app,
            chat_id,
            "send",
            json!("hello"),
            json!({"pending_patch":edit}),
        )
        .await;
        assert_eq!(response_json(duplicate).await["status"], "duplicate");
        if !standalone_first {
            let replay = response_json(mutate(&app, chat_id, "late-edit", edit).await).await;
            assert_eq!(replay["status"], "replayed");
            assert_eq!(
                replay["settings"]["result_revision"],
                body["settings_revision"]
            );
        }
        let session = session.lock().await;
        assert_eq!(session.command_queue.len(), 1);
        assert!(session.has_queued_settings_pin(body["client_request_id"].as_str().unwrap()));
        assert!(session.messages.is_empty());
        assert_eq!(session.thread.temperature, Some(0.75));
        assert!(session.trajectory_dirty);
    }
}

#[tokio::test]
async fn rejected_compound_send_does_not_apply_the_embedded_settings() {
    let (_workspace, app) = app().await;
    let chat_id = "versioned-send-admission-reject";
    let mut initial = fixture_session(chat_id);
    initial.test_queue_capacity = Some(0);
    let session = insert(&app, initial).await;
    let revision = session.lock().await.settings_revision();
    let edit = mutation(revision, uuid::Uuid::new_v4(), json!({"temperature":0.75}));
    let queue_full = enabled_send(
        &app,
        chat_id,
        "good-content",
        json!("hello"),
        json!({"pending_patch":edit}),
    )
    .await;
    assert_eq!(queue_full.status(), StatusCode::TOO_MANY_REQUESTS);
    let invalid = enabled_send(
        &app,
        chat_id,
        "bad-content",
        json!(123),
        json!({"pending_patch":edit}),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    let session = session.lock().await;
    assert_eq!(session.settings_revision(), revision);
    assert_eq!(session.thread.temperature, None);
    assert!(session.command_queue.is_empty());
    assert!(session.settings.lock().unwrap().queued.is_empty());
}

#[tokio::test]
async fn guarded_managed_cloud_refusal_has_no_send_or_settings_side_effects() {
    let (_workspace, app) = app().await;
    for (i, raw) in [
        r#"{"backend":"bedrock","auth_token":"fixture-token"}"#,
        r#"{"backend":"bedrock","aws_region":"us-east-1","aws_profile":"fixture"}"#,
        r#"{"backend":"bedrock","aws_region":"us-east-1","aws_access_key_id":"fixture-id"}"#,
        r#"{"backend":"vertex","gcp_project":"fixture","gcp_region":"global"}"#,
        r#"{"backend":"vertex","auth_token":"fixture-token"}"#,
        r#"{"backend":"foundry","auth_token":"","api_key":""}"#,
        r#"{"backend":"foundry","auth_token":"  ","api_key":"fixture-key"}"#,
        r#"{"api_key":"fixture-key"}"#,
        r#"{"backend":"unknown","auth_token":"fixture-token"}"#,
        r#"{"backend":"foundry","api_key":42}"#,
        r#"{"backend":"foundry","backend":"custom","api_key":"fixture-key"}"#,
        r#"{"backend":"foundry","api_key":"fixture-key""#,
    ]
    .into_iter()
    .enumerate()
    {
        let chat_id = format!("guarded-cloud-refusal-{i}");
        install_fixture_caps_with_transport(&app, "http://127.0.0.1:1".into(), Some(raw)).await;
        let session = insert(&app, fixture_session(&chat_id)).await;
        let (revision, mut rx) = {
            let session = session.lock().await;
            session
                .queue_processor_running
                .store(true, Ordering::Release);
            (session.settings_revision(), session.subscribe())
        };
        let request = format!("{}.refused-cloud-send", session.lock().await.send_admission_window());
        let id = request.as_str();
        let edit = mutation(revision, uuid::Uuid::new_v4(), json!({"temperature":0.75}));
        let response = enabled_send_with_app_context(
            &app,
            &chat_id,
            id,
            json!("must not be queued"),
            json!({"pending_patch": edit}),
            vec![uuid::Uuid::new_v4().to_string()],
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(
            body,
            json!({
                "code":"settings_conflict",
                "reason":"managed_cloud_credentials_not_supported",
                "current_revision":revision,
                "phase":"admission",
                "client_request_id":id,
                "error":"Send does not support this Claude cloud credential configuration yet.",
            })
        );
        let ack = raw_event(&mut rx).await;
        assert_eq!(ack["type"], "ack");
        assert_eq!(ack["client_request_id"], id);
        assert_eq!(ack["accepted"], false);
        assert_eq!(ack["result"], body);
        let rejected = raw_event(&mut rx).await;
        assert_eq!(rejected["event"]["kind"], "submission_rejected");
        assert_eq!(rejected["event"]["request_id"], id);
        assert_eq!(rejected["event"]["phase"], "admission");
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let session = session.lock().await;
        assert_eq!(session.settings_revision(), revision);
        assert_eq!(session.thread.temperature, None);
        assert!(!session.has_seen_request(id));
        assert!(session.command_queue.is_empty());
        assert!(session.messages.is_empty());
        assert!(!session.has_queued_settings_pin(id));
        assert!(!session.trajectory_dirty);
    }
}

#[tokio::test]
async fn guarded_managed_cloud_allows_literal_bedrock_and_foundry_credentials() {
    let (_workspace, app) = app().await;
    for (i, raw) in [
        r#"{"backend":"bedrock","aws_region":"us-east-1","auth_token":"fixture-token"}"#,
        r#"{"backend":"bedrock","aws_region":"us-east-1","auth_token":"","aws_profile":"unused","aws_access_key_id":"fixture-id","aws_secret_access_key":"fixture-key"}"#,
        r#"{"backend":"foundry","auth_token":"fixture-token"}"#,
        r#"{"backend":"foundry","auth_token":"","api_key":"fixture-key"}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let chat_id = format!("guarded-cloud-literal-{i}");
        let model_id = install_fixture_caps_with_transport(
            &app, "http://127.0.0.1:1".into(), Some(raw),
        )
        .await;
        let session = insert(&app, fixture_session(&chat_id)).await;
        let (revision, mut rx) = {
            let session = session.lock().await;
            session.queue_processor_running.store(true, Ordering::Release);
            (session.settings_revision(), session.subscribe())
        };
        let request = format!("{}.allowed-cloud-send", session.lock().await.send_admission_window());
        let id = request.as_str();
        let response = enabled_send(&app, &chat_id, id, json!("queued"), json!({"revision":revision})).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(event(&mut rx).await["type"], "queue_updated");
        let ack = event(&mut rx).await;
        assert_eq!(ack["client_request_id"], id);
        assert_eq!(ack["accepted"], true);
        let session = session.lock().await;
        assert_eq!(session.command_queue.len(), 1);
        assert_eq!(session.settings.lock().unwrap().queued[id].model_id, model_id);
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
async fn scoped_compound_send_uses_accepted_revision_at_a_real_provider_boundary() {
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
    initial.add_message(ChatMessage::new("system".into(), "Local fixture".into()));
    let session = insert(&app, initial).await;
    let (blocked, path) = crate::chat::trajectories::hold_live_writer_for_test(&app, chat_id).await;
    let (revision, window, mut rx) = {
        let session = session.lock().await;
        (session.settings_revision(), session.send_admission_window(), session.subscribe())
    };
    let edit = mutation(revision, uuid::Uuid::new_v4(), json!({"temperature":0.75}));
    let response = enabled_send(
        &app,
        chat_id,
        "send-loopback",
        json!("hello versioned fixture"),
        json!({"pending_patch":edit}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = timeout(DEADLINE, received.recv()).await.unwrap().unwrap();
    assert_eq!(model_id, "test/instant-settings");
    assert_eq!(body["model"], "settings-fixture");
    assert_eq!(body["temperature"], 0.75);
    assert!(body["messages"]
        .to_string()
        .contains("hello versioned fixture"));
    let revision = {
        let session = session.lock().await;
        assert_eq!(session.commands_taken, 1);
        assert_eq!(session.thread.auto_compression_cap, Some(7_372));
        assert!(!session.thread.auto_compression_cap_pending);
        assert_eq!(session.compression_cap_intent(), 0);
        let settings = session.settings.lock().unwrap();
        assert!(settings.dispatched);
        assert!(settings.preparing.is_none());
        assert!(!settings.queued.contains_key(&format!("{window}.send-loopback")));
        drop(settings);
        session.settings_revision()
    };
    let second = timeout(
        DEADLINE,
        enabled_send(
            &app,
            chat_id,
            "send-after-dispatch",
            json!("queued during the first stream"),
            json!({"revision":revision}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(second.status(), StatusCode::ACCEPTED);
    {
        let session = session.lock().await;
        assert_eq!(session.command_queue.len(), 1);
        assert!(session.has_queued_settings_pin(&format!("{window}.send-after-dispatch")));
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
    let saved = load_trajectory_for_chat(app.gcx.clone(), chat_id).await.unwrap();
    assert_eq!(saved.thread.temperature, Some(0.75));
    assert!(saved.messages.iter().any(|message| message.content.content_text_only().contains("hello versioned fixture")));
}

#[tokio::test]
#[serial_test::serial(provider_pressure, coordination_metrics, runtime_settings)]
async fn queued_send_runs_with_its_admitted_settings_after_a_later_change() {
    let (_workspace, app) = app().await;
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    let chat_id = "versioned-send-pinned-queue";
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
    initial.add_message(ChatMessage::new("system".into(), "Local fixture".into()));
    let session = insert(&app, initial).await;
    let (revision, processor_running) = {
        let session = session.lock().await;
        session
            .queue_processor_running
            .store(true, Ordering::Release);
        (
            session.settings_revision(),
            session.queue_processor_running.clone(),
        )
    };
    let response = enabled_send(
        &app,
        chat_id,
        "pinned-queued",
        json!("admitted at 0.25"),
        json!({"revision":revision}),
    )
    .await;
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
        body["temperature"], 0.25,
        "a queued Send keeps the settings it was admitted with"
    );
    assert!(body["messages"].to_string().contains("admitted at 0.25"));
    assert_eq!(
        session.lock().await.thread.temperature,
        Some(0.75),
        "later changes apply to future Sends"
    );
}

#[tokio::test]
async fn guarded_send_refuses_equal_legacy_cap_writes_and_cap_aba() {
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
        let cap_id = format!("{}.cap-send", session.lock().await.send_admission_window());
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
        let queued = enabled_send(
            &app,
            &chat_id,
            "cap-send",
            json!("must not be appended"),
            json!({"revision":revision}),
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
        {
            let mut session = session.lock().await;
            session.emit(ChatEvent::ThreadUpdated {
                params: json!({"auto_compression_cap": initial_cap}),
            });
            assert_eq!(session.compression_cap_intent(), 0);
        }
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
            let session = session.lock().await;
            assert_eq!(session.compression_cap_intent(), index as u64 + 1);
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
        let refusal = event_matching(&mut rx, |evt| {
            evt["type"] == "ack"
                && evt["client_request_id"] == cap_id
                && evt["accepted"] == false
        })
        .await;
        assert_eq!(refusal["result"]["phase"], "before_append");
        assert_eq!(refusal["result"]["reason"], "auto_compression_cap_changed");
        assert!(session.lock().await.messages.is_empty());
    }
}

#[tokio::test]
async fn queued_equal_cap_patch_records_intent_when_applied_not_admitted() {
    use crate::chat::queue::process_command_queue;
    use crate::chat::types::{CommandRequest, EnqueueCommandOutcome};

    let (_workspace, app) = app().await;
    let chat_id = "versioned-cap-queued-application";
    install_fixture_caps(&app, "http://127.0.0.1:1".into()).await;
    let mut initial = fixture_session(chat_id);
    initial.thread.auto_compression_cap = Some(6_000);
    let session = insert(&app, initial).await;
    let cap_id = format!("{}.cap-send", session.lock().await.send_admission_window());
    let (revision, mut rx, running) = {
        let mut session = session.lock().await;
        session
            .queue_processor_running
            .store(true, Ordering::Release);
        let request: CommandRequest = serde_json::from_value(json!({
            "type":"set_params", "client_request_id":"queued-cap", "patch":{"auto_compression_cap":6_000},
        })).unwrap();
        assert_eq!(
            session.enqueue_accepted_command(request),
            EnqueueCommandOutcome::Accepted
        );
        assert_eq!(session.compression_cap_intent(), 0);
        (
            session.settings_revision(),
            session.subscribe(),
            session.queue_processor_running.clone(),
        )
    };
    assert_eq!(
        enabled_send(
            &app,
            chat_id,
            "cap-send",
            json!("must not be appended"),
            json!({"revision":revision})
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    let _processor = AbortOnDropHandle::new(tokio::spawn(process_command_queue(
        app,
        session.clone(),
        running,
    )));
    let refusal = event_matching(&mut rx, |evt| {
        evt["type"] == "ack" && evt["client_request_id"] == cap_id && evt["accepted"] == false
    })
    .await;
    assert_eq!(refusal["result"]["reason"], "auto_compression_cap_changed");
    let session = session.lock().await;
    assert_eq!(session.compression_cap_intent(), 1);
    assert_eq!(session.thread.auto_compression_cap, Some(6_000));
    assert!(session.messages.is_empty());
}

fn oversized_browser_snapshot() -> crate::chat::browser_context::BrowserContextSnapshot {
    use crate::chat::browser_context::{compute_context_size, BrowserContextSnapshot};
    let console = vec![crate::integrations::browser_types::ConsoleEntry {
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
async fn guarded_browser_pin_reserves_during_both_off_lock_preparations_and_keeps_original_correlation(
) {
    use crate::chat::queue::{process_command_queue, BrowserSnapshotFixture, BROWSER_SNAPSHOT_FIXTURE};
    use tokio::sync::Notify;

    let (_workspace, app) = app().await;
    let chat_id = "versioned-browser-claimed";
    install_fixture_caps(&app, "http://127.0.0.1:1".into()).await;
    let mut initial = fixture_session(chat_id);
    initial.thread.browser_meta = Some(Default::default());
    let session = insert(&app, initial).await;
    let window = session.lock().await.send_admission_window();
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
    assert_eq!(
        enabled_send(
            &app,
            chat_id,
            "guarded",
            json!("submit me"),
            json!({"revision":revision})
        )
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
        assert!(!session.has_queued_settings_pin(&format!("{window}.guarded")));
        let settings = session.settings.lock().unwrap();
        assert_eq!(
            settings.preparing_pin(&format!("{window}.guarded")).unwrap().request_id,
            format!("{window}.guarded")
        );
    }
    let queued = enabled_send(
        &app,
        chat_id,
        "queued-during-user-prep",
        json!("queued behind"),
        json!({"revision":revision}),
    )
    .await;
    assert_eq!(queued.status(), StatusCode::ACCEPTED);
    assert!(session
        .lock()
        .await
        .has_queued_settings_pin(&format!("{window}.queued-during-user-prep")));
    resume.notify_one();
    let parked = event_matching(&mut rx, |evt| evt["type"] == "browser_context_oversize").await;
    let descriptor = &parked["pending_message_id"];
    {
        let session = session.lock().await;
        let settings = session.settings.lock().unwrap();
        let (id, pin) = settings.browser.as_ref().unwrap();
        assert_eq!(descriptor.as_str().unwrap(), id);
        assert_eq!(pin.request_id, format!("{window}.guarded"));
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
            format!("{window}.guarded")
        );
    }
    let queued = enabled_send(
        &app,
        chat_id,
        "queued-during-decision-prep",
        json!("queued behind"),
        json!({"revision":revision}),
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
                && evt["client_request_id"] == format!("{window}.guarded")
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
async fn legacy_priority_replaces_exact_guarded_browser_descriptor_and_stale_decision_cannot_adopt_it(
) {
    use crate::chat::queue::{process_command_queue, BrowserSnapshotFixture, BROWSER_SNAPSHOT_FIXTURE};

    let (_workspace, app) = app().await;
    let chat_id = "versioned-browser-priority-replacement";
    install_fixture_caps(&app, "http://127.0.0.1:1".into()).await;
    let mut initial = fixture_session(chat_id);
    initial.thread.browser_meta = Some(Default::default());
    let session = insert(&app, initial).await;
    let window = session.lock().await.send_admission_window();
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
    assert_eq!(
        enabled_send(
            &app,
            chat_id,
            "old-guarded",
            json!("must not be appended"),
            json!({"revision":revision})
        )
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
    let priority = command(&app, chat_id, json!({
        "type":"user_message_versioned", "client_request_id":"priority", "priority":true,
        "content":"replacement", "client_message_id":"replacement", "settings":{"revision":revision},
    })).await;
    assert_eq!(priority.status(), StatusCode::ACCEPTED);
    let mut old_settlements = Vec::new();
    let replacement = event_matching(&mut rx, |evt| {
        if evt["type"] == "ack"
            && evt["client_request_id"] == format!("{window}.old-guarded")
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
                && evt["client_request_id"] == format!("{window}.old-guarded")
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
        let mut session = session.lock().await;
        let pending = session.pending_browser_message.as_ref().unwrap();
        assert_eq!(pending.pending_message_id, new.as_str().unwrap());
        assert_eq!(pending.content, "replacement");
        assert!(session.has_live_settings_send());
        let settings = session.settings.lock().unwrap();
        let (parked, pin) = settings.browser.as_ref().unwrap();
        assert_eq!(parked, new.as_str().unwrap());
        assert_eq!(pin.request_id, format!("{window}.priority"));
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
                && evt["client_request_id"] == format!("{window}.old-guarded")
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
    session.add_message(ChatMessage::new("system".into(), "Local fixture".into()));
    let session = insert(&app, session).await;
    let (writer_block, path) = crate::chat::trajectories::hold_live_writer_for_test(&app, chat_id).await;
    let mut rx = session.lock().await.event_tx.subscribe();
    let settings = versioned_set(&app, chat_id, "sample", json!({"temperature":0.5}));
    let applied = response_json(timeout(DEADLINE, settings).await.unwrap()).await;
    let send = command(
        &app,
        chat_id,
        json!({
            "client_request_id":"prompt","type":"user_message_versioned","content":"Hello fixture",
            "suppress_auto_enrichment":true,
            "settings":{"revision":applied["settings"]["result_revision"]},
        }),
    );
    assert_eq!(
        timeout(DEADLINE, send).await.unwrap().status(),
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
    let saved = load_trajectory_for_chat(app.gcx.clone(), chat_id).await.unwrap();
    assert_eq!(saved.thread.temperature, Some(0.5));
    assert!(saved.messages.iter().any(|message| message.role == "assistant" && message.content.content_text_only() == "done"));
}

#[cfg(unix)]
const CRASH_ROOT: &str = "REFACT_TEST_CRASH_PERSISTENCE_ROOT";
#[cfg(unix)]
const CRASH_PROVIDER: &str = "REFACT_TEST_CRASH_PERSISTENCE_PROVIDER";
#[cfg(unix)]
const CRASH_CHAT: &str = "crash-unflushed-chat";

#[cfg(unix)]
async fn crash_test_app(root: &std::path::Path, provider: String) -> AppState {
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx_with_dirs(
        root.join("cache"), root.join("config"),
    ).await).await;
    *app.workspace.documents_state.workspace_folders.lock().unwrap() = vec![root.to_path_buf()];
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    install_fixture_caps(&app, provider).await;
    app
}

#[cfg(unix)]
#[tokio::test]
async fn chat_persistence_crash_child() {
    let Some(root) = std::env::var_os(CRASH_ROOT) else { return };
    let root = std::path::PathBuf::from(root);
    let app = crash_test_app(&root, std::env::var(CRASH_PROVIDER).unwrap()).await;
    let owner = crate::chat::session_runtime::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, CRASH_CHAT).await.unwrap();
    let (revision, window) = {
        let live = owner.lock().await;
        (live.settings_revision(), live.send_admission_window())
    };
    let request = format!("{window}.before-crash");
    tokio::fs::write(root.join("old-request.json"), serde_json::to_vec(&json!({"id": request, "revision": revision})).unwrap()).await.unwrap();
    let response = enabled_send(&app, CRASH_CHAT, &request, json!("first provider effect"), json!({"revision":revision})).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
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
    seed.add_message(ChatMessage::new("system".into(), "Local crash fixture".into()));
    crate::chat::trajectories::save_trajectory_snapshot(app.gcx.clone(), crate::chat::trajectories::trajectory_snapshot_from_session(&seed)).await.unwrap();
    let (storage_lock, path) = crate::chat::trajectories::hold_live_writer_for_test(&app, CRASH_CHAT).await;
    let before = tokio::fs::read(&path).await.unwrap();
    drop(app);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
    let (send, mut seen) = mpsc::unbounded_channel();
    let router = Router::new().route("/v1/chat/completions", post(fake_model)).with_state(send);
    let _server = AbortOnDropHandle::new(tokio::spawn(axum::Server::from_tcp(listener).unwrap().serve(router.into_make_service())));
    let child_filter = concat!(module_path!(), "::chat_persistence_crash_child");
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact").arg(child_filter.split_once("::").unwrap().1).arg("--nocapture")
        .env(CRASH_ROOT, root.path()).env(CRASH_PROVIDER, &endpoint).kill_on_drop(true).spawn().unwrap();
    let body = tokio::select! {
        result = child.wait() => panic!("engine fixture exited before it dispatched: {result:?}"),
        body = timeout(DEADLINE, seen.recv()) => body.unwrap().unwrap(),
    };
    assert!(body["messages"].to_string().contains("first provider effect"));
    assert_eq!(tokio::fs::read(&path).await.unwrap(), before, "a different process holds the backing lock");
    child.kill().await.unwrap();
    drop(storage_lock);

    let submitted: Value = serde_json::from_slice(&tokio::fs::read(root.path().join("old-request.json")).await.unwrap()).unwrap();
    let app = crash_test_app(root.path(), endpoint).await;
    let owner = crate::chat::session_runtime::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, CRASH_CHAT).await.unwrap();
    let (revision, window) = {
        let live = owner.lock().await;
        assert!(live.command_queue.is_empty());
        (live.settings_revision(), live.send_admission_window())
    };
    let id = submitted["id"].as_str().unwrap();
    let response = enabled_send(&app, CRASH_CHAT, id, json!("first provider effect"), json!({"revision": submitted["revision"]})).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let unknown: Value = serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap()).unwrap();
    assert_eq!(unknown["code"], "outcome_unknown");
    assert!(owner.lock().await.command_queue.is_empty());
    assert!(seen.try_recv().is_err());
    let retry = format!("{window}.explicit-retry");
    let settings = json!({"revision":revision});
    let result = enabled_send(&app, CRASH_CHAT, &retry, json!("explicit retry effect"), settings.clone()).await;
    assert_eq!(result.status(), StatusCode::ACCEPTED);
    let body = timeout(DEADLINE, seen.recv()).await.unwrap().unwrap();
    assert!(body["messages"].to_string().contains("explicit retry effect"));
    assert!(!body["messages"].to_string().contains("first provider effect"));
    let duplicate = enabled_send(&app, CRASH_CHAT, &retry, json!("explicit retry effect"), settings.clone()).await;
    assert_eq!(response_json(duplicate).await["status"], "duplicate");
    let changed = enabled_send(&app, CRASH_CHAT, &retry, json!("changed retry"), settings).await;
    assert_eq!(changed.status(), StatusCode::CONFLICT);
    crate::chat::trajectories::wait_live_writer_for_test(&app, &owner).await;
    assert!(seen.try_recv().is_err());
}
