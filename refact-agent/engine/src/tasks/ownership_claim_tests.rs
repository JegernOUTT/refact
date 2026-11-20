use super::*;
use crate::chat::types::{ChatSession, SessionState};
use crate::tasks::assignment::{load_assignment, save_assignment, Assignment};

async fn register_planner(
    gcx: &Arc<GlobalContext>,
    chat_id: &str,
) -> Arc<AMutex<AtCommandsContext>> {
    let ccx = chat_ccx(gcx.clone(), chat_id).await;
    let mut session = ChatSession::new(chat_id.into());
    session.thread.model = "provider/model".into();
    session.thread.task_meta = ccx.lock().await.task_meta.clone();
    session.work_project_root = gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .first()
        .cloned();
    gcx.chat_sessions
        .write()
        .await
        .insert(chat_id.into(), Arc::new(AMutex::new(session)));
    ccx
}

async fn claim_call(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    args: &HashMap<String, Value>,
) -> Result<Value, String> {
    let (_, messages) = ToolTaskBoardClaimCard::new()
        .tool_execute(ccx.clone(), &"claim".into(), args)
        .await?;
    Ok(serde_json::from_str(&tool_text(messages)).unwrap())
}

async fn observed_release(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    id: &str,
) -> HashMap<String, Value> {
    let mut args = HashMap::from([("card_id".into(), json!(id))]);
    let (_, messages) = ToolTaskBoardGet::new()
        .tool_execute(ccx.clone(), &"read".into(), &args)
        .await
        .unwrap();
    let details: Value = serde_yaml::from_str(&tool_text(messages)).unwrap();
    assert!(details["owner_epoch"].is_u64());
    assert!(details["claim"]["claimant_chat_id"].is_string());
    assert!(details["claim"].get("idempotency_key").is_none());
    args.extend([
        ("release".into(), json!(true)),
        (
            "expected_owner_epoch".into(),
            details["owner_epoch"].clone(),
        ),
        ("expected_claim".into(), details["claim"].clone()),
    ]);
    if details["claim"].get("claim_revision").is_none() {
        args.insert("expected_board_rev".into(), details["board_rev"].clone());
    }
    args
}

fn error_code(error: &str) -> Value {
    let body: Value = serde_json::from_str(error).unwrap();
    body["code"].clone()
}

#[tokio::test]
async fn successor_releases_only_the_observed_claim_after_handoff() {
    let mut active_worker = card("active", "Active worker", "doing", "P1", vec![]);
    active_worker.assignee = Some("worker-agent-id".into());
    active_worker.agent_chat_id = Some("worker-chat".into());
    active_worker.agent_worktree = Some("/checkout/active".into());
    active_worker.agent_branch = Some("agent/active".into());
    let mut board = TaskBoard {
        cards: vec![
            card("T-1", "Reserved", "planned", "P1", vec![]),
            active_worker,
        ],
        ..Default::default()
    };
    board.try_transfer_owner("before", 1).unwrap();
    board
        .claim_card("active", "worker-chat", "active-key", "t0".into())
        .unwrap();
    let (gcx, _temp) = setup_task(board).await;
    let before = chat_ccx(gcx.clone(), "before").await;
    let after = register_planner(&gcx, "after").await;
    let mut live = ChatSession::new("worker-chat".into());
    live.thread.task_meta = Some(ThreadTaskMeta {
        task_id: "task-1".into(),
        role: "agents".into(),
        agent_id: Some("worker-agent-id".into()),
        card_id: Some("active".into()),
        planner_chat_id: Some("before".into()),
    });
    live.work_project_root = Some(_temp.path().to_path_buf());
    live.runtime.state = SessionState::Generating;
    let worker = Arc::new(AMutex::new(live));
    gcx.chat_sessions
        .write()
        .await
        .insert("worker-chat".into(), worker.clone());
    let claim_args = HashMap::from([
        ("card_id".into(), json!("T-1")),
        ("idempotency_key".into(), json!("same-key")),
    ]);
    let ordinary_release = HashMap::from([
        ("card_id".into(), json!("T-1")),
        ("release".into(), json!(true)),
    ]);

    assert_eq!(
        claim_call(&before, &claim_args).await.unwrap()["already_held"],
        false
    );
    let first = storage::load_board(gcx.clone(), "task-1")
        .await
        .unwrap()
        .card_claim("T-1")
        .unwrap()
        .clone();
    assert_eq!(
        claim_call(&before, &claim_args).await.unwrap()["already_held"],
        true
    );
    assert_eq!(
        storage::load_board(gcx.clone(), "task-1")
            .await
            .unwrap()
            .card_claim("T-1"),
        Some(&first)
    );
    claim_call(&before, &ordinary_release).await.unwrap();
    // Same chat/key and the same timestamp cannot recreate the old claim revision.
    storage::update_board_atomic(gcx.clone(), "task-1", |board| {
        board
            .claim_card("T-1", "before", "same-key", first.claimed_at.clone())
            .unwrap();
        board
            .try_transfer_owner("after", 2)
            .map_err(|error| error.to_string())
    })
    .await
    .unwrap();
    assert_eq!(
        crate::tasks::custody::rebind_task_agents(gcx.clone(), "task-1")
            .await
            .unwrap(),
        1
    );
    let current = storage::load_board(gcx.clone(), "task-1").await.unwrap();
    let second = current.card_claim("T-1").unwrap();
    assert_eq!(first.owner_epoch, Some(1));
    assert_ne!(first.claim_revision, second.claim_revision);
    assert!(claim_call(&before, &ordinary_release).await.is_err());
    assert!(claim_call(&before, &claim_args).await.is_err());
    assert_eq!(
        error_code(&claim_call(&after, &claim_args).await.unwrap_err()),
        "already_claimed"
    );

    let release = observed_release(&after, "T-1").await;
    for (key, stale_value) in [
        ("expected_owner_epoch", json!(1)),
        ("expected_claim", json!(first.identity())),
    ] {
        let mut stale = release.clone();
        stale.insert(key.into(), stale_value);
        assert_eq!(
            error_code(&claim_call(&after, &stale).await.unwrap_err()),
            "claim_changed"
        );
        let unchanged = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        assert_eq!(unchanged.rev, current.rev);
        assert_eq!(unchanged.card_claim("T-1"), Some(second));
    }
    let receipt = claim_call(&after, &release).await.unwrap();
    assert_eq!(receipt["action"], "release_predecessor");
    assert_eq!(receipt["claimant_chat_id"], "before");
    assert_eq!(receipt["released_by_chat_id"], "after");
    let released = storage::load_board(gcx.clone(), "task-1").await.unwrap();
    assert!(released.card_claim("T-1").is_none());
    assert_eq!(released.card_claim("active"), current.card_claim("active"));
    assert_eq!(
        serde_json::to_value(released.get_card("active").unwrap()).unwrap(),
        serde_json::to_value(current.get_card("active").unwrap()).unwrap(),
    );
    let registered = gcx
        .chat_sessions
        .read()
        .await
        .get("worker-chat")
        .cloned()
        .unwrap();
    assert!(Arc::ptr_eq(&registered, &worker));
    let live = worker.lock().await;
    assert_eq!(live.runtime.state, SessionState::Generating);
    let binding = live.thread.task_meta.as_ref().unwrap();
    assert_eq!(binding.agent_id.as_deref(), Some("worker-agent-id"));
    assert_eq!(binding.planner_chat_id.as_deref(), Some("after"));
    drop(live);
    assert_eq!(
        error_code(&claim_call(&after, &release).await.unwrap_err()),
        "claim_changed"
    );
    assert_eq!(
        storage::load_board(gcx.clone(), "task-1")
            .await
            .unwrap()
            .rev,
        released.rev
    );
    claim_call(&after, &claim_args).await.unwrap();
    let reacquired = storage::load_board(gcx.clone(), "task-1").await.unwrap();
    assert_eq!(
        reacquired.card_claim("T-1").unwrap().claimant_chat_id,
        "after"
    );
    assert_eq!(
        error_code(&claim_call(&after, &release).await.unwrap_err()),
        "claim_changed"
    );
    let unchanged = storage::load_board(gcx, "task-1").await.unwrap();
    assert_eq!(unchanged.rev, reacquired.rev);
    assert_eq!(unchanged.card_claim("T-1"), reacquired.card_claim("T-1"));
}

#[tokio::test]
async fn successor_retains_worker_bindings_unrelated_claims_and_assignment_records() {
    let mut working = card("worker", "Live worker", "doing", "P1", vec![]);
    working.assignee = Some("agent-id".into());
    working.agent_chat_id = Some("worker-chat".into());
    working.agent_worktree = Some("/checkout/worker".into());
    working.agent_branch = Some("agent/branch".into());
    let mut board = TaskBoard {
        cards: vec![
            working,
            card("assignment", "Has assignment", "planned", "P1", vec![]),
            card("foreign", "Foreign claimant", "planned", "P1", vec![]),
        ],
        ..Default::default()
    };
    board.try_transfer_owner("before", 1).unwrap();
    board
        .claim_card("worker", "before", "worker-key", "t0".into())
        .unwrap();
    board
        .claim_card("assignment", "before", "assignment-key", "t0".into())
        .unwrap();
    board
        .claim_card("foreign", "unrelated-agent", "agent-key", "t0".into())
        .unwrap();
    board.try_transfer_owner("after", 2).unwrap();
    let (gcx, _temp) = setup_task(board).await;
    let after = register_planner(&gcx, "after").await;
    let snapshot = storage::load_board(gcx.clone(), "task-1").await.unwrap();
    let assignment = Assignment::from_card(snapshot.get_card("assignment").unwrap());
    save_assignment(gcx.clone(), "task-1", &assignment)
        .await
        .unwrap();
    for id in ["worker", "assignment", "foreign"] {
        let args = observed_release(&after, id).await;
        assert_eq!(
            error_code(&claim_call(&after, &args).await.unwrap_err()),
            "claim_retained"
        );
    }
    let unchanged = storage::load_board(gcx.clone(), "task-1").await.unwrap();
    assert_eq!(
        serde_json::to_value(unchanged).unwrap(),
        serde_json::to_value(snapshot).unwrap()
    );
    assert_eq!(
        load_assignment(gcx, "task-1", "assignment").await.unwrap(),
        Some(assignment)
    );
}

#[tokio::test]
async fn legacy_claim_requires_proven_tenure_and_the_same_board_revision() {
    let mut board = TaskBoard {
        cards: vec![
            card("proven", "Proven legacy claim", "planned", "P1", vec![]),
            card(
                "boundary",
                "Ambiguous legacy claim",
                "planned",
                "P1",
                vec![],
            ),
        ],
        ..Default::default()
    };
    board.try_transfer_owner("before", 1_000).unwrap();
    for (id, timestamp) in [
        ("proven", "1970-01-01T00:00:02Z"),
        ("boundary", "1970-01-01T00:00:03Z"),
    ] {
        board.card_claims.insert(
            id.into(),
            serde_json::from_value(json!({
                "claimant_chat_id": "before",
                "idempotency_key": "legacy-key",
                "claimed_at": timestamp,
            }))
            .unwrap(),
        );
    }
    board.try_transfer_owner("after", 3_000).unwrap();
    let (gcx, _temp) = setup_task(board).await;
    let after = register_planner(&gcx, "after").await;
    let initial = observed_release(&after, "proven").await;
    storage::update_board_atomic(gcx.clone(), "task-1", |board| {
        board.get_card_mut("proven").unwrap().title = "Updated title".into();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        error_code(&claim_call(&after, &initial).await.unwrap_err()),
        "claim_changed"
    );
    let boundary = observed_release(&after, "boundary").await;
    assert_eq!(
        error_code(&claim_call(&after, &boundary).await.unwrap_err()),
        "claim_retained"
    );
    let current = observed_release(&after, "proven").await;
    assert_eq!(
        claim_call(&after, &current).await.unwrap()["action"],
        "release_predecessor"
    );
    let final_board = storage::load_board(gcx, "task-1").await.unwrap();
    assert!(final_board.card_claim("proven").is_none());
    assert_eq!(
        final_board.card_claim("boundary").unwrap().claimed_at,
        "1970-01-01T00:00:03Z"
    );
}
