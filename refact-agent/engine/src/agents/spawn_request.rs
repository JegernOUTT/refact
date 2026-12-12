//! What a background-agent launch takes and returns. Moved down from `agents::spawn` (now in
//! `refact-agents-rt`) so core can build the launches it hands to the agents runtime through
//! `wiring::agents`.

use std::sync::Arc;

use refact_core::chat_types::PushMode;
use serde_json::Value;
use tokio::sync::{Mutex as AMutex, mpsc::UnboundedSender, oneshot};

use crate::agents::types::{BackgroundAgent, BgAgentKind};
use crate::call_validation::ChatMessage;
use crate::chat::types::{GoalBudget, GoalCriterion, TaskMeta};
use crate::worktrees::types::WorktreeMeta;

#[derive(Clone)]
pub struct ParentInheritedLaunch {
    pub thread: crate::chat::types::ThreadParams,
    pub context_messages: Vec<ChatMessage>,
    pub parent_instructions: Option<String>,
}

#[derive(Clone)]
pub struct SpawnRequest {
    pub parent_inherited_launch: Option<ParentInheritedLaunch>,
    pub native_supervision_guard: Option<crate::supervision::authority::NativeSpawnGuard>,
    pub kind: BgAgentKind,
    pub parent_chat_id: String,
    pub parent_root_chat_id: Option<String>,
    pub parent_tool_call_id: Option<String>,
    pub config_name: String,
    pub title: String,
    pub prompt: String,
    pub initial_context_messages: Vec<ChatMessage>,
    pub history_source_model: Option<String>,
    pub custom_instructions: Option<String>,
    pub tools: Option<Vec<String>>,
    pub target_files: Vec<String>,
    pub max_steps: usize,
    pub model: String,
    pub model_type: Option<String>,
    pub context_tokens_cap: Option<usize>,
    pub goal: Option<SpawnGoal>,
    pub plan: Option<String>,
    pub deliverable: Option<refact_chat_api::DeliverableContract>,
    pub profile: Option<super::profile::ResolvedProfile>,
    pub worktree_mode: SpawnWorktreeMode,
    pub parent_subchat_tx: Option<Arc<AMutex<UnboundedSender<Value>>>>,
    pub parent_worktree: Option<WorktreeMeta>,
    pub parent_task_meta: Option<TaskMeta>,
    pub subchat_depth: usize,
    pub notify_parent: NotifyParent,
    pub completion_push: PushMode,
}

#[derive(Clone, PartialEq, serde::Serialize)]
pub struct SpawnGoal {
    pub content: String,
    pub criteria: Vec<GoalCriterion>,
    pub budget: Option<GoalBudget>,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub enum SpawnWorktreeMode {
    #[default]
    Inherit,
    Isolated {
        auto_merge: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NotifyParent {
    Auto,
    Silent,
}

pub struct SpawnHandle {
    pub route: refact_core::chat_types::AgentRoute,
    pub agent_id: String,
    pub child_chat_id: String,
    pub launch_revision: u64,
    pub launch_digest: String,
    pub worktree_branch: Option<String>,
    pub auto_merge: Option<bool>,
    pub completion_rx: oneshot::Receiver<BackgroundAgent>,
}
