//! A `chat::queue` test that runs real Python, relocated from `refact-lsp`. Its generation fixture
//! is core's `chat::generation_retry_fixture`; `make_request` is the queue tests' helper.
use std::sync::Arc;

use serde_json::json;

use crate::chat::generation_retry_fixture::{generation_fixture_with_tools, serve_statuses};
use crate::chat::queue::select_next_command;
use crate::chat::types::{ChatCommand, CommandRequest, SessionState};

fn make_request(cmd: ChatCommand) -> CommandRequest {
    CommandRequest {
        author: None,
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
    // The generation fixture is core's: install the Python runtime and the builtin tools it runs.
    crate::install_for_tests();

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
        let mut code =
            format!("await pause(target={{'kind': 'goal'}}, until_ms={until}, push='when_idle')");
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
            crate::chat::queue::command_handlers::handle_queue_command(
                app,
                session.clone(),
                request,
            ),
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
