use std::collections::BTreeMap;

use refact_chat_api::NotificationEvent;
use refact_chat_history::trajectory_event::TrajectoryEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Identity;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatPersistencePayload {
    pub incarnation: String,
    pub live_version: u64,
    pub saved_version: Option<u64>,
    pub pending_since: Option<u64>,
    #[serde(flatten)]
    pub state: ChatPersistenceState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChatPersistenceState {
    Saved,
    Pending,
    Failed { reason: ChatPersistenceFailure },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatPersistenceFailure {
    SourceConflict,
    SourceBusy,
    StorageUnavailable,
    Encode,
    DurabilityUncertain,
    OwnerUnavailable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ClientStatePayload<T> {
    Snapshot {
        schema_version: u8,
        sections: BTreeMap<ClientStateSection, Option<T>>,
    },
    Change {
        schema_version: u8,
        section: ClientStateSection,
        value: Option<T>,
    },
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientStateSection {
    Caps,
    Modes,
    Indexing,
}

#[derive(Serialize, Deserialize)]
pub struct CapsMetadata {
    pub caps_version: i64,
    pub chat_models: BTreeMap<String, ModelMetadata>,
    pub chat_default_model: String,
    pub chat_model_2: String,
    pub task_planner_agent_model: String,
    pub chat_thinking_model: String,
    pub chat_light_model: String,
    pub chat_buddy_model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chat_memory_model: String,
    pub metadata: Features,
}

#[derive(Serialize, Deserialize)]
pub struct Features {
    pub features: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_model_discovery: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct ModelMetadata {
    #[serde(rename = "type")]
    pub model_type: String,
    pub id: String,
    pub name: String,
    pub display_name: Option<String>,
    pub n_ctx: usize,
    pub enabled: bool,
    pub supports_tools: bool,
    pub supports_multimodality: bool,
    pub supports_clicks: bool,
    pub supports_agent: bool,
    pub reasoning_effort_options: Option<Vec<String>>,
    pub supports_thinking_budget: bool,
    pub supports_adaptive_thinking_budget: bool,
    pub max_thinking_tokens: Option<usize>,
    pub supports_temperature: bool,
    pub default_temperature: Option<f32>,
    pub default_frequency_penalty: Option<f32>,
    pub default_max_tokens: Option<usize>,
    pub max_output_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
}

#[derive(Serialize, Deserialize)]
pub struct Pricing {
    pub prompt: f64,
    pub generated: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_over_200k: Option<PricingTier>,
}

#[derive(Serialize, Deserialize)]
pub struct PricingTier {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<f64>,
}

#[derive(Serialize, Deserialize)]
pub struct ModesMetadata {
    pub modes: Vec<ModeMetadata>,
}

#[derive(Serialize, Deserialize)]
pub struct ModeMetadata {
    pub id: String,
    pub title: String,
    pub description: String,
    pub tools_count: usize,
    pub thread_defaults: ThreadDefaults,
    pub ui: ModeUi,
}

#[derive(Serialize, Deserialize)]
pub struct ThreadDefaults {
    pub include_project_info: bool,
    pub auto_approve_editing_tools: bool,
    pub auto_approve_dangerous_commands: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ModeUi {
    pub order: i32,
    pub tags: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexingState {
    #[default]
    TurnedOff,
    Indexing,
    Working,
    Error,
}

#[derive(Default, Serialize, Deserialize)]
pub struct IndexingCounts {
    pub nodes: i64,
    pub edges: i64,
    pub files: i64,
    pub fts_docs: i64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct IndexingMetadata {
    pub counts: Option<IndexingCounts>,
    pub queued: usize,
    pub cross_file_edges: Option<i64>,
    pub cross_file_ready: bool,
    pub throughput_files_per_min: f64,
    pub eta_seconds: Option<u64>,
    pub state: IndexingState,
    pub parse_failures: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRootsPayload {
    pub workspace_roots: Vec<String>,
    pub project_root: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Starting,
    Ready,
    Draining,
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerHealthPayload {
    pub state: WorkerState,
    pub instance_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineIdentityPayload {
    #[serde(flatten)]
    pub identity: Identity,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSkillsPayload {
    pub skills_available: usize,
    #[serde(default)]
    pub skills_free_slots: usize,
    #[serde(default)]
    pub skills_slot_limit: usize,
    pub skills_included: Vec<String>,
    pub skills_enabled: bool,
    pub active_skill: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_skills: Vec<ActiveSkillSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_context_off: Option<bool>,
}

/// UI metadata only. Authorization stays in the live chat and snapshot services.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveSkillSummary {
    pub id: String,
    pub revision: String,
    pub origin: refact_chat_api::SkillActivationOrigin,
}

/// `chat.collaboration` is an invalidation lane: it never carries thread content, actors or inbox
/// recipients. A subscriber refetches the authorized collaboration snapshot over HTTP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatCollaborationPayload {
    /// The latest collaboration revision this worker observed for the chat; `None` before the
    /// lane saw its first change.
    pub revision: Option<u64>,
    /// Presence-only invalidations of this lane. Presence can repeat a revision.
    pub presence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPagination {
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub total_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HistoryListPayload<T = Value> {
    Snapshot {
        trajectories: Vec<T>,
        pagination: HistoryPagination,
    },
    Delta(TrajectoryEvent),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NotificationsPayload {
    Snapshot {
        notifications: Vec<NotificationEvent>,
    },
    Delta(NotificationEvent),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatActivityPayload {
    pub chats: Vec<ChatActivityRow>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatActivityRow {
    pub id: String,
    pub title: String,
    pub updated_at_ms: i64,
    pub session_state: Option<String>,
    pub recovery_state: Option<String>,
    pub schedule_count: usize,
    pub paused_schedule_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupStatusPayload {
    pub configured: bool,
    pub reasons: Vec<String>,
    pub detail: SetupStatusDetail,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupStatusDetail {
    pub project_root: Option<String>,
    pub has_agents_md: bool,
    pub has_knowledge: bool,
    pub has_trajectories: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaRefreshRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuotaRefreshAck {
    pub accepted: bool,
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json, to_value};

    use super::ChatCollaborationPayload;

    #[test]
    fn collaboration_invalidation_has_only_revision_and_presence() {
        let payload = ChatCollaborationPayload {
            revision: Some(7),
            presence: 2,
        };
        assert_eq!(
            to_value(payload).unwrap(),
            json!({"revision": 7, "presence": 2})
        );
        assert_eq!(
            to_value(ChatCollaborationPayload::default()).unwrap(),
            json!({"revision": null, "presence": 0})
        );
        for leaked in [
            json!({"revision": 1, "presence": 0, "inbox_accounts": ["acct"]}),
            json!({"revision": 1, "presence": 0, "body": "secret"}),
        ] {
            assert!(from_value::<ChatCollaborationPayload>(leaked).is_err());
        }
    }
}
