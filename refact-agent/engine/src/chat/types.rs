use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, Mutex as AMutex, Notify};

use crate::call_validation::{ChatMessage, ChatUsage};
use refact_runtime_api::{ToolCatalogSnapshot, TurnToolPool};

pub use refact_chat_api::ChatOwnerId;
pub use refact_chat_api::chat_local_types::{
    max_queue_size, session_cleanup_interval, session_idle_timeout, stream_heartbeat,
    stream_idle_timeout, stream_total_timeout, EnqueueCommandOutcome, PendingBrowserMessage,
    TrajectorySourceIdentity,
};
pub use refact_chat_api::{
    delivery_id_of_message, ActiveCommandContext, BackgroundAgentSummary, BrowserMeta,
    BrowserSnapshot, BrowserTabInfo, BuddyThreadMeta, CausalStamp, ChatCommand, ChatEvent,
    CommandRequest, CompressionPhase, CompressionReason, CriterionEvidence, CriterionVerdict,
    DeliveryOutcome, DeliveryStatus, DeliveryStatusRecord, DeltaOp, DiffBox, EventEnvelope,
    GoalAttempt, GoalBudget, GoalCriterion, GoalEvent, GoalLedgerEntry, GoalLedgerOp, GoalProgress,
    GoalSnapshot, GoalStatus, GoalWait, GoalWaitResume, GoalWaitSubject, PauseReason,
    PendingDelivery, PendingQuestion, PendingQuestionSet, PendingQuestionStatus, PushMode,
    QuestionAnswer, QueuedItem, RuntimeState, SessionState, TaskMeta, ThreadParams, TimelineEntry,
    ToolDecisionItem, VerdictSource, WindowBounds, WorktreeMeta, CLIENT_MESSAGE_ID_EXTRA_KEY,
    DELIVERY_COMMAND_TYPE, DELIVERY_EXTRA_KEY,
};

fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Escalating goal-nudge backoff: each consecutive no-progress turn doubles the
/// effective cooldown (`cooldown_ms << min(no_progress_turns, BACKOFF_SHIFT_CAP)`),
/// capped at `MAX_BACKOFF_MS`. With `no_progress_turns == 0` it is the plain cooldown.
pub const GOAL_NUDGE_BACKOFF_SHIFT_CAP: u32 = 8;
pub const GOAL_NUDGE_MAX_BACKOFF_MS: u64 = 300_000;

pub trait GoalSnapshotBudgetExt {
    fn goal_budget_exhaustion_status_at(&self, now_ms: u64) -> Option<GoalStatus>;
    fn goal_budget_exhausted_at(&self, now_ms: u64) -> bool;
    fn goal_budget_exhausted(&self) -> bool;
    fn goal_can_pursue_at(&self, now_ms: u64) -> bool;
    fn goal_can_pursue(&self) -> bool;
    fn goal_nudge_ready_at(&self, now_ms: u64) -> bool;
    fn goal_nudge_ready_at_with_backoff(&self, now_ms: u64) -> bool;
    fn goal_record_progress(&mut self, tokens: u64, made_progress: bool, cost_cents: u64);
    fn goal_record_verifier_attempt(&mut self, tokens: u64);
    fn goal_note_no_progress_turn(&mut self);
    fn goal_record_nudge(&mut self, at_ms: u64);
    fn goal_reset_no_progress(&mut self);
    fn goal_push_attempt(&mut self, attempt: GoalAttempt);
    fn goal_push_event(&mut self, event: GoalEvent);
}

impl GoalSnapshotBudgetExt for GoalSnapshot {
    fn goal_budget_exhaustion_status_at(&self, now_ms: u64) -> Option<GoalStatus> {
        refact_chat_api::goal_budget_exhaustion_status(&self.budget, &self.progress, now_ms)
    }

    fn goal_budget_exhausted_at(&self, now_ms: u64) -> bool {
        self.goal_budget_exhaustion_status_at(now_ms).is_some()
    }

    fn goal_budget_exhausted(&self) -> bool {
        self.goal_budget_exhausted_at(epoch_ms_now())
    }

    fn goal_can_pursue_at(&self, now_ms: u64) -> bool {
        self.active && self.status == GoalStatus::Active && !self.goal_budget_exhausted_at(now_ms)
    }

    fn goal_can_pursue(&self) -> bool {
        self.goal_can_pursue_at(epoch_ms_now())
    }

    fn goal_nudge_ready_at(&self, now_ms: u64) -> bool {
        self.progress.last_nudge_at_ms == 0
            || now_ms
                >= self
                    .progress
                    .last_nudge_at_ms
                    .saturating_add(self.budget.cooldown_ms)
    }

    fn goal_nudge_ready_at_with_backoff(&self, now_ms: u64) -> bool {
        if self.progress.last_nudge_at_ms == 0 {
            return true;
        }
        let shift = self
            .progress
            .no_progress_turns
            .min(GOAL_NUDGE_BACKOFF_SHIFT_CAP);
        let effective_cooldown_ms = self
            .budget
            .cooldown_ms
            .saturating_mul(1u64 << shift)
            .min(GOAL_NUDGE_MAX_BACKOFF_MS);
        now_ms
            >= self
                .progress
                .last_nudge_at_ms
                .saturating_add(effective_cooldown_ms)
    }

    fn goal_record_progress(&mut self, tokens: u64, made_progress: bool, cost_cents: u64) {
        if self.progress.started_at_ms == 0 {
            self.progress.started_at_ms = epoch_ms_now();
        }
        self.progress.turns_used = self.progress.turns_used.saturating_add(1);
        self.progress.tokens_used = self.progress.tokens_used.saturating_add(tokens);
        self.progress.cost_used_cents = self.progress.cost_used_cents.saturating_add(cost_cents);
        if made_progress {
            self.progress.no_progress_turns = 0;
        } else {
            self.progress.no_progress_turns = self.progress.no_progress_turns.saturating_add(1);
        }
        match self.goal_budget_exhaustion_status_at(epoch_ms_now()) {
            Some(status) => self.status = status,
            None if matches!(
                self.status,
                GoalStatus::BudgetExhausted | GoalStatus::NoProgress
            ) =>
            {
                self.status = GoalStatus::Active;
            }
            None => {}
        }
    }

    fn goal_record_verifier_attempt(&mut self, tokens: u64) {
        if self.progress.started_at_ms == 0 {
            self.progress.started_at_ms = epoch_ms_now();
        }
        self.progress.turns_used = self.progress.turns_used.saturating_add(1);
        self.progress.tokens_used = self.progress.tokens_used.saturating_add(tokens);
        match self.goal_budget_exhaustion_status_at(epoch_ms_now()) {
            Some(status) => self.status = status,
            None if matches!(
                self.status,
                GoalStatus::BudgetExhausted | GoalStatus::NoProgress
            ) =>
            {
                self.status = GoalStatus::Active;
            }
            None => {}
        }
    }

    fn goal_note_no_progress_turn(&mut self) {
        if self.progress.started_at_ms == 0 {
            self.progress.started_at_ms = epoch_ms_now();
        }
        self.progress.no_progress_turns = self.progress.no_progress_turns.saturating_add(1);
        match self.goal_budget_exhaustion_status_at(epoch_ms_now()) {
            Some(status) => self.status = status,
            None if matches!(
                self.status,
                GoalStatus::BudgetExhausted | GoalStatus::NoProgress
            ) =>
            {
                self.status = GoalStatus::Active;
            }
            None => {}
        }
    }

    fn goal_record_nudge(&mut self, at_ms: u64) {
        self.progress.last_nudge_at_ms = at_ms;
    }

    fn goal_reset_no_progress(&mut self) {
        self.progress.no_progress_turns = 0;
        self.snoozed_until_ms = None;
        self.wait = None;
        if matches!(
            self.status,
            GoalStatus::BudgetExhausted | GoalStatus::NoProgress
        ) {
            self.status = self
                .goal_budget_exhaustion_status_at(epoch_ms_now())
                .unwrap_or(GoalStatus::Active);
        }
    }

    fn goal_push_attempt(&mut self, attempt: GoalAttempt) {
        self.attempts.push(attempt);
    }

    fn goal_push_event(&mut self, event: GoalEvent) {
        self.events.push(event);
    }
}

pub(crate) trait TrajectorySourceIdentitySessionExt {
    fn from_session(session: &ChatSession) -> Self;
    fn matches_session(&self, session: &ChatSession) -> bool;
    fn matches_session_for_delete(&self, session: &ChatSession) -> bool;
}

impl TrajectorySourceIdentitySessionExt for TrajectorySourceIdentity {
    fn from_session(session: &ChatSession) -> Self {
        Self::from_session_parts(&session.thread)
    }

    fn matches_session(&self, session: &ChatSession) -> bool {
        &Self::from_session(session) == self
    }

    fn matches_session_for_delete(&self, session: &ChatSession) -> bool {
        let active_source = Self::from_session(session);
        match (self, active_source) {
            (
                Self::Task {
                    task_id,
                    role,
                    agent_id,
                    card_id,
                    planner_chat_id,
                },
                Self::Task {
                    task_id: active_task_id,
                    role: active_role,
                    agent_id: active_agent_id,
                    card_id: active_card_id,
                    planner_chat_id: active_planner_chat_id,
                },
            ) => {
                task_id == &active_task_id
                    && role == &active_role
                    && agent_id
                        .as_ref()
                        .is_none_or(|agent_id| Some(agent_id) == active_agent_id.as_ref())
                    && card_id
                        .as_ref()
                        .is_none_or(|card_id| Some(card_id) == active_card_id.as_ref())
                    && planner_chat_id.as_ref().is_none_or(|planner_chat_id| {
                        Some(planner_chat_id) == active_planner_chat_id.as_ref()
                    })
            }
            (left, right) => left == &right,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ExternalReloadPending {
    Update { source: TrajectorySourceIdentity },
    Delete { source: TrajectorySourceIdentity },
}

impl ExternalReloadPending {
    pub(crate) fn update(source: TrajectorySourceIdentity) -> Self {
        Self::Update {
            source,
        }
    }

    pub(crate) fn delete(source: TrajectorySourceIdentity) -> Self {
        Self::Delete {
            source,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EnrichmentTurnIdentity {
    pub revision: u64,
    pub latest_user_id: String,
    pub query_fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlannerPause {
    pub since: String,
    pub by: Option<String>,
}

/// Private, single-use continuation. A receipt is progress metadata, never authority.
/// Preparation must re-admit the same nonce against fresh Review scope and policy.
pub struct ReviewReadinessContinuation {
    pub turn_nonce: String,
    pub receipt: crate::tool_jobs::JobReceipt,
    pub command: ActiveCommandContext,
    pub(super) goal_wake: Option<super::queue::GoalWakePin>,
    pub(super) recovery: Option<(
        Arc<refact_core::recovery::RecoveryBudget>,
        refact_core::recovery::RecoveryPolicySource,
    )>,
    pub(super) turn_settings: Option<Arc<super::handlers::instant_settings::PinnedOrdinary>>,
    pub trajectory_version: u64,
    pub thread_fingerprint: serde_json::Value,
    pub cancelled: Arc<AtomicBool>,
    pub ready: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerRestoreAuthority {
    Current,
    RetiredHistorical,
}

/// What fences a chat's queued deliveries against the runners that own the chat
/// in turn.
#[derive(Default)]
pub struct RunnerCustody {
    /// Counts runner claims of the chat: a runner hands its chat back only while
    /// no later claim has been made.
    pub(crate) epoch: u64,
    /// Opened for a resume rather than by the chat's open path: the first
    /// acceptance that takes the chat runs the open's reconciliation (reporting
    /// jobs a restart orphaned), even after an earlier acceptance was refused.
    pub reconcile_on_acceptance: bool,
    /// Delivery ids cancelled for good while this chat was loaded (its agent's
    /// registry keeps them durably): never admitted to or landed in the chat
    /// again, whichever path brings them.
    pub cancelled_deliveries: std::collections::HashSet<String>,
}

pub struct ChatSession {
    pub worker_restore_authority: WorkerRestoreAuthority,
    pub(crate) settings: std::sync::Mutex<super::handlers::instant_settings::SettingsState>,
    #[cfg(any(test, feature = "test-support"))]
    pub test_queue_capacity: Option<usize>,
    pub review_readiness_pending: Option<ReviewReadinessContinuation>,
    pub review_readiness_resume_nonce: Option<String>,
    pub verifier_readiness_pending: Option<super::goal_verifier::VerifierReadinessContinuation>,
    pub verifier_readiness_resume_nonce: Option<String>,
    pub(crate) delivery_save_id: uuid::Uuid,
    pub(crate) instant_enrichment_epoch: u64,
    pub(super) knowledge_followups: super::generation::KnowledgeFollowups,
    pub(crate) instant_enrichment_results: VecDeque<(
        super::instant_enrichment::InstantEnrichmentTicket,
        super::instant_enrichment::InstantEnrichmentResult,
    )>,
    pub native_commands_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    /// Commands the queue processor has taken off the queue and not finished handling.
    pub commands_taken: usize,
    // A selected goal wake yields to a queued command until it enters preparation.
    pub(super) goal_wake_awaiting_preparation: bool,
    /// Live only: a restored chat may try preparing its preamble again.
    pub(super) unsent_preamble_notice_id: Option<String>,
    /// Who started the current turn, latched when it started; `None` until a turn starts.
    pub turn_origin: Option<refact_chat_history::history_gates::TurnOrigin>,
    /// Client message id of the user row whose command started the current turn: a send or a
    /// question answer. `None` when anything else started it. A send latches it with
    /// `turn_origin`; an answer only once it is accepted.
    pub(crate) turn_client: Option<String>,
    pub goal_wake_turn: bool,
    pub runner_lease: Option<(String, Arc<AtomicBool>)>,
    /// Claims of this chat by runners, and moves of its queue (see `RunnerCustody`).
    pub runner_custody: RunnerCustody,
    pub(crate) runner_message_digest: Option<[u8; 32]>,
    pub recovery_policy_source: refact_core::recovery::RecoveryPolicySource,
    pub recovery_notify: Arc<Notify>,
    pub recovery_budget: Option<Arc<refact_core::recovery::RecoveryBudget>>,
    pub chat_id: String,
    pub thread: ThreadParams,
    pub messages: Vec<ChatMessage>,
    pub(super) persistence_history: super::persistence::history::History,
    pub(super) authors: Vec<refact_chat_api::ChatAuthor>,
    pub(super) persistence_source: Option<super::persistence::Source>,
    pub(super) persistence_binding: Option<(std::path::PathBuf, super::persistence::FilePin)>,
    /// Somebody else deleted the chat, so this session was emptied. Says nothing any more once there
    /// is another `persistence_binding`.
    pub(super) deleted_elsewhere: bool,
    pub runtime: RuntimeState,
    pub(crate) planner_pause: Option<PlannerPause>,
    pub planner_pause_revision: u64,
    pub planner_pause_pending_tools: bool,
    pub board_restored_pending_tools: bool,
    pub(crate) task_goal_messages: Option<Vec<ChatMessage>>,
    pub(crate) task_goal_partial_write: Option<Arc<crate::tasks::goal::TaskGoalPartialWrite>>,
    pub(super) project_goal_custody: Option<refact_work_core::store::goals::GoalWorkCustody>,
    pub project_goal_run: Option<crate::coordination::launch_intents::GoalRunOwner>,
    pub project_goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
    pub goal: Option<GoalSnapshot>,
    pub goal_active: bool,
    pub goal_status: Option<GoalStatus>,
    pub goal_turns_used: u32,
    pub goal_tokens_used: u64,
    pub goal_no_progress_turns: u32,
    pub pending_context_rebuild: Option<super::context_rebuild::PendingContextRebuild>,
    pub pending_mode_handoff: Option<serde_json::Value>,
    pub last_rebuild_attempt_version: Option<u64>,
    pub is_compressing: bool,
    pub compression_phase: Option<CompressionPhase>,
    pub compression_reason: Option<CompressionReason>,
    pub(crate) compression_attempt_generation: u64,
    pub(crate) active_compression_attempt: Option<u64>,
    pub(crate) compression_attempt_started_at_ms: Option<u64>,
    pub(crate) compression_abort_flag: Option<Arc<AtomicBool>>,
    pub(crate) compression_abort_token: Option<tokio_util::sync::CancellationToken>,
    pub draft_message: Option<ChatMessage>,
    pub draft_usage: Option<ChatUsage>,
    pub command_queue: VecDeque<CommandRequest>,
    pub event_seq: u64,
    pub event_tx: broadcast::Sender<Arc<String>>,
    pub(super) ui_event_tx: broadcast::Sender<Arc<serde_json::Value>>,
    pub(super) ui_history_revision: String,
    pub delivery_capacity: Arc<Notify>,
    pub state_changed: Arc<Notify>,
    pub trajectory_events_tx: Option<broadcast::Sender<super::trajectories::TrajectoryEvent>>,
    pub recent_request_ids: VecDeque<String>,
    pub recent_request_ids_set: HashSet<String>,
    pub abort_flag: Arc<AtomicBool>,
    /// Origin-bound execution cancellation. Never reset an Arc held by an old job.
    pub execution_abort: Arc<AtomicBool>,
    pub execution_cancellation: tokio_util::sync::CancellationToken,
    pub interruptible_waits: usize,
    /// Active opt-ins only; the wait token is shared by the whole tool window.
    pub(crate) quiet_waits: usize,
    pub wait_delivery_boundary: bool,
    pub(crate) wait_tool_window_active: bool,
    pub wait_interrupt_flag: Arc<AtomicBool>,
    pub wait_interrupt_token: tokio_util::sync::CancellationToken,
    pub user_interrupt_flag: Arc<AtomicBool>,
    pub queue_processor_running: Arc<AtomicBool>,
    pub queue_notify: Arc<Notify>,
    pub queue_processor_counters: Arc<QueueProcessorCounters>,
    pub last_activity: Instant,
    pub(crate) idle_cleanup_scheduled: bool,
    pub(crate) observations: super::observations::Observations,
    pub(crate) task_monitor_changed: Option<Arc<Notify>>,
    /// Trusted creation/restoration project; not request-editable thread metadata.
    pub work_project_root: Option<std::path::PathBuf>,
    pub(crate) restored_planner_path: Option<std::path::PathBuf>,
    /// The first preamble skipped project memories while the index was busy.
    pub(crate) memories_deferred: bool,
    pub(super) fresh_client_chat: bool,
    /// The mode scope this chat was admitted in when it is bound to no project root or worktree.
    pub admission_scope: Option<crate::yaml_configs::mode_scope::ModeScope>,
    /// See `refact_chat_api::EmptyPromptGovernance`.
    pub(crate) empty_prompt_governance: Option<refact_chat_api::EmptyPromptGovernance>,
    /// This chat's scope binding as the session store's readers see it without the chat's lock.
    pub(crate) scope_binding: crate::yaml_configs::mode_scope::SharedScopeBinding,
    pub(crate) work_provenance: crate::coordination::provenance::WorkProvenance,
    pub work_capsule_state: crate::coordination::capsule::CapsuleState,
    pub(crate) work_catalog_signature: String,
    pub(crate) work_catalog_publisher:
        std::sync::Weak<crate::coordination::catalog_cache::SessionPublications>,
    pub last_stream_delta_at: Option<Instant>,
    pub command_enqueued_at: HashMap<String, Instant>,
    pub(crate) live_diagnostics: super::live_diagnostics::RuntimeDiagnostics,
    pub stream_started_at: Option<Instant>,
    pub confirmation_paused_at: Option<(Instant, HashSet<String>)>,
    pub approval_wrapper_calls: HashMap<String, crate::call_validation::ChatToolCall>,
    pub automation_approval_receipts:
        HashMap<String, refact_scheduler_core::automation_approval::AutomationApprovalReceipt>,
    pub(crate) app_workspace_mutation_lock: Arc<AMutex<()>>,
    pub last_tool_started_at: Option<Instant>,
    pub last_tool_progress_at: Option<Instant>,
    pub trajectory_dirty: bool,
    pub trajectory_version: u64,
    pub(crate) verifier_trajectory_revision: u64,
    pub(crate) task_goal_verifier_revision: Option<u64>,
    pub trajectory_committed_version: u64,
    pub trajectory_save_in_flight: bool,
    pub trajectory_save_queued: bool,
    pub trajectory_save_mutex: Arc<AMutex<()>>,
    pub trajectory_commit_notify: Arc<Notify>,
    pub trajectory_save_error: Option<String>,
    pub created_at: String,
    pub closed: bool,
    pub closed_flag: Arc<AtomicBool>,
    pub external_reload_pending: Option<ExternalReloadPending>,
    pub last_prompt_messages: Vec<ChatMessage>,
    pub(crate) tool_exposure_has_parent: Arc<tokio::sync::OnceCell<bool>>,
    pub tool_catalog: Option<Arc<ToolCatalogSnapshot>>,
    pub turn_tool_pool: Option<TurnToolPool>,
    /// The paused batch's assistant message id and what its calls were checked against: the
    /// approval resume runs them under it. Dropped with the pause, or when the turn's state is.
    pub paused_tool_binding: Option<(String, super::tools::ToolBatchBinding)>,
    /// Identity of the tool-confirmation pause asking now: every pause that asks a person gets a
    /// new one, and each queued tool decision carries the one it was admitted against, so it
    /// answers only that ask (one call can be asked about again under the same tool call id).
    pub tool_pause_epoch: u64,
    pub pending_max_new_tokens_boost: Option<usize>,
    pub cache_guard_snapshot: Option<serde_json::Value>,
    pub cache_guard_request_generation: u64,
    pub cache_guard_snapshot_generation: u64,
    pub cache_guard_reset_generation: u64,
    pub cache_guard_force_next: bool,
    pub provider_usage_stale: bool,
    /// Usage restored from disk may describe history edited before the restart.
    pub provider_context_tokens: Option<usize>,
    pub task_agent_error: Option<String>,
    pub pending_browser_message: Option<PendingBrowserMessage>,
    pub post_tool_side_effects: VecDeque<ChatMessage>,
    /// Deliveries accepted by this session and waiting for their `push` boundary.
    pub pending_deliveries: VecDeque<PendingDelivery>,
    /// Read-only mirror of deliveries owned by the background-agent runner for
    /// this chat. Included in queue snapshots for the UI, never drained here —
    /// the runner registry stays authoritative for them.
    pub runner_pending_deliveries: Vec<PendingDelivery>,
    /// Delivery ids already appended to this chat, for restart-safe dedupe.
    pub delivered_delivery_ids: HashSet<String>,
    /// Terminal delivery audit records not represented by stamped messages,
    /// bounded so receipts stay truthful across restore.
    pub dropped_deliveries: VecDeque<DeliveryStatusRecord>,
    /// Nesting depth of the generation turn loop. Zero means the whole turn
    /// (assistant + multi-step tool loop) has ended, which is the `when_idle`
    /// boundary; the `Idle` runtime state alone can be transient between steps.
    pub turn_depth: usize,
    /// Coalesced non-interrupting generation request from landed deliveries.
    pub delivery_wake_sources: HashSet<&'static str>,
    pub(super) landed_goal_wake: Option<refact_core::chat_types::GoalWakeOrigin>,
    pub active_command: ActiveCommandContext,
    pub pending_skill_invocation: Option<(crate::ext::skill_activation::Activation, String)>,
    pub(crate) skill_invocation: Option<crate::ext::skill_activation::Activation>,
    pub(crate) background_skill_fork: Option<tokio::task::JoinHandle<()>>,
    pub(crate) scheduled_skill_job: Option<(String, String)>,
    pub temporary_skills: crate::ext::temporary_skills::SessionCache,
    pub active_skill_instances: Vec<crate::ext::skill_activation::Activation>,
    pub skills_available_count: usize,
    pub skill_model_index: String,
    pub(crate) tool_guide_mode: crate::ext::skills_context::SkillsAutoTrigger,
    pub skill_load_diagnostics: crate::ext::skill_load_diagnostics::LiveDiagnostics,
    pub(crate) mcp_skill_index_servers: Vec<String>,
    pub skills_included: Vec<String>,
    pub post_turn_task_handles: Vec<tokio::task::JoinHandle<()>>,
    pub openai_codex_websocket: super::openai_codex_ws::OpenAICodexWebSocketSession,
    pub suppress_auto_enrichment_for_next_turn: bool,
    pub(crate) enrichment_identities: HashSet<String>,
    pub wake_up_at: Option<chrono::DateTime<chrono::Utc>>,
    pub waiting_for_card_ids: Vec<String>,
    /// Latest known background agent summaries for this parent chat, keyed by `agent_id`.
    /// Kept in sync by `emit_background_agent_update` and snapshot enrichment paths so
    /// every `ChatEvent::Snapshot` carries the current agent set instead of an empty list.
    pub background_agents: HashMap<String, BackgroundAgentSummary>,
    pub goal_stopped_by_abort: bool,
    /// Identity of the current or most recent run: stamped when the outermost turn starts and
    /// never inherited by a replacement, so a stop addressed to one run cannot stop the next.
    pub run_serial: u64,
    pub goal_ledger: Vec<GoalLedgerEntry>,
    /// Memoized reduction of `goal_ledger` into the sub-goal DAG. The ledger
    /// stays the only source of truth; this is discarded whenever it changes.
    pub(crate) sub_goal_graph_cache: SubGoalGraphCache,
    pub goal_turn_evidence: bool,
    pub goal_verification_blocked_until_ms: Option<u64>,
    pub goal_verification_generation: u64,
    pub pending_questions: Vec<PendingQuestionSet>,
    pub native_decision_receipts: Vec<serde_json::Value>,
}

#[derive(Default)]
pub(crate) struct SubGoalGraphCache {
    pub(crate) reduced: std::sync::Mutex<Option<SubGoalGraphCacheEntry>>,
    pub(crate) reductions: std::sync::atomic::AtomicU64,
}

pub(crate) struct SubGoalGraphCacheEntry {
    pub(crate) ledger_seq: u64,
    pub(crate) ledger_len: usize,
    pub(crate) graph: Arc<refact_chat_api::SubGoalGraph>,
}

#[derive(Default)]
pub struct QueueProcessorCounters {
    pub notify_wakes: AtomicU64,
    pub timeout_wakes: AtomicU64,
    pub processor_starts: AtomicU64,
    pub processor_exits: AtomicU64,
    pub empty_locks: AtomicU64,
}
