use super::*;
use refact_chat_api::{ChatEvent, EventEnvelope};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast::Receiver;
use tokio_util::task::AbortOnDropHandle;

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

fn event(raw: &str) -> ChatEvent {
    serde_json::from_str::<EventEnvelope>(raw).unwrap().event
}

fn begin(session: &mut ChatSession) -> u32 {
    let id = session.begin_turn_progress().unwrap();
    assert!(session.advance_turn_progress(id, TurnProgressStage::Preparing));
    id
}

async fn next_progress(rx: &mut Receiver<Arc<String>>, id: u32) -> TurnProgressStage {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let ChatEvent::TurnProgressUpdated {
                turn_progress,
            } = event(&rx.recv().await.unwrap())
            {
                assert_eq!(turn_progress.turn_id.get(), id);
                return turn_progress.stage;
            }
        }
    })
    .await
    .expect("timed out before the expected turn progress event")
}

#[tokio::test]
async fn blank_deltas_and_signature_only_thinking_do_not_emit_first_output() {
    use TurnProgressStage::*;

    let session = Arc::new(AMutex::new(ChatSession::new(
        "instant-progress-deltas".into(),
    )));
    let mut locked = session.lock().await;
    let id = begin(&mut locked);
    let (draft_id, _) = locked.start_stream().unwrap();
    let mut ticket = Some(StreamProgress::new(&session, id, draft_id));
    assert!(locked.advance_turn_progress(id, Provider));
    let mut rx = locked.subscribe();
    emit_stream_delta_with_progress(
        &mut locked,
        vec![
            DeltaOp::AppendContent {
                text: " \t".into(),
            },
            DeltaOp::AppendReasoning {
                text: "\n".into(),
            },
            DeltaOp::SetThinkingBlocks {
                blocks: vec![json!({"type": "thinking", "signature": "opaque"})],
            },
            DeltaOp::SetToolCalls {
                tool_calls: vec![
                    json!({"id": "", "type": "function", "function": {"name": "", "arguments": ""}}),
                ],
            },
        ],
        &mut ticket,
    );
    assert_eq!(locked.turn_progress().unwrap().stage, Provider);
    assert!(ticket.is_some());
    assert!(matches!(
        event(&rx.try_recv().unwrap()),
        ChatEvent::StreamDelta { .. }
    ));
    assert!(rx.try_recv().is_err());

    emit_stream_delta_with_progress(
        &mut locked,
        vec![DeltaOp::AppendContent {
            text: "answer".into(),
        }],
        &mut ticket,
    );
    assert!(matches!(
        event(&rx.try_recv().unwrap()),
        ChatEvent::StreamDelta { .. }
    ));
    assert_eq!(next_progress(&mut rx, id).await, FirstOutput);
    assert!(ticket.is_none());
}

#[tokio::test]
async fn old_turn_replaced_draft_and_abort_cannot_publish_progress() {
    use TurnProgressStage::*;

    let session = Arc::new(AMutex::new(ChatSession::new(
        "instant-progress-stale".into(),
    )));
    let mut locked = session.lock().await;
    let old_id = begin(&mut locked);
    let (old_draft, _) = locked.start_stream().unwrap();
    let old_ticket = StreamProgress::new(&session, old_id, old_draft.clone());
    let new_id = begin(&mut locked);
    let mut rx = locked.subscribe();

    old_ticket.advance_locked(&mut locked, Provider);
    old_ticket.advance_locked(&mut locked, FirstOutput);
    assert!(rx.try_recv().is_err());
    let ticket_with_old_draft = StreamProgress::new(&session, new_id, old_draft);
    locked.draft_message.as_mut().unwrap().message_id = "replacement".into();
    ticket_with_old_draft.advance_locked(&mut locked, FirstOutput);
    assert!(rx.try_recv().is_err());

    let current = StreamProgress::new(&session, new_id, "replacement".into());
    locked.abort_flag.store(true, Ordering::Release);
    current.advance_locked(&mut locked, Provider);
    current.advance_locked(&mut locked, FirstOutput);
    assert!(rx.try_recv().is_err());
    assert_eq!(locked.turn_progress().unwrap().stage, Preparing);
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn real_generation_reports_provider_before_visible_output() {
    use TurnProgressStage::*;

    let gcx = crate::global_context::tests::make_test_gcx().await;
    crate::http::routers::v1::client_state::refresh::publish_current_modes_for_test(&gcx).await;
    let app = AppState::from_gcx(gcx.clone()).await;
    *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (seen_tx, mut seen_rx) = tokio::sync::oneshot::channel();
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let provider = AbortOnDropHandle::new(tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut chunk = [0; 4096];
            let count = socket.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0);
            bytes.extend_from_slice(&chunk[..count]);
        }
        seen_tx.send(()).unwrap();
        reply_rx.await.unwrap();
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    }));

    let model_id = "instant-progress-test/model";
    let credential = "instant-progress-test-credential";
    let base = BaseModelRecord {
        id: model_id.into(),
        name: "model".into(),
        api_key: credential.into(),
        endpoint: format!("http://{address}/v1/chat/completions"),
        wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
        tokenizer: "fake".into(),
        n_ctx: 8192,
        ..Default::default()
    };
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        model_id.into(),
        Arc::new(crate::caps::ChatModelRecord {
            base,
            ..Default::default()
        }),
    );
    caps.defaults.chat_default_model = model_id.into();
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

    let mut session = ChatSession::new("instant-progress-http".into());
    session.thread.model = model_id.into();
    session.thread.mode = "ask".into();
    session.thread.include_project_info = false;
    session.add_message(crate::chat::prompts::base_system_message());
    session.add_message(ChatMessage::new("user".into(), "hello".into()));
    let id = begin(&mut session);
    let mut events = session.subscribe();
    let chat_id = session.chat_id.clone();
    let session = Arc::new(AMutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id, session.clone());

    let generation = AbortOnDropHandle::new(tokio::spawn(start_generation(app, session.clone())));
    assert_eq!(next_progress(&mut events, id).await, Privacy);
    assert_eq!(next_progress(&mut events, id).await, Provider);
    tokio::time::timeout(TIMEOUT, &mut seen_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        session.lock().await.turn_progress().unwrap().stage,
        Provider
    );
    reply_tx.send(()).unwrap();
    assert_eq!(next_progress(&mut events, id).await, FirstOutput);
    tokio::time::timeout(TIMEOUT, generation)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TIMEOUT, provider)
        .await
        .unwrap()
        .unwrap();
    let session = session.lock().await;
    assert!(
        session
            .messages
            .iter()
            .any(|msg| msg.role == "assistant" && msg.content.content_text_only() == "answer")
    );
}
