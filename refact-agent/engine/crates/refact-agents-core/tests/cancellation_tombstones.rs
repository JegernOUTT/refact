//! A cancelled delivery stays cancelled for the agent: its tombstone is kept
//! apart from the dropped-status history, whose retention never evicts it.

use refact_agents_core::{BackgroundAgentRegistry, BgAgentKind, CreateAgentRequest};
use refact_chat_api::{ChatMessage, DeliveryOutcome, DeliveryStatus, PendingDelivery, PushMode};
use refact_work_core::{install_coordination_settings, CoordinationSettings};

fn note(text: &str) -> PendingDelivery {
    PendingDelivery::new(
        vec![ChatMessage::new("user".into(), text.into())],
        PushMode::Append,
        "test",
        false,
    )
}

#[tokio::test]
async fn a_cancellation_outlives_the_dropped_status_history() {
    // Keep a single dropped status, the smallest retention the settings allow.
    install_coordination_settings(CoordinationSettings {
        delivery_status_retention: 1,
        ..CoordinationSettings::default()
    })
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("background_agents");
    let registry = BackgroundAgentRegistry::new(root.clone()).await.unwrap();
    let (agent, _, _) = registry
        .create(CreateAgentRequest {
            parent_chat_id: "parent".into(),
            parent_root_chat_id: None,
            parent_tool_call_id: None,
            kind: BgAgentKind::Subagent,
            config_name: "test".into(),
            title: "Cancellation tombstones".into(),
            prompt: "Continue".into(),
            target_files: Vec::new(),
            model: "test-model".into(),
            model_type: None,
            goal_summary: None,
            plan_present: false,
            worktree_id: None,
            worktree_branch: None,
        })
        .await
        .unwrap();
    registry
        .mark_running(&agent.agent_id, "child-chat".into())
        .await
        .unwrap();
    let cancelled = note("Cancelled for good.");
    registry
        .enqueue_delivery(&agent.agent_id, cancelled.clone())
        .await
        .unwrap();
    registry
        .cancel_delivery(&agent.agent_id, &cancelled.id, false)
        .await
        .unwrap();
    // Later deliveries end, and the dropped-status history moves past the cancellation.
    for n in 0..3 {
        let other = note(&format!("Expired {n}."));
        registry
            .enqueue_delivery(&agent.agent_id, other.clone())
            .await
            .unwrap();
        registry
            .record_delivery_status(&agent.agent_id, &other.id, DeliveryStatus::Expired)
            .await
            .unwrap();
    }

    // A replay of the cancelled delivery is still refused.
    assert_eq!(
        registry
            .enqueue_delivery(&agent.agent_id, cancelled.clone())
            .await
            .unwrap(),
        DeliveryOutcome::Duplicate
    );
    assert!(!registry
        .pending_deliveries(&agent.agent_id)
        .await
        .iter()
        .any(|pending| pending.id == cancelled.id));
    install_coordination_settings(CoordinationSettings::default()).unwrap();
}
