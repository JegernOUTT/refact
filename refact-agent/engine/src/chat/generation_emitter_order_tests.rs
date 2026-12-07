use super::*;
use crate::chat::stream_core::run_llm_stream;
use refact_chat_api::{ChatEvent, EventEnvelope};
use refact_core::recovery::{RecoveryMode, RecoveryPolicyOverrides};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::task::AbortOnDropHandle;

const TIMEOUT: Duration = Duration::from_secs(15);
const FRAGMENTS: usize = 600;
const ANSWER: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer after retry\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const PARTIAL: &str = "The beginning of an answer that the provider did not finish.";
const OVERFLOW_EVENT: &str =
    "data: {\"error\":{\"message\":\"context_length_exceeded: prompt is too long\"}}\n\n";
const TRANSIENT_EVENT: &str =
    "data: {\"error\":{\"message\":\"provider temporarily unavailable\"}}\n\n";

fn fragment(index: usize) -> String {
    format!("f{index:04}")
}

fn emitted_text(events: &mut broadcast::Receiver<Arc<String>>, draft_id: &str) -> String {
    emitted_delta_batches(events, draft_id)
        .into_iter()
        .flatten()
        .filter_map(|op| match op {
            DeltaOp::AppendContent {
                text,
            } => Some(text),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn saturated_session_collector_keeps_draft_and_emitted_deltas_in_order() {
    let mut session = ChatSession::new("ordered-emitter".into());
    let (draft_id, _) = session.start_stream().unwrap();
    let mut events = session.subscribe();
    let session = Arc::new(AMutex::new(session));
    let (mut collector, rx) = SessionCollector::channel();
    let activity = collector.activity_pending.clone();
    for index in 1..=FRAGMENTS {
        collector.on_delta_ops(
            0,
            vec![DeltaOp::AppendContent {
                text: fragment(index),
            }],
        );
    }
    drop(collector);
    spawn_stream_delta_emitter(
        rx,
        activity,
        session.clone(),
        None,
        "ordered-emitter".into(),
        Some(draft_id.clone()),
        None,
    )
    .await
    .unwrap();

    let expected: String = (1..=FRAGMENTS).map(fragment).collect();
    let draft = session.lock().await.draft_message.clone().unwrap();
    assert_eq!(draft.content.content_text_only(), expected);
    assert_eq!(emitted_text(&mut events, &draft_id), expected);
}

fn emitted_delta_batches(
    events: &mut broadcast::Receiver<Arc<String>>,
    draft_id: &str,
) -> Vec<Vec<DeltaOp>> {
    let mut batches = Vec::new();
    loop {
        let raw = match events.try_recv() {
            Ok(raw) => raw,
            Err(broadcast::error::TryRecvError::Empty) => return batches,
            Err(error) => panic!("lost session events: {error}"),
        };
        if let ChatEvent::StreamDelta {
            message_id,
            ops,
        } = serde_json::from_str::<EventEnvelope>(&raw).unwrap().event
        {
            assert_eq!(message_id, draft_id);
            batches.push(ops);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn session_emitter_coalesces_1000_tool_argument_events_by_window() {
    use crate::chat::openai_merge::ToolCallAccumulator;

    const EVENTS_PER_WINDOW: usize = 50;
    const WINDOWS: usize = 20;
    let mut session = ChatSession::new("tool-emitter".into());
    let (draft_id, _) = session.start_stream().unwrap();
    let mut events = session.subscribe();
    let session = Arc::new(AMutex::new(session));
    let (mut collector, rx) = SessionCollector::channel();
    let emitter = spawn_stream_delta_emitter(
        rx,
        collector.activity_pending.clone(),
        session.clone(),
        None,
        "tool-emitter".into(),
        Some(draft_id.clone()),
        None,
    );
    let mut unbatched = ChatSession::new("unbatched-tools".into());
    unbatched.start_stream().unwrap();
    let mut accumulated = ToolCallAccumulator::default();
    let mut expected = Vec::new();
    let mut arguments = String::new();
    for index in 1..=EVENTS_PER_WINDOW * WINDOWS {
        let fragment = match index {
            1 => r#"{"text":""#.to_string(),
            n if n == EVENTS_PER_WINDOW * WINDOWS => r#""}"#.to_string(),
            n => fragment(n),
        };
        arguments.push_str(&fragment);
        accumulated.merge(&json!({
            "index": 0, "id": "call_0", "type": "function",
            "function": {"name": "lookup", "arguments": fragment},
        }));
        let op = DeltaOp::SetToolCalls {
            tool_calls: accumulated.finalize(),
        };
        unbatched.emit_stream_delta(vec![op.clone()]);
        if index % EVENTS_PER_WINDOW == 0 {
            expected.push(json!([op.clone()]));
        }
        collector.on_activity();
        collector.on_delta_ops(0, vec![op]);
        tokio::task::yield_now().await;
        if index % EVENTS_PER_WINDOW == 0 && index < EVENTS_PER_WINDOW * WINDOWS {
            tokio::time::sleep(DELTA_COALESCE_WINDOW + Duration::from_millis(1)).await;
        }
    }
    drop(collector);
    emitter.await.unwrap();

    let batches = emitted_delta_batches(&mut events, &draft_id);
    assert_eq!(batches.len(), WINDOWS, "one emit per 10 ms window or EOF");
    assert_eq!(
        batches.iter().map(|ops| json!(ops)).collect::<Vec<_>>(),
        expected,
    );
    let draft = session.lock().await.draft_message.clone().unwrap();
    let baseline = unbatched.draft_message.unwrap();
    assert_eq!(json!(draft.tool_calls), json!(baseline.tool_calls));
    let calls = draft.tool_calls.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].function.arguments, arguments);
}

fn tool_snapshot(id: &str, arguments: &str) -> DeltaOp {
    DeltaOp::SetToolCalls {
        tool_calls: vec![json!({
            "id": id, "index": 0, "type": "function",
            "function": {"name": "lookup", "arguments": arguments},
        })],
    }
}

#[tokio::test(start_paused = true)]
async fn session_emitter_keeps_tool_runs_on_each_side_of_fifo_boundaries() {
    let mut session = ChatSession::new("tool-boundaries".into());
    let (draft_id, _) = session.start_stream().unwrap();
    let mut events = session.subscribe();
    let session = Arc::new(AMutex::new(session));
    let (mut collector, rx) = SessionCollector::channel();
    let emitter = spawn_stream_delta_emitter(
        rx,
        collector.activity_pending.clone(),
        session.clone(),
        None,
        "tool-boundaries".into(),
        Some(draft_id.clone()),
        None,
    );

    let text = |text: &str| DeltaOp::AppendContent {
        text: text.into(),
    };
    let tools = |args| tool_snapshot("call_0", args);
    collector.on_delta_ops(0, vec![text("before"), tools("1")]);
    collector.on_delta_ops(0, vec![tools("12")]);
    collector.on_delta_ops(0, vec![text("after")]);
    collector.on_delta_ops(0, vec![tools("123"), tools("1234")]);
    collector.on_usage(&ChatUsage::default());
    collector.on_delta_ops(0, vec![tools("12345")]);
    collector.on_finish(0, Some("tool_calls".into()));
    collector.on_delta_ops(0, vec![tools("123456")]);
    collector.on_delta_ops(0, vec![tool_snapshot("call_1", "7")]);
    collector.on_delta_ops(0, vec![tool_snapshot("call_1", "78")]);
    drop(collector);
    emitter.await.unwrap();

    let expected = [
        text("before"),
        tools("12"),
        text("after"),
        tools("1234"),
        tools("12345"),
        tools("123456"),
        tool_snapshot("call_1", "78"),
    ];
    let emitted: Vec<_> = emitted_delta_batches(&mut events, &draft_id)
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(json!(emitted), json!(expected));
    let session = session.lock().await;
    let draft = session.draft_message.as_ref().unwrap();
    assert_eq!(draft.content.content_text_only(), "beforeafter");
    assert_eq!(
        draft.tool_calls.as_ref().unwrap()[0].function.arguments,
        "78"
    );
    assert!(session.draft_usage.is_some());
}

#[tokio::test(start_paused = true)]
async fn session_emitter_flushes_on_upstream_abort_only_while_the_draft_is_current() {
    for remove_draft in [false, true] {
        let mut session = ChatSession::new("tool-abort".into());
        let (draft_id, abort) = session.start_stream().unwrap();
        let mut events = session.subscribe();
        let session = Arc::new(AMutex::new(session));
        let (mut collector, rx) = SessionCollector::channel();
        let emitter = spawn_stream_delta_emitter(
            rx,
            collector.activity_pending.clone(),
            session.clone(),
            None,
            "tool-abort".into(),
            Some(draft_id.clone()),
            None,
        );
        collector.on_delta_ops(0, vec![tool_snapshot("call_0", "first")]);
        let latest = tool_snapshot("call_0", "last");
        collector.on_delta_ops(0, vec![latest.clone()]);
        tokio::task::yield_now().await;
        assert!(emitted_delta_batches(&mut events, &draft_id).is_empty());
        if remove_draft {
            session.lock().await.abort_stream();
        } else {
            abort.store(true, Ordering::SeqCst);
        }
        drop(collector);
        emitter.await.unwrap();

        let batches = emitted_delta_batches(&mut events, &draft_id);
        if remove_draft {
            assert!(batches.is_empty());
        } else {
            assert_eq!(json!(batches), json!([[latest]]));
        }
    }
}

async fn provider_fixture(
    address: SocketAddr,
    workspace: Option<&std::path::Path>,
) -> (AppState, BaseModelRecord, ChatSession) {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    if let Some(root) = workspace {
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.into()];
    }
    crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
        .await
        .expect("load fixture mode and tool policy");
    let mut app = AppState::from_gcx(gcx.clone()).await;
    if workspace.is_some() {
        app.python_tool = Arc::new(crate::python_tool::PythonToolRuntime {
            registry: crate::python_tool::registry::KernelRegistry::new(
                crate::python_tool::registry::WorkerBackend::InThread,
            ),
            ..Default::default()
        });
    }
    *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    let base = BaseModelRecord {
        id: "ordered-test/model".into(),
        name: "ordered-test".into(),
        endpoint: format!("http://{address}/v1/chat/completions"),
        api_key: "loopback-test-key".into(),
        wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
        tokenizer: "fake".into(),
        n_ctx: if workspace.is_some() { 128_000 } else { 8192 },
        ..Default::default()
    };
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        base.id.clone(),
        Arc::new(crate::caps::ChatModelRecord {
            base: base.clone(),
            supports_tools: workspace.is_some(),
            supports_agent: workspace.is_some(),
            supports_temperature: false,
            ..Default::default()
        }),
    );
    caps.defaults.chat_default_model = base.id.clone();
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
    let mut session = ChatSession::new(Uuid::new_v4().to_string());
    session.work_project_root = workspace.map(Into::into);
    session.thread.model = base.id.clone();
    session.thread.mode = "ask".into();
    session.thread.title = "Generation fixture".into();
    session.thread.is_title_generated = true;
    session.thread.include_project_info = false;
    session.thread.recovery_policy = Some(RecoveryPolicyOverrides {
        mode: Some(RecoveryMode::Transient),
        max_retries: Some(1),
        delay_ms: Some(0),
        total_timeout_ms: Some(60_000),
    });
    session.add_message(crate::chat::prompts::base_system_message());
    session.add_message(ChatMessage::new("user".into(), "hello".into()));
    (app, base, session)
}

fn sse_delta(content: &str, finish_reason: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":finish_reason}]})
    )
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> serde_json::Value {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0);
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let length = std::str::from_utf8(&bytes[..end])
                .unwrap()
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            if bytes.len() >= end + 4 + length {
                return serde_json::from_slice(&bytes[end + 4..end + 4 + length]).unwrap();
            }
        }
    }
}

async fn serve_truncated_burst(listener: TcpListener) {
    let (mut socket, _) = listener.accept().await.unwrap();
    read_request(&mut socket).await;
    let body: String = (1..=FRAGMENTS)
        .map(|index| sse_delta(&fragment(index), None))
        .collect();
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len() + 1);
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn saturated_session_collector_keeps_an_in_order_prefix_after_transport_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, base, mut session) = provider_fixture(listener.local_addr().unwrap(), None).await;
    let provider = AbortOnDropHandle::new(tokio::spawn(serve_truncated_burst(listener)));
    let (draft_id, abort_flag) = session.start_stream().unwrap();
    let mut events = session.subscribe();
    let (mut collector, rx) = SessionCollector::channel();
    let params = StreamRunParams {
        llm_request: LlmRequest::new(base.id.clone(), session.messages.clone()),
        model_rec: base,
        chat_id: Some(session.chat_id.clone()),
        allow_websocket: false,
        abort_flag: Some(abort_flag),
        abort_token: Some(session.execution_cancellation.clone()),
        supports_tools: false,
        supports_reasoning: false,
        reasoning_type: None,
        supports_temperature: false,
        recovery_budget: None,
        goal_run: None,
    };
    let error = match tokio::time::timeout(TIMEOUT, run_llm_stream(app, params, &mut collector))
        .await
        .unwrap()
    {
        Err(error) => error,
        Ok(_) => panic!("provider closed mid-body without a completion signal"),
    };
    assert!(error.partial_output_emitted, "{error}");
    provider.await.unwrap();

    let activity = collector.activity_pending.clone();
    drop(collector);
    let chat_id = session.chat_id.clone();
    let session = Arc::new(AMutex::new(session));
    spawn_stream_delta_emitter(
        rx,
        activity,
        session.clone(),
        None,
        chat_id,
        Some(draft_id.clone()),
        None,
    )
    .await
    .unwrap();

    let mut session = session.lock().await;
    session.preserve_interrupted_recovery_output();
    let kept = session.messages.last().unwrap();
    assert_eq!(kept.role, "assistant");
    assert_eq!(kept.finish_reason.as_deref(), Some("interrupted"));
    let text = kept.content.content_text_only();
    let expected: String = (1..=FRAGMENTS).map(fragment).collect();
    assert!(text.len() > 256 * fragment(1).len());
    assert!(
        expected.starts_with(&text),
        "kept output is not an in-order prefix: {text}"
    );
    assert_eq!(emitted_text(&mut events, &draft_id), text);
}

async fn run_generation_with_replies(
    replies: &[(u16, &str)],
) -> (
    Vec<serde_json::Value>,
    Arc<AMutex<ChatSession>>,
    broadcast::Receiver<Arc<String>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, _, session) = provider_fixture(listener.local_addr().unwrap(), None).await;
    let chat_id = session.chat_id.clone();
    let events = session.subscribe();
    let session = Arc::new(AMutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id, session.clone());
    let requests = Arc::new(AMutex::new(Vec::new()));
    let provider_requests = requests.clone();
    let replies: Vec<_> = replies
        .iter()
        .map(|(status, body)| (*status, body.to_string()))
        .collect();
    let _server = AbortOnDropHandle::new(tokio::spawn(async move {
        for (status, body) in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            provider_requests.lock().await.push(request);
            let response = format!("HTTP/1.1 {status} Fixture\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    }));
    tokio::time::timeout(TIMEOUT, start_generation(app, session.clone()))
        .await
        .unwrap();
    let requests = std::mem::take(&mut *requests.lock().await);
    (requests, session, events)
}

fn streamed_job_call(id: &str, name: &str) -> String {
    let choice = json!({"index":0,"delta":{"tool_calls":[{
        "index":0,"type":"function","id":id,"function":{"name":name,"arguments":"{}"}
    }]},"finish_reason":"tool_calls"});
    format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[choice]}))
}

async fn streamed_job_binding_and_landing(subsequent: bool) {
    const CALL_ID: &str = "call_reused";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (base, _, mut live) =
        provider_fixture(listener.local_addr().unwrap(), Some(workspace.path())).await;
    live.thread.mode = "agent".into();
    let chat_id = live.chat_id.clone();
    let session = Arc::new(AMutex::new(live));
    let (app, barrier) = crate::chat::tools::tests::streamed_job_fixture_app(base);
    let runtime = &app.runtime.tool_jobs;
    runtime.set_test_inline_budget(Some(TIMEOUT));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.clone(), session.clone());

    let mut replies = Vec::new();
    if subsequent {
        replies.push((streamed_job_call("call_previous", "get_goal"), false));
    }
    replies.extend([
        (streamed_job_call(CALL_ID, "activate_skill"), true),
        (ANSWER.into(), false),
    ]);
    if !subsequent {
        replies.extend([
            (streamed_job_call(CALL_ID, "get_goal"), false),
            (ANSWER.into(), false),
        ]);
    }
    let provider_runtime = runtime.clone();
    let provider = AbortOnDropHandle::new(tokio::spawn(async move {
        for (body, detach) in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            // Select deferral before the matching streamed call can dispatch. The
            // barrier still keeps the actual tool blocked until the test releases it.
            provider_runtime.set_test_inline_budget((!detach).then_some(TIMEOUT));
            let response = format!("HTTP/1.1 200 Fixture\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    }));
    tokio::time::timeout(TIMEOUT, start_generation(app.clone(), session.clone()))
        .await
        .unwrap();
    let (turn_index, turn_id, job_id) = {
        let live = session.lock().await;
        let (index, turn) = live
            .messages
            .iter()
            .enumerate()
            .find(|(_, message)| {
                message.role == "assistant"
                    && message.tool_calls.as_ref().is_some_and(|calls| {
                        calls.iter().any(|call| {
                            call.id == CALL_ID && call.function.name == "activate_skill"
                        })
                    })
            })
            .expect("stream persisted the assistant call");
        let receipt = &live.messages[index + 1];
        assert_eq!(receipt.role, "tool");
        assert_eq!(receipt.tool_call_id, CALL_ID);
        assert_eq!(receipt.extra["tool_job"]["status"], "accepted");
        (
            index,
            turn.message_id.clone(),
            receipt.extra["tool_job"]["job_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        )
    };
    assert!(!turn_id.is_empty());
    let binding = runtime.get(&chat_id, &job_id).unwrap().receipt.binding;
    if subsequent {
        assert_eq!(
            binding.turn_id, turn_id,
            "producer must bind the persisted streamed assistant, not the prior request or call ID"
        );
    }
    if !subsequent {
        // Retry from the assistant boundary, then complete an actual replacement
        // stream whose provider reuses the old call ID with a new assistant UUID.
        {
            let mut live = session.lock().await;
            live.truncate_messages(turn_index);
        }
        tokio::time::timeout(TIMEOUT, start_generation(app.clone(), session.clone()))
            .await
            .unwrap();
        let live = session.lock().await;
        let replacement = &live.messages[turn_index];
        assert_ne!(replacement.message_id, turn_id);
        assert_eq!(replacement.tool_calls.as_ref().unwrap()[0].id, CALL_ID);
        let answer = &live.messages[turn_index + 1];
        assert_eq!(answer.tool_call_id, CALL_ID);
        assert_eq!(answer.content.content_text_only(), "deterministic result");
    }
    provider.await.unwrap();
    // Observe bridge settlement without waking another unscripted generation.
    session
        .lock()
        .await
        .queue_processor_running
        .store(true, Ordering::SeqCst);
    tokio::time::timeout(TIMEOUT, barrier.wait()).await.unwrap();
    let terminal = tokio::time::timeout(TIMEOUT, runtime.wait_terminal(&chat_id, &job_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(terminal.status, crate::tool_jobs::JobStatus::Succeeded);
    runtime
        .wait_background_ack_for_test(&chat_id, &job_id)
        .await;
    let live = session.lock().await;
    let landed: Vec<_> = live
        .messages
        .iter()
        .filter(|message| {
            message
                .extra
                .get("tool_job_result")
                .and_then(|meta| meta["job_id"].as_str())
                == Some(job_id.as_str())
        })
        .collect();
    if subsequent {
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].content.content_text_only(), "released");
    } else {
        assert!(landed.is_empty(), "the old result must not land in the replacement; producer bound {:?}, expected {turn_id:?}", binding.turn_id);
        assert_eq!(
            live.delivery_status(&format!("tool_job:{job_id}:{}", terminal.revision)),
            super::super::types::DeliveryStatus::Superseded
        );
        assert_eq!(
            binding.turn_id, turn_id,
            "first streamed tool must use its persisted assistant ID"
        );
    }
    assert!(live.pending_deliveries.is_empty());
    drop(live);
    runtime.shutdown().await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn streamed_deferred_first_turn_binding_rejects_reused_call_in_replacement() {
    streamed_job_binding_and_landing(false).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn streamed_deferred_subsequent_turn_binds_and_lands_its_result() {
    streamed_job_binding_and_landing(true).await;
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn context_overflow_after_partial_output_surfaces_without_resend() {
    let body = sse_delta(PARTIAL, None) + OVERFLOW_EVENT;
    let (requests, session, _) = run_generation_with_replies(&[(200, &body), (200, ANSWER)]).await;
    assert_eq!(requests.len(), 1);
    let session = session.lock().await;
    assert_eq!(session.runtime.state, SessionState::Error);
    assert!(session.messages.iter().any(|message| message
        .content
        .content_text_only()
        .contains("context_length_exceeded")));
    assert!(session.messages.iter().any(
        |message| message.role == "assistant" && message.content.content_text_only() == PARTIAL
    ));
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn visible_text_length_stop_appends_at_most_two_continuations() {
    let first = "It started";
    let second = "and kept going without a complete answer.";
    let third = "There is still more it could have said.";
    let length_stop = |text| sse_delta(text, Some("length")) + "data: [DONE]\n\n";
    let (requests, session, _) = run_generation_with_replies(&[
        (200, &length_stop(first)),
        (200, &length_stop(second)),
        (200, &length_stop(third)),
        (200, ANSWER),
    ])
    .await;
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        let messages = request["messages"].as_array().unwrap();
        let text: Vec<_> = messages
            .iter()
            .filter(|message| message["role"] == "assistant")
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(text, [first, second][..index]);
        if index != 0 {
            let last = messages.last().unwrap();
            assert_eq!(last["role"], "user");
            assert!(last["content"]
                .as_str()
                .unwrap()
                .contains("Continue exactly where it stopped"));
            assert!(messages.starts_with(requests[index - 1]["messages"].as_array().unwrap()));
        }
    }
    let session = session.lock().await;
    let text: Vec<_> = session
        .messages
        .iter()
        .filter(|message| message.role == "assistant")
        .map(|message| message.content.content_text_only())
        .collect();
    assert_eq!(text, [first, second, third]);
    assert_eq!(length_stop_recovery_attempts(&session.messages), 2);
    assert!(session.messages.iter().any(|message| message
        .content
        .content_text_only()
        .contains("automatic retries exhausted")));
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn visible_reasoning_length_stop_is_not_deleted_and_resent() {
    let reasoning = "I was still reasoning when the model reached its limit.";
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"reasoning_content":reasoning},"finish_reason":"length"}]})
    );
    let (requests, session, mut events) =
        run_generation_with_replies(&[(200, &body), (200, ANSWER)]).await;
    assert_eq!(requests.len(), 1);

    let mut states_after_finish = Vec::new();
    let mut stream_finished = false;
    let mut emitted_reasoning = false;
    loop {
        let event = match events.try_recv() {
            Ok(raw) => serde_json::from_str::<EventEnvelope>(&raw).unwrap().event,
            Err(broadcast::error::TryRecvError::Empty) => break,
            Err(error) => panic!("lost session events: {error}"),
        };
        match event {
            ChatEvent::StreamDelta {
                ops, ..
            } => {
                emitted_reasoning |= ops
                    .iter()
                    .any(|op| matches!(op, DeltaOp::AppendReasoning { text } if text == reasoning));
            }
            ChatEvent::StreamFinished {
                finish_reason, ..
            } if finish_reason.as_deref() == Some("length") => {
                stream_finished = true;
            }
            ChatEvent::RuntimeUpdated {
                state, ..
            } if stream_finished => states_after_finish.push(state),
            _ => {}
        }
    }
    assert!(emitted_reasoning);
    assert!(!states_after_finish.is_empty());
    assert!(
        states_after_finish
            .iter()
            .all(|state| *state == SessionState::Error),
        "unexpected runtime states after length stop: {states_after_finish:?}"
    );

    let session = session.lock().await;
    assert_eq!(session.runtime.state, SessionState::Error);
    assert!(session.messages.iter().any(|message| message
        .content
        .content_text_only()
        .contains("Send a message to continue")));
    let partial = session
        .messages
        .iter()
        .find(|message| message.role == "assistant")
        .unwrap();
    assert!(partial.content.content_text_only().is_empty());
    assert_eq!(partial.reasoning_content.as_deref(), Some(reasoning));
    assert_eq!(partial.finish_reason.as_deref(), Some("length"));
    assert!(!session
        .messages
        .iter()
        .any(|message| message.tool_call_id == LENGTH_STOP_CONTINUE_MARKER));
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn transient_error_before_output_still_resends() {
    let (requests, session, _) =
        run_generation_with_replies(&[(200, TRANSIENT_EVENT), (200, ANSWER)]).await;
    assert_eq!(requests.len(), 2);
    let session = session.lock().await;
    assert_ne!(session.runtime.state, SessionState::Error);
    assert!(session
        .messages
        .iter()
        .any(|message| message.role == "assistant"
            && message.content.content_text_only() == "answer after retry"));
}

#[test]
fn responses_critical_pressure_synthesis_keeps_original_error_after_output() {
    let base = BaseModelRecord {
        wire_format: crate::llm::WireFormat::OpenaiResponses,
        ..Default::default()
    };
    let messages = [ChatMessage::new("user".into(), "token ".repeat(1000))];
    for partial_output_emitted in [false, true] {
        let error = synthesize_responses_context_cutoff_error_if_needed(
            LlmStreamError::new(RESPONSES_INCOMPLETE_STREAM_ERROR, partial_output_emitted),
            &base,
            &messages,
            100,
            true,
        );
        if partial_output_emitted {
            assert_eq!(error.message, RESPONSES_INCOMPLETE_STREAM_ERROR);
        } else {
            assert!(
                error.message.starts_with(RESPONSES_CONTEXT_CUTOFF_ERROR),
                "{error}"
            );
        }
    }
}
