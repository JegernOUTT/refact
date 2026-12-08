//! A `chat::queue` test that runs real Python, relocated from `refact-lsp` with the parts of the
//! generation fixture (`chat/generation_retry_tests.rs`) and queue test helpers it uses.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use indexmap::IndexMap;
use refact_core::recovery::{RecoveryMode, RecoveryPolicyOverrides};
use refact_privacy::PolicyLoad;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
use crate::chat::queue::select_next_command;
use crate::chat::types::{ChatCommand, ChatSession, CommandRequest, SessionState};
use crate::llm::WireFormat;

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
    session.add_message(crate::chat::prompts::base_system_message());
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

fn make_request(cmd: ChatCommand) -> CommandRequest {
    CommandRequest {
        native_approval_guard: None,
        supervision_guard: None,
        client_request_id: "req-1".into(),
        priority: false,
        command: cmd,
    }
}

#[tokio::test]
#[serial_test::serial(coordination_metrics, runtime_settings)]
async fn python_goal_snooze_ends_only_successful_goal_wake_turns() {
    use crate::chat::goal_monitor::{
        try_apply_goal_nudge, GoalNudgeConfig, GoalNudgeOutcome, GoalNudgeTrigger,
    };
    use std::sync::atomic::Ordering;

    for (automatic, valid_pause, nested_failure, expected_sends) in [
        (true, true, false, 1),
        (false, true, false, 2),
        (true, false, false, 2),
        (true, true, true, 2),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut app, session) =
            generation_fixture_with_tools(listener.local_addr().unwrap(), true).await;
        let project = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(project.path()).unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &app.gcx, &root,
        )
        .await;
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
        session.lock().await.work_project_root = Some(root);
        app.python_tool = Arc::new(crate::python_tool::PythonToolRuntime {
            registry: crate::python_tool::registry::KernelRegistry::new(
                crate::python_tool::registry::WorkerBackend::InThread,
            ),
            ..Default::default()
        });
        let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let until = if valid_pause { now + 300_000 } else { 0 };
        let mut code = format!(
            "await pause(target={{'kind': 'goal'}}, until_ms={until}, push='when_idle')"
        );
        if nested_failure {
            code.push_str("\nawait pause(target={'kind': 'goal'}, until_ms=0)");
        }
        let tool_args = json!({"code": code});
        let chunk = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call-snooze","type":"function","function":{"name":"python","arguments":tool_args.to_string()}}]},"finish_reason":"tool_calls"}]});
        let script = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let (hits, provider) = serve_statuses(
            listener,
            vec![
                (200, None, script),
                (200, None, concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"thinking\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                ).to_owned()),
            ],
        )
        .await;
        let _provider = tokio_util::task::AbortOnDropHandle::new(provider);
        {
            let mut session = session.lock().await;
            session.thread.mode = "agent".into();
            session.thread.code_mode_enabled = Some(true);
            session.install_goal("agent", "monitor the build", true, Default::default());
            if automatic {
                assert!(matches!(
                    try_apply_goal_nudge(
                        &mut session,
                        GoalNudgeTrigger::InlineTurnEnd,
                        now,
                        std::time::Instant::now(),
                        GoalNudgeConfig::default(),
                        None,
                    ),
                    GoalNudgeOutcome::Nudged(_)
                ));
            } else {
                session.enqueue_command(make_request(ChatCommand::Regenerate {}));
            }
        }
        let request = select_next_command(&session)
            .await
            .unwrap()
            .command
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            crate::chat::queue::command_handlers::handle_queue_command(app, session.clone(), request),
        )
        .await
        .expect("the turn should finish");
        let session = session.lock().await;
        let result = session
            .messages
            .iter()
            .find(|message| message.role == "tool" && message.tool_call_id == "call-snooze")
            .expect("the provider tool call must receive a result");
        let result_text = result.content.content_text_only();
        assert_eq!(
            session.goal.as_ref().unwrap().snoozed_until_ms,
            valid_pause.then_some(until),
            "{result_text}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            expected_sends,
            "automatic={automatic}, valid_pause={valid_pause}, goal_wake={}: {result_text}",
            session.goal_wake_turn
        );
        if nested_failure {
            let calls = result.extra["python"]["calls"].as_array().unwrap();
            assert_eq!(result.tool_failed, Some(false));
            assert_eq!(calls[0]["status"], "ok");
            assert_eq!(calls[1]["status"], "failed");
        }
        if expected_sends == 1 {
            assert_eq!(session.runtime.state, SessionState::Idle);
            assert!(session.runtime.error.is_none());
            assert!(session.runtime.recovery.is_none());
            assert!(session
                .messages
                .iter()
                .all(|message| message.role != "error"));
            assert!(session
                .messages
                .iter()
                .any(|message| message.role == "event"
                    && message
                        .content
                        .content_text_only()
                        .contains("Goal pursuit snoozed")));
        } else {
            assert_eq!(session.runtime.state, SessionState::Error);
            assert!(session
                .messages
                .iter()
                .any(|message| message.role == "error"
                    && message
                        .content
                        .content_text_only()
                        .contains("without a usable response")));
        }
    }
}
