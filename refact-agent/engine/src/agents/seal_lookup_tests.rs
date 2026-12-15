use std::time::Duration;

use crate::agents::seal::{is_sealed, seal_reason, SealReason};
use crate::chat::task_agent_monitor::tests::setup_monitor_case;
use crate::chat::types::SessionState;
use crate::tasks::storage;

async fn observe_board_change(
    app: &crate::app_state::AppState,
    root: &std::path::Path,
    task_id: &str,
    ready: impl Fn(Option<&crate::tasks::types::TaskBoard>) -> bool,
) {
    let root = dunce::canonicalize(root).unwrap();
    let path = root.join(".refact/tasks").join(task_id).join("board.yaml");
    crate::event_bus_core::signals::work::paths_changed(
        &notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(path),
    );
    app.gcx
        .task_card_states
        .wait_execution_board(&app.gcx.config_dir, &root, task_id, ready)
        .await;
}

#[tokio::test]
async fn card_leaving_doing_is_sealed_after_the_next_commit() {
    let (_workspace, app, task_id, chat_id, _session, _planner) =
        setup_monitor_case("doing", SessionState::Idle, Duration::ZERO, vec![]).await;
    assert!(!is_sealed(&app, &chat_id).await);
    storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
        board.get_card_mut("T-1").unwrap().column = "done".into();
        Ok(())
    })
    .await
    .unwrap();
    let before = app.gcx.task_card_states.parse_count();
    assert!(is_sealed(&app, &chat_id).await);
    assert_eq!(app.gcx.task_card_states.parse_count(), before);

    storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
        board.get_card_mut("T-1").unwrap().column = "doing".into();
        Ok(())
    })
    .await
    .unwrap();
    assert!(!is_sealed(&app, &chat_id).await);
    storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
        board.get_card_mut("T-1").unwrap().agent_chat_id = Some("replacement".into());
        Ok(())
    })
    .await
    .unwrap();
    assert!(is_sealed(&app, &chat_id).await);
    storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
        board.get_card_mut("T-1").unwrap().agent_chat_id = None;
        Ok(())
    })
    .await
    .unwrap();
    assert!(!is_sealed(&app, &chat_id).await);
    storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
        board.cards.clear();
        Ok(())
    })
    .await
    .unwrap();
    assert!(matches!(seal_reason(&app, &chat_id).await,
        Some(SealReason::TaskCardLeftDoing { column, .. }) if column == "deleted"));
}

#[tokio::test]
async fn another_worker_commit_cannot_leave_a_stale_seal_or_owner() {
    let (workspace, app, task_id, chat_id, _session, _planner) =
        setup_monitor_case("done", SessionState::Idle, Duration::ZERO, vec![]).await;
    assert!(is_sealed(&app, &chat_id).await);
    crate::tasks::board_watch::start_board_changes(&app.gcx);
    let other = crate::global_context::tests::make_test_gcx().await;
    *other.documents_state.workspace_folders.lock().unwrap() = app
        .gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clone();
    storage::update_board_atomic(other.clone(), &task_id, |board| {
        board.get_card_mut("T-1").unwrap().column = "doing".into();
        Ok(())
    })
    .await
    .unwrap();
    observe_board_change(&app, workspace.path(), &task_id, |board| {
        board
            .and_then(|board| board.get_card("T-1"))
            .is_some_and(|card| card.column == "doing")
    })
    .await;
    assert!(!is_sealed(&app, &chat_id).await);
    storage::update_board_atomic(other.clone(), &task_id, |board| {
        board.get_card_mut("T-1").unwrap().agent_chat_id = Some("other-worker-owner".into());
        Ok(())
    })
    .await
    .unwrap();
    observe_board_change(&app, workspace.path(), &task_id, |board| {
        board
            .and_then(|board| board.get_card("T-1"))
            .is_some_and(|card| card.agent_chat_id.as_deref() == Some("other-worker-owner"))
    })
    .await;
    assert!(is_sealed(&app, &chat_id).await);
    storage::update_board_atomic(other, &task_id, |board| {
        board.get_card_mut("T-1").unwrap().agent_chat_id = Some(chat_id.clone());
        Ok(())
    })
    .await
    .unwrap();
    observe_board_change(&app, workspace.path(), &task_id, |board| {
        board
            .and_then(|board| board.get_card("T-1"))
            .is_some_and(|card| card.agent_chat_id.as_deref() == Some(chat_id.as_str()))
    })
    .await;
    assert!(!is_sealed(&app, &chat_id).await);
}

#[tokio::test]
async fn rejected_commit_and_read_failure_never_publish_a_seal() {
    let (workspace, app, task_id, chat_id, _session, _planner) =
        setup_monitor_case("doing", SessionState::Idle, Duration::ZERO, vec![]).await;
    let mut board = storage::load_board(app.gcx.clone(), &task_id)
        .await
        .unwrap();
    board.cards[0].column = "done".into();
    assert!(
        storage::save_board_checked(app.gcx.clone(), &task_id, board.rev + 1, &board)
            .await
            .is_err()
    );
    assert!(!is_sealed(&app, &chat_id).await);
    storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
        board.cards[0].column = "done".into();
        Ok(())
    })
    .await
    .unwrap();
    assert!(is_sealed(&app, &chat_id).await);
    let dir = storage::find_task_dir(app.gcx.clone(), &task_id)
        .await
        .unwrap();
    tokio::fs::write(dir.join("board.yaml"), "cards: [invalid")
        .await
        .unwrap();
    crate::tasks::board_watch::start_board_changes(&app.gcx);
    observe_board_change(&app, workspace.path(), &task_id, |board| board.is_none()).await;
    assert!(
        matches!(seal_reason(&app, &chat_id).await, Some(SealReason::TaskAuthorityUnavailable { task_id: id }) if id == task_id)
    );
}
