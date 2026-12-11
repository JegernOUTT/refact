//! The worker and stall-case fixtures of `chat::task_agent_monitor`'s tests, shared with the tests
//! of `refact-agents-rt` that drive task agents through the same setups (moved out of
//! `task_agent_monitor::tests`).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::types::{ChatSession, SessionState, TaskMeta};
use crate::tasks::types::{
    BoardCard, StatusUpdate, TaskBoard, TaskMeta as StoredTaskMeta, TaskStatus,
};

/// Drive an admitted worker up to the first generation's thread-snapshot barrier.
pub async fn run_worker_generation_at_stream_claim<T>(
    app: AppState,
    session: Arc<AMutex<ChatSession>>,
    at_claim: impl std::future::Future<Output = T>,
) -> T {
    use super::generation::{start_generation, STREAM_CLAIM_GATE};

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let generation = STREAM_CLAIM_GATE.scope(
        (entered.clone(), release.clone()),
        start_generation(app, session.clone()),
    );
    tokio::pin!(generation);
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            _ = entered.notified() => {},
            _ = &mut generation => panic!(
                "Worker did not reach stream claim: {:?}", session.lock().await.runtime
            ),
        }
        let result = at_claim.await;
        release.notify_one();
        generation.await;
        result
    })
    .await
    .expect("worker generation barrier timed out")
}

pub async fn run_worker_queue_at_stream_claims(
    app: AppState,
    session: Arc<AMutex<ChatSession>>,
    at_first_claim: impl std::future::Future<Output = ()>,
    at_goal_claim: impl std::future::Future<Output = ()>,
) {
    use super::generation::STREAM_CLAIM_GATE;
    use crate::chat::queue::process_command_queue;

    let running = session.lock().await.queue_processor_running.clone();
    assert!(!running.swap(true, Ordering::SeqCst));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let queue = STREAM_CLAIM_GATE.scope(
        (entered.clone(), release.clone()),
        process_command_queue(app, session.clone(), running),
    );
    tokio::pin!(queue);
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            _ = entered.notified() => {},
            _ = &mut queue => panic!("queue exited before first stream claim"),
        }
        at_first_claim.await;
        release.notify_one();
        tokio::select! {
            _ = entered.notified() => {},
            _ = &mut queue => panic!("queue exited before goal wake stream claim"),
        }
        assert!(session.lock().await.goal_wake_turn);
        at_goal_claim.await;
        release.notify_one();

        // Drive the processor through completion of the selected wake,
        // without starting a second runner for its session.
        let completed = async {
            loop {
                let live = session.lock().await;
                if live.commands_taken == 0 {
                    break;
                }
                let mut changed = Box::pin(live.state_changed.clone().notified_owned());
                changed.as_mut().enable();
                drop(live);
                changed.await;
            }
        };
        tokio::select! {
            _ = completed => {},
            _ = &mut queue => panic!("queue exited before completing the selected goal wake"),
            _ = entered.notified() => panic!("an unexpected third generation reached the stream claim"),
        }
    })
    .await
    .expect("worker queue stream barriers timed out");
}

pub fn create_test_card(id: &str, column: &str, assignee: Option<String>) -> BoardCard {
    let agent_chat_id = assignee.as_ref().map(|a| format!("agent-{}", a));
    BoardCard {
        id: id.to_string(),
        title: format!("Card {}", id),
        column: column.to_string(),
        priority: "P1".to_string(),
        depends_on: vec![],
        instructions: "Test instructions".to_string(),
        assignee,
        agent_chat_id,
        status_updates: vec![],
        comments: vec![],
        final_report: None,
        final_report_structured: None,
        verifier_report: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        started_at: Some(chrono::Utc::now().to_rfc3339()),
        last_heartbeat_at: None,
        paused_at: None,
        paused_by: None,
        completed_at: None,
        agent_branch: None,
        agent_worktree: None,
        agent_worktree_name: None,
        base_branch: None,
        base_commit: None,
        ab_variants: None,
        team_members: vec![],
        target_files: vec![],
        scope_guard_mode: Default::default(),
        attention: None,
        deliverable: None,
        verification: Vec::new(),
    }
}

pub fn make_test_agent_session(
    task_id: &str,
    card_id: &str,
    agent_id: &str,
    agent_chat_id: &str,
    state: SessionState,
    idle_for: Duration,
) -> ChatSession {
    let mut session = ChatSession::new(agent_chat_id.to_string());
    session.thread.task_meta = Some(TaskMeta {
        task_id: task_id.to_string(),
        role: "agents".to_string(),
        agent_id: Some(agent_id.to_string()),
        card_id: Some(card_id.to_string()),
        planner_chat_id: Some("planner-test".to_string()),
    });
    session.runtime.state = state;
    let activity_at = Instant::now()
        .checked_sub(idle_for)
        .unwrap_or_else(Instant::now);
    session.last_activity = activity_at;
    match state {
        SessionState::Generating => session.last_stream_delta_at = Some(activity_at),
        SessionState::ExecutingTools => session.last_tool_started_at = Some(activity_at),
        _ => {}
    }
    session
        .queue_processor_running
        .store(true, Ordering::SeqCst);
    session
}

pub async fn setup_monitor_case(
    column: &str,
    state: SessionState,
    idle_for: Duration,
    status_updates: Vec<StatusUpdate>,
) -> (
    tempfile::TempDir,
    AppState,
    String,
    String,
    Arc<tokio::sync::Mutex<ChatSession>>,
    Arc<tokio::sync::Mutex<ChatSession>>,
) {
    // Canonical, so callers' `temp.path()` matches the canonical roots production stores.
    let temp = tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx.clone()).await;
    *app.workspace
        .documents_state
        .workspace_folders
        .lock()
        .unwrap() = vec![temp.path().to_path_buf()];
    let task = crate::tasks::storage::create_task(gcx.clone(), "Stall task")
        .await
        .unwrap();
    let now = Utc::now().to_rfc3339();
    let meta = StoredTaskMeta {
        schema_version: 1,
        id: task.id.clone(),
        name: task.name.clone(),
        status: TaskStatus::Active,
        created_at: now.clone(),
        updated_at: now,
        cards_total: 1,
        cards_done: 0,
        cards_failed: 0,
        agents_active: if column == "doing" { 1 } else { 0 },
        base_branch: None,
        base_commit: None,
        default_agent_model: None,
        is_name_generated: true,
        last_agents_summary_at: None,
        planner_session_state: None,
    };
    crate::tasks::storage::save_task_meta(gcx.clone(), &task.id, &meta)
        .await
        .unwrap();

    let card_id = "T-1".to_string();
    let agent_id = "agent-1".to_string();
    let agent_chat_id = "agent-T-1".to_string();
    let mut card = create_test_card(&card_id, column, Some(agent_id.clone()));
    card.agent_chat_id = Some(agent_chat_id.clone());
    card.status_updates = status_updates;
    crate::tasks::storage::save_board(
        gcx.clone(),
        &task.id,
        &TaskBoard {
            cards: vec![card],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let mut session = make_test_agent_session(
        &task.id,
        &card_id,
        &agent_id,
        &agent_chat_id,
        state,
        idle_for,
    );
    session.work_project_root = Some(dunce::canonicalize(temp.path()).unwrap());
    let session_arc = Arc::new(tokio::sync::Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert(agent_chat_id.clone(), session_arc.clone());

    let planner_chat_id = "planner-test".to_string();
    let mut planner_session = ChatSession::new(planner_chat_id.clone());
    planner_session.thread.task_meta = Some(TaskMeta {
        task_id: task.id.clone(),
        role: "planner".to_string(),
        agent_id: None,
        card_id: None,
        planner_chat_id: None,
    });
    planner_session.runtime.state = SessionState::Generating;
    planner_session.draft_message = Some(ChatMessage {
        role: "assistant".to_string(),
        content: crate::call_validation::ChatContent::SimpleText(
            "Unfinished planner draft".to_string(),
        ),
        ..Default::default()
    });
    planner_session
        .queue_processor_running
        .store(true, Ordering::SeqCst);
    let planner_arc = Arc::new(tokio::sync::Mutex::new(planner_session));
    app.chat
        .sessions
        .write()
        .await
        .insert(planner_chat_id, planner_arc.clone());

    (temp, app, task.id, agent_chat_id, session_arc, planner_arc)
}
