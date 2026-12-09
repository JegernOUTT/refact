//! Task-agent waits through the `wait` tool, relocated from `tools::tool_task_check_agents::tests`:
//! the wait for task agents lives in this crate.

use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex as AMutex;

use crate::call_validation::{ChatContent, ContextEnum};
use crate::chat::types::SessionState;
use crate::global_context::GlobalContext;
use crate::tasks::types::TaskBoard;
use crate::tools::tool_task_check_agents::test_support::{
    ab_doing_card, args, insert_live_variant_session, orphan_doing_card, planner_ccx,
    tool_output_text,
};
use crate::tools::tool_wait::ToolWait;
use crate::tools::tools_description::Tool;

/// The task-board fixture of those tests, with this crate's runtime installed first.
async fn write_task_board(root: &std::path::Path, board: TaskBoard) -> Arc<GlobalContext> {
    crate::install_for_tests();
    crate::tools::tool_task_check_agents::test_support::write_task_board(root, board).await
}

#[tokio::test]
async fn wait_agents_records_ab_variant_ids() {
    use crate::chat::types::ChatSession;
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let board = TaskBoard {
        cards: vec![ab_doing_card("T-AB")],
        ..Default::default()
    };
    let variants = board.cards[0].ab_variants.clone().unwrap();
    let gcx = write_task_board(temp.path(), board).await;
    insert_live_variant_session(gcx.clone(), "T-AB", &variants.a, SessionState::Generating)
        .await;
    insert_live_variant_session(
        gcx.clone(),
        "T-AB",
        &variants.b,
        SessionState::ExecutingTools,
    )
    .await;
    let ccx = planner_ccx(gcx, "planner").await;
    let app = {
        let ccx_lock = ccx.lock().await;
        ccx_lock.app.clone()
    };
    let session_arc = Arc::new(AMutex::new(ChatSession::new("planner-chat".to_string())));
    app.chat
        .sessions
        .write()
        .await
        .insert("planner-chat".to_string(), session_arc.clone());

    let result = ToolWait {
        config_path: String::new(),
    }
    .tool_execute(
        ccx.clone(),
        &"call".to_string(),
        &args(&[("target", json!({"kind": "task_agents"}))]),
    )
    .await
    .unwrap();

    let output = tool_output_text(result);
    assert!(output.contains("T-AB/a"));
    assert!(output.contains("T-AB/b"));
    let session = session_arc.lock().await;
    assert_eq!(session.waiting_for_card_ids, vec!["T-AB/a", "T-AB/b"]);
    drop(session);
    let aborted = {
        let ccx_lock = ccx.lock().await;
        ccx_lock.abort_flag.load(Ordering::SeqCst)
    };
    assert!(!aborted);
}

#[tokio::test]
async fn wait_agents_invalid_wait_does_not_record_wait_state_or_abort() {
    use crate::chat::types::ChatSession;
    use std::sync::atomic::Ordering;

    let temp = tempfile::tempdir().unwrap();
    let board = TaskBoard {
        cards: vec![orphan_doing_card("T-1")],
        ..Default::default()
    };
    let gcx = write_task_board(temp.path(), board).await;
    let ccx = planner_ccx(gcx, "planner").await;
    let app = {
        let ccx_lock = ccx.lock().await;
        ccx_lock.app.clone()
    };
    let session_arc = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
        "planner-chat".to_string(),
    )));
    app.chat
        .sessions
        .write()
        .await
        .insert("planner-chat".to_string(), session_arc.clone());

    let result = ToolWait {
        config_path: String::new(),
    }
    .tool_execute(
        ccx.clone(),
        &"call".to_string(),
        &args(&[(
            "target",
            json!({"kind": "task_agents", "card_ids": ["T-1"]}),
        )]),
    )
    .await
    .unwrap();

    let ContextEnum::ChatMessage(message) = &result.1[0] else {
        panic!("expected chat message")
    };
    assert_eq!(message.tool_failed, Some(true));
    let ChatContent::SimpleText(text) = &message.content else {
        panic!("expected text")
    };
    assert!(text.contains("planner wait mode was not entered"));
    assert!(text.contains("T-1"));
    assert!(text.contains("STUCK"));

    let session = session_arc.lock().await;
    assert!(session.waiting_for_card_ids.is_empty());
    assert!(session.wake_up_at.is_none());
    drop(session);

    let aborted = {
        let ccx_lock = ccx.lock().await;
        ccx_lock.abort_flag.load(Ordering::SeqCst)
    };
    assert!(!aborted);
}

#[tokio::test]
async fn wait_for_agents_rejects_mismatched_task_id_override() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let ccx = planner_ccx(gcx, "planner").await;

    let err = ToolWait {
        config_path: String::new(),
    }
    .tool_execute(
        ccx,
        &"call".to_string(),
        &args(&[(
            "target",
            json!({"kind": "task_agents", "task_id": "task-2"}),
        )]),
    )
    .await
    .unwrap_err();

    assert_eq!(
        err,
        "task_id override is not allowed from this planner chat"
    );
}
