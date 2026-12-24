use super::{
    now_ms, request,
    tests::{fixture, Fixture},
    user,
};
use crate::chat::types::{ChatSession, QuestionAnswer};
use refact_chat_api::{FrozenRequestPrefix, QuestionKind, QuestionState};
use refact_work_core::{ApprovalDecision, ApprovalError, PendingApproval};
use std::sync::Arc;
use tokio::sync::Mutex;

async fn parent(fixture: &Fixture, approval_tool: bool) -> Arc<Mutex<ChatSession>> {
    let parent = fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .get("parent")
        .cloned()
        .unwrap();
    let catalog = fixture
        .app
        .tool_registry
        .acquire_tool_catalog("agent", Some("test/model"), None)
        .await;
    let mut session = parent.lock().await;
    session.tool_catalog = Some(catalog);
    let mut names = vec!["shell"];
    if approval_tool {
        names.push("agent_approval");
    }
    session.thread.frozen_request_prefix = Some(FrozenRequestPrefix {
        schema_version: 1,
        code_mode: false,
        created_at: chrono::Utc::now().to_rfc3339(),
        system_prompt: Some("frozen parent".into()),
        tools_canonical: Some(serde_json::json!(names.into_iter().map(|name| {
            serde_json::json!({"type":"function","function":{"name":name,"parameters":{"type":"object"}}})
        }).collect::<Vec<_>>())),
    });
    drop(session);
    parent
}

async fn ready<F: std::future::Future<Output = Result<bool, String>>>(
    fixture: &Fixture,
    future: &mut std::pin::Pin<Box<F>>,
    parent: &Arc<Mutex<ChatSession>>,
) -> PendingApproval {
    let pending = fixture.waiting(future.as_mut()).await;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            assert!(futures::poll!(future.as_mut()).is_pending());
            let session = parent.lock().await;
            if session
                .messages
                .iter()
                .any(|message| message.content.content_text_only().contains(&pending.id))
            {
                break;
            }
            drop(session);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("approval was not routed");
    pending
}

async fn user_answer(
    fixture: &Fixture,
    parent: &Arc<Mutex<ChatSession>>,
    pending: &PendingApproval,
    answer: &str,
) {
    use crate::chat::types::{ChatCommand, CommandRequest};
    use std::sync::atomic::Ordering;
    let running = {
        let mut session = parent.lock().await;
        let set = session
            .pending_questions
            .iter()
            .find(|set| set.questions[0].id == pending.id)
            .unwrap()
            .clone();
        let request = CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "user-approval-answer".into(),
            priority: true,
            command: ChatCommand::AnswerQuestions {
                tool_call_id: set.tool_call_id,
                answers: vec![QuestionAnswer {
                    id: pending.id.clone(),
                    answer: serde_json::json!(answer),
                }],
                asked_at_ms: Some(set.asked_at_ms),
            },
        };
        session.command_queue.push_back(request);
        session.set_runtime_state(crate::chat::types::SessionState::Idle, None);
        session.queue_processor_running.clone()
    };
    running.store(true, Ordering::SeqCst);
    let worker = tokio::spawn(crate::chat::process_command_queue(
        fixture.app.clone(),
        parent.clone(),
        running,
    ));
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            if fixture
                .app
                .questions()
                .pending_for_asker(&fixture.agent_id, chrono::Utc::now())
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("committed user answer did not settle approval question");
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    let submissions = parent.lock().await.submission_projections();
    assert!(submissions.is_empty(), "no turn begins: {submissions:?}");
}

/// Whoever decided, and also when nobody can any more.
#[tokio::test]
async fn the_user_is_asked_no_longer_than_the_approval_lives() {
    for end in ["decided elsewhere", "expired", "child stopped"] {
        let fixture = fixture().await;
        let parent = parent(&fixture, false).await;
        let call = fixture.call("shell");
        let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
        let pending = ready(&fixture, &mut future, &parent).await;
        let mut events = parent.lock().await.subscribe();
        let approvals = &fixture.app.agent_approvals;
        match end {
            "decided elsewhere" => {
                let generation = pending.run_generation;
                approvals
                    .decide("parent", generation, &pending.id, false, now_ms())
                    .unwrap();
                assert!(!future.await.unwrap());
            }
            "expired" => {
                approvals.expire(pending.expires_at);
                assert_ne!(future.await, Ok(true));
            }
            _ => drop(future),
        }
        let withdrawn = async {
            loop {
                let event = events.recv().await.unwrap();
                let event: serde_json::Value = serde_json::from_str(&event).unwrap();
                if event["type"] == "snapshot" {
                    break event["pending_questions"][0]["status"].clone();
                }
            }
        };
        let status = tokio::time::timeout(std::time::Duration::from_secs(15), withdrawn).await;
        assert_eq!(status.expect(end), "cancelled", "{end}");
        assert!(fixture.ccx.lock().await.approved_executions.is_empty());
    }
}

/// Child agents go on after Stop. Either the question of one that waits stays open, or its wait ends as
/// well: otherwise nobody can answer, and the child waits until the approval expires.
#[tokio::test]
async fn the_stop_of_a_prompt_leaves_no_child_waiting_for_an_answer_nobody_can_give() {
    use tower::ServiceExt;
    let limit = std::time::Duration::from_secs(15);
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    parent.lock().await.begin_prompt_for_test("p1");
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
    let pending = fixture.waiting_for_decision(future.as_mut()).await;

    let stop = axum::http::Request::delete("/v1/chats/parent/queue/p1?scope=prompt")
        .body(axum::body::Body::empty())
        .unwrap();
    let router = crate::http::routers::make_refact_http_server(fixture.app.clone());
    let response = tokio::time::timeout(limit, router.oneshot(stop)).await;
    let response = response.expect("the stop hangs").unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);

    // A stop that ends the wait of the child has the time to do so.
    let wait = std::time::Duration::from_secs(2);
    let ended = tokio::time::timeout(wait, future.as_mut()).await.is_ok();
    let status = parent.lock().await.pending_questions[0].status.clone();
    let waits_for = pending.expires_at.saturating_sub(now_ms()) / 1000;
    assert!(
        ended || status == crate::chat::types::PendingQuestionStatus::Pending,
        "the question is {status:?}, but the child waits {waits_for} s more for its answer"
    );
}

/// A question that has outlived its approval refuses the first answer, and asks no more.
#[tokio::test]
async fn an_answer_that_decides_nothing_ends_the_question() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    parent
        .lock()
        .await
        .register_pending_questions(crate::chat::types::PendingQuestionSet {
            tool_call_id: "agent-approval:gone".into(),
            questions: vec![crate::chat::types::PendingQuestion {
                id: "gone".into(),
                question_type: "single_select".into(),
                text: "Run it?".into(),
                options: Some(vec!["approve".into(), "reject".into()]),
            }],
            asked_at_ms: 7,
            status: crate::chat::types::PendingQuestionStatus::Pending,
            answers: vec![],
            resolution_id: None,
            response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
            response: None,
            turn_client: None,
        })
        .unwrap();
    let answer = serde_json::json!({
        "type":"submit_question_response", "client_request_id":"late",
        "tool_call_id":"agent-approval:gone", "asked_at_ms":7,
        "response":{"answers":[{"id":"gone","disposition":"answered","answer":"approve"}]}
    });
    let response = crate::chat::handle_v1_chat_command(
        axum::extract::State(fixture.app.clone()),
        axum::extract::Path("parent".into()),
        hyper::body::Bytes::from(answer.to_string()),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(
        parent.lock().await.pending_questions[0].status,
        crate::chat::types::PendingQuestionStatus::Cancelled
    );
}

#[tokio::test]
async fn approval_for_parent_without_agent_approval_escalates_to_user_immediately() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    let mut notifications = fixture
        .app
        .gcx
        .notification_events_tx
        .as_ref()
        .unwrap()
        .subscribe();
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    let questions = fixture
        .app
        .questions()
        .pending_for_asker(&fixture.agent_id, chrono::Utc::now());
    assert_eq!(questions.len(), 1);
    assert_eq!(
        questions[0].answerer, "user",
        "approval must not wait on an incapable parent"
    );
    assert_eq!(questions[0].kind, QuestionKind::PermissionEscalation);
    let queue = fixture.app.attention().queue(chrono::Utc::now());
    assert_eq!(queue.waiting.len(), 1);
    assert_eq!(
        queue.waiting[0].priority,
        crate::attention::AttentionPriority::Blocking
    );
    assert!(queue.waiting[0].presented);
    assert!(matches!(notifications.try_recv().unwrap(),
        refact_chat_api::NotificationEvent::AskQuestions { chat_id, questions, .. }
        if chat_id == "parent" && questions[0].id == pending.id
    ));
    assert!(parent.lock().await.messages.iter().any(|message| {
        message
            .content
            .content_text_only()
            .contains("Escalated to the user because the parent session cannot answer")
    }));
    assert!(fixture
        .app
        .agents
        .get_any(&fixture.agent_id)
        .await
        .unwrap()
        .progress
        .unwrap()
        .contains("Waiting for user"));
    assert!(fixture.ccx.lock().await.approved_executions.is_empty());
    assert!(fixture
        .app
        .questions()
        .answer(
            &questions[0].id,
            "parent",
            "approve".into(),
            chrono::Utc::now(),
        )
        .is_err());
    user_answer(&fixture, &parent, &pending, "reject").await;
    assert!(!future.await.unwrap());
    assert!(!fixture.dir.path().join("approval.txt").exists());
}

#[tokio::test]
async fn custom_approve_text_and_skips_never_grant_command_permission() {
    for disposition in ["custom", "skipped"] {
        let fixture = fixture().await;
        let parent = parent(&fixture, false).await;
        let call = fixture.call("shell");
        let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
        let pending = ready(&fixture, &mut future, &parent).await;
        let set = parent.lock().await.pending_questions[0].clone();
        let mut item = serde_json::json!({"id":pending.id,"disposition":disposition});
        if disposition == "custom" {
            item["answer"] = serde_json::json!("approve");
        }
        let response = crate::chat::handle_v1_chat_command(
            axum::extract::State(fixture.app.clone()),
            axum::extract::Path("parent".into()),
            hyper::body::Bytes::from(serde_json::json!({
                "type":"submit_question_response", "client_request_id":format!("nonconsent-{disposition}"),
                "tool_call_id":set.tool_call_id, "asked_at_ms":set.asked_at_ms,
                "response":{"answers":[item],"overall_comments":"not granting permission"}
            }).to_string()),
        ).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(!future.await.unwrap());
        let target = crate::agents::approval_target::ApprovalTarget::resolve(
            &fixture.app,
            &pending.child_work_id,
        )
        .await
        .unwrap();
        let child = fixture
            .app
            .chat
            .sessions
            .read()
            .await
            .get(&target.chat_id)
            .cloned()
            .unwrap();
        assert!(child.lock().await.messages.iter().any(|message| {
            message
                .content
                .content_text_only()
                .contains("not granting permission")
                && message.content.content_text_only().contains(disposition)
        }));
        assert!(fixture.ccx.lock().await.approved_executions.is_empty());
        assert!(!fixture.dir.path().join("approval.txt").exists());
        assert!(matches!(
            fixture.app.agent_approvals.consume_user_once(
                "parent",
                &pending.id,
                pending.run_generation,
                &set.tool_call_id,
                now_ms(),
            ),
            Err(ApprovalError::NotApproved | ApprovalError::AlreadyDecided)
        ));
    }
}

#[tokio::test]
async fn a_spoken_answer_never_settles_a_command_approval() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    let set = parent.lock().await.pending_questions[0].clone();
    let refused = crate::chat::handle_v1_chat_command(
        axum::extract::State(fixture.app.clone()),
        axum::extract::Path("parent".into()),
        hyper::body::Bytes::from(serde_json::json!({
            "type":"submit_question_response",
            "client_request_id":format!("{}spoken", crate::chat::delivery::VOICE_ANSWER_PREFIX),
            "tool_call_id":set.tool_call_id, "asked_at_ms":set.asked_at_ms,
            "response":{"answers":[{"id":pending.id,"disposition":"answered","answer":"approve"}],
                        "overall_comments":""}
        }).to_string()),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.status_code, axum::http::StatusCode::FORBIDDEN);
    assert!(futures::poll!(future.as_mut()).is_pending());
    assert_eq!(
        parent.lock().await.pending_questions[0].status,
        crate::chat::types::PendingQuestionStatus::Pending
    );
    user_answer(&fixture, &parent, &pending, "reject").await;
    assert!(!future.await.unwrap());
    assert!(fixture.ccx.lock().await.approved_executions.is_empty());
    assert!(!fixture.dir.path().join("approval.txt").exists());
}

async fn assert_stale_user_answer(
    fixture: &Fixture,
    parent: &Arc<Mutex<ChatSession>>,
    pending: &PendingApproval,
) {
    let contract = fixture
        .app
        .questions()
        .pending_for_asker(&fixture.agent_id, chrono::Utc::now())
        .pop()
        .unwrap();
    let set = parent.lock().await.pending_questions[0].clone();
    let response = crate::chat::handle_v1_chat_command(
        axum::extract::State(fixture.app.clone()),
        axum::extract::Path("parent".into()),
        hyper::body::Bytes::from(
            serde_json::json!({
                "client_request_id":"stale-user-answer", "type":"answer_questions",
                "tool_call_id":set.tool_call_id, "asked_at_ms":set.asked_at_ms,
                "answers":[{"id":pending.id,"answer":"approve"}],
            })
            .to_string(),
        ),
    )
    .await
    .unwrap();
    let settled = fixture.app.questions().get(&contract.id).unwrap();
    assert_eq!(
        settled.state,
        QuestionState::Withdrawn,
        "stale child approval must be withdrawn before recording the user answer"
    );
    assert_eq!(settled.answer, None);
    assert_eq!(settled.answered_at, None);
    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body["error"],
        "approval no longer pending: the child run ended or was replaced; nothing was approved"
    );
    assert_eq!(
        fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
        Err(ApprovalError::NotApproved)
    );
    assert_eq!(
        fixture.app.agent_approvals.consume_user_once(
            "parent",
            &pending.id,
            pending.run_generation,
            &set.tool_call_id,
            now_ms(),
        ),
        Err(ApprovalError::NotApproved)
    );
    assert!(fixture.ccx.lock().await.approved_executions.is_empty());
    assert!(!fixture.dir.path().join("approval.txt").exists());
    assert_eq!(fixture.app.attention().blocked_runs(&contract.id), 0);
    assert!(fixture
        .app
        .attention()
        .questions_for_waiter(&fixture.agent_id)
        .is_empty());
    let session = parent.lock().await;
    let set = &session.pending_questions[0];
    assert_eq!(
        set.status,
        crate::chat::types::PendingQuestionStatus::Cancelled
    );
    assert!(set.answers.is_empty());
    assert_eq!(set.resolution_id, None);
    assert!(session.messages.iter().any(|message| {
        message.extra.get("event").is_some_and(|event| {
            event["payload"]["state"] == "withdrawn"
                && event["payload"]["reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.is_empty())
        })
    }));
}

#[tokio::test]
async fn user_answer_after_child_terminal_is_refused_before_settling() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    fixture
        .app
        .agents
        .mark_failed(&fixture.agent_id, "child ended".into())
        .await
        .unwrap();
    assert_stale_user_answer(&fixture, &parent, &pending).await;
    assert!(future.await.is_err());
    assert!(fixture.ccx.lock().await.approved_executions.is_empty());
    assert_eq!(
        fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
        Ok(ApprovalDecision::Cancelled)
    );
}

#[tokio::test]
async fn user_answer_after_card_replacement_is_refused() {
    let fixture = super::tests::board_fixture().await;
    let parent = parent(&fixture, false).await;
    let child_id = fixture.ccx.lock().await.chat_id.clone();
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "board approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    crate::tasks::storage::update_board_atomic(fixture.app.gcx.clone(), "approval-task", |board| {
        board.get_card_mut("card").unwrap().agent_chat_id = Some("replacement".into());
        Ok(())
    })
    .await
    .unwrap();
    assert_stale_user_answer(&fixture, &parent, &pending).await;
    assert!(future.await.is_err());
    assert!(fixture.ccx.lock().await.approved_executions.is_empty());
    crate::tasks::admission::end(&child_id).await;
}

#[tokio::test]
async fn user_answer_after_child_generation_changes_is_refused() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    let terminal = fixture
        .app
        .agents
        .mark_failed(&fixture.agent_id, "old run ended".into())
        .await
        .unwrap();
    fixture
        .app
        .agents
        .reopen(&fixture.agent_id, "parent", terminal.change_seq, false)
        .await
        .unwrap();
    let current = fixture
        .app
        .agents
        .mark_running(&fixture.agent_id, "replacement-child-chat".into())
        .await
        .unwrap();
    assert_ne!(current.run_generation, pending.run_generation);
    assert_stale_user_answer(&fixture, &parent, &pending).await;
    assert!(future.await.is_err());
    assert!(fixture.ccx.lock().await.approved_executions.is_empty());
}

#[tokio::test]
async fn approval_for_parent_with_agent_approval_still_goes_to_parent() {
    let fixture = fixture().await;
    let parent = parent(&fixture, true).await;
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    let question = fixture.app.questions().get(&pending.id).unwrap();
    assert_eq!(question.answerer, "parent");
    assert!(fixture
        .app
        .attention()
        .queue(chrono::Utc::now())
        .waiting
        .is_empty());
    assert!(parent.lock().await.pending_questions.is_empty());
    assert!(fixture
        .app
        .agents
        .get_any(&fixture.agent_id)
        .await
        .unwrap()
        .progress
        .unwrap()
        .contains("Waiting for parent parent"));
    fixture
        .app
        .agent_approvals
        .decide(
            "parent",
            pending.run_generation,
            &pending.id,
            false,
            now_ms(),
        )
        .unwrap();
    assert!(!future.await.unwrap());
}

async fn start_parent_runner(fixture: &Fixture) -> String {
    use crate::agents::types::{BgAgentKind, CreateAgentRequest};

    let app = &fixture.app;
    let (runner, _, _) = app
        .agents
        .create(CreateAgentRequest {
            parent_chat_id: "grandparent".into(),
            parent_root_chat_id: Some("grandparent".into()),
            parent_tool_call_id: None,
            kind: BgAgentKind::Subagent,
            config_name: "test".into(),
            title: "parent runner".into(),
            prompt: "test".into(),
            target_files: vec![],
            model: "test/model".into(),
            model_type: None,
            goal_summary: None,
            plan_present: false,
            worktree_id: None,
            worktree_branch: None,
        })
        .await
        .unwrap();
    app.agents
        .mark_running(&runner.agent_id, "parent".into())
        .await
        .unwrap();
    runner.agent_id
}

#[tokio::test]
async fn approval_notice_stays_in_the_live_parent_runner_queue() {
    use refact_core::chat_types::{PendingDelivery, PushMode};

    let fixture = fixture().await;
    let parent = parent(&fixture, true).await;
    let app = &fixture.app;
    let runner_id = start_parent_runner(&fixture).await;
    app.agents
        .enqueue_delivery(
            &runner_id,
            PendingDelivery::with_id(
                "older-runner-message",
                vec![crate::call_validation::ChatMessage::new(
                    "user".into(),
                    "older".into(),
                )],
                PushMode::Append,
                "test",
                false,
            ),
        )
        .await
        .unwrap();

    let call = fixture.call("shell");
    let mut approval = Box::pin(request(app, &fixture.ccx, &call, "needs approval"));
    let pending = fixture.waiting(approval.as_mut()).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            assert!(futures::poll!(approval.as_mut()).is_pending());
            let session = parent.lock().await;
            if session.runner_pending_deliveries.len() == 2 {
                assert!(!session
                    .messages
                    .iter()
                    .any(|message| { message.content.content_text_only().contains(&pending.id) }));
                break;
            }
            drop(session);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("approval must reach the live runner queue");

    let mut state = parent.lock().await;
    assert_eq!(state.pending_deliveries_for_snapshot().len(), 1);
    let notice = &state.runner_pending_deliveries[1];
    assert_eq!(notice.push, PushMode::Append);
    assert_eq!(notice.source, crate::agents::push::NOTICE_APPROVAL);
    let route = notice.route.as_ref().unwrap();
    assert_eq!(route.kind, "approval_request");
    assert_eq!(route.question_id.as_ref(), Some(&pending.id));
    assert_eq!(route.from.chat_id, "subchat-approval-test");
    assert_eq!(route.from.agent_id.as_ref(), Some(&fixture.agent_id));
    assert_eq!(route.to.chat_id, "parent");
    assert_eq!(route.to.agent_id.as_ref(), Some(&runner_id));
    assert!(notice.preview_text().contains(&route.from.alias));
    assert!(notice.wake);
    let notice_id = notice.id.clone();
    state.set_runtime_state(crate::chat::types::SessionState::Idle, None);
    let lease = state
        .claim_runner(
            "parent-delivery".into(),
            app.agents.abort_flag(&runner_id).await.unwrap(),
        )
        .unwrap();
    let mut messages = Vec::new();
    assert!(crate::subchat::append_authorized_runner_batch(
        app,
        &runner_id,
        "parent",
        Some(&lease),
        Some((&parent, &state)),
        true,
        true,
        &mut messages,
    )
    .await
    .unwrap());
    let ids = messages
        .iter()
        .filter_map(refact_core::chat_types::delivery_id_of_message)
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["older-runner-message", notice_id.as_str()]);
    assert!(messages[1]
        .content
        .content_text_only()
        .contains(&pending.id));
    assert!(!crate::subchat::append_authorized_runner_batch(
        app,
        &runner_id,
        "parent",
        Some(&lease),
        Some((&parent, &state)),
        true,
        false,
        &mut messages,
    )
    .await
    .unwrap());
    assert_eq!(messages.len(), 2);
    drop(state);
    app.agent_approvals
        .decide(
            "parent",
            pending.run_generation,
            &pending.id,
            false,
            now_ms(),
        )
        .unwrap();
    assert!(!approval.await.unwrap());
}

#[tokio::test]
async fn replacement_after_runner_preflight_does_not_accept_the_approval() {
    use crate::agents::delivery::BEFORE_BOUND_RUNNER_ENQUEUE;
    use tokio::sync::Notify;
    use tokio::time::{timeout, Duration};

    let fixture = fixture().await;
    let original = parent(&fixture, true).await;
    let runner = start_parent_runner(&fixture).await;
    let app = &fixture.app;
    let call = fixture.call("shell");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut approval = Box::pin(BEFORE_BOUND_RUNNER_ENQUEUE.scope(
        (entered.clone(), release.clone()),
        request(app, &fixture.ccx, &call, "needs approval"),
    ));
    let pending = fixture.waiting(approval.as_mut()).await;
    timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut approval => panic!("approval ended before enqueue: {result:?}"),
            _ = entered.notified() => {},
        }
    })
    .await
    .unwrap();
    assert!(app.agents.pending_deliveries(&runner).await.is_empty());
    let replacement = Arc::new(Mutex::new(ChatSession::new("parent".into())));
    app.chat
        .sessions
        .write()
        .await
        .insert("parent".into(), replacement.clone());
    release.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(10), approval)
            .await
            .unwrap()
            .unwrap_err(),
        "chat lifecycle changed"
    );
    assert!(app.agents.pending_deliveries(&runner).await.is_empty());
    assert!(original.lock().await.runner_pending_deliveries.is_empty());
    assert!(replacement
        .lock()
        .await
        .runner_pending_deliveries
        .is_empty());
    assert_eq!(
        app.agent_approvals.wait_now(&pending.id, now_ms()),
        Ok(ApprovalDecision::Cancelled)
    );
}

#[tokio::test]
async fn runner_approval_queue_update_does_not_expose_notice_to_replacement_parent() {
    use crate::agents::delivery::BEFORE_RUNNER_QUEUE_PUBLICATION;
    use tokio::sync::Notify;
    use tokio::time::{timeout, Duration};

    let fixture = fixture().await;
    let original = parent(&fixture, true).await;
    let runner_id = start_parent_runner(&fixture).await;
    let app = &fixture.app;
    let call = fixture.call("shell");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut approval = Box::pin(BEFORE_RUNNER_QUEUE_PUBLICATION.scope(
        (entered.clone(), release.clone()),
        request(app, &fixture.ccx, &call, "needs approval"),
    ));
    let pending = fixture.waiting(approval.as_mut()).await;
    timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut approval => panic!("approval ended before runner publication: {result:?}"),
            _ = entered.notified() => {},
        }
    })
    .await
    .expect("approval must be accepted by the runner before replacing the session");

    let queued = app.agents.pending_deliveries(&runner_id).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].source, crate::agents::push::NOTICE_APPROVAL);
    assert!(original.lock().await.runner_pending_deliveries.is_empty());
    let replacement = Arc::new(Mutex::new(ChatSession::new("parent".into())));
    let replacement_incarnation = replacement.lock().await.delivery_save_id;
    app.chat
        .sessions
        .write()
        .await
        .insert("parent".into(), replacement.clone());
    app.agent_approvals
        .decide(
            "parent",
            pending.run_generation,
            &pending.id,
            false,
            now_ms(),
        )
        .unwrap();
    release.notify_one();
    let _ = timeout(Duration::from_secs(10), approval)
        .await
        .expect("approval should settle after the queue publication gate opens");

    assert!(
        replacement
            .lock()
            .await
            .runner_pending_deliveries
            .iter()
            .all(|delivery| delivery.id != queued[0].id),
        "replacement parent observed the previous owner's queued approval",
    );
    crate::agents::delivery::publish_runner_queue(app, &runner_id).await;
    assert!(
        replacement
            .lock()
            .await
            .runner_pending_deliveries
            .iter()
            .all(|delivery| delivery.id != queued[0].id),
        "an independent queue refresh exposed the stale approval",
    );
    let deliveries = app
        .agents
        .apply_session_deliveries(&runner_id, true, false, replacement_incarnation, Ok)
        .await
        .unwrap();
    assert!(deliveries.is_empty());
    let ended = app
        .agents
        .mark_failed(&runner_id, "parent run stopped".into())
        .await
        .unwrap();
    app.agents
        .reopen(&runner_id, "grandparent", ended.change_seq, false)
        .await
        .unwrap();
    assert!(app.agents.pending_deliveries(&runner_id).await.is_empty());
    assert_eq!(
        app.agents.delivery_status(&runner_id, &queued[0].id).await,
        refact_chat_api::DeliveryStatus::Failed
    );
}

#[tokio::test]
async fn replacement_parent_does_not_receive_the_old_approval_notice() {
    use std::time::Duration;
    use tokio::sync::Notify;

    let fixture = fixture().await;
    let original = parent(&fixture, true).await;
    let call = fixture.call("shell");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut approval = Box::pin(super::BEFORE_PARENT_APPROVAL_NOTICE.scope(
        (entered.clone(), release.clone()),
        request(&fixture.app, &fixture.ccx, &call, "needs approval"),
    ));
    let pending = fixture.waiting(approval.as_mut()).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut approval => panic!("approval ended before notice dispatch: {result:?}"),
            _ = entered.notified() => {},
        }
    })
    .await
    .expect("approval must reach notice dispatch");

    let replacement = Arc::new(Mutex::new(ChatSession::new("parent".into())));
    let processor = replacement.lock().await.queue_processor_running.clone();
    processor.store(true, std::sync::atomic::Ordering::Relaxed);
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert("parent".into(), replacement.clone());
    let mut events = replacement.lock().await.subscribe();
    release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut approval => result,
            event = events.recv() => {
                let raw = event.unwrap();
                assert!(!raw.contains(&pending.id), "replacement parent received the old approval notice");
                panic!("unexpected replacement parent event");
            },
        }
    })
    .await
    .expect("stale approval should refuse rather than waiting for a decision");
    assert!(result.is_err(), "{result:?}");
    for session in [original, replacement] {
        let session = session.lock().await;
        assert!(!session
            .messages
            .iter()
            .any(|message| { message.content.content_text_only().contains(&pending.id) }));
        assert!(session.pending_deliveries_for_snapshot().is_empty());
    }
    assert_eq!(
        fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
        Ok(ApprovalDecision::Cancelled),
    );
    assert!(fixture
        .app
        .questions()
        .pending_for_asker(&fixture.agent_id, chrono::Utc::now())
        .is_empty());
}

#[tokio::test]
async fn parent_replaced_at_approval_settlement_cannot_grant_the_old_request() {
    let fixture = fixture().await;
    let parent = parent(&fixture, true).await;
    let call = fixture.call("shell");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut future = Box::pin(super::BEFORE_APPROVAL_SETTLEMENT.scope(
        (entered.clone(), release.clone()),
        request(&fixture.app, &fixture.ccx, &call, "needs approval"),
    ));
    let pending = ready(&fixture, &mut future, &parent).await;
    let ledger = &fixture.app.agent_approvals;
    ledger
        .decide(
            "parent",
            pending.run_generation,
            &pending.id,
            true,
            now_ms(),
        )
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            result = &mut future => panic!("approval settled before the test barrier: {result:?}"),
            _ = entered.notified() => {},
        }
    })
    .await
    .expect("decision must reach settlement");
    let replacement = Arc::new(Mutex::new(ChatSession::new("parent".into())));
    fixture
        .app
        .chat
        .sessions
        .write()
        .await
        .insert("parent".into(), replacement);
    release.notify_one();

    assert_eq!(
        future.await.unwrap_err(),
        "parent session changed before recording approval"
    );
    assert!(fixture.ccx.lock().await.approved_executions.is_empty());
    assert!(
        ledger
            .consume(&pending.id, &call.id, &pending.args, now_ms())
            .is_ok(),
        "refusal must leave the ledger entry unconsumed"
    );
}

#[tokio::test]
async fn escalated_approval_is_never_auto_approved() {
    for answer in ["approve", "expire"] {
        let fixture = fixture().await;
        let parent = parent(&fixture, false).await;
        let call = fixture.call("shell");
        let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
        let pending = ready(&fixture, &mut future, &parent).await;
        let question = fixture
            .app
            .questions()
            .pending_for_asker(&fixture.agent_id, chrono::Utc::now())
            .pop()
            .unwrap();
        assert_eq!(question.default_answer, None);
        assert_eq!(
            fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
            Err(ApprovalError::NotApproved)
        );
        assert!(futures::poll!(future.as_mut()).is_pending());
        assert!(fixture.ccx.lock().await.approved_executions.is_empty());
        assert!(!fixture.dir.path().join("approval.txt").exists());
        if answer == "approve" {
            user_answer(&fixture, &parent, &pending, answer).await;
            assert!(future.await.unwrap());
            assert!(fixture
                .ccx
                .lock()
                .await
                .approved_executions
                .contains_key(&call.id));
        } else {
            fixture
                .app
                .questions()
                .expire(question.expires_at.unwrap() + chrono::Duration::seconds(1));
            assert!(!future.await.unwrap());
            assert_eq!(
                fixture.app.questions().get(&question.id).unwrap().state,
                QuestionState::Expired
            );
            assert_eq!(
                fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
                Ok(ApprovalDecision::Rejected)
            );
            assert!(fixture.ccx.lock().await.approved_executions.is_empty());
        }
        assert!(!fixture.dir.path().join("approval.txt").exists());
    }
}

#[tokio::test]
async fn capability_check_uses_frozen_tools_then_active_catalog_and_command_allowlist() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    let mut session = parent.lock().await;
    assert!(!user::parent_can_answer(&session));
    session.thread.frozen_request_prefix = None;
    assert!(user::parent_can_answer(&session));
    session.active_command.allowed_tools = vec!["shell".into()];
    assert!(!user::parent_can_answer(&session));
    session.active_command.allowed_tools.clear();
    let mut catalog = session.tool_catalog.as_ref().unwrap().as_ref().clone();
    catalog
        .index
        .tools
        .retain(|tool| tool.name != "agent_approval");
    session.tool_catalog = Some(Arc::new(catalog));
    assert!(!user::parent_can_answer(&session));
    session.tool_catalog = None;
    assert!(user::parent_can_answer(&session));
}

#[tokio::test]
async fn code_mode_approval_routing_respects_execution_catalog_and_mandatory_human() {
    for (mandatory, idle) in [(false, false), (false, true), (true, false)] {
        let fixture = fixture().await;
        let parent = parent(&fixture, false).await;
        {
            let mut session = parent.lock().await;
            session.thread.code_mode_enabled = Some(true);
            let prefix = session.thread.frozen_request_prefix.as_mut().unwrap();
            prefix.code_mode = true;
            prefix.tools_canonical =
                Some(serde_json::json!([{"type":"function","function":{"name":"python"}}]));
            assert!(user::parent_can_answer(&session));
            if idle {
                session.runtime.state = crate::chat::types::SessionState::Idle;
                session.tool_catalog = None;
            }
        }
        let reason = if mandatory {
            crate::chat::tools::PROTECTED_CONFIG_APPROVAL
        } else {
            "mode policy: ask"
        };
        let call = fixture.call("shell");
        let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, reason));
        let pending = ready(&fixture, &mut future, &parent).await;
        assert_eq!(pending.requires_human, mandatory);
        let session = parent.lock().await;
        if mandatory {
            assert_eq!(session.pending_questions[0].questions[0].id, pending.id);
            assert!(session.messages.iter().any(|message| message
                .content
                .content_text_only()
                .contains("Waiting for the user")));
        } else {
            assert!(session.pending_questions.is_empty());
            assert!(session.messages.iter().any(|message| message
                .content
                .content_text_only()
                .contains("Use agent_approval")));
        }
    }
}

#[tokio::test]
async fn board_child_approval_reaches_user_and_preserves_run_binding() {
    let fixture = super::tests::board_fixture().await;
    let parent = parent(&fixture, false).await;
    let child_id = fixture.ccx.lock().await.chat_id.clone();
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "board approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    assert_eq!(pending.child_work_id, fixture.agent_id);
    assert_eq!(pending.run_generation, fixture.generation);
    let child = fixture
        .app
        .chat
        .sessions
        .read()
        .await
        .get(&child_id)
        .cloned()
        .unwrap();
    assert!(child.lock().await.messages.iter().any(|message| {
        message
            .content
            .content_text_only()
            .contains("Waiting for user command approval")
    }));
    user_answer(&fixture, &parent, &pending, "approve").await;
    assert!(future.await.unwrap());
    assert!(fixture
        .ccx
        .lock()
        .await
        .approved_executions
        .contains_key(&call.id));
    assert!(!fixture.dir.path().join("approval.txt").exists());
    crate::tasks::admission::end(&child_id).await;
}

/// Most modes have helpers but not `agent_approval`, which is why the user is asked. The user's yes
/// does not need the tool. The model that lacks it still cannot approve anything.
#[tokio::test]
async fn the_user_can_approve_where_the_parent_cannot() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    let design = fixture
        .app
        .tool_registry
        .acquire_tool_catalog("design", Some("test/model"), None)
        .await;
    {
        let mut session = parent.lock().await;
        session.thread.mode = "design".into();
        session.thread.frozen_request_prefix = None;
        session.tool_catalog = Some(design);
    }
    let call = fixture.call("shell");
    let mut future = Box::pin(request(
        &fixture.app,
        &fixture.ccx,
        &call,
        "mode policy: ask",
    ));
    let pending = ready(&fixture, &mut future, &parent).await;
    assert_eq!(parent.lock().await.pending_questions.len(), 1);

    let args = serde_json::json!({"action": "approve", "request_id": pending.id});
    let args = args.as_object().unwrap().clone().into_iter().collect();
    let context = crate::at_commands::at_commands::AtCommandsContext::new_from_app(
        fixture.app.clone(),
        4096,
        1,
        false,
        vec![],
        "parent".into(),
        None,
        "test/model".into(),
        None,
        None,
    )
    .await;
    let mut tool = crate::tools::tool_agent_approval::ToolAgentApproval {
        config_path: String::new(),
    };
    let refused = crate::tools::tools_description::Tool::tool_execute(
        &mut tool,
        Arc::new(Mutex::new(context)),
        &format!("agent-approval:{}", pending.id),
        &args,
    )
    .await;
    assert!(refused.unwrap_err().contains("not authorized to approve"));

    user_answer(&fixture, &parent, &pending, "approve").await;
    assert_eq!(future.await, Ok(true));
    let approved = &fixture.ccx.lock().await.approved_executions;
    assert!(approved.contains_key(&call.id));
}

#[tokio::test]
async fn escalated_user_approval_cannot_override_parent_tool_denial() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    parent.lock().await.active_command.allowed_tools = vec!["cat".into()];
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    user_answer(&fixture, &parent, &pending, "approve").await;
    assert!(future.await.unwrap_err().contains("not authorized"));
    assert!(fixture.ccx.lock().await.approved_executions.is_empty());
    assert!(!fixture.dir.path().join("approval.txt").exists());
}

#[tokio::test]
async fn escalated_user_answer_bypasses_busy_parent_without_interrupting_it() {
    let fixture = fixture().await;
    let parent = parent(&fixture, false).await;
    let call = fixture.call("shell");
    let mut future = Box::pin(request(&fixture.app, &fixture.ccx, &call, "needs approval"));
    let pending = ready(&fixture, &mut future, &parent).await;
    let set = parent.lock().await.pending_questions[0].clone();
    assert_eq!(
        parent.lock().await.runtime.state,
        crate::chat::types::SessionState::Generating
    );
    let body = serde_json::json!({
        "client_request_id":"busy-parent-answer", "type":"answer_questions",
        "tool_call_id":set.tool_call_id, "asked_at_ms":set.asked_at_ms,
        "answers":[{"id":pending.id,"answer":"approve"}],
    });
    for invalid in ["answer", "instance"] {
        let mut invalid_body = body.clone();
        invalid_body["client_request_id"] = serde_json::json!(format!("invalid-{invalid}"));
        if invalid == "answer" {
            invalid_body["answers"][0]["answer"] = "yes".into();
        } else {
            invalid_body["asked_at_ms"] = serde_json::json!(set.asked_at_ms + 1);
        }
        let response = crate::chat::handle_v1_chat_command(
            axum::extract::State(fixture.app.clone()),
            axum::extract::Path("parent".into()),
            hyper::body::Bytes::from(invalid_body.to_string()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(
            fixture.app.agent_approvals.wait_now(&pending.id, now_ms()),
            Err(ApprovalError::NotApproved)
        );
    }
    let response = crate::chat::handle_v1_chat_command(
        axum::extract::State(fixture.app.clone()),
        axum::extract::Path("parent".into()),
        hyper::body::Bytes::from(body.to_string()),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(
        parent.lock().await.runtime.state,
        crate::chat::types::SessionState::Generating
    );
    assert!(parent.lock().await.command_queue.is_empty());
    assert!(future.await.unwrap());
    assert!(fixture
        .ccx
        .lock()
        .await
        .approved_executions
        .contains_key(&call.id));
    assert!(!fixture.dir.path().join("approval.txt").exists());
}
