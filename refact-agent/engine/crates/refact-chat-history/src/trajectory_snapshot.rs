use refact_chat_api::versioned_settings::SettingsRevision;
use refact_chat_api::{
    AdmissionScope, BuddyThreadMeta, ChatOwnerId, ClaudeCodeIdentity, EmptyPromptGovernance,
    FrozenRequestPrefix, GenerationBaseline, GoalLedgerEntry, GoalSnapshot, PromptOutcome,
    SentProviderHistory, StoredAppWorkspace, TaskMeta, ThreadParams, WorktreeMeta,
};
use refact_core::chat_types::{ChatMessage, DeliveryStatusRecord, PendingDelivery};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendReceiptDisposition {
    Accepted,
    Preparing,
    Parked,
    Dispatched,
    Completed,
    Rejected,
    OutcomeUnknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSendReceipt {
    pub request_id: String,
    pub input_digest: String,
    pub accepted_revision: SettingsRevision,
    pub client_message_id: Option<String>,
    /// The prompt's message, once it is in the chat.
    pub message_id: Option<String>,
    pub turn_id: Option<String>,
    pub disposition: SendReceiptDisposition,
}

/// An accepted prompt as saved with its chat. One that was open then has no outcome, because the
/// file does not tell what the engine did with it afterwards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPrompt {
    pub request_id: String,
    pub input_digest: String,
    pub accepted_revision: SettingsRevision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<String>,
    /// Its message, if that has been in the chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<PromptOutcome>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SnapshotPersistence {
    pub generation: String,
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted_draft: Option<ChatMessage>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "tolerant_list"
    )]
    pub prompts: Vec<SnapshotPrompt>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingBrowserDecisionSnapshot {
    pub version: u8,
    pub pending_message_id: String,
    pub client_message_id: Option<String>,
    pub browser_runtime_id: Option<String>,
    pub requires_revalidation: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TrajectorySnapshot {
    #[serde(default)]
    pub model_contract_version: u64,
    #[serde(default = "enabled")]
    pub allow_mcp_tools: bool,
    #[serde(default = "enabled")]
    pub allow_skills_tools: bool,
    #[serde(default)]
    pub recovery: Option<refact_core::recovery::RecoveryRecord>,
    #[serde(default)]
    pub recovery_policy: Option<refact_core::recovery::RecoveryPolicyOverrides>,
    pub chat_id: String,
    pub title: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_baseline: Option<GenerationBaseline>,
    pub mode: String,
    pub tool_use: String,
    pub messages: Vec<ChatMessage>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_reasoning: Option<bool>,
    pub context_tokens_cap: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compression_cap: Option<usize>,
    #[serde(default)]
    pub auto_compression_cap_pending: bool,
    pub include_project_info: bool,
    pub is_title_generated: bool,
    pub auto_approve_editing_tools: bool,
    pub auto_approve_dangerous_commands: bool,
    pub autonomous_no_confirm: bool,
    pub version: u64,
    pub task_meta: Option<TaskMeta>,
    pub worktree: Option<WorktreeMeta>,
    pub parent_id: Option<String>,
    pub link_type: Option<String>,
    pub root_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<ChatOwnerId>,
    pub reasoning_effort: Option<String>,
    pub thinking_budget: Option<usize>,
    pub temperature: Option<f32>,
    pub frequency_penalty: Option<f32>,
    pub max_tokens: Option<usize>,
    pub parallel_tool_calls: Option<bool>,
    pub previous_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_provider_history: Option<SentProviderHistory>,
    #[serde(default)]
    pub codex_developer_instructions: bool,
    pub active_skill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_skills: Option<Vec<refact_chat_api::ActiveSkill>>,
    pub auto_enrichment_enabled: Option<bool>,
    pub code_mode_enabled: Option<bool>,
    pub buddy_meta: Option<BuddyThreadMeta>,
    pub auto_compact_enabled: Option<bool>,
    pub frozen_request_prefix: Option<FrozenRequestPrefix>,
    pub claude_code_identity: Option<ClaudeCodeIdentity>,
    pub reactive_compact_attempts: Option<usize>,
    pub wake_up_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_for_card_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_questions: Vec<refact_chat_api::PendingQuestionSet>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_decision_receipts: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_deliveries: Vec<PendingDelivery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_deliveries: Vec<DeliveryStatusRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalSnapshot>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "tolerant_list"
    )]
    pub goal_ledger: Vec<GoalLedgerEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_verification_blocked_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_browser_decision: Option<PendingBrowserDecisionSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_workspace: Option<StoredAppWorkspace>,
    /// See `AdmissionScope`; only chats bound to no project root or worktree carry one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_scope: Option<AdmissionScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_prompt_governance: Option<EmptyPromptGovernance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence: Option<SnapshotPersistence>,
}

/// Leaves out the entries another version wrote that this one cannot read.
fn tolerant_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let raw = Vec::<serde_json::Value>::deserialize(deserializer).unwrap_or_default();
    Ok(raw
        .into_iter()
        .filter_map(|entry| serde_json::from_value(entry).ok())
        .collect())
}

fn enabled() -> bool {
    true
}

impl TrajectorySnapshot {
    pub fn from_thread_parts(
        chat_id: String,
        thread: &ThreadParams,
        messages: Vec<ChatMessage>,
        created_at: String,
        version: u64,
    ) -> Self {
        Self {
            chat_id,
            title: thread.title.clone(),
            model: thread.model.clone(),
            model_contract_version: thread.model_contract_version,
            allow_mcp_tools: thread.allow_mcp_tools,
            allow_skills_tools: thread.allow_skills_tools,
            generation_baseline: thread.generation_baseline.clone(),
            mode: thread.mode.clone(),
            tool_use: thread.tool_use.clone(),
            messages,
            created_at,
            boost_reasoning: thread.boost_reasoning,
            context_tokens_cap: thread.context_tokens_cap,
            recovery: None,
            recovery_policy: thread.recovery_policy.clone(),
            auto_compression_cap: thread.auto_compression_cap,
            auto_compression_cap_pending: thread.auto_compression_cap_pending,
            include_project_info: thread.include_project_info,
            is_title_generated: thread.is_title_generated,
            auto_approve_editing_tools: thread.auto_approve_editing_tools,
            auto_approve_dangerous_commands: thread.auto_approve_dangerous_commands,
            autonomous_no_confirm: thread.autonomous_no_confirm,
            version,
            task_meta: thread.task_meta.clone(),
            worktree: thread.worktree.clone(),
            parent_id: thread.parent_id.clone(),
            link_type: thread.link_type.clone(),
            root_chat_id: thread.root_chat_id.clone(),
            created_by: thread.created_by.clone(),
            reasoning_effort: thread.reasoning_effort.clone(),
            thinking_budget: thread.thinking_budget,
            temperature: thread.temperature,
            frequency_penalty: thread.frequency_penalty,
            max_tokens: thread.max_tokens,
            parallel_tool_calls: thread.parallel_tool_calls,
            previous_response_id: thread.previous_response_id.clone(),
            sent_provider_history: thread.sent_provider_history.clone(),
            codex_developer_instructions: thread.codex_developer_instructions,
            active_skill: thread.primary_skill().map(str::to_owned),
            active_skills: thread.active_skills.clone(),
            auto_enrichment_enabled: thread.auto_enrichment_enabled,
            code_mode_enabled: thread.code_mode_enabled,
            buddy_meta: thread.buddy_meta.clone(),
            auto_compact_enabled: thread.auto_compact_enabled,
            frozen_request_prefix: thread.frozen_request_prefix.clone(),
            claude_code_identity: thread.claude_code_identity.clone(),
            reactive_compact_attempts: thread.reactive_compact_attempts,
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            pending_deliveries: Vec::new(),
            dropped_deliveries: Vec::new(),
            goal: None,
            goal_ledger: Vec::new(),
            goal_verification_blocked_until_ms: None,
            pending_browser_decision: None,
            app_workspace: thread.app_workspace.clone(),
            admission_scope: None,
            empty_prompt_governance: None,
            persistence: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_chat_api::{GoalBudget, GoalLedgerOp, GoalProgress, GoalStatus, PromptOutcomeKind};

    fn goal_snapshot() -> GoalSnapshot {
        GoalSnapshot {
            owner: None,
            revision: 0,
            plan: None,
            tasks: None,
            content: "ship the card".to_string(),
            version: 1,
            active: true,
            status: GoalStatus::Active,
            budget: GoalBudget::default(),
            progress: GoalProgress {
                turns_used: 2,
                tokens_used: 120,
                started_at_ms: 123,
                no_progress_turns: 0,
                last_nudge_at_ms: 456,
                cost_used_cents: 0,
            },
            attempts: Vec::new(),
            events: Vec::new(),
            criteria: Vec::new(),
            snoozed_until_ms: None,
            wait: None,
            stop_reason: None,
            transferred_from: None,
            transferred_to: None,
            work_progress: None,
            sub_goals: Default::default(),
        }
    }

    fn snapshot() -> TrajectorySnapshot {
        TrajectorySnapshot::from_thread_parts(
            "chat-id".to_string(),
            &ThreadParams::default(),
            Vec::new(),
            "2026-06-18T00:00:00Z".to_string(),
            1,
        )
    }

    const OWNER: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn created_by_is_omitted_when_unstamped_and_legacy_snapshots_decode_unstamped() {
        let encoded = serde_json::to_value(snapshot()).unwrap();
        assert!(encoded.get("created_by").is_none());
        let legacy: TrajectorySnapshot = serde_json::from_value(encoded.clone()).unwrap();
        assert!(legacy.created_by.is_none());
        assert_eq!(serde_json::to_value(legacy).unwrap(), encoded);
    }

    #[test]
    fn created_by_roundtrips_from_the_thread_through_the_snapshot() {
        let thread = ThreadParams {
            created_by: ChatOwnerId::parse(OWNER),
            ..Default::default()
        };
        let snapshot = TrajectorySnapshot::from_thread_parts(
            "owned-chat".to_string(),
            &thread,
            Vec::new(),
            "2026-06-18T00:00:00Z".to_string(),
            1,
        );
        assert_eq!(snapshot.created_by, thread.created_by);
        let encoded = serde_json::to_string(&snapshot).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["created_by"], serde_json::json!(OWNER));
        let restored: TrajectorySnapshot = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            restored.created_by.as_ref().map(ChatOwnerId::as_str),
            Some(OWNER)
        );
        assert_eq!(serde_json::to_string(&restored).unwrap(), encoded);
    }

    #[test]
    fn created_by_rejects_invalid_persisted_ids() {
        let mut value = serde_json::to_value(snapshot()).unwrap();
        for invalid in [
            serde_json::json!(""),
            serde_json::json!("0123456789ABCDEF0123456789ABCDEF"),
            serde_json::json!("not-an-account"),
            serde_json::json!(42),
            serde_json::json!({"id": OWNER}),
        ] {
            value["created_by"] = invalid.clone();
            assert!(
                serde_json::from_value::<TrajectorySnapshot>(value.clone()).is_err(),
                "{invalid}"
            );
        }
        value["created_by"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<TrajectorySnapshot>(value)
            .unwrap()
            .created_by
            .is_none());
    }

    #[test]
    fn persistence_metadata_is_optional_and_roundtrips() {
        let mut snapshot = snapshot();
        let original = serde_json::to_value(&snapshot).unwrap();
        assert!(original.get("persistence").is_none());
        assert!(
            serde_json::from_value::<TrajectorySnapshot>(original.clone())
                .unwrap()
                .persistence
                .is_none()
        );
        snapshot.persistence = Some(SnapshotPersistence {
            generation: "owner-generation".into(),
            version: 1,
            interrupted_draft: Some(ChatMessage::new("assistant".into(), "interrupted".into())),
            prompts: Vec::new(),
        });
        let mut encoded = serde_json::to_value(&snapshot).unwrap();
        let mut legacy = encoded.clone();
        legacy["persistence"]["send_receipts"] = serde_json::json!([{
            "request_id": "legacy-request",
            "disposition": "outcome_unknown",
        }]);
        let restored = serde_json::from_value::<TrajectorySnapshot>(legacy).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), encoded);
        encoded.as_object_mut().unwrap().remove("persistence");
        assert_eq!(encoded, original);
    }

    #[test]
    fn saved_prompts_roundtrip_and_unreadable_ones_do_not_hide_the_rest() {
        use refact_chat_api::versioned_settings::SettingsIncarnation;
        let prompt = |id: &str, outcome| SnapshotPrompt {
            request_id: id.into(),
            input_digest: "00".repeat(32),
            accepted_revision: SettingsRevision::initial(SettingsIncarnation::fresh()),
            client_message_id: None,
            message_id: Some(format!("{id}-message")),
            outcome,
        };
        let prompts = vec![
            prompt("running", None),
            prompt(
                "over",
                Some(PromptOutcome::with_code(
                    PromptOutcomeKind::Failed,
                    "provider_rate_limit",
                )),
            ),
        ];
        let mut snapshot = snapshot();
        snapshot.persistence = Some(SnapshotPersistence {
            generation: "owner".into(),
            version: 1,
            interrupted_draft: None,
            prompts: prompts.clone(),
        });
        let mut value = serde_json::to_value(&snapshot).unwrap();
        assert!(value["persistence"]["prompts"][0].get("outcome").is_none());
        let mut newer = value["persistence"]["prompts"][1].clone();
        newer["outcome"]["kind"] = serde_json::json!("from_the_future");
        value["persistence"]["prompts"]
            .as_array_mut()
            .unwrap()
            .insert(0, newer);
        let restored: TrajectorySnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(restored.persistence.unwrap().prompts, prompts);
    }

    #[test]
    fn trajectory_snapshot_boost_reasoning_roundtrips_optional_boolean() {
        for boost_reasoning in [None, Some(false), Some(true)] {
            let thread = ThreadParams {
                boost_reasoning,
                ..Default::default()
            };
            let snapshot = TrajectorySnapshot::from_thread_parts(
                "reasoning-chat".to_string(),
                &thread,
                Vec::new(),
                "2026-06-18T00:00:00Z".to_string(),
                1,
            );
            let value = serde_json::to_value(snapshot).unwrap();
            let expected = boost_reasoning.map(serde_json::Value::Bool);
            assert_eq!(value.get("boost_reasoning"), expected.as_ref());
            let restored: TrajectorySnapshot = serde_json::from_value(value).unwrap();
            assert_eq!(restored.boost_reasoning, boost_reasoning);
        }
    }

    #[test]
    fn pending_deliveries_roundtrip_and_legacy_absence() {
        use refact_core::chat_types::PushMode;
        let mut snapshot = snapshot();
        let mut delivery = PendingDelivery::with_id(
            "stable-id",
            vec![ChatMessage::new("user".into(), "queued".into())],
            PushMode::WhenIdle,
            "test",
            true,
        );
        delivery.enqueued_at_ms = 42;
        snapshot.pending_deliveries.push(delivery.clone());
        let mut value = serde_json::to_value(&snapshot).unwrap();
        let decoded: TrajectorySnapshot = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded.pending_deliveries, vec![delivery]);
        value.as_object_mut().unwrap().remove("pending_deliveries");
        value
            .as_object_mut()
            .unwrap()
            .remove("auto_compression_cap_pending");
        let legacy: TrajectorySnapshot = serde_json::from_value(value).unwrap();
        assert!(legacy.pending_deliveries.is_empty());
        assert!(serde_json::to_value(legacy)
            .unwrap()
            .get("pending_deliveries")
            .is_none());
    }

    #[test]
    fn delivery_status_records_roundtrip_and_legacy_absence() {
        let mut snapshot = snapshot();
        snapshot.dropped_deliveries.push(DeliveryStatusRecord {
            id: "expired-1".to_string(),
            status: refact_core::chat_types::DeliveryStatus::Expired,
        });
        let mut value = serde_json::to_value(&snapshot).unwrap();
        let decoded: TrajectorySnapshot = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded.dropped_deliveries, snapshot.dropped_deliveries);
        value.as_object_mut().unwrap().remove("dropped_deliveries");
        let legacy: TrajectorySnapshot = serde_json::from_value(value).unwrap();
        assert!(legacy.dropped_deliveries.is_empty());
    }

    #[test]
    fn trajectory_snapshot_goal_roundtrip() {
        let mut snapshot = snapshot();
        let goal = goal_snapshot();
        snapshot.goal = Some(goal.clone());

        let encoded = serde_json::to_string(&snapshot).unwrap();
        let decoded: TrajectorySnapshot = serde_json::from_str(&encoded).unwrap();

        assert_eq!(decoded.goal, Some(goal));
    }

    #[test]
    fn trajectory_snapshot_auto_compression_cap_roundtrip_and_legacy_absence() {
        let mut thread = ThreadParams::default();
        thread.auto_compression_cap = Some(4096);
        let snapshot = TrajectorySnapshot::from_thread_parts(
            "cap-chat".to_string(),
            &thread,
            Vec::new(),
            "2026-06-18T00:00:00Z".to_string(),
            1,
        );
        let mut value = serde_json::to_value(&snapshot).unwrap();
        let decoded: TrajectorySnapshot = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded.auto_compression_cap, Some(4096));
        assert!(decoded.auto_compression_cap_pending);
        value
            .as_object_mut()
            .unwrap()
            .remove("auto_compression_cap_pending");

        value
            .as_object_mut()
            .unwrap()
            .remove("auto_compression_cap");
        let legacy: TrajectorySnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(legacy.auto_compression_cap, None);
        assert!(!legacy.auto_compression_cap_pending);
    }

    #[test]
    fn tolerant_goal_ledger_skips_unknown_ops_and_keeps_known() {
        let mut snapshot = snapshot();
        snapshot.goal_ledger = vec![GoalLedgerEntry {
            seq: 1,
            at_ms: 1_000,
            op: GoalLedgerOp::NudgeRecorded,
        }];
        let mut value = serde_json::to_value(&snapshot).unwrap();
        value["goal_ledger"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"seq": 2, "at_ms": 2_000, "op": "from_the_future", "x": 1}));

        let decoded: TrajectorySnapshot = serde_json::from_value(value).unwrap();

        assert_eq!(decoded.goal_ledger.len(), 1);
        assert_eq!(decoded.goal_ledger[0].seq, 1);
    }

    #[test]
    fn goal_verification_blocked_until_ms_roundtrips() {
        let mut snapshot = snapshot();
        snapshot.goal_verification_blocked_until_ms = Some(4_242);

        let encoded = serde_json::to_string(&snapshot).unwrap();
        let decoded: TrajectorySnapshot = serde_json::from_str(&encoded).unwrap();

        assert_eq!(decoded.goal_verification_blocked_until_ms, Some(4_242));
    }

    #[test]
    fn pending_questions_roundtrip_and_legacy_absence() {
        let mut value = serde_json::to_value(snapshot()).unwrap();
        assert!(value.get("pending_questions").is_none());
        let legacy: TrajectorySnapshot = serde_json::from_value(value.clone()).unwrap();
        assert!(legacy.pending_questions.is_empty());
        value["pending_questions"] = serde_json::json!([{
            "tool_call_id": "ask-1",
            "questions": [{ "id": "choice", "type": "yes_no", "text": "Continue?" }],
            "asked_at_ms": 100,
            "status": "pending",
            "answers": []
        }]);
        let snapshot: TrajectorySnapshot = serde_json::from_value(value).unwrap();
        let saved = serde_json::to_string(&snapshot).unwrap();
        let restored: TrajectorySnapshot = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.pending_questions, snapshot.pending_questions);
        assert_eq!(restored.pending_questions[0].tool_call_id, "ask-1");
        assert_eq!(
            restored.pending_questions[0].status,
            refact_chat_api::PendingQuestionStatus::Pending
        );
    }

    #[test]
    fn pending_browser_decision_roundtrips_without_proposed_message_payload() {
        let mut snapshot = snapshot();
        snapshot.pending_browser_decision = Some(PendingBrowserDecisionSnapshot {
            version: 1,
            pending_message_id: "browser-pending".to_string(),
            client_message_id: Some("optimistic-browser".to_string()),
            browser_runtime_id: Some("browser-runtime".to_string()),
            requires_revalidation: true,
        });

        let value = serde_json::to_value(&snapshot).unwrap();
        assert!(value["pending_browser_decision"].get("content").is_none());
        assert!(value["pending_browser_decision"]
            .get("attachments")
            .is_none());
        let restored: TrajectorySnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(
            restored.pending_browser_decision,
            snapshot.pending_browser_decision
        );
    }

    #[test]
    fn trajectory_snapshot_waiting_for_card_ids_roundtrip() {
        let mut snapshot = snapshot();
        snapshot.waiting_for_card_ids = vec!["T-1".to_string(), "T-2".to_string()];

        let encoded = serde_json::to_string(&snapshot).unwrap();
        let decoded: TrajectorySnapshot = serde_json::from_str(&encoded).unwrap();

        assert_eq!(
            decoded.waiting_for_card_ids,
            vec!["T-1".to_string(), "T-2".to_string()]
        );
    }
}
