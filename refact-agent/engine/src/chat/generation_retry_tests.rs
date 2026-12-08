use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use indexmap::IndexMap;
use refact_privacy::PolicyLoad;
use serial_test::serial;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AMutex;

use super::generation::start_generation;
use super::types::ChatSession;
use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
use crate::llm::WireFormat;
use refact_core::recovery::{RecoveryMode, RecoveryPolicyOverrides, RecoveryRecord, RecoveryState};

const SAFETY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

// JoinHandle detaches on drop: keep abort handles so assertion failures cannot
// leave either generation or a loopback provider running in the test runtime.
#[derive(Default)]
struct TestTasks(Vec<tokio::task::AbortHandle>);

impl TestTasks {
    fn track<T>(&mut self, task: tokio::task::JoinHandle<T>) -> tokio::task::JoinHandle<T> {
        self.0.push(task.abort_handle());
        task
    }
}

impl Drop for TestTasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

pub(super) async fn read_provider_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(
            count, 0,
            "connection closed before complete request arrived"
        );
        request.extend_from_slice(&chunk[..count]);
        if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&request[..header_end]).unwrap();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .expect("fixture expects a fixed-length provider request");
            if request.len() >= header_end + 4 + length {
                return request[header_end + 4..header_end + 4 + length].to_vec();
            }
        }
    }
}

pub(super) async fn serve_statuses(
    listener: tokio::net::TcpListener,
    statuses: Vec<(u16, Option<&'static str>, impl Into<String>)>,
) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let statuses = owned_statuses(statuses);
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = hits.clone();
    let task = tokio::spawn(async move {
        respond_with_statuses(&listener, statuses, &server_hits).await;
    });
    (hits, task)
}

pub(super) async fn serve_statuses_keeping_listener(
    listener: tokio::net::TcpListener,
    statuses: Vec<(u16, Option<&'static str>, impl Into<String>)>,
) -> (Arc<AtomicUsize>, tokio::task::JoinHandle<tokio::net::TcpListener>) {
    let statuses = owned_statuses(statuses);
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = hits.clone();
    let task = tokio::spawn(async move {
        respond_with_statuses(&listener, statuses, &server_hits).await;
        listener
    });
    (hits, task)
}

fn owned_statuses(
    statuses: Vec<(u16, Option<&'static str>, impl Into<String>)>,
) -> Vec<(u16, Option<&'static str>, String)> {
    statuses
        .into_iter()
        .map(|(status, retry, body)| (status, retry, body.into()))
        .collect()
}

async fn respond_with_statuses(
    listener: &tokio::net::TcpListener,
    statuses: Vec<(u16, Option<&'static str>, String)>,
    hits: &AtomicUsize,
) {
    for (status, retry_after, body) in statuses {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_provider_request(&mut socket).await;
        hits.fetch_add(1, Ordering::SeqCst);
        let (label, content_type) = match status {
            200 => ("OK", "text/event-stream"),
            401 => ("Unauthorized", "application/json"),
            _ => ("Service Unavailable", "application/json"),
        };
        let retry = retry_after
            .map(|value| format!("Retry-After: {value}\r\n"))
            .unwrap_or_default();
        let response = format!(
            "HTTP/1.1 {status} {label}\r\nContent-Type: {content_type}\r\n{retry}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }
}

async fn run_generation(
    statuses: Vec<(u16, Option<&'static str>, &'static str)>,
) -> (usize, String, Vec<ChatMessage>, Option<RecoveryRecord>) {
    run_generation_with_admission(statuses, false).await
}

async fn run_generation_with_admission(
    statuses: Vec<(u16, Option<&'static str>, &'static str)>,
    admit_send: bool,
) -> (usize, String, Vec<ChatMessage>, Option<RecoveryRecord>) {
    let mut tasks = TestTasks::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (hits, server) = serve_statuses(listener, statuses).await;
    let server = tasks.track(server);

    let (app, session_arc) = generation_fixture(address).await;
    if admit_send {
        // Reproduce the versioned Send handoff immediately after message append, without
        // introducing queue, enrichment, title or hook requests into the POST oracle.
        let caps = app.gcx.caps_state.read().await.caps.clone().unwrap();
        let mut session = session_arc.lock().await;
        let mut pin = super::handlers::instant_settings::SendPin::admit(&session, "scoped-http-send", [0; 32]);
        pin.refresh_before_preparation(&session, Ok(caps));
        assert_eq!(pin.settings.model_id, session.thread.model);
        session.attach_send_dispatch(pin);
        assert!(session.settings.get_mut().unwrap().awaiting_dispatch.is_some());
    }
    let task = tasks.track(tokio::spawn(start_generation(app, session_arc.clone())));
    tokio::time::timeout(SAFETY_TIMEOUT, task)
        .await
        .expect("generation must terminate")
        .unwrap();
    server.abort();
    let _ = server.await;
    let session = session_arc.lock().await;
    let error = session.runtime.error.clone().unwrap_or_default();
    let messages = session.messages.clone();
    let recovery = session.runtime.recovery.clone();
    let count = hits.load(Ordering::SeqCst);
    drop(session);
    (count, error, messages, recovery)
}

pub(super) async fn generation_fixture(
    address: std::net::SocketAddr,
) -> (AppState, Arc<AMutex<ChatSession>>) {
    generation_fixture_with_tools(address, false).await
}

pub(super) async fn generation_fixture_with_tools(
    address: std::net::SocketAddr,
    supports_tools: bool,
) -> (AppState, Arc<AMutex<ChatSession>>) {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx.clone()).await;
    *gcx.privacy_policy_load.write().unwrap() = PolicyLoad::default();
    let model_id = "test/generation-retry";
    let model = Arc::new(ChatModelRecord {
        base: BaseModelRecord {
            id: model_id.to_string(),
            name: "generation-retry".to_string(),
            endpoint: format!("http://{address}/v1/chat/completions"),
            wire_format: WireFormat::OpenaiChatCompletions,
            tokenizer: "fake".to_string(),
            n_ctx: if supports_tools { 128_000 } else { 8192 },
            ..Default::default()
        },
        supports_tools,
        supports_agent: supports_tools,
        supports_temperature: false,
        ..Default::default()
    });
    let mut caps = CodeAssistantCaps::default();
    caps.chat_models = IndexMap::new();
    caps.chat_models.insert(model_id.to_string(), model);
    caps.defaults.chat_default_model = model_id.to_string();
    {
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
    }
    crate::yaml_configs::customization_registry::get_project_registry(gcx.clone()).await.unwrap();
    let chat_id = "retry-generation-test".to_string();
    let mut session = ChatSession::new(chat_id.clone());
    session.thread.model = model_id.to_string();
    session.thread.mode = "ask".to_string();
    session.thread.include_project_info = false;
    session.thread.recovery_policy = Some(RecoveryPolicyOverrides {
        mode: Some(RecoveryMode::Transient),
        max_retries: Some(2),
        delay_ms: Some(0),
        total_timeout_ms: Some(600_000),
    });
    session.add_message(super::prompts::base_system_message());
    session.add_message(ChatMessage {
        role: "user".to_string(),
        content: ChatContent::SimpleText("hello".to_string()),
        ..Default::default()
    });
    let session_arc = Arc::new(AMutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id, session_arc.clone());

    (app, session_arc)
}

#[tokio::test]
#[serial(coordination_metrics, runtime_settings)]
async fn local_context_overflow_rebuilds_before_sending_the_reply() {
    for (enabled, analyzer_fits, admit_send) in [
        (true, true, false),
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, session) =
            generation_fixture(listener.local_addr().unwrap()).await;
        let mut caps = app.gcx.caps_state.read().await.caps.as_deref().unwrap().clone();
        let model = Arc::make_mut(caps.chat_models.get_mut("test/generation-retry").unwrap());
        model.base.n_ctx = if analyzer_fits { 128_000 } else { 8_192 };
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            chrono::Utc::now().timestamp() as u64,
        ).await;
        let (hits, server) = serve_statuses(listener, vec![
            (200, None, concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"<summary>Earlier work reviewed.</summary><handoff_message>Continue.</handoff_message>\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )),
            (200, None, "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Recovered reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
        ]).await;
        let mut tasks = TestTasks::default();
        let server = tasks.track(server);
        let caps = app.gcx.caps_state.read().await.caps.clone().unwrap();
        let pending_id = {
            let mut s = session.lock().await;
            s.thread.context_tokens_cap = Some(8_192);
            s.thread.max_tokens = Some(512);
            s.thread.auto_compact_enabled = Some(enabled);
            s.thread.auto_compression_cap = Some(6_000);
            for _ in 0..24 {
                for role in ["user", "assistant"] {
                    s.add_message(ChatMessage {
                        role: role.into(),
                        content: ChatContent::SimpleText("Earlier discussion. ".repeat(100)),
                        ..Default::default()
                    });
                }
            }
            let last_reply = s.messages.last_mut().unwrap();
            last_reply.usage = Some(crate::call_validation::ChatUsage {
                prompt_tokens: 512,
                completion_tokens: 64,
                total_tokens: 576,
                ..Default::default()
            });
            let reply_id = last_reply.message_id.clone();
            s.confirm_provider_usage(&reply_id);
            s.add_message(ChatMessage::new("user".into(), "Preserve this latest question.".into()));
            if admit_send {
                let mut pin = super::handlers::instant_settings::SendPin::admit(&s, "overflow-send", [0; 32]);
                pin.refresh_before_preparation(&s, Ok(caps));
                s.attach_send_dispatch(pin);
                assert!(s.has_pending_settings_dispatch());
            }
            assert_eq!(s.fresh_provider_context_tokens(), Some(576));
            s.messages.last().unwrap().message_id.clone()
        };
        let task = tasks.track(tokio::spawn(start_generation(app, session.clone())));
        tokio::time::timeout(SAFETY_TIMEOUT, task).await.unwrap().unwrap();
        server.abort();
        let _ = server.await;

        let s = session.lock().await;
        let succeeds = enabled && analyzer_fits;
        assert_eq!(hits.load(Ordering::SeqCst), if succeeds { 2 } else { 0 }, "{:?}", s.runtime.error);
        assert_eq!(s.messages.iter().filter(|m| refact_core::active_context::is_reconstruction_report(m)).count(), usize::from(succeeds));
        if succeeds {
            assert_eq!(s.runtime.error, None);
            let active = refact_core::active_context::active_context(&s.messages).unwrap().messages;
            assert!(active.iter().any(|m| m.message_id == pending_id));
            assert_eq!(active.last().unwrap().content.content_text_only(), "Recovered reply");
        } else if enabled {
            assert!(s.runtime.error.as_deref().unwrap().starts_with("Context rebuild failed:"));
        } else {
            assert_eq!(s.runtime.error.as_deref(), Some("Context too large"));
            assert_eq!(s.compression_attempt_generation, 0);
        }
        assert!(s.draft_message.is_none());
    }
}
#[tokio::test]
async fn prepared_goal_wake_cannot_start_an_edited_goal() {
    use super::goal_monitor::{
        dispatch_goal_nudge, GoalNudgeOutcome, GoalNudgeReason, GoalNudgeTrigger,
    };
    use super::types::*;
    use refact_chat_api::TurnProgressStage;

    for (source, change, at_claim, should_start) in [
        ("goal", "none", false, true),
        ("mixed", "edit", false, true),
        ("explicit", "edit", false, true),
        ("goal", "edit", false, false),
        ("goal", "edit", true, false),
        ("goal", "delta", true, false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (app, session) = generation_fixture(listener.local_addr().unwrap()).await;
        let (hits, server) = serve_statuses(
            listener,
            vec![(
                200,
                None,
                concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"goal wake answer\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ),
            )],
        )
        .await;
        let _server = tokio_util::task::AbortOnDropHandle::new(server);
        let (running, mut events) = {
            let mut live = session.lock().await;
            live.install_goal(
                "ask",
                "Original objective",
                true,
                GoalBudget {
                    cooldown_ms: 600_000,
                    ..Default::default()
                },
            );
            let running = live.queue_processor_running.clone();
            running.store(true, Ordering::Release);
            (running, live.subscribe())
        };
        if source == "explicit" {
            let mut live = session.lock().await;
            live.goal_record_nudge(crate::agents::approval::now_ms());
            assert_eq!(
                live.enqueue_command(
                    serde_json::from_value(serde_json::json!({
                        "type": "regenerate", "client_request_id": "explicit-regen"
                    }))
                    .unwrap()
                ),
                EnqueueCommandOutcome::Accepted
            );
        } else {
            assert_eq!(
                dispatch_goal_nudge(
                    app.clone(),
                    session.clone(),
                    GoalNudgeTrigger::InlineTurnEnd
                )
                .await,
                GoalNudgeOutcome::Nudged(GoalNudgeReason::TurnEnd)
            );
            if source == "mixed" {
                let delivery = PendingDelivery::new(
                    vec![ChatMessage::new("event".into(), "Independent wake".into())],
                    PushMode::Append,
                    "test.independent",
                    true,
                );
                assert_eq!(
                    session.lock().await.enqueue_delivery(delivery).unwrap(),
                    DeliveryOutcome::Delivered
                );
            }
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let process = super::queue::process_command_queue(app, session.clone(), running);
        let gate = if at_claim {
            &super::generation::STREAM_CLAIM_GATE
        } else {
            &super::generation::KNOWLEDGE_PREPARATION_GATE
        };
        let processor = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            gate.scope((entered.clone(), release.clone()), process),
        ));
        tokio::time::timeout(SAFETY_TIMEOUT, entered.notified())
            .await
            .unwrap();
        let turn_id = {
            let mut live = session.lock().await;
            let progress = live.turn_progress().expect("queue admitted a turn");
            assert_eq!(progress.stage, TurnProgressStage::Preparing);
            assert!(live.draft_message.is_none());
            if change == "edit" {
                if !at_claim && source == "goal" {
                    live.suppress_auto_enrichment_for_next_turn = true;
                }
                let mut base = live
                    .messages
                    .iter()
                    .find(|m| m.role == "goal")
                    .unwrap()
                    .clone();
                let id = base.message_id.clone();
                base.content = ChatContent::SimpleText("Edited objective".into());
                assert!(live.update_message(&id, base).is_some());
                assert_eq!(live.goal.as_ref().unwrap().content, "Edited objective");
            } else if change == "delta" {
                let base = live.goal_wake_origin().unwrap();
                let delta = super::internal_roles::goal_delta(
                    "test.objective",
                    serde_json::json!({"goal_id": base.goal_message_id, "seq": 1}),
                    "New constraint",
                );
                assert_eq!(
                    live.enqueue_delivery(PendingDelivery::new(
                        vec![delta],
                        PushMode::Append,
                        "test.objective",
                        false,
                    ))
                    .unwrap(),
                    DeliveryOutcome::Delivered
                );
                assert_eq!(
                    live.goal.as_ref().unwrap().content,
                    "Original objective\n\n---\n\n## Goal updates\n\nNew constraint"
                );
                assert_eq!(live.goal_wake_origin(), Some(base));
            }
            progress.turn_id
        };
        release.notify_one();
        let streams = tokio::time::timeout(SAFETY_TIMEOUT, async {
            let mut streams = 0;
            loop {
                let event: EventEnvelope =
                    serde_json::from_str(&events.recv().await.unwrap()).unwrap();
                match event.event {
                    ChatEvent::StreamStarted {
                        ..
                    } => streams += 1,
                    ChatEvent::TurnProgressUpdated {
                        turn_progress,
                    } if turn_progress.turn_id == turn_id && turn_progress.stage.is_terminal() => {
                        return streams
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            streams,
            usize::from(should_start),
            "{source}, change={change}, at_claim={at_claim}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            usize::from(should_start),
            "{source}, change={change}, at_claim={at_claim}"
        );
        let mut live = tokio::time::timeout(SAFETY_TIMEOUT, async {
            loop {
                let live = session.lock().await;
                if live.commands_taken == 0 {
                    break live;
                }
                let mut changed = Box::pin(live.queue_notify.clone().notified_owned());
                changed.as_mut().enable();
                drop(live);
                changed.await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("{source}, change={change}, at_claim={at_claim}: command did not settle")
        });
        assert!(live.turn_finished());
        assert!(live.draft_message.is_none());
        if !should_start && !at_claim {
            assert!(live.suppress_auto_enrichment_for_next_turn);
        }
        assert_eq!(
            live.messages
                .iter()
                .any(|m| m.role == "assistant"
                    && m.content.content_text_only() == "goal wake answer"),
            should_start
        );
        live.close_event_channel();
        drop(live);
        tokio::time::timeout(SAFETY_TIMEOUT, processor)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
#[serial(coordination_metrics, runtime_settings)]
async fn d10_scoped_http_incomplete_success_is_not_replayed() {
    for body in ["", "data: {\"choices\": []}\n\n"] {
        // The second POST may reconcile, but must not replay the original action.
        let responses = vec![
            (200, None, body),
            (200, None, "data: {\"choices\":[{\"delta\":{\"content\":\"complete\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
        ];
        let (count, error, messages, recovery) =
            run_generation_with_admission(responses.clone(), true).await;
        assert_eq!(count, 2, "expected the first POST and one reconciliation ({body:?})");
        assert!(error.is_empty());
        assert!(retry_statuses(&messages).is_empty());
        assert!(recovery.is_none(), "unknown delivery must not hold the chat");
        assert!(messages.iter().any(|message| message.extra.get("event").is_some_and(|event| {
            event["source"] == "chat.recovery"
                && event["payload"]["code"] == "delivery_unknown"
                && event["payload"]["delivery_state"] == "possibly_delivered"
        })));
        assert!(messages.iter().any(|message| message.role == "assistant"
            && message.content.content_text_only() == "complete"));
        let (count, error, _, _) = run_generation(responses).await;
        assert_eq!(count, 2, "the legacy unscoped attempt may retry ({body:?})");
        assert!(error.is_empty(), "the unscoped retry should complete: {error}");
    }
}

#[tokio::test]
#[serial(coordination_metrics, runtime_settings)]
async fn generation_401_is_sent_once() {
    let (count, _, _, recovery) = run_generation(vec![(
        401,
        None,
        r#"{"error":{"message":"invalid api key"}}"#,
    )])
    .await;

    assert_eq!(count, 1);
    let recovery = recovery.expect("401 must produce a recovery record");
    assert_eq!(recovery.state, RecoveryState::NeedsAction);
    assert!(!recovery.latest_error.is_retryable);
}

#[tokio::test]
#[serial(coordination_metrics, runtime_settings)]
async fn cold_generation_uses_local_caps_while_provider_discovery_is_held() {
    use crate::providers::custom::CustomProvider;
    use crate::providers::ollama::OllamaProvider;
    use crate::providers::instance::ProviderInstance;

    let mut tasks = TestTasks::default();
    let chat_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chat_address = chat_listener.local_addr().unwrap();
    let (hits, chat_server) = serve_statuses(
        chat_listener,
        vec![(200, None, concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cold start worked\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ))],
    )
    .await;
    let chat_server = tasks.track(chat_server);

    let discovery_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let discovery_address = discovery_listener.local_addr().unwrap();
    let (discovery_started, started) = tokio::sync::oneshot::channel();
    let (release_discovery, release) = tokio::sync::oneshot::channel();
    let discovery_server = tasks.track(tokio::spawn(async move {
        let (mut socket, _) = discovery_listener.accept().await.unwrap();
        let mut request = [0; 2048];
        let _ = socket.read(&mut request).await.unwrap();
        let _ = discovery_started.send(());
        let _ = release.await;
        let body = b"{\"models\":[]}";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            std::str::from_utf8(body).unwrap(),
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }));

    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx.clone()).await;
    *gcx.privacy_policy_load.write().unwrap() = PolicyLoad::default();
    assert!(gcx.caps_state.read().await.caps.is_none());
    assert!(gcx.published_chat_caps.load().is_none());
    {
        let mut registry = app.model.providers.write().await;
        registry.add(Box::new(ProviderInstance::from_inner(
            "test",
            Box::new(CustomProvider {
                enabled: true,
                chat_endpoint: format!("http://{chat_address}/v1/chat/completions"),
                enabled_models: vec!["generation-retry".into()],
                custom_models: std::collections::HashMap::from([(
                    "generation-retry".into(),
                    Default::default(),
                )]),
                ..Default::default()
            }),
        )));
        registry.add(Box::new(OllamaProvider {
            enabled: true,
            endpoint: format!("http://{discovery_address}"),
            enabled_models: vec!["slow-model".into()],
            custom_models: std::collections::HashMap::from([(
                "slow-model".into(),
                Default::default(),
            )]),
            ..Default::default()
        }));
    }

    crate::yaml_configs::customization_registry::get_project_registry(gcx.clone()).await.unwrap();
    let chat_id = "cold-start-local-caps".to_string();
    let mut session = ChatSession::new(chat_id.clone());
    session.thread.model = "test/generation-retry".to_string();
    session.thread.mode = "ask".to_string();
    session.thread.include_project_info = false;
    session.add_message(super::prompts::base_system_message());
    session.add_message(ChatMessage {
        role: "user".to_string(),
        content: ChatContent::SimpleText("hello".to_string()),
        ..Default::default()
    });
    let session_arc = Arc::new(AMutex::new(session));
    app.chat.sessions.write().await.insert(chat_id, session_arc.clone());

    // This startup publication must not seed CapsState or claim full discovery.
    app.gcx.caps_state.write().await.models_dev_startup_refresh_attempted = true;
    crate::global_context::publish_startup_local_chat_caps(&app.gcx).await;
    assert!(app.gcx.caps_state.read().await.caps.is_none());
    let published = app.gcx.published_chat_caps.load();
    let published = published.as_ref().expect("local configured model is published");
    let model = published
        .caps
        .chat_models
        .get("test/generation-retry")
        .expect("configured model is present in local projection");
    assert_eq!(
        model.base.provider_caps_revision,
        published.provider_revisions.get("test").copied()
    );

    let discovery = tasks.track(tokio::spawn({
        let gcx = app.gcx.clone();
        async move { crate::global_context::refresh_caps_if_needed(&gcx, 0).await }
    }));
    tokio::time::timeout(SAFETY_TIMEOUT, started)
        .await
        .expect("optional provider discovery should start")
        .expect("discovery hold signal should arrive");

    let send = tasks.track(tokio::spawn(start_generation(app, session_arc.clone())));
    tokio::time::timeout(SAFETY_TIMEOUT, send)
        .await
        .expect("Send should not wait for held discovery")
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let session = session_arc.lock().await;
    assert_eq!(session.runtime.state, super::types::SessionState::Idle);
    assert!(session.runtime.error.is_none());
    assert!(session.turn_finished());
    assert!(session.draft_message.is_none());
    assert!(session.messages.iter().any(|message| {
        message.role == "assistant"
            && message.content.content_text_only() == "cold start worked"
            && message.finish_reason.as_deref() == Some("stop")
    }));
    drop(session);

    let _ = release_discovery.send(());
    let discovered = tokio::time::timeout(SAFETY_TIMEOUT, discovery)
        .await
        .expect("full caps discovery must finish after release")
        .unwrap()
        .expect("full caps discovery must publish independently");
    assert!(discovered.chat_models.contains_key("test/generation-retry"));
    assert!(gcx.caps_state.read().await.caps.is_some());
    chat_server.abort();
    let _ = chat_server.await;
    discovery_server.abort();
}

fn retry_statuses(messages: &[ChatMessage]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .filter_map(|message| message.extra.get("retry_status"))
        .cloned()
        .collect()
}

#[tokio::test]
#[serial(coordination_metrics, runtime_settings)]
async fn generation_429_surfaces_without_waiting_for_retry_after() {
    let (count, error, messages, recovery) = run_generation(vec![
        (
            429,
            Some("60"),
            r#"{"error":{"message":"rate limit"}}"#
        );
        3
    ])
    .await;

    assert_eq!(count, 3);
    assert_eq!(error, "Rate limit reached");
    let recovery = recovery.expect("429 must produce a recovery record");
    assert_eq!(recovery.latest_error.category, "ProviderRateLimit");
    assert_eq!(recovery.state, RecoveryState::Exhausted);
    assert_eq!(recovery.retries_used, 2);
    assert!(recovery.latest_error.is_retryable);
    assert!(retry_statuses(&messages).is_empty());
}

#[tokio::test]
#[serial(coordination_metrics, runtime_settings)]
async fn generation_persistent_503_stops_at_recovery_retry_limit() {
    let (count, _, messages, recovery) = run_generation(vec![
        (
            503,
            None,
            r#"{"error":{"message":"temporarily unavailable"}}"#
        );
        8
    ])
    .await;

    assert_eq!(count, 3);
    let recovery = recovery.expect("503 must produce a recovery record");
    assert_eq!(recovery.state, RecoveryState::Exhausted);
    assert_eq!(recovery.retries_used, 2);
    assert!(retry_statuses(&messages).is_empty());
}

fn active_record() -> RecoveryRecord {
    use refact_core::recovery::{RecoveryError, RecoveryPolicy, RecoveryPolicySource};
    RecoveryRecord {
        operation_id: "operation-1".into(),
        run_id: "run-1".into(),
        revision: 4,
        state: RecoveryState::Attempting,
        policy: RecoveryPolicy::default(),
        policy_source: RecoveryPolicySource::Thread,
        manual: false,
        retries_used: 1,
        latest_error: RecoveryError {
            category: "network".into(),
            title: "Network".into(),
            explanation: "offline".into(),
            suggested_action: "retry".into(),
            is_retryable: true,
            raw_error: "Authorization: Bearer secret-token".into(),
        },
        next_retry_at_ms: Some(123),
        deadline_at_ms: Some(999),
        terminal_reason: None,
        attempts: vec![],
    }
}

#[tokio::test]
async fn runner_lease_blocks_native_regenerate_even_when_runtime_idle() {
    use super::types::{ChatCommand, CommandRequest, SessionState};
    let (app, session) = generation_fixture("127.0.0.1:9".parse().unwrap()).await;
    let abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let token = session
        .lock()
        .await
        .claim_runner("held-runner".into(), abort.clone())
        .unwrap();
    let history = serde_json::to_value(&session.lock().await.messages).unwrap();
    let request = CommandRequest {
        native_approval_guard: None,
        supervision_guard: None,
        client_request_id: "leased-regenerate".into(),
        priority: true,
        command: ChatCommand::Regenerate {},
    };
    let error = super::handlers::handle_v1_chat_command(
        axum::extract::State(app.clone()),
        axum::extract::Path("retry-generation-test".into()),
        serde_json::to_vec(&request).unwrap().into(),
    )
    .await
    .err()
    .expect("native regenerate must be refused while runner is held");
    assert_eq!(error.status_code, hyper::StatusCode::CONFLICT);
    start_generation(app, session.clone()).await;
    let mut session = session.lock().await;
    assert_eq!(session.runtime.state, SessionState::Idle);
    assert_eq!(serde_json::to_value(&session.messages).unwrap(), history);
    assert!(session.command_queue.is_empty());
    assert!(!session.turn_finished());
    assert!(session.start_stream().is_none());
    assert!(session.runner_owned_by(Some(&token)));
    session.release_runner(&token);
    assert!(session.turn_finished());
}

#[test]
fn stale_runner_identity_cannot_release_a_new_lease() {
    let mut session = ChatSession::new("lease-identity".into());
    let old = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let token = session.claim_runner("old".into(), old.clone()).unwrap();
    session.release_runner(&token);
    let current = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let replacement = session
        .claim_runner("replacement".into(), current.clone())
        .unwrap();
    session.release_runner(&token);
    assert!(!session.runner_owned_by(Some(&token)));
    assert!(session.runner_owned_by(Some(&replacement)));
    assert_eq!(session.runner_lease.as_ref().unwrap().0, replacement);
}

#[tokio::test]
async fn native_mutation_in_flight_blocks_runner_claim_until_guard_drop() {
    let session = Arc::new(AMutex::new(ChatSession::new("native-mutation".into())));
    let guard =
        super::session::NativeMutationGuard::enter_locked(&session, &mut *session.lock().await)
            .unwrap();
    let abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(session
        .lock()
        .await
        .claim_runner("too-early".into(), abort.clone())
        .is_err());
    drop(guard);
    assert!(session
        .lock()
        .await
        .claim_runner("after-quiescence".into(), abort)
        .is_ok());
}

#[tokio::test]
async fn populated_recovery_snapshot_load_interrupts_and_redacts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
    let mut session = ChatSession::new("recovery-reload".into());
    session.add_message(ChatMessage::new("user".into(), "continue".into()));
    session.runtime.recovery = Some(active_record());
    let snapshot = super::trajectories::trajectory_snapshot_from_session(&session);
    super::trajectories::save_trajectory_snapshot(gcx.clone(), snapshot)
        .await
        .unwrap();
    let path = super::trajectories::find_trajectory_path(gcx.clone(), "recovery-reload")
        .await
        .unwrap();
    assert!(
        path.starts_with(&root),
        "persistence must use the isolated workspace"
    );
    let mut saved: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
    assert_eq!(saved["recovery"]["operation_id"], "operation-1");
    assert_eq!(saved["recovery"]["state"], "attempting");
    // Old/external snapshots may contain secrets even if today's writer scrubs.
    // Inject on disk so the load-consumer oracle cannot pass via writer redaction.
    saved["recovery"]["latest_error"]["raw_error"] =
        serde_json::json!("Authorization: Bearer secret-token");
    saved["recovery"]["attempts"] = serde_json::json!([{
        "at_ms": 42, "retry_number": 1, "outcome": "failed",
        "error": saved["recovery"]["latest_error"].clone()
    }]);
    saved["recovery"]["retry_not_before_ms"] = serde_json::json!(42);
    tokio::fs::write(&path, serde_json::to_vec(&saved).unwrap())
        .await
        .unwrap();
    let persisted = tokio::fs::read_to_string(&path).await.unwrap();
    assert!(
        persisted.contains("secret-token"),
        "load redaction needs an on-disk adversary"
    );
    let loaded = super::trajectories::load_trajectory_for_chat(gcx, "recovery-reload")
        .await
        .unwrap();
    let record = loaded.recovery.expect("saved recovery must load");
    assert_eq!(record.operation_id, "operation-1");
    assert_eq!(record.run_id, "run-1");
    assert_eq!(
        record.policy,
        refact_core::recovery::RecoveryPolicy::default()
    );
    assert_eq!(record.state, RecoveryState::NeedsAction);
    assert_eq!(record.revision, 5);
    assert_eq!(record.terminal_reason.as_deref(), Some("interrupted"));
    assert_eq!(record.next_retry_at_ms, None);
    assert!(!record.latest_error.raw_error.contains("secret-token"));
    assert_eq!(record.attempts.len(), 1);
    assert_eq!(record.attempts[0].at_ms, 42);
    assert!(!record.attempts[0]
        .error
        .as_ref()
        .unwrap()
        .raw_error
        .contains("secret-token"));
    assert!(record.holds_goal());

    // Exercise the shipping monitor consumer, not only RecoveryRecord::holds_goal.
    use super::goal_monitor::{
        try_apply_goal_nudge, GoalNudgeConfig, GoalNudgeOutcome, GoalNudgeReason, GoalNudgeSkip,
        GoalNudgeTrigger,
    };
    let mut restored = ChatSession::new("loaded-goal".into());
    restored.install_goal(
        "agent",
        "finish recovery",
        true,
        super::types::GoalBudget::default(),
    );
    restored.runtime.recovery = Some(record);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 60_000;
    let nudge = |session: &mut ChatSession| {
        try_apply_goal_nudge(
            session,
            GoalNudgeTrigger::InlineTurnEnd,
            now_ms,
            std::time::Instant::now(),
            GoalNudgeConfig::default(),
            None,
        )
    };
    assert_eq!(
        nudge(&mut restored),
        GoalNudgeOutcome::Skipped(GoalNudgeSkip::WaitingForInput)
    );
    assert!(restored.command_queue.is_empty());
    restored.runtime.recovery = None;
    assert_eq!(
        nudge(&mut restored),
        GoalNudgeOutcome::Nudged(GoalNudgeReason::TurnEnd),
        "without recovery the same active goal must be eligible"
    );
}

#[tokio::test]
#[serial(coordination_metrics, runtime_settings)]
async fn deadline_cancels_pending_retry_stream() {
    use refact_core::recovery::{RecoveryBudget, RecoveryPolicy};
    let mut tasks = TestTasks::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = hits.clone();
    let server = tasks.track(tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_provider_request(&mut socket).await;
        server_hits.fetch_add(1, Ordering::SeqCst);
        let mut bytes = [0; 8192];
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
        // A valid SSE heartbeat, but no terminal chunk or [DONE]: the body stays pending.
        socket.write_all(b"3\r\n:\n\n\r\n").await.unwrap();
        ready_tx.send(()).unwrap();
        loop {
            match socket.read(&mut bytes).await {
                Ok(0) => break,
                Ok(_) => {},
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(error) => panic!("unexpected provider socket error: {error}"),
            }
        }
        let _ = closed_tx.send(());
    }));
    let (app, session) = generation_fixture(address).await;
    let mut policy = RecoveryPolicy::default();
    policy.total_timeout_ms = 60_000;
    let budget = Arc::new(RecoveryBudget::new_manual(policy.clone()));
    {
        let mut s = session.lock().await;
        let mut record = active_record();
        record.policy = policy;
        s.runtime.recovery = Some(record);
        s.recovery_budget = Some(budget.clone());
    }
    let task = tasks.track(tokio::spawn(start_generation(app, session.clone())));
    tokio::time::timeout(SAFETY_TIMEOUT, ready_rx)
        .await
        .expect("provider readiness timed out")
        .expect("retry stream must reach provider before deadline");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(budget.sends_used(), 2);
    assert!(!task.is_finished());
    // Real time during the IO handshake prevents Tokio's idle auto-advance
    // from expiring the deadline before a provider request exists.
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    tokio::time::resume();
    tokio::time::timeout(SAFETY_TIMEOUT, task)
        .await
        .expect("deadline must terminate generation")
        .unwrap();
    tokio::time::timeout(SAFETY_TIMEOUT, closed_rx)
        .await
        .expect("deadline must drop the pending HTTP body")
        .expect("provider must observe socket closure");
    let s = session.lock().await;
    let record = s.runtime.recovery.as_ref().expect("deadline recovery");
    assert_eq!(record.state, RecoveryState::Exhausted);
    assert_eq!(
        record.terminal_reason.as_deref(),
        Some("deadline_exhausted")
    );
    assert_eq!(budget.sends_used(), 2);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    drop(s);
    tokio::time::timeout(SAFETY_TIMEOUT, server)
        .await
        .unwrap()
        .unwrap();
}

fn destination_caps(address: std::net::SocketAddr, default: &str) -> Arc<CodeAssistantCaps> {
    let mut caps = CodeAssistantCaps::default();
    caps.chat_models = IndexMap::new();
    for id in ["x/default", "y/b"] {
        caps.chat_models.insert(
            id.to_string(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: id.to_string(),
                    name: id.to_string(),
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    wire_format: WireFormat::OpenaiChatCompletions,
                    tokenizer: "fake".to_string(),
                    n_ctx: 8192,
                    ..Default::default()
                },
                supports_temperature: false,
                ..Default::default()
            }),
        );
    }
    caps.defaults.chat_default_model = default.to_string();
    Arc::new(caps)
}

#[tokio::test]
#[serial(coordination_metrics, runtime_settings)]
async fn a_capsule_cleared_for_another_destination_never_reaches_the_provider() {
    for (default_moves, sent) in [(false, true), (true, false)] {
        let mut tasks = TestTasks::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let provider = tasks.track(tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = read_provider_request(&mut socket).await;
            let answer = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(body).unwrap()
        }));
        let (app, session_arc) = generation_fixture(address).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            destination_caps(address, "x/default"),
            now,
        )
        .await;
        {
            let mut session = session_arc.lock().await;
            // The default alias: the request resolves its model only when it is assembled.
            session.thread.model = String::new();
            session.add_message(crate::coordination::capsule::test_capsule_cleared_for(
                "x/default",
                "CAPSULE-CLEARED-FOR-X",
            ));
            session.add_message(ChatMessage::new("user".into(), "continue".into()));
        }
        if default_moves {
            // Caps move the default to provider y before the request resolves its model.
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                destination_caps(address, "y/b"),
                now,
            )
            .await;
        }
        let generation = tasks.track(tokio::spawn(start_generation(app, session_arc.clone())));
        tokio::time::timeout(SAFETY_TIMEOUT, generation)
            .await
            .expect("generation must terminate")
            .unwrap();
        let body = tokio::time::timeout(SAFETY_TIMEOUT, provider)
            .await
            .expect("the provider received the request")
            .unwrap();
        assert_eq!(
            body.contains("CAPSULE-CLEARED-FOR-X"),
            sent,
            "default moved: {default_moves}; request body: {body}"
        );
    }
}
