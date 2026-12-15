//! Spawn admission through the board tools: a single spawn and a batch spawn wait for the planner,
//! then dispatch once. Moved from the tests of `refact_lsp::tools::tool_task_restart_agent` because
//! the batch spawn tool and the chat-summary inspector live in this crate.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;
use uuid::Uuid;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ContextEnum;
use crate::tasks::storage;
use crate::tools::tool_task_restart_agent::ToolTaskRestartAgent;
use crate::tools::tools_description::Tool;

#[tokio::test]
async fn admitted_single_and_batch_wait_for_planner_then_dispatch_once() {
    for batch in [false, true] {
        exercise_pre_session_admission(batch, false).await;
    }
}

#[tokio::test]
async fn cancelled_pre_session_claim_restarts_fresh_without_old_trajectory() {
    exercise_pre_session_admission(false, true).await;
}

async fn exercise_pre_session_admission(batch: bool, cancel: bool) {
    use crate::tasks::test_fixtures::{await_started, setup_repo_task, RecordingFacade};
    use crate::tools::tool_task_batch::ToolSpawnAgentsBatch;
    use crate::tools::tool_task_spawn_agent::ToolTaskSpawnAgent;
    let (gcx, _temp, source) = setup_repo_task().await;
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models
        .insert("test/model".into(), Arc::new(Default::default()));
    crate::global_context::tests::install_stamped_caps(
        &gcx,
        Arc::new(caps),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .await;
    let planner = Uuid::new_v4().to_string();
    let meta = refact_chat_api::TaskMeta {
        task_id: "task-1".into(),
        role: "planner".into(),
        agent_id: None,
        card_id: None,
        planner_chat_id: Some(planner.clone()),
    };
    let mut session = crate::chat::types::ChatSession::new(planner.clone());
    session.work_project_root = Some(source.clone());
    session.thread.task_meta = Some(meta.clone());
    session.thread.model = "test/model".into();
    let session = Arc::new(AMutex::new(session));
    gcx.chat_sessions
        .write()
        .await
        .insert(planner.clone(), session.clone());
    storage::update_board_atomic(gcx.clone(), "task-1", |board| {
        board.owner_chat_id = Some(planner.clone());
        Ok(())
    })
    .await
    .unwrap();
    let mut app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    app.work_scheduler = Arc::new(refact_work_core::AdmissionScheduler::new(
        refact_work_core::CoordinationSettings {
            max_active_engine: 1,
            max_active_project: 1,
            max_active_root: 1,
            ..Default::default()
        },
    ));
    let facade = Arc::new(RecordingFacade::with_sessions(app.chat.sessions.clone()));
    app.chat.facade = facade.clone();
    let ccx = Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            app.clone(),
            4096,
            20,
            false,
            vec![],
            planner.clone(),
            Some(planner.clone()),
            "test/model".into(),
            Some(meta),
            None,
        )
        .await,
    ));
    let holder = app
        .work_scheduler
        .reserve(refact_work_core::AdmissionRequest::new(
            refact_work_core::WorkKey::background_agent("holder").run(1),
            crate::tasks::admission::board_scope(
                &crate::coordination::roots::project_identity(&source),
                &planner,
            ),
        ))
        .unwrap()
        .acquire()
        .await
        .unwrap();
    let (mut tool, key, value): (Box<dyn Tool>, _, _) = if batch {
        (
            Box::new(ToolSpawnAgentsBatch::new()),
            "cards",
            json!([{"card_id":"T-1"}]),
        )
    } else {
        (Box::new(ToolTaskSpawnAgent::new()), "card_id", json!("T-1"))
    };
    let (_, result) = crate::file_activity::TOOL_ACTOR
        .scope(
            planner.clone(),
            tool.tool_execute(
                ccx.clone(),
                &"spawn".into(),
                &HashMap::from([(key.into(), value)]),
            ),
        )
        .await
        .unwrap();
    let ContextEnum::ChatMessage(message) = &result[0] else {
        panic!("tool result")
    };
    let receipt: Value = serde_json::from_str(&message.content.content_text_only()).unwrap();
    let receipt = if batch { &receipt[0] } else { &receipt };
    let chat = receipt["agent_chat_id"].as_str().expect("accepted attempt");
    assert_eq!(receipt["execution_state"], "queued");
    let acceptance = if batch {
        &message.extra["delivery_receipts"]["cards"][0]
    } else {
        &message.extra["delivery_receipt"]
    };
    {
        let route = &acceptance["route"];
        assert_eq!(route["kind"], "task_assignment");
        assert_eq!(route["from"]["chat_id"], planner);
        if !batch {
            assert_eq!(route["to"]["agent_id"], receipt["agent_id"]);
        }
        assert_eq!(route["to"]["chat_id"], chat);
        assert_eq!(acceptance["to"], route["to"]);
        let name = route["to"]["alias"].as_str().unwrap();
        assert_eq!(
            crate::chat::alias::resolve(&source, name).await.as_deref(),
            Some(chat)
        );
    }
    let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
    let queued = board.get_card("T-1").unwrap();
    assert_eq!(queued.agent_chat_id.as_deref(), Some(chat));
    assert!(queued.started_at.is_none() && queued.agent_worktree.is_none());
    assert!(facade.created.lock().unwrap().is_empty());
    let old = crate::tasks::admission::current_attempt(chat).unwrap();
    let expected = if cancel {
        old.cancel_setup_and_wait(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let failed = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        let card = failed.get_card("T-1").unwrap();
        assert_eq!(card.column, "failed");
        assert_eq!(card.agent_chat_id.as_deref(), Some(chat));
        assert!(card.started_at.is_none());
        assert!(!source
            .join(".refact/tasks/task-1/trajectories/agents")
            .join(card.assignee.as_ref().unwrap())
            .join(format!("{chat}.json"))
            .exists());
        // Use the real read path; a recording facade does not expose a speculative chat open.
        let observed = app.chat.facade.clone();
        ccx.lock().await.app.chat.facade = crate::app_state::AppState::from_gcx(gcx.clone())
            .await
            .chat
            .facade;
        for mut inspector in [
            Box::new(crate::tools::tool_agent_chat_summary::ToolAgentChatSummary::new())
                as Box<dyn Tool>,
            Box::new(crate::tools::tool_task_check_agents::ToolTaskCheckAgents::new()),
        ] {
            let (_, result) = crate::file_activity::TOOL_ACTOR
                .scope(
                    planner.clone(),
                    inspector.tool_execute(
                        ccx.clone(),
                        &"observe".into(),
                        &HashMap::from([
                            ("card_id".into(), json!("T-1")),
                            ("format".into(), json!("detail")),
                        ]),
                    ),
                )
                .await
                .unwrap();
            assert!(
                matches!(result.first(), Some(ContextEnum::ChatMessage(message)) if message.tool_failed != Some(true))
            );
            assert!(
                !app.chat.sessions.read().await.contains_key(chat),
                "status observations must not create a worker session"
            );
        }
        ccx.lock().await.app.chat.facade = observed;
        let shell = Arc::new(AMutex::new(crate::chat::types::ChatSession::new(
            chat.to_owned(),
        )));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.to_owned(), shell.clone());
        let refused = crate::file_activity::TOOL_ACTOR
            .scope(
                planner.clone(),
                ToolTaskRestartAgent::new().tool_execute(
                    ccx.clone(),
                    &"conflict".into(),
                    &HashMap::from([
                        ("card_id".into(), json!("T-1")),
                        ("force".into(), json!(true)),
                    ]),
                ),
            )
            .await
            .unwrap_err();
        assert!(refused.contains("unbound live chat"), "{refused}");
        assert!(Arc::ptr_eq(&app.chat.sessions.read().await[chat], &shell));
        assert!(!shell.lock().await.closed);
        assert_eq!(
            storage::load_board(gcx.clone(), "task-1")
                .await
                .unwrap()
                .rev,
            failed.rev
        );
        app.chat.sessions.write().await.remove(chat);
        let restart = || async {
            let (_, restarted) = crate::file_activity::TOOL_ACTOR
                .scope(
                    planner.clone(),
                    ToolTaskRestartAgent::new().tool_execute(
                        ccx.clone(),
                        &"restart".into(),
                        &HashMap::from([
                            ("card_id".into(), json!("T-1")),
                            ("mode".into(), json!("fresh")),
                        ]),
                    ),
                )
                .await
                .unwrap();
            let ContextEnum::ChatMessage(message) = &restarted[0] else {
                panic!("tool result")
            };
            let restarted: Value =
                serde_json::from_str(&message.content.content_text_only()).unwrap();
            assert_eq!(restarted["execution_state"], "queued");
            restarted["agent_chat_id"].as_str().unwrap().to_string()
        };
        let interrupted = restart().await;
        let stopped = crate::tasks::admission::current_attempt(&interrupted).unwrap();
        stopped
            .cancel_setup_and_wait(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let restored = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        assert_eq!(restored.pre_session_failures["T-1"].chat_id, chat);
        assert_eq!(
            restored.pre_session_failures["T-1"].generation,
            restored.card_attempt_generations["T-1"]
        );
        assert_ne!(
            restored.pre_session_failures["T-1"].generation,
            failed.pre_session_failures["T-1"].generation
        );
        let replacement = restart().await;
        assert_ne!(replacement, interrupted);
        assert_ne!(replacement, chat);
        stopped.end();
        old.end();
        holder.release();
        replacement
    } else {
        let held = session.lock().await;
        holder.release();
        tokio::time::sleep(std::time::Duration::from_millis(850)).await;
        assert!(facade.created.lock().unwrap().is_empty());
        assert!(
            old.is_current(),
            "transient planner lock must not discard accepted setup"
        );
        drop(held);
        chat.to_string()
    };
    await_started(&facade, 1).await;
    assert_eq!(
        facade.created.lock().unwrap().as_slice(),
        &[expected.clone()]
    );
    assert_eq!(
        facade.started.lock().unwrap().as_slice(),
        &[expected.clone()]
    );
    assert!(app.chat.sessions.read().await.contains_key(&expected));
    if !cancel {
        let child = app.chat.sessions.read().await[&expected].clone();
        let agent = child.lock().await;
        let assignment = agent
            .messages
            .iter()
            .find(|m| {
                m.extra
                    .get("event")
                    .is_some_and(|event| event["source"] == "tool.task_spawn_agent")
            })
            .unwrap();
        assert_eq!(assignment.extra["route"], acceptance["route"]);
    }
    let final_board = storage::load_board(gcx, "task-1").await.unwrap();
    assert_eq!(
        final_board.get_card("T-1").unwrap().agent_chat_id.as_ref(),
        Some(&expected)
    );
    assert!(final_board.get_card("T-1").unwrap().started_at.is_some());
    assert_eq!(
        facade.threads.lock().unwrap()[0].code_mode_enabled,
        Some(true)
    );
    crate::tasks::admission::shutdown(&app).await;
    assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
}
