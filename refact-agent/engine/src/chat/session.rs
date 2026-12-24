use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;
use tokio::sync::{broadcast, Mutex as AMutex, Notify, RwLock as ARwLock};
use tracing::warn;
use uuid::Uuid;

use crate::call_validation::{ChatContent, ChatMessage, ChatUsage};
use crate::chat::diagnostics::make_ui_only_error_message;
use crate::chat::internal_roles::{event, EventSubkind, GOAL_ROLE};
use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome};
use refact_chat_api::role_projection::{checkpoint_provenance, CHECKPOINT_SOURCE};
use refact_chat_history::history_patch;
use refact_core::chat_types::GoalWakeOrigin;

use super::types::*;

fn delivery_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}
use super::config::limits;
use super::prompt_run;
use super::trajectories::{task_context_from_task_meta, trajectory_meta_title, TrajectoryEvent};
use super::types::session_idle_timeout;

pub use super::session_runtime::{
    clean_background_processes_for_chat, close_all_chat_sessions,
    get_or_create_session_with_trajectory, snapshot_with_agents, snapshot_with_agents_mode,
    start_session_cleanup_task, try_restore_session_if_trajectory_exists,
};

pub(super) fn has_displayable_assistant_content(message: &ChatMessage) -> bool {
    let has_text_content = match &message.content {
        ChatContent::SimpleText(s) => !s.trim().is_empty(),
        ChatContent::Multimodal(v) => !v.is_empty(),
        ChatContent::ContextFiles(v) => !v.is_empty(),
    };
    let has_structured_data = message
        .tool_calls
        .as_ref()
        .map_or(false, |tc| !tc.is_empty())
        || message
            .reasoning_content
            .as_ref()
            .map_or(false, |r| !r.trim().is_empty())
        || message
            .thinking_blocks
            .as_ref()
            .map_or(false, |tb| !tb.is_empty())
        || !message.citations.is_empty()
        || !message.server_content_blocks.is_empty()
        || (!message.extra.is_empty() && has_non_metadata_extra(message));

    has_text_content || has_structured_data
}

fn has_non_metadata_extra(message: &ChatMessage) -> bool {
    message
        .extra
        .keys()
        .any(|key| !key.starts_with('_') && key != "openai_response_id")
}

fn is_background_agent_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

/// States that end a turn; they release its turn-only state once nothing is queued.
fn ends_turn(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Completed
            | SessionState::Interrupted
            | SessionState::Error
            | SessionState::WaitingUserInput
    )
}

fn is_terminal_runtime_state(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Idle
            | SessionState::Completed
            | SessionState::Interrupted
            | SessionState::Error
            | SessionState::WaitingUserInput
    )
}

fn is_active_compression_phase(phase: Option<CompressionPhase>) -> bool {
    matches!(
        phase,
        Some(CompressionPhase::Checking | CompressionPhase::Running)
    )
}

/// A chat session's pending-delivery queue is bounded by the session queue cap
/// and by the coordination delivery cap; the tighter of the two wins.
#[cfg(test)]
fn max_pending_deliveries(settings: &refact_work_core::CoordinationSettings) -> usize {
    max_queue_size().min(settings.delivery_max_pending)
}

fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn event_subkind(message: &ChatMessage) -> Option<&str> {
    if message.role != crate::chat::internal_roles::EVENT_ROLE {
        return None;
    }
    message
        .extra
        .get("event")
        .and_then(|event| event.get("subkind"))
        .and_then(|subkind| subkind.as_str())
}

fn is_goal_projection_event(message: &ChatMessage) -> bool {
    matches!(event_subkind(message), Some("goal_delta" | "goal_pursuit"))
}

fn message_affects_goal_projection(message: &ChatMessage) -> bool {
    message.role == GOAL_ROLE || is_goal_projection_event(message)
}

/// Node-id prefix for lanes opened automatically for a spawned child, as
/// opposed to lanes a parent composed explicitly.
pub(crate) const AUTO_SUB_GOAL_LANE_PREFIX: &str = "agent:";

/// Why an automatic lane was not opened. `NoGoal` is the ordinary case for a
/// chat that is not pursuing a goal; the other two are refusals worth logging.
#[derive(Debug)]
pub(crate) enum AutoSubGoalLaneRefusal {
    NoGoal,
    CapReached { lanes: usize, cap: usize },
    Rejected(refact_chat_api::SubGoalDeclarationError),
}

impl AutoSubGoalLaneRefusal {
    pub(crate) fn is_no_goal(&self) -> bool {
        matches!(self, AutoSubGoalLaneRefusal::NoGoal)
    }
}

impl std::fmt::Display for AutoSubGoalLaneRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AutoSubGoalLaneRefusal::NoGoal => write!(f, "chat is not pursuing a goal"),
            AutoSubGoalLaneRefusal::CapReached {
                lanes,
                cap,
            } => write!(
                f,
                "goal already tracks {lanes} automatic sub-goal lanes, at the cap of {cap}; \
                 the child runs untracked"
            ),
            AutoSubGoalLaneRefusal::Rejected(error) => write!(f, "{error}"),
        }
    }
}

pub(crate) const TOOL_CALL_CUT_OFF_BY_RESTART: &str =
    "Tool call has no result: the engine stopped before it finished. It was not retried; any effects it had are unknown.";

pub(crate) const TOOL_CALL_LEFT_IN_ORIGINAL: &str =
    "Tool call has no result here: this chat is a copy that ends before it. The call may have run in the original chat, so check its effects before you call it again.";

pub(crate) const TOOL_CALL_SKIPPED_BY_STOP: &str =
    "Tool call not run: the batch stopped before it started. Call it again if it is still needed.";

const GOAL_EVIDENCE_EXEMPT_TOOLS: &[&str] = &["wait", "get_goal", "pause", "resume"];

fn tool_result_counts_as_goal_evidence(message: &ChatMessage, history: &[ChatMessage]) -> bool {
    if message.tool_failed == Some(true)
        || message
            .extra
            .get("goal_progress_only")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        return false;
    }
    if message.tool_call_id.is_empty() {
        return true;
    }
    let resolved_name = history.iter().rev().find_map(|prior| {
        prior
            .tool_calls
            .as_ref()?
            .iter()
            .find(|call| call.id == message.tool_call_id)
            .map(|call| call.function.name.clone())
    });
    match resolved_name {
        Some(name) => !GOAL_EVIDENCE_EXEMPT_TOOLS.contains(&name.as_str()),
        None => true,
    }
}

fn goal_runtime_projection(
    goal: Option<&GoalSnapshot>,
) -> (bool, Option<GoalStatus>, u32, u64, u32) {
    goal.map(|goal| {
        (
            goal.active,
            Some(goal.status),
            goal.progress.turns_used,
            goal.progress.tokens_used,
            goal.progress.no_progress_turns,
        )
    })
    .unwrap_or((false, None, 0, 0, 0))
}

fn apply_goal_runtime_projection(runtime: &mut RuntimeState, goal: Option<&GoalSnapshot>) {
    let (goal_active, goal_status, goal_turns_used, goal_tokens_used, goal_no_progress_turns) =
        goal_runtime_projection(goal);
    runtime.goal_active = goal_active;
    runtime.goal_status = goal_status;
    runtime.goal_turns_used = goal_turns_used;
    runtime.goal_tokens_used = goal_tokens_used;
    runtime.goal_no_progress_turns = goal_no_progress_turns;
}

fn synthesized_goal_content(messages: &[ChatMessage], base: &ChatMessage) -> String {
    let base_index = messages
        .iter()
        .position(|m| std::ptr::eq(m, base))
        .unwrap_or(0);
    let base_id = &base.message_id;
    let base = base.content.content_text_only();
    let notes = messages
        .iter()
        .skip(base_index + 1)
        .filter(|message| {
            message
                .extra
                .get("event")
                .and_then(|e| e.get("payload"))
                .and_then(|p| p.get("goal_id"))
                .and_then(serde_json::Value::as_str)
                .map_or(true, |id| id == base_id)
        })
        .filter(|message| {
            event_subkind(message) == Some("goal_delta")
                && !crate::chat::goal_role::is_plan_delta(message)
                && !crate::chat::goal_role::is_task_delta(message)
        })
        .map(|message| message.content.content_text_only())
        .collect::<Vec<_>>();
    if notes.is_empty() {
        base
    } else {
        format!("{base}\n\n---\n\n## Goal updates\n\n{}", notes.join("\n\n"))
    }
}

fn goal_events_from_messages(messages: &[ChatMessage]) -> Vec<GoalEvent> {
    messages
        .iter()
        .filter_map(|message| {
            if crate::chat::goal_role::is_plan_delta(message)
                || crate::chat::goal_role::is_task_delta(message)
                || checkpoint_provenance(message).is_some()
                || message
                    .extra
                    .get("event")
                    .and_then(|event| event.get("source"))
                    .and_then(|source| source.as_str())
                    == Some(CHECKPOINT_SOURCE)
            {
                return None;
            }
            let subkind = event_subkind(message)?;
            if !matches!(subkind, "goal_delta" | "goal_pursuit") {
                return None;
            }
            let payload = message
                .extra
                .get("event")
                .and_then(|event| event.get("payload"));
            let at_ms = payload
                .and_then(|payload| payload.get("at_ms"))
                .or_else(|| payload.and_then(|payload| payload.get("created_at_ms")))
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            Some(GoalEvent {
                at_ms,
                kind: subkind.to_string(),
                text: message.content.content_text_only(),
            })
        })
        .collect()
}

const MAX_GOAL_SNAPSHOT_EVENTS: usize = 100;

fn merge_goal_events(derived: Vec<GoalEvent>, extras: Option<Vec<GoalEvent>>) -> Vec<GoalEvent> {
    let mut merged = derived;
    for event in extras.unwrap_or_default() {
        let already_present = merged.iter().any(|existing| {
            existing.kind == event.kind
                && existing.at_ms == event.at_ms
                && existing.text == event.text
        });
        if !already_present {
            merged.push(event);
        }
    }
    if merged.len() > MAX_GOAL_SNAPSHOT_EVENTS {
        merged.drain(..merged.len() - MAX_GOAL_SNAPSHOT_EVENTS);
    }
    merged
}

fn goal_budget_has_hard_limits(budget: &GoalBudget) -> bool {
    budget.max_turns.is_some_and(|limit| limit > 0)
        || budget.max_minutes.is_some_and(|limit| limit > 0)
        || budget.max_tokens.is_some_and(|limit| limit > 0)
        || budget.max_cost_cents.is_some_and(|limit| limit > 0)
        || budget.no_progress_turns.is_some_and(|limit| limit > 0)
}

pub fn goal_snapshot_from_messages(
    messages: &[ChatMessage],
    existing: Option<&GoalSnapshot>,
) -> Option<GoalSnapshot> {
    let active = match refact_core::active_context::active_context(messages) {
        Ok(active) => active,
        Err(_) => return existing.cloned(),
    };
    let imported = crate::chat::goal_role::import_legacy_plan(&active.messages);
    let messages = &imported;
    let (base_index, version, base) = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            crate::chat::goal_role::goal_version(message).map(|version| (index, version, message))
        })
        .max_by_key(|(index, version, _)| (*version, *index))
        .filter(|(_, _, message)| !crate::chat::goal_role::is_cleared(message))?;
    let _ = base_index;
    let meta = base.extra.get("goal");
    let prior = existing.filter(|goal| goal.version == version);
    let has_prior = prior.is_some();
    let active = prior
        .map(|goal| goal.active)
        .or_else(|| {
            meta.and_then(|meta| meta.get("active"))
                .and_then(|value| value.as_bool())
        })
        .unwrap_or(true);
    let meta_status = meta
        .and_then(|meta| meta.get("status"))
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let status = prior
        .map(|goal| goal.status)
        .or(meta_status)
        .unwrap_or(if active {
            GoalStatus::Active
        } else {
            GoalStatus::Paused
        });
    let budget = meta
        .and_then(|meta| meta.get("budget"))
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .or_else(|| prior.map(|goal| goal.budget.clone()))
        .unwrap_or_default();
    let budget = budget.migrate_legacy_default_hard_limits();
    let progress = prior
        .map(|goal| goal.progress.clone())
        .or_else(|| {
            meta.and_then(|meta| meta.get("progress"))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
        })
        .unwrap_or_default();
    let derived_events = goal_events_from_messages(messages);
    let extra_events: Option<Vec<GoalEvent>> =
        prior.map(|goal| goal.events.clone()).or_else(|| {
            meta.and_then(|meta| meta.get("events"))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
        });
    let events = merge_goal_events(derived_events, extra_events);
    let mut snapshot = GoalSnapshot {
        owner: prior.and_then(|goal| goal.owner.clone()).or_else(|| {
            meta.and_then(|m| m.get("owner"))
                .and_then(|v| serde_json::from_value(v.clone()).ok())
        }),
        revision: prior
            .filter(|g| matches!(g.owner, Some(refact_chat_api::GoalOwner::Task { .. })))
            .map_or_else(
                || crate::chat::goal_role::goal_revision_from_messages(messages),
                |g| g.revision,
            ),
        plan: crate::chat::goal_role::current_goal_plan(
            messages,
            crate::runtime_settings::plan_projection_limits(),
            false,
        ),
        tasks: crate::chat::goal_role::current_goal_tasks(messages),
        content: synthesized_goal_content(messages, base),
        version,
        active,
        status,
        budget,
        progress,
        attempts: prior
            .map(|goal| goal.attempts.clone())
            .or_else(|| {
                meta.and_then(|meta| meta.get("attempts"))
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
            })
            .unwrap_or_default(),
        events,
        criteria: prior
            .map(|goal| goal.criteria.clone())
            .or_else(|| {
                meta.and_then(|meta| meta.get("criteria"))
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
            })
            .unwrap_or_default(),
        snoozed_until_ms: prior.and_then(|goal| goal.snoozed_until_ms),
        wait: prior.and_then(|goal| goal.wait.clone()),
        stop_reason: prior.and_then(|goal| goal.stop_reason.clone()),
        transferred_from: prior
            .and_then(|goal| goal.transferred_from.clone())
            .or_else(|| {
                meta.and_then(|meta| meta.get("transferred_from"))
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            }),
        transferred_to: prior
            .and_then(|goal| goal.transferred_to.clone())
            .or_else(|| {
                meta.and_then(|meta| meta.get("transferred_to"))
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            }),
        work_progress: prior.and_then(|goal| goal.work_progress.clone()),
        sub_goals: prior.map(|goal| goal.sub_goals.clone()).unwrap_or_default(),
    };
    if (!has_prior || !snapshot.budget.supervised)
        && matches!(
            snapshot.status,
            GoalStatus::BudgetExhausted | GoalStatus::NoProgress
        )
        && (!snapshot.budget.supervised || !goal_budget_has_hard_limits(&snapshot.budget))
    {
        snapshot.status = if snapshot.active {
            GoalStatus::Active
        } else {
            GoalStatus::Paused
        };
    }
    Some(snapshot)
}

pub(super) fn should_replace_background_agent(
    existing: Option<&BackgroundAgentSummary>,
    incoming: &BackgroundAgentSummary,
) -> bool {
    match existing {
        None => true,
        Some(existing) if incoming.change_seq > existing.change_seq => true,
        Some(existing) if incoming.change_seq < existing.change_seq => false,
        Some(existing) => {
            is_background_agent_terminal(&incoming.status)
                && !is_background_agent_terminal(&existing.status)
        }
    }
}

pub type SessionsMap = Arc<SessionStore>;

#[derive(Default)]
pub struct SessionStore(
    ARwLock<HashMap<String, Arc<AMutex<ChatSession>>>>,
    pub Arc<crate::coordination::catalog_cache::SessionPublications>,
    pub(crate) super::session_runtime::RestoreTasks,
    pub(super) super::persistence::Registry,
    parking_lot::Mutex<HashMap<String, Arc<SessionOwnerSlot>>>,
    Arc<AtomicU64>,
);

impl SessionStore {
    pub(super) async fn fresh_entries(&self) -> SessionStoreWrite<'_> {
        SessionStoreWrite::new(self.0.write().await, self, false)
    }

    pub(super) fn publish_fresh_entry(&self, session: &mut ChatSession) {
        session.work_catalog_publisher = Arc::downgrade(&self.1);
        self.1.activity.publish(session);
        self.1.record_source_root(
            &session.chat_id,
            crate::coordination::scope::session_source_root(session),
        );
        self.1.publish(&session.chat_id);
    }

    pub fn try_read(
        &self,
    ) -> Result<
        tokio::sync::RwLockReadGuard<'_, HashMap<String, Arc<AMutex<ChatSession>>>>,
        tokio::sync::TryLockError,
    > {
        self.0.try_read()
    }

    pub fn try_write(&self) -> Result<SessionStoreWrite<'_>, tokio::sync::TryLockError> {
        self.0
            .try_write()
            .map(|guard| SessionStoreWrite::new(guard, self, true))
    }

    pub async fn read(
        &self,
    ) -> tokio::sync::RwLockReadGuard<'_, HashMap<String, Arc<AMutex<ChatSession>>>> {
        self.0.read().await
    }

    pub async fn write(&self) -> SessionStoreWrite<'_> {
        SessionStoreWrite::new(self.0.write().await, self, true)
    }

    /// Pins the committed owner for this chat without retaining the session map lock or a
    /// strong session reference. Hold only for short synchronous admission/effect registration.
    pub fn owner_guard(&self, chat_id: &str) -> Option<SessionOwnerGuard> {
        let slot = self.4.lock().get(chat_id).cloned()?;
        // Recursive read avoids parking_lot's writer-preference deadlock if the same task
        // already has this chat's owner guard and a replacement writer is queued.
        let owner = slot.owner.read_arc_recursive();
        owner.as_ref()?;
        Some(SessionOwnerGuard {
            owner,
        })
    }

    /// Synchronous, nonwaiting owner check for hooks and other short admission seams.
    pub fn is_committed_owner(&self, chat_id: &str, session: &Arc<AMutex<ChatSession>>) -> bool {
        self.owner_guard(chat_id)
            .is_some_and(|owner| owner.is_owner(session))
    }

    /// Returns the currently committed session, upgrading its weak identity only for the
    /// caller. Callers needing serialized admission should retain `owner_guard` instead.
    pub fn committed_session(&self, chat_id: &str) -> Option<Arc<AMutex<ChatSession>>> {
        let owner = self.owner_guard(chat_id)?;
        owner.owner.as_ref()?.upgrade()
    }

    pub(crate) fn access_revision(&self) -> u64 {
        self.5.load(Ordering::Acquire)
    }

    /// A live row masks a disk row even when its committed owner has no usable binding.
    /// The map guard pins the owner set; none of its owners' chat locks are awaited.
    pub(crate) async fn access_bindings(&self) -> HashMap<String, Option<SessionAccessBinding>> {
        self.0
            .read()
            .await
            .iter()
            .map(|(id, session)| (id.clone(), self.access_binding(id, session)))
            .collect()
    }

    pub(crate) fn access_binding(
        &self,
        id: &str,
        session: &Arc<AMutex<ChatSession>>,
    ) -> Option<SessionAccessBinding> {
        let slot = self.4.lock().get(id).cloned()?;
        let owner = slot.owner.read_arc_recursive();
        let weak = owner
            .as_ref()
            .filter(|weak| weak.ptr_eq(&Arc::downgrade(session)))?;
        let mut published = slot.scope.lock();
        if let Some((_, binding)) = published.as_ref().filter(|(owner, _)| owner.ptr_eq(weak)) {
            return binding.read().access.clone();
        }
        // A generic insertion may have happened while the new owner was locked. Recover its
        // own binding once readable; until then neither the displaced owner nor disk can win.
        let session = session.try_lock().ok()?;
        session.publish_scope_binding();
        let binding = session.scope_binding.clone();
        let access = binding.read().access.clone();
        replace_owner_scope(&mut published, Some((weak.clone(), binding)), &self.5);
        self.5.fetch_add(1, Ordering::Release);
        access
    }

    /// The committed owner's scope binding as published with that owner, without taking the
    /// chat's lock; the owner itself when none was published with it. `None` without an owner.
    pub(crate) fn committed_scope(&self, chat_id: &str) -> Option<CommittedScope> {
        let slot = self.4.lock().get(chat_id).cloned()?;
        let owner = slot.owner.read_arc_recursive();
        let weak = owner.as_ref()?;
        let recorded = slot
            .scope
            .lock()
            .as_ref()
            .filter(|(published, _)| Weak::ptr_eq(published, weak))
            .map(|(_, binding)| binding.read().scope.clone());
        match recorded {
            Some(binding) => Some(CommittedScope::Bound(binding)),
            None => weak.upgrade().map(CommittedScope::Unrecorded),
        }
    }

    /// The tool recovery receipt of this exact committed owner, without its session lock.
    pub fn committed_tool_recovery(
        &self,
        chat_id: &str,
    ) -> Option<(
        Arc<AMutex<ChatSession>>,
        Arc<crate::yaml_configs::mode_scope::ToolRecoveryBinding>,
    )> {
        let slot = self.4.lock().get(chat_id).cloned()?;
        let owner = slot.owner.read_arc_recursive();
        let weak = owner.as_ref()?;
        let published = slot.scope.lock();
        let (_, binding) = published
            .as_ref()
            .filter(|(owner, _)| Weak::ptr_eq(owner, weak))?;
        let recovery = binding.read().tools.clone()?;
        Some((weak.upgrade()?, recovery))
    }

    /// Republishes a live owner's scope binding after it changed outside a store write; a
    /// session that is no longer the chat's owner changes nothing.
    pub(crate) fn refresh_scope(
        &self,
        chat_id: &str,
        session: &Arc<AMutex<ChatSession>>,
        binding: crate::yaml_configs::mode_scope::SharedScopeBinding,
    ) {
        let Some(slot) = self.4.lock().get(chat_id).cloned() else {
            return;
        };
        let owner = slot.owner.read_arc_recursive();
        let current = Arc::downgrade(session);
        if owner
            .as_ref()
            .is_some_and(|weak| Weak::ptr_eq(weak, &current))
        {
            let mut published = slot.scope.lock();
            if !published.as_ref().is_some_and(|(weak, previous)| {
                Weak::ptr_eq(weak, &current) && Arc::ptr_eq(previous, &binding)
            }) {
                replace_owner_scope(&mut published, Some((current, binding)), &self.5);
                self.5.fetch_add(1, Ordering::Release);
            }
        }
    }

    /// Candidate IDs for recovery; resolve the committed owner again before acting.
    pub(super) fn committed_session_candidates(&self) -> Vec<String> {
        self.4.lock().keys().cloned().collect()
    }
}

/// The owner is stored weakly, so registry bookkeeping never affects session idle eviction.
struct SessionOwnerSlot {
    owner: Arc<parking_lot::RwLock<Option<Weak<AMutex<ChatSession>>>>>,
    /// The committed owner's scope binding, keyed by that owner: published and replaced together
    /// with the owner, never read for another one.
    scope: parking_lot::Mutex<Option<OwnerScope>>,
}

type OwnerScope = (
    Weak<AMutex<ChatSession>>,
    crate::yaml_configs::mode_scope::SharedScopeBinding,
);

fn replace_owner_scope(
    published: &mut Option<OwnerScope>,
    next: Option<OwnerScope>,
    revision: &Arc<AtomicU64>,
) {
    if let Some((_, previous)) = published.as_ref() {
        previous.write().access_revision = Weak::new();
    }
    if let Some((_, binding)) = next.as_ref() {
        binding.write().access_revision = Arc::downgrade(revision);
    }
    *published = next;
}

/// Only the live owner's access inputs, not its messages or runtime state.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct SessionAccessBinding {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) owner: Option<String>,
    pub(crate) source_root: Option<std::path::PathBuf>,
    pub(crate) task: Option<String>,
    pub(crate) root: Option<String>,
    pub(crate) parent: Option<String>,
}

impl SessionAccessBinding {
    pub(crate) fn of(session: &ChatSession) -> Option<Self> {
        let thread = &session.thread;
        if session.chat_id != thread.id || session.closed || thread.buddy_meta.is_some() {
            return None;
        }
        Some(Self {
            id: thread.id.clone(),
            title: trajectory_meta_title(&thread.title),
            owner: thread.created_by.as_ref().map(|id| id.as_str().to_owned()),
            source_root: crate::coordination::scope::session_source_root(session),
            task: thread.task_meta.as_ref().map(|meta| meta.task_id.clone()),
            root: thread.root_chat_id.clone(),
            parent: thread.parent_id.clone(),
        })
    }
}

impl SessionOwnerSlot {
    fn new(owner: Option<Weak<AMutex<ChatSession>>>) -> Self {
        Self {
            owner: Arc::new(parking_lot::RwLock::new(owner)),
            scope: parking_lot::Mutex::new(None),
        }
    }
}

/// A committed owner's scope binding, or the owner itself when its binding was not published
/// with it.
pub(crate) enum CommittedScope {
    Bound(crate::yaml_configs::mode_scope::ScopeBinding),
    Unrecorded(Arc<AMutex<ChatSession>>),
}

/// A committed-owner lease. The owned read lock serializes same-chat replacement/removal;
/// its Weak identity never contributes to session Arc strong counts. Do not hold across awaits.
pub struct SessionOwnerGuard {
    owner:
        parking_lot::ArcRwLockReadGuard<parking_lot::RawRwLock, Option<Weak<AMutex<ChatSession>>>>,
}

impl SessionOwnerGuard {
    pub fn is_owner(&self, session: &Arc<AMutex<ChatSession>>) -> bool {
        self.is_weak_owner(&Arc::downgrade(session))
    }

    pub fn is_weak_owner(&self, session: &Weak<AMutex<ChatSession>>) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|owner| Weak::ptr_eq(owner, session))
    }

    /// Runs a synchronous admission action only while this exact Weak identity remains committed.
    /// The per-chat owner mutex is held during the callback; the session-map lock is not.
    pub fn with_owner<R>(
        &self,
        session: &Arc<AMutex<ChatSession>>,
        action: impl FnOnce() -> R,
    ) -> Option<R> {
        self.with_weak_owner(&Arc::downgrade(session), action)
    }

    pub fn with_weak_owner<R>(
        &self,
        session: &Weak<AMutex<ChatSession>>,
        action: impl FnOnce() -> R,
    ) -> Option<R> {
        self.owner
            .as_ref()
            .filter(|owner| Weak::ptr_eq(owner, session))?;
        Some(action())
    }
}

pub struct SessionStoreWrite<'a> {
    map: tokio::sync::RwLockWriteGuard<'a, HashMap<String, Arc<AMutex<ChatSession>>>>,
    publications: Arc<crate::coordination::catalog_cache::SessionPublications>,
    owner_index: &'a parking_lot::Mutex<HashMap<String, Arc<SessionOwnerSlot>>>,
    access_revision: &'a Arc<AtomicU64>,
    original: HashMap<String, Weak<AMutex<ChatSession>>>,
    publish_catalog: bool,
    /// Scope bindings the inserting code published with its owners.
    scoped: HashMap<String, OwnerScope>,
}

impl<'a> SessionStoreWrite<'a> {
    fn new(
        map: tokio::sync::RwLockWriteGuard<'a, HashMap<String, Arc<AMutex<ChatSession>>>>,
        store: &'a SessionStore,
        publish_catalog: bool,
    ) -> Self {
        let original = map
            .iter()
            .map(|(chat_id, session)| (chat_id.clone(), Arc::downgrade(session)))
            .collect();
        Self {
            map,
            publications: store.1.clone(),
            owner_index: &store.4,
            access_revision: &store.5,
            original,
            publish_catalog,
            scoped: HashMap::new(),
        }
    }

    /// Publishes `binding` with `session` should it become the chat's owner in this write, so
    /// readers find it with the owner without taking the chat's lock.
    pub(crate) fn scope_owner(
        &mut self,
        chat_id: &str,
        session: &Arc<AMutex<ChatSession>>,
        binding: crate::yaml_configs::mode_scope::SharedScopeBinding,
    ) {
        self.scoped
            .insert(chat_id.to_owned(), (Arc::downgrade(session), binding));
    }

    /// The binding published with `owner`: the inserting code's, else the session's own when its
    /// lock is free; `None` leaves readers to refuse rather than guess.
    fn owner_scope(&self, chat_id: &str, owner: &Weak<AMutex<ChatSession>>) -> Option<OwnerScope> {
        if let Some((weak, binding)) = self.scoped.get(chat_id) {
            if Weak::ptr_eq(weak, owner) {
                return Some((weak.clone(), binding.clone()));
            }
        }
        let session = owner.upgrade()?;
        let session = session.try_lock().ok()?;
        session.publish_scope_binding();
        Some((owner.clone(), session.scope_binding.clone()))
    }

    /// Removes a mapping only while it still names the exact registered session Arc.
    pub fn remove_if_owner(
        &mut self,
        chat_id: &str,
        expected: &Arc<AMutex<ChatSession>>,
    ) -> Option<Arc<AMutex<ChatSession>>> {
        self.map
            .get(chat_id)
            .filter(|current| Arc::ptr_eq(current, expected))?;
        self.map.remove(chat_id)
    }

    fn reconcile_owners(&mut self) {
        let mut changed = HashSet::new();
        for (chat_id, old_owner) in &self.original {
            if !self
                .map
                .get(chat_id)
                .is_some_and(|current| Weak::ptr_eq(old_owner, &Arc::downgrade(current)))
            {
                changed.insert(chat_id.clone());
            }
        }
        for (chat_id, current) in self.map.iter() {
            if !self
                .original
                .get(chat_id)
                .is_some_and(|old_owner| Weak::ptr_eq(old_owner, &Arc::downgrade(current)))
            {
                changed.insert(chat_id.clone());
            }
        }

        // Lock ordering: callers hold the session-map write lock, take the owner-index mutex
        // only to clone/create slots, release it, then acquire per-chat permits. Readers do the
        // same index-then-release-then-permit sequence and never acquire the map under a permit.
        for chat_id in changed {
            let current = self.map.get(&chat_id).map(Arc::downgrade);
            let slot = {
                let mut index = self.owner_index.lock();
                match current {
                    Some(_) => Some(
                        index
                            .entry(chat_id.clone())
                            .or_insert_with(|| Arc::new(SessionOwnerSlot::new(None)))
                            .clone(),
                    ),
                    None => index.get(&chat_id).cloned(),
                }
            };
            let Some(slot) = slot else {
                continue;
            };
            // This same-chat lock is the logical publication linearization point. Readers
            // that cloned the slot first either observe the old owner before this commit, or
            // the new/empty owner after it; the session map is still write-locked throughout.
            // The scope binding is replaced under the same lock: a reader never sees one owner
            // with another's binding.
            let scope = current
                .as_ref()
                .and_then(|owner| self.owner_scope(&chat_id, owner));
            let mut owner = slot.owner.write_arc();
            replace_owner_scope(&mut slot.scope.lock(), scope, self.access_revision);
            *owner = current;
            self.access_revision.fetch_add(1, Ordering::Release);
            drop(owner);
            if !self.map.contains_key(&chat_id) {
                // Remove the tombstone from the index after clearing the owner. A reader that
                // already cloned the slot will see None; subsequent lookups cannot resurrect it.
                self.owner_index.lock().remove(&chat_id);
            }
        }
    }
}

impl std::ops::Deref for SessionStoreWrite<'_> {
    type Target = HashMap<String, Arc<AMutex<ChatSession>>>;
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl std::ops::DerefMut for SessionStoreWrite<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.map
    }
}

impl Drop for SessionStoreWrite<'_> {
    fn drop(&mut self) {
        self.reconcile_owners();
        if self.publish_catalog {
            for (id, session) in self.map.iter() {
                if let Ok(mut session) = session.try_lock() {
                    session.work_catalog_publisher = Arc::downgrade(&self.publications);
                    self.publications.activity.publish(&session);
                    self.publications.record_source_root(
                        id,
                        crate::coordination::scope::session_source_root(&session),
                    );
                }
            }
            self.publications
                .retain_source_roots(|id| self.map.contains_key(id));
            self.publications
                .activity
                .retain(|id| self.map.contains_key(id));
            self.publications.invalidate();
        }
    }
}

pub struct NativeMutationGuard(Arc<std::sync::atomic::AtomicUsize>, Arc<Notify>);

impl NativeMutationGuard {
    pub fn enter_locked(
        _session_arc: &Arc<AMutex<ChatSession>>,
        session: &mut ChatSession,
    ) -> Result<Self, String> {
        if session.worker_restore_authority == WorkerRestoreAuthority::RetiredHistorical {
            return Err("Retired task worker history is read-only".into());
        }
        if session.runner_lease.is_some() {
            return Err("Background runner owns this conversation; use the parent conversation or agent lifecycle controls".into());
        }
        session
            .native_commands_in_flight
            .fetch_add(1, Ordering::SeqCst);
        Ok(Self(
            session.native_commands_in_flight.clone(),
            session.state_changed.clone(),
        ))
    }
}

impl Drop for NativeMutationGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
        self.1.notify_waiters();
    }
}

pub fn create_sessions_map() -> SessionsMap {
    Arc::new(SessionStore::default())
}

pub struct ToolDecisionOutcome {
    pub accepted_ids: Vec<String>,
    pub denied_ids: Vec<String>,
}

fn tool_decision_message(decision: &str, tool_call_ids: Vec<String>, scope: &str) -> ChatMessage {
    let count = tool_call_ids.len();
    let verb = if decision == "approve" {
        "approved"
    } else {
        "rejected"
    };
    let noun = if count == 1 {
        "tool call"
    } else {
        "tool calls"
    };
    event(
        EventSubkind::ToolDecision,
        "chat.session",
        json!({
            "tool_call_ids": tool_call_ids,
            "decision": decision,
            "scope": scope,
        }),
        format!("User {verb} {count} {noun} ({scope})"),
    )
}

fn background_process_cleanup_notice(killed_count: usize) -> ChatMessage {
    event(
        EventSubkind::SystemNotice,
        "chat.session",
        json!({ "killed_count": killed_count }),
        format!("Cleared {killed_count} background processes from this chat"),
    )
}

fn typed_question_answer_valid(
    question: &PendingQuestion,
    answer: &serde_json::Value,
    nonblank: bool,
) -> bool {
    let option_valid = |value: &str| {
        question
            .options
            .as_ref()
            .is_some_and(|options| options.iter().any(|option| option == value))
    };
    match question.question_type.as_str() {
        "yes_no" => answer.is_boolean(),
        "free_text" => answer
            .as_str()
            .is_some_and(|value| !nonblank || !value.trim().is_empty()),
        "single_select" => answer.as_str().is_some_and(option_valid),
        "multi_select" => answer.as_array().is_some_and(|values| {
            values
                .iter()
                .all(|value| value.as_str().is_some_and(option_valid))
        }),
        _ => false,
    }
}

/// Source of the transcript marker an accepted keyed start leaves behind.
pub(crate) const KEYED_START_SOURCE: &str = refact_core::chat_types::KEYED_START_EVENT_SOURCE;

/// The never-model-visible marker that makes an accepted keyed start durable.
pub fn keyed_start_marker(request_id: &str, command: &str, caller: &str) -> ChatMessage {
    event(
        EventSubkind::SystemNotice,
        KEYED_START_SOURCE,
        json!({"kind": "keyed_start", "request_id": request_id, "command": command, "caller": caller}),
        format!("Chat {caller} started this {command} (keyed request {request_id})."),
    )
}

/// The request ID of a keyed-start marker, if `message` is one.
pub fn keyed_start_of(message: &ChatMessage) -> Option<&str> {
    let event = message.extra.get("event")?;
    if event.get("source")?.as_str()? != KEYED_START_SOURCE {
        return None;
    }
    event.get("payload")?.get("request_id")?.as_str()
}

impl ChatSession {
    pub fn register_pending_questions(
        &mut self,
        mut set: PendingQuestionSet,
    ) -> Result<(), String> {
        if set.tool_call_id.trim().is_empty() || set.questions.is_empty() {
            return Err("questions require a tool_call_id and at least one question".to_string());
        }
        let mut ids = HashSet::new();
        for question in &set.questions {
            if question.id.trim().is_empty()
                || question.text.trim().is_empty()
                || !ids.insert(&question.id)
            {
                return Err("questions require unique non-empty ids and text".to_string());
            }
            match question.question_type.as_str() {
                "yes_no" | "free_text" => {}
                "single_select" | "multi_select"
                    if question
                        .options
                        .as_ref()
                        .is_some_and(|options| !options.is_empty()) => {}
                _ => return Err(format!("invalid question schema for id: {}", question.id)),
            }
        }
        if self
            .pending_questions
            .iter()
            .any(|existing| existing.tool_call_id == set.tool_call_id)
        {
            return Err("a question set already exists for this tool call".to_string());
        }
        const MAX_RESOLVED_QUESTION_SETS: usize = 64;
        let resolved = self
            .pending_questions
            .iter()
            .filter(|set| set.status != PendingQuestionStatus::Pending)
            .count();
        if resolved >= MAX_RESOLVED_QUESTION_SETS {
            if let Some(index) = self
                .pending_questions
                .iter()
                .position(|set| set.status != PendingQuestionStatus::Pending)
            {
                self.pending_questions.remove(index);
            }
        }
        set.turn_client = self
            .turn_client
            .clone()
            .filter(|id| refact_chat_api::is_bounded_client_id(id));
        self.pending_questions.push(set);
        self.increment_version();
        Ok(())
    }

    /// The client message id of the send or answer whose command started the turn that asked
    /// this question set.
    pub fn question_origin(&self, tool_call_id: &str) -> Option<&str> {
        self.pending_questions
            .iter()
            .find(|set| set.tool_call_id == tool_call_id)?
            .turn_client
            .as_deref()
    }

    pub fn answer_pending_questions(
        &mut self,
        tool_call_id: &str,
        answers: Vec<QuestionAnswer>,
        resolution_id: String,
    ) -> Result<bool, String> {
        self.answer_pending_questions_at(tool_call_id, answers, resolution_id, None)
    }

    pub fn answer_pending_questions_at(
        &mut self,
        tool_call_id: &str,
        answers: Vec<QuestionAnswer>,
        resolution_id: String,
        asked_at_ms: Option<u64>,
    ) -> Result<bool, String> {
        let set = self
            .pending_questions
            .iter_mut()
            .find(|set| set.tool_call_id == tool_call_id)
            .ok_or_else(|| "unknown question tool_call_id".to_string())?;
        if set.response.is_some() {
            return Err("question set already has a structured response".into());
        }
        if asked_at_ms.is_some_and(|timestamp| timestamp != set.asked_at_ms) {
            return Err("question instance changed; refresh before answering".to_string());
        }
        let mut answers = answers;
        for answer in &mut answers {
            if let Some(values) = answer.answer.as_array_mut() {
                values.sort_by(|left, right| left.to_string().cmp(&right.to_string()));
                values.dedup();
            }
        }
        answers.sort_by(|left, right| left.id.cmp(&right.id));
        if set.status == PendingQuestionStatus::Answered {
            let mut existing = set.answers.clone();
            existing.sort_by(|left, right| left.id.cmp(&right.id));
            return if existing == answers {
                Ok(false)
            } else {
                Err("conflicting answer for an already resolved question set".to_string())
            };
        }
        if set.status != PendingQuestionStatus::Pending {
            return Err("question set is no longer pending".to_string());
        }
        if answers.len() != set.questions.len() {
            return Err("answers must include every pending question exactly once".to_string());
        }
        let mut seen = HashSet::new();
        for answer in &answers {
            let question = set
                .questions
                .iter()
                .find(|question| question.id == answer.id)
                .ok_or_else(|| format!("unknown question id: {}", answer.id))?;
            if !seen.insert(&answer.id) {
                return Err(format!("duplicate answer id: {}", answer.id));
            }
            let valid = typed_question_answer_valid(question, &answer.answer, false);
            if !valid {
                return Err(format!("invalid answer for question id: {}", answer.id));
            }
        }
        set.answers = answers;
        set.status = PendingQuestionStatus::Answered;
        set.resolution_id = Some(resolution_id);
        self.increment_version();
        Ok(true)
    }

    pub fn submit_question_response(
        &mut self,
        tool_call_id: &str,
        asked_at_ms: u64,
        mut response: refact_chat_api::QuestionResponse,
        resolution_id: String,
    ) -> Result<bool, String> {
        use refact_chat_api::QuestionResponseValue;
        let set = self
            .pending_questions
            .iter_mut()
            .find(|set| set.tool_call_id == tool_call_id)
            .ok_or("unknown question tool_call_id")?;
        if set.asked_at_ms != asked_at_ms {
            return Err("question instance changed; refresh before responding".into());
        }
        if response.overall_comments.len() > 32_768 || response.answers.len() != set.questions.len()
        {
            return Err(
                "response must include every question exactly once and bounded comments".into(),
            );
        }
        let mut seen = HashSet::new();
        for item in &mut response.answers {
            let question = set
                .questions
                .iter()
                .find(|q| q.id == item.id)
                .ok_or_else(|| format!("unknown question id: {}", item.id))?;
            if !seen.insert(item.id.clone()) || item.explanation.len() > 32_768 {
                return Err("duplicate question id or explanation too long".into());
            }
            let valid = match &mut item.value {
                QuestionResponseValue::Skipped => true,
                QuestionResponseValue::Custom {
                    answer,
                } => !answer.trim().is_empty() && answer.len() <= 32_768,
                QuestionResponseValue::Answered {
                    answer,
                } => {
                    if let Some(values) = answer.as_array_mut() {
                        values.sort_by_cached_key(|value| value.to_string());
                        values.dedup();
                    }
                    answer.to_string().len() <= 32_768
                        && typed_question_answer_valid(question, answer, true)
                }
            };
            if !valid {
                return Err(format!("invalid response for question id: {}", item.id));
            }
        }
        response.answers.sort_by(|a, b| a.id.cmp(&b.id));
        if set.status == PendingQuestionStatus::Answered {
            return if set.response.as_ref() == Some(&response) {
                Ok(false)
            } else {
                Err("conflicting response for an already resolved question set".into())
            };
        }
        if set.status != PendingQuestionStatus::Pending {
            return Err("question set is no longer pending".into());
        }
        set.answers = response.legacy_answers();
        set.response = Some(response);
        set.status = PendingQuestionStatus::Answered;
        set.resolution_id = Some(resolution_id);
        self.increment_version();
        Ok(true)
    }

    pub(crate) fn cancel_pending_question(&mut self, tool_call_id: &str) -> bool {
        let Some(set) = self.pending_questions.iter_mut().find(|set| {
            set.tool_call_id == tool_call_id && set.status == PendingQuestionStatus::Pending
        }) else {
            return false;
        };
        set.status = PendingQuestionStatus::Cancelled;
        self.increment_version();
        true
    }

    /// Of the chat's own agent. A child agent goes on, and what it asks is taken back with its request.
    pub fn cancel_pending_questions(&mut self) -> bool {
        let mut changed = false;
        for set in &mut self.pending_questions {
            let is_of_child = crate::agents::approval::is_user_approval(&set.tool_call_id);
            if set.status == PendingQuestionStatus::Pending && !is_of_child {
                set.status = PendingQuestionStatus::Cancelled;
                changed = true;
            }
        }
        if changed {
            self.increment_version();
        }
        changed
    }

    pub fn rollback_answered_questions(
        &mut self,
        tool_call_id: &str,
        resolution_id: &str,
        staged_message_id: Option<&str>,
    ) -> bool {
        let Some(set) = self.pending_questions.iter_mut().find(|set| {
            set.tool_call_id == tool_call_id
                && set.status == PendingQuestionStatus::Answered
                && set.resolution_id.as_deref() == Some(resolution_id)
        }) else {
            return false;
        };
        set.status = PendingQuestionStatus::Pending;
        set.answers.clear();
        set.response = None;
        set.resolution_id = None;
        if let Some(message_id) = staged_message_id {
            self.remove_message(message_id);
        }
        self.increment_version();
        true
    }

    pub fn add_background_process_cleanup_notice(&mut self, killed_count: usize) {
        self.add_message(background_process_cleanup_notice(killed_count));
    }
}

impl ChatSession {
    /// Rotate at a whole-turn boundary; never clear a flag retained by an old job.
    pub fn begin_execution_origin(&mut self) {
        self.unsent_preamble_notice_id = None;
        let aborted = self.abort_flag.load(Ordering::SeqCst);
        self.execution_abort = Arc::new(AtomicBool::new(aborted));
        self.execution_cancellation = tokio_util::sync::CancellationToken::new();
        if aborted {
            self.execution_cancellation.cancel();
        }
    }

    pub fn cancel_execution(&self) {
        self.execution_abort.store(true, Ordering::SeqCst);
        self.execution_cancellation.cancel();
    }

    /// What stopped the last turn, or ended a job of it later, must not reach the next one, which is
    /// prepared before it begins.
    pub(super) fn retire_stopped_execution(&mut self) {
        let is_stopped = self.execution_abort.load(Ordering::SeqCst)
            || self.execution_cancellation.is_cancelled();
        if self.turn_depth == 0 && is_stopped {
            self.begin_execution_origin();
        }
    }

    /// The user has stopped what runs. That closed its calls and set the chat's state, and nobody
    /// would undo what came after it.
    pub(super) fn is_run_stopped(&self) -> bool {
        self.execution_abort.load(Ordering::Acquire)
            && self.user_interrupt_flag.load(Ordering::Acquire)
    }

    pub(super) fn command_queue_at_capacity(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(capacity) = self.test_queue_capacity {
            return self.command_queue.len() >= capacity;
        }
        false
    }

    fn delivery_queue_at_capacity(&self, pending: usize) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(capacity) = self.test_queue_capacity {
            return pending >= capacity;
        }
        let _ = pending;
        false
    }

    pub fn new(chat_id: String) -> Self {
        let (event_tx, _) = broadcast::channel(limits().event_channel_capacity);
        let (ui_event_tx, _) = broadcast::channel(limits().event_channel_capacity);
        Self {
            #[cfg(any(test, feature = "test-support"))]
            test_queue_capacity: None,
            delivery_save_id: Uuid::new_v4(),
            settings: Default::default(),
            chat_id: chat_id.clone(),
            instant_enrichment_epoch: 0,
            knowledge_followups: Default::default(),
            instant_enrichment_results: VecDeque::new(),
            runner_lease: None,
            runner_custody: Default::default(),
            runner_message_digest: None,
            native_commands_in_flight: Default::default(),
            commands_taken: 0,
            goal_wake_awaiting_preparation: false,
            unsent_preamble_notice_id: None,
            turn_origin: None,
            turn_client: None,
            goal_wake_turn: false,
            recovery_budget: None,
            recovery_policy_source: refact_core::recovery::RecoveryPolicySource::Global,
            recovery_notify: Arc::new(Notify::new()),
            thread: ThreadParams {
                id: chat_id,
                ..Default::default()
            },
            messages: Vec::new(),
            persistence_history: Default::default(),
            authors: Vec::new(),
            persistence_source: None,
            worker_restore_authority: WorkerRestoreAuthority::Current,
            persistence_binding: None,
            deleted_elsewhere: false,
            runtime: RuntimeState::default(),
            planner_pause: None,
            planner_pause_revision: 0,
            planner_pause_pending_tools: false,
            board_restored_pending_tools: false,
            task_goal_messages: None,
            project_goal_custody: None,
            project_goal_run: None,
            project_goal_execution: None,
            task_goal_partial_write: None,
            goal: None,
            goal_active: false,
            goal_status: None,
            goal_turns_used: 0,
            goal_tokens_used: 0,
            goal_no_progress_turns: 0,
            is_compressing: false,
            compression_phase: None,
            compression_reason: None,
            pending_context_rebuild: None,
            pending_mode_handoff: None,
            last_rebuild_attempt_version: None,
            compression_attempt_generation: 0,
            active_compression_attempt: None,
            compression_attempt_started_at_ms: None,
            compression_abort_flag: None,
            compression_abort_token: None,
            draft_message: None,
            draft_usage: None,
            command_queue: VecDeque::new(),
            event_seq: 0,
            event_tx,
            ui_event_tx,
            ui_history_revision: Uuid::new_v4().to_string(),
            trajectory_events_tx: None,
            recent_request_ids: VecDeque::with_capacity(limits().recent_request_ids_capacity),
            recent_request_ids_set: HashSet::new(),
            abort_flag: Arc::new(AtomicBool::new(false)),
            execution_abort: Arc::new(AtomicBool::new(false)),
            execution_cancellation: tokio_util::sync::CancellationToken::new(),
            delivery_capacity: Arc::new(Notify::new()),
            state_changed: Arc::new(Notify::new()),
            idle_cleanup_scheduled: false,
            observations: Default::default(),
            interruptible_waits: 0,
            quiet_waits: 0,
            wait_delivery_boundary: false,
            wait_tool_window_active: false,
            wait_interrupt_flag: Arc::new(AtomicBool::new(false)),
            wait_interrupt_token: tokio_util::sync::CancellationToken::new(),
            user_interrupt_flag: Arc::new(AtomicBool::new(false)),
            queue_processor_running: Arc::new(AtomicBool::new(false)),
            queue_notify: Arc::new(Notify::new()),
            queue_processor_counters: Arc::new(QueueProcessorCounters::default()),
            last_activity: Instant::now(),
            task_monitor_changed: None,
            work_project_root: None,
            restored_planner_path: None,
            memories_deferred: false,
            fresh_client_chat: false,
            admission_scope: None,
            empty_prompt_governance: None,
            scope_binding: Default::default(),
            work_provenance: Default::default(),
            work_capsule_state: Default::default(),
            work_catalog_signature: String::new(),
            work_catalog_publisher: Default::default(),
            last_stream_delta_at: None,
            live_diagnostics: Default::default(),
            command_enqueued_at: HashMap::new(),
            stream_started_at: None,
            confirmation_paused_at: None,
            approval_wrapper_calls: HashMap::new(),
            automation_approval_receipts: HashMap::new(),
            app_workspace_mutation_lock: Arc::new(AMutex::new(())),
            last_tool_started_at: None,
            last_tool_progress_at: None,
            trajectory_dirty: false,
            trajectory_version: 0,
            verifier_trajectory_revision: 0,
            task_goal_verifier_revision: None,
            trajectory_committed_version: 0,
            trajectory_save_in_flight: false,
            trajectory_save_queued: false,
            trajectory_save_mutex: Arc::new(AMutex::new(())),
            trajectory_commit_notify: Arc::new(Notify::new()),
            trajectory_save_error: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            closed: false,
            closed_flag: Arc::new(AtomicBool::new(false)),
            external_reload_pending: None,
            last_prompt_messages: Vec::new(),
            tool_exposure_has_parent: Arc::new(tokio::sync::OnceCell::new()),
            tool_catalog: None,
            turn_tool_pool: None,
            paused_tool_binding: None,
            tool_pause_epoch: 0,
            pending_max_new_tokens_boost: None,
            cache_guard_snapshot: None,
            cache_guard_request_generation: 0,
            cache_guard_snapshot_generation: 0,
            cache_guard_reset_generation: 0,
            cache_guard_force_next: false,
            provider_usage_stale: false,
            provider_context_tokens: None,
            task_agent_error: None,
            pending_browser_message: None,
            post_tool_side_effects: VecDeque::new(),
            pending_deliveries: VecDeque::new(),
            runner_pending_deliveries: Vec::new(),
            delivered_delivery_ids: HashSet::new(),
            dropped_deliveries: VecDeque::new(),
            turn_depth: 0,
            delivery_wake_sources: Default::default(),
            landed_goal_wake: None,
            active_command: ActiveCommandContext::default(),
            temporary_skills: Default::default(),
            active_skill_instances: Vec::new(),
            pending_skill_invocation: None,
            skill_invocation: None,
            background_skill_fork: None,
            scheduled_skill_job: None,
            review_readiness_pending: None,
            review_readiness_resume_nonce: None,
            verifier_readiness_pending: None,
            verifier_readiness_resume_nonce: None,
            skills_available_count: 0,
            skill_model_index: String::new(),
            tool_guide_mode: crate::ext::skills_context::SkillsAutoTrigger::Off,
            skill_load_diagnostics: Default::default(),
            mcp_skill_index_servers: Vec::new(),
            skills_included: Vec::new(),
            post_turn_task_handles: Vec::new(),
            openai_codex_websocket: Default::default(),
            suppress_auto_enrichment_for_next_turn: false,
            enrichment_identities: HashSet::new(),
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            background_agents: HashMap::new(),
            goal_stopped_by_abort: false,
            run_serial: 0,
            goal_ledger: Vec::new(),
            sub_goal_graph_cache: Default::default(),
            goal_turn_evidence: false,
            goal_verification_blocked_until_ms: None,
            goal_verification_generation: 0,
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
        }
    }

    pub fn new_with_trajectory(
        chat_id: String,
        messages: Vec<ChatMessage>,
        mut thread: ThreadParams,
        created_at: String,
        wake_up_at: Option<chrono::DateTime<chrono::Utc>>,
        waiting_for_card_ids: Vec<String>,
        goal: Option<GoalSnapshot>,
    ) -> Self {
        // A legacy name is UI/history metadata, not an instruction or grant to restore.
        thread.active_skill = thread
            .active_skills
            .as_ref()
            .and_then(|skills| skills.first())
            .map(|skill| skill.id.clone());
        let goal = goal_snapshot_from_messages(&messages, goal.as_ref()).or(goal);
        let (goal_active, goal_status, goal_turns_used, goal_tokens_used, goal_no_progress_turns) =
            goal_runtime_projection(goal.as_ref());
        let mut runtime = RuntimeState::default();
        runtime.goal_active = goal_active;
        runtime.goal_status = goal_status;
        runtime.goal_turns_used = goal_turns_used;
        runtime.goal_tokens_used = goal_tokens_used;
        runtime.goal_no_progress_turns = goal_no_progress_turns;
        let (event_tx, _) = broadcast::channel(limits().event_channel_capacity);
        let (ui_event_tx, _) = broadcast::channel(limits().event_channel_capacity);
        let enrichment_identities = messages
            .iter()
            .filter_map(|message| {
                message
                    .extra
                    .get("knowledge_enrichment")
                    .and_then(|value| value.get("identity"))
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            })
            .collect();
        let work_provenance =
            crate::coordination::provenance::WorkProvenance::from_message_count(messages.len());
        Self {
            #[cfg(any(test, feature = "test-support"))]
            test_queue_capacity: None,
            delivery_save_id: Uuid::new_v4(),
            settings: Default::default(),
            chat_id,
            instant_enrichment_epoch: 0,
            knowledge_followups: Default::default(),
            instant_enrichment_results: VecDeque::new(),
            runner_lease: None,
            runner_custody: Default::default(),
            runner_message_digest: None,
            native_commands_in_flight: Default::default(),
            commands_taken: 0,
            goal_wake_awaiting_preparation: false,
            unsent_preamble_notice_id: None,
            turn_origin: None,
            turn_client: None,
            goal_wake_turn: false,
            recovery_budget: None,
            recovery_policy_source: refact_core::recovery::RecoveryPolicySource::Global,
            recovery_notify: Arc::new(Notify::new()),
            thread,
            persistence_history: super::persistence::history::History::from_slice(&messages),
            authors: super::author::authors(&messages),
            persistence_source: None,
            worker_restore_authority: WorkerRestoreAuthority::Current,
            persistence_binding: None,
            deleted_elsewhere: false,
            messages,
            runtime,
            planner_pause: None,
            planner_pause_revision: 0,
            planner_pause_pending_tools: false,
            board_restored_pending_tools: false,
            task_goal_messages: None,
            project_goal_custody: None,
            project_goal_run: None,
            project_goal_execution: None,
            task_goal_partial_write: None,
            goal,
            goal_active,
            goal_status,
            goal_turns_used,
            goal_tokens_used,
            goal_no_progress_turns,
            is_compressing: false,
            compression_phase: None,
            compression_reason: None,
            pending_context_rebuild: None,
            pending_mode_handoff: None,
            last_rebuild_attempt_version: None,
            compression_attempt_generation: 0,
            active_compression_attempt: None,
            compression_attempt_started_at_ms: None,
            compression_abort_flag: None,
            compression_abort_token: None,
            draft_message: None,
            draft_usage: None,
            command_queue: VecDeque::new(),
            event_seq: 0,
            event_tx,
            ui_event_tx,
            ui_history_revision: Uuid::new_v4().to_string(),
            trajectory_events_tx: None,
            recent_request_ids: VecDeque::with_capacity(limits().recent_request_ids_capacity),
            recent_request_ids_set: HashSet::new(),
            abort_flag: Arc::new(AtomicBool::new(false)),
            execution_abort: Arc::new(AtomicBool::new(false)),
            execution_cancellation: tokio_util::sync::CancellationToken::new(),
            delivery_capacity: Arc::new(Notify::new()),
            state_changed: Arc::new(Notify::new()),
            idle_cleanup_scheduled: false,
            observations: Default::default(),
            interruptible_waits: 0,
            quiet_waits: 0,
            wait_delivery_boundary: false,
            wait_tool_window_active: false,
            wait_interrupt_flag: Arc::new(AtomicBool::new(false)),
            wait_interrupt_token: tokio_util::sync::CancellationToken::new(),
            user_interrupt_flag: Arc::new(AtomicBool::new(false)),
            queue_processor_running: Arc::new(AtomicBool::new(false)),
            queue_notify: Arc::new(Notify::new()),
            queue_processor_counters: Arc::new(QueueProcessorCounters::default()),
            last_activity: Instant::now(),
            task_monitor_changed: None,
            work_project_root: None,
            restored_planner_path: None,
            memories_deferred: false,
            fresh_client_chat: false,
            admission_scope: None,
            empty_prompt_governance: None,
            scope_binding: Default::default(),
            work_provenance,
            work_capsule_state: Default::default(),
            work_catalog_signature: String::new(),
            work_catalog_publisher: Default::default(),
            last_stream_delta_at: None,
            live_diagnostics: Default::default(),
            command_enqueued_at: HashMap::new(),
            stream_started_at: None,
            confirmation_paused_at: None,
            approval_wrapper_calls: HashMap::new(),
            automation_approval_receipts: HashMap::new(),
            app_workspace_mutation_lock: Arc::new(AMutex::new(())),
            last_tool_started_at: None,
            last_tool_progress_at: None,
            external_reload_pending: None,
            trajectory_dirty: false,
            trajectory_version: 0,
            verifier_trajectory_revision: 0,
            task_goal_verifier_revision: None,
            trajectory_committed_version: 0,
            trajectory_save_in_flight: false,
            trajectory_save_queued: false,
            trajectory_save_mutex: Arc::new(AMutex::new(())),
            trajectory_commit_notify: Arc::new(Notify::new()),
            trajectory_save_error: None,
            created_at,
            closed: false,
            closed_flag: Arc::new(AtomicBool::new(false)),
            last_prompt_messages: Vec::new(),
            tool_exposure_has_parent: Arc::new(tokio::sync::OnceCell::new()),
            tool_catalog: None,
            turn_tool_pool: None,
            paused_tool_binding: None,
            tool_pause_epoch: 0,
            pending_max_new_tokens_boost: None,
            cache_guard_snapshot: None,
            cache_guard_request_generation: 0,
            cache_guard_snapshot_generation: 0,
            cache_guard_reset_generation: 0,
            cache_guard_force_next: false,
            provider_usage_stale: false,
            provider_context_tokens: None,
            task_agent_error: None,
            pending_browser_message: None,
            post_tool_side_effects: VecDeque::new(),
            pending_deliveries: VecDeque::new(),
            runner_pending_deliveries: Vec::new(),
            delivered_delivery_ids: HashSet::new(),
            dropped_deliveries: VecDeque::new(),
            turn_depth: 0,
            delivery_wake_sources: Default::default(),
            landed_goal_wake: None,
            active_command: ActiveCommandContext::default(),
            temporary_skills: Default::default(),
            active_skill_instances: Vec::new(),
            pending_skill_invocation: None,
            skill_invocation: None,
            background_skill_fork: None,
            scheduled_skill_job: None,
            review_readiness_pending: None,
            review_readiness_resume_nonce: None,
            verifier_readiness_pending: None,
            verifier_readiness_resume_nonce: None,
            skills_available_count: 0,
            skill_model_index: String::new(),
            tool_guide_mode: crate::ext::skills_context::SkillsAutoTrigger::Off,
            skill_load_diagnostics: Default::default(),
            mcp_skill_index_servers: Vec::new(),
            skills_included: Vec::new(),
            post_turn_task_handles: Vec::new(),
            openai_codex_websocket: Default::default(),
            suppress_auto_enrichment_for_next_turn: false,
            enrichment_identities,
            wake_up_at,
            waiting_for_card_ids,
            background_agents: HashMap::new(),
            goal_stopped_by_abort: false,
            run_serial: 0,
            goal_ledger: Vec::new(),
            sub_goal_graph_cache: Default::default(),
            goal_turn_evidence: false,
            goal_verification_blocked_until_ms: None,
            goal_verification_generation: 0,
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
        }
    }

    /// Publishes this chat's scope binding to readers that never take its lock.
    pub(crate) fn publish_scope_binding(&self) {
        use crate::yaml_configs::mode_scope::{ScopeBinding, ToolRecoveryBinding};
        let scope = ScopeBinding::of(self);
        let tools = Arc::new(ToolRecoveryBinding::of(self, scope.clone()));
        let access = SessionAccessBinding::of(self);
        let mut binding = self.scope_binding.write();
        binding.scope = scope;
        binding.tools = Some(tools);
        if binding.access != access {
            binding.access = access;
            if let Some(revision) = binding.access_revision.upgrade() {
                revision.fetch_add(1, Ordering::Release);
            }
        }
    }

    fn publish_work_metadata(&mut self) {
        self.publish_scope_binding();
        if let Some(publisher) = self.work_catalog_publisher.upgrade() {
            publisher.activity.publish(self);
        }
        let signature = serde_json::json!([
            self.work_project_root,
            self.thread.worktree,
            self.thread.title,
            self.thread.task_meta,
            self.thread.parent_id,
            self.thread.root_chat_id,
            self.thread.link_type,
            self.thread.mode,
            self.thread.model,
            format!("{:?}", self.runtime.state),
            self.runtime.pause_reasons.is_empty(),
            self.runtime.queue_size.max(self.command_queue.len()),
            self.closed,
            self.waiting_for_card_ids,
            self.pending_questions,
            self.goal.as_ref().map(|goal| format!("{:?}", goal.status)),
            self.trajectory_dirty
        ])
        .to_string();
        if signature != self.work_catalog_signature {
            self.work_catalog_signature = signature;
            if let Some(publisher) = self.work_catalog_publisher.upgrade() {
                publisher.record_source_root(
                    &self.chat_id,
                    crate::coordination::scope::session_source_root(self),
                );
                publisher.publish(&self.chat_id);
            }
        }
    }

    pub(crate) fn refresh_persistence_message(&mut self, index: usize) {
        self.persistence_history
            .replace(index, &self.messages[index]);
    }

    pub fn refresh_persistence_history(&mut self) {
        self.invalidate_ui_history();
        self.persistence_history = super::persistence::history::History::from_slice(&self.messages);
        self.authors = super::author::authors(&self.messages);
    }

    pub(crate) fn insert_persistence_message(&mut self, index: usize, message: &ChatMessage) {
        if index < self.messages.len() {
            self.invalidate_ui_history_as(crate::chat::collaboration::history::Rewrite::Kept);
        }
        self.persistence_history.insert(index, message);
    }

    pub fn increment_version(&mut self) {
        self.verifier_trajectory_revision += 1;
        self.mark_trajectory_dirty();
    }

    /// Publishes the unchanged history under a new trajectory version, so the live writer
    /// rewrites the file and moves its pin. A first collaboration contribution does this while it
    /// holds the history guard: another engine's save over the previous file then fails with
    /// `SourceConflict` instead of erasing the message the discussion is anchored to.
    pub(crate) fn republish_history_for_anchor(&mut self) {
        self.mark_trajectory_dirty();
    }

    pub(crate) fn mark_trajectory_dirty(&mut self) {
        self.trajectory_version += 1;
        self.state_changed.notify_waiters();
        let was_dirty = self.trajectory_dirty;
        self.trajectory_dirty = true;
        if let Some(source) = &self.persistence_source {
            source.mark_dirty(self.trajectory_version);
        }
        // Observers must never see this change without its pending persistence.
        self.publish_work_metadata();
        if !was_dirty && !self.messages.is_empty() && self.thread.buddy_meta.is_none() {
            self.emit_trajectory_title_change(self.thread.title.clone());
        }
    }

    pub(crate) fn has_enrichment_identity(&self, identity: &str) -> bool {
        self.enrichment_identities.contains(identity)
    }

    pub(crate) fn record_enrichment_identity(&mut self, identity: String) {
        self.enrichment_identities.insert(identity);
    }

    pub(crate) fn trajectory_commit_can_write(&self, version: u64) -> bool {
        version >= self.trajectory_committed_version
    }

    pub(crate) fn complete_trajectory_commit(&mut self, version: u64) -> bool {
        if !self.trajectory_commit_can_write(version) {
            return false;
        }
        let changed = self.trajectory_committed_version != version
            || self.trajectory_dirty != (self.trajectory_version != version);
        self.trajectory_committed_version = version;
        self.trajectory_dirty = self.trajectory_version != version;
        if changed {
            self.state_changed.notify_waiters();
            self.publish_work_metadata();
        }
        true
    }

    pub(crate) fn refresh_goal_runtime_mirror(&mut self) {
        let (goal_active, goal_status, goal_turns_used, goal_tokens_used, goal_no_progress_turns) =
            goal_runtime_projection(self.goal.as_ref());
        self.goal_active = goal_active;
        self.goal_status = goal_status;
        self.goal_turns_used = goal_turns_used;
        self.goal_tokens_used = goal_tokens_used;
        self.goal_no_progress_turns = goal_no_progress_turns;
        apply_goal_runtime_projection(&mut self.runtime, self.goal.as_ref());
    }

    pub fn set_goal_projection(&mut self, goal: Option<GoalSnapshot>) {
        self.goal = goal;
        self.refresh_goal_runtime_mirror();
    }

    pub(crate) fn publish_work_progress(
        &mut self,
        update: refact_chat_api::goal_progress::WorkProgressUpdate,
        tool_call_id: Option<String>,
        goal_revision: u64,
    ) -> bool {
        use refact_chat_api::goal_progress::{WorkProgress, WorkProgressResult};

        self.ensure_goal_ledger_installed();
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        let now = epoch_ms_now();
        let last_meaningful_progress = if let Some(result) = update.result {
            Some(WorkProgressResult {
                at_ms: now,
                chat_id: self.chat_id.clone(),
                tool_call_id,
                goal_content_revision: goal_revision,
                result,
            })
        } else {
            goal.work_progress
                .as_ref()
                .and_then(|p| p.last_meaningful_progress.clone())
        };
        let progress = WorkProgress {
            position: update.position,
            last_meaningful_progress,
        };
        if goal.work_progress.as_ref() == Some(&progress) {
            return false;
        }
        goal.work_progress = Some(progress.clone());
        self.goal_ledger_append_at(
            GoalLedgerOp::WorkProgressPublished {
                progress,
            },
            now,
        );
        if self.task_goal_messages.is_none() {
            self.mark_trajectory_dirty();
        }
        true
    }

    pub fn goal_budget_exhausted(&self) -> bool {
        self.goal
            .as_ref()
            .is_some_and(GoalSnapshotBudgetExt::goal_budget_exhausted)
    }

    pub fn goal_can_pursue(&self) -> bool {
        self.goal
            .as_ref()
            .is_some_and(GoalSnapshotBudgetExt::goal_can_pursue)
    }

    pub fn goal_nudge_ready_at(&self, now_ms: u64) -> bool {
        self.goal
            .as_ref()
            .is_some_and(|goal| goal.goal_nudge_ready_at(now_ms))
    }

    pub fn goal_record_progress(&mut self, tokens: u64, made_progress: bool) -> bool {
        self.goal_record_progress_with_cost(tokens, made_progress, 0)
    }

    pub fn goal_record_progress_with_cost(
        &mut self,
        tokens: u64,
        made_progress: bool,
        cost_cents: u64,
    ) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        goal.goal_record_progress(tokens, made_progress, cost_cents);
        self.goal_ledger_append(GoalLedgerOp::ProgressRecorded {
            tokens,
            made_progress,
            cost_cents,
        });
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    pub fn goal_record_progress_from_usage(&mut self, usage: &ChatUsage) -> bool {
        let Some(goal) = self.goal.as_ref() else {
            return false;
        };
        let evidence = std::mem::take(&mut self.goal_turn_evidence);
        let made_progress =
            evidence || usage.completion_tokens as u64 >= goal.budget.no_progress_token_threshold;
        let cost_cents = usage
            .metering_usd
            .as_ref()
            .map(|metering| metering.total_usd)
            .filter(|usd| usd.is_finite() && *usd > 0.0)
            .map(|usd| (usd * 100.0).round() as u64)
            .unwrap_or(0);
        self.goal_record_progress_with_cost(usage.total_tokens as u64, made_progress, cost_cents)
    }

    pub fn goal_record_verifier_attempt(&mut self, tokens: u64) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        goal.goal_record_verifier_attempt(tokens);
        self.goal_ledger_append(GoalLedgerOp::VerifierAttemptRecorded {
            tokens,
        });
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    pub fn goal_note_no_progress_turn(&mut self) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        goal.goal_note_no_progress_turn();
        self.goal_ledger_append(GoalLedgerOp::NoProgressNoted);
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    pub fn goal_record_nudge(&mut self, at_ms: u64) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        goal.goal_record_nudge(at_ms);
        self.goal_ledger_append_at(GoalLedgerOp::NudgeRecorded, at_ms);
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    pub fn goal_reset_no_progress(&mut self) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        let before = (
            goal.progress.no_progress_turns,
            goal.status,
            goal.snoozed_until_ms,
            goal.wait.is_some(),
        );
        goal.goal_reset_no_progress();
        if before
            == (
                goal.progress.no_progress_turns,
                goal.status,
                goal.snoozed_until_ms,
                goal.wait.is_some(),
            )
        {
            return false;
        }
        self.goal_ledger_append(GoalLedgerOp::ProgressReset {
            reason: "user_message".to_string(),
        });
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    pub fn goal_set_status(&mut self, status: GoalStatus) -> bool {
        self.goal_set_status_reason(status, "")
    }

    pub fn goal_set_status_reason(&mut self, status: GoalStatus, reason: &str) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        if goal.status == status
            && !(status == GoalStatus::Stopped
                && !reason.is_empty()
                && goal.stop_reason.as_deref() != Some(reason))
        {
            self.emit_goal_status();
            return true;
        }
        let from = goal.status;
        goal.status = status;
        if status == GoalStatus::Stopped {
            goal.stop_reason = (!reason.is_empty()).then(|| reason.to_string());
        } else if matches!(status, GoalStatus::Active | GoalStatus::Verifying) {
            goal.stop_reason = None;
        }
        self.goal_ledger_append(GoalLedgerOp::StatusChanged {
            from,
            to: status,
            reason: reason.to_string(),
        });
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    pub fn goal_set_snooze(&mut self, until_ms: Option<u64>) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        goal.snoozed_until_ms = until_ms;
        self.goal_ledger_append(GoalLedgerOp::SnoozeSet {
            until_ms,
        });
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    /// Reduces the goal ledger into the sub-goal DAG once per ledger state.
    /// The ledger stays authoritative; the memo is keyed on its last sequence
    /// and length, so any append discards it.
    pub(crate) fn sub_goal_graph(&self) -> Arc<refact_chat_api::SubGoalGraph> {
        let ledger_seq = self.goal_ledger_last_seq();
        let ledger_len = self.goal_ledger.len();
        let mut cache = self
            .sub_goal_graph_cache
            .reduced
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.as_ref() {
            if entry.ledger_seq == ledger_seq && entry.ledger_len == ledger_len {
                return entry.graph.clone();
            }
        }
        let graph = Arc::new(
            refact_chat_api::reduce_goal_ledger(&self.goal_ledger)
                .map(|state| state.sub_goals)
                .unwrap_or_default(),
        );
        self.sub_goal_graph_cache
            .reductions
            .fetch_add(1, Ordering::Relaxed);
        *cache = Some(SubGoalGraphCacheEntry {
            ledger_seq,
            ledger_len,
            graph: graph.clone(),
        });
        graph
    }

    pub(crate) fn invalidate_sub_goal_graph_cache(&self) {
        *self
            .sub_goal_graph_cache
            .reduced
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// The only supported way to replace the ledger wholesale: a restore must
    /// not leave a reduction from the previous ledger behind.
    pub fn set_goal_ledger(&mut self, ledger: Vec<GoalLedgerEntry>) {
        self.goal_ledger = ledger;
        self.invalidate_sub_goal_graph_cache();
    }

    /// Rolls the goal's required and optional child lanes into one mechanical
    /// decision. Reads structured criterion verdicts only.
    pub(crate) fn sub_goal_rollup(&self) -> refact_chat_api::SubGoalRollup {
        refact_chat_api::aggregate_sub_goals(
            &self.sub_goal_graph(),
            refact_chat_api::ROOT_SUB_GOAL_ID,
        )
    }

    pub(crate) fn sub_goal_lane_for_owner(
        &self,
        owner: &refact_chat_api::SubGoalOwner,
    ) -> Option<String> {
        self.sub_goal_graph()
            .nodes
            .iter()
            .find(|state| state.node.owner.as_ref() == Some(owner))
            .map(|state| state.node.id.clone())
    }

    /// Looks up or opens this owner's lane and marks it dispatched under a
    /// single acquisition, so two concurrent spawns cannot both observe "no
    /// lane" and declare one each.
    ///
    /// The lane is optional: composing a required lane is the parent's explicit
    /// choice, and an automatic one must never start gating a goal that never
    /// asked for it. Auto-created lanes are capped, and passing the cap is an
    /// explicit refusal — the child still runs, it is simply not tracked.
    pub(crate) fn ensure_and_dispatch_sub_goal_lane(
        &mut self,
        owner: refact_chat_api::SubGoalOwner,
        title: String,
    ) -> Result<String, AutoSubGoalLaneRefusal> {
        if let Some(node_id) = self.sub_goal_lane_for_owner(&owner) {
            self.dispatch_sub_goal(&node_id, Some(owner));
            return Ok(node_id);
        }
        if self.goal.is_none() {
            return Err(AutoSubGoalLaneRefusal::NoGoal);
        }
        let cap = crate::runtime_settings::auto_sub_goal_lane_cap();
        let lanes = self
            .sub_goal_graph()
            .nodes
            .iter()
            .filter(|state| state.node.id.starts_with(AUTO_SUB_GOAL_LANE_PREFIX))
            .count();
        if lanes >= cap {
            return Err(AutoSubGoalLaneRefusal::CapReached {
                lanes,
                cap,
            });
        }
        let node_id = format!("{AUTO_SUB_GOAL_LANE_PREFIX}{}", owner.id);
        let declaration = refact_chat_api::SubGoalDeclaration {
            nodes: vec![
                refact_chat_api::SubGoalNode::new(node_id.clone(), title).with_owner(owner.clone())
            ],
            edges: vec![refact_chat_api::SubGoalEdge::optional(
                refact_chat_api::ROOT_SUB_GOAL_ID,
                node_id.clone(),
            )],
        };
        self.declare_sub_goals(declaration)
            .map_err(AutoSubGoalLaneRefusal::Rejected)?;
        self.dispatch_sub_goal(&node_id, Some(owner));
        Ok(node_id)
    }

    /// Validates the whole prospective graph before a single op is written, so
    /// a cycle is a structured rejection rather than a runtime surprise.
    pub(crate) fn declare_sub_goals(
        &mut self,
        declaration: refact_chat_api::SubGoalDeclaration,
    ) -> Result<u64, refact_chat_api::SubGoalDeclarationError> {
        self.sub_goal_graph()
            .validate_declaration(&declaration, crate::runtime_settings::sub_goal_limits())?;
        let seq = self.goal_ledger_append(GoalLedgerOp::SubGoalsDeclared {
            declaration,
        });
        self.mark_persisted_runtime_changed();
        Ok(seq)
    }

    pub(crate) fn dispatch_sub_goal(
        &mut self,
        node_id: &str,
        owner: Option<refact_chat_api::SubGoalOwner>,
    ) -> bool {
        if self.sub_goal_graph().node(node_id).is_none() {
            return false;
        }
        self.goal_ledger_append(GoalLedgerOp::SubGoalDispatched {
            node_id: node_id.to_string(),
            owner,
        });
        self.mark_persisted_runtime_changed();
        true
    }

    pub(crate) fn record_sub_goal_report(
        &mut self,
        node_id: &str,
        mut report: refact_chat_api::SubGoalReport,
    ) -> bool {
        if self.sub_goal_graph().node(node_id).is_none() {
            return false;
        }
        if self.goal_ledger.iter().any(|entry| {
            matches!(&entry.op, GoalLedgerOp::SubGoalReported { node_id: recorded_node, report: recorded }
                if recorded_node == node_id && recorded.reported_at_ms == report.reported_at_ms)
        }) {
            return false;
        }
        report.result_summary = report.result_summary.chars().take(2_000).collect();
        self.goal_ledger_append(GoalLedgerOp::SubGoalReported {
            node_id: node_id.to_string(),
            report,
        });
        self.mark_persisted_runtime_changed();
        true
    }

    pub(crate) fn supersede_sub_goal(&mut self, node_id: &str, reason: &str) -> bool {
        if self.sub_goal_graph().node(node_id).is_none() {
            return false;
        }
        self.goal_ledger_append(GoalLedgerOp::SubGoalSuperseded {
            node_id: node_id.to_string(),
            reason: reason.to_string(),
        });
        self.mark_persisted_runtime_changed();
        true
    }

    /// Park the goal on a typed subject. Replacing a live wait is refused: the
    /// existing wait keeps its identity so the settle path stays single-shot.
    pub fn goal_begin_wait(&mut self, mut wait: GoalWait, at_ms: u64) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        if goal.wait.is_some() {
            return false;
        }
        wait.since_ms = at_ms;
        goal.wait = Some(wait.clone());
        self.goal_ledger_append_at(
            GoalLedgerOp::WaitSet {
                wait: Some(wait),
            },
            at_ms,
        );
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    /// Settle the wait exactly once. Racing wake sources — a process exit and a
    /// deadline, say — call this concurrently and only the first gets the wait
    /// back, so the goal resumes once.
    pub fn goal_settle_wait(
        &mut self,
        subject: Option<&GoalWaitSubject>,
        at_ms: u64,
    ) -> Option<GoalWait> {
        let goal = self.goal.as_mut()?;
        let waiting = goal.wait.as_ref()?;
        if subject.is_some_and(|subject| !waiting.matches(subject)) {
            return None;
        }
        let settled = goal.wait.take();
        self.goal_ledger_append_at(
            GoalLedgerOp::WaitSet {
                wait: None,
            },
            at_ms,
        );
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        settled
    }

    pub fn goal_wait(&self) -> Option<&GoalWait> {
        self.goal.as_ref().and_then(|goal| goal.wait.as_ref())
    }

    /// The generation an in-flight verification job forked from. Pause, snooze
    /// and cancellation bump it so a verdict computed before the control landed
    /// is discarded instead of finalizing a goal the user just held.
    pub fn goal_verification_generation(&self) -> u64 {
        self.goal_verification_generation
    }

    pub fn supersede_goal_verification(&mut self) -> u64 {
        self.goal_verification_generation = self.goal_verification_generation.saturating_add(1);
        self.goal_verification_generation
    }

    pub fn goal_ledger_append(&mut self, op: GoalLedgerOp) -> u64 {
        self.goal_ledger_append_at(op, epoch_ms_now())
    }

    pub(crate) fn goal_ledger_append_at(&mut self, op: GoalLedgerOp, at_ms: u64) -> u64 {
        let seq = self
            .goal_ledger
            .last()
            .map(|entry| entry.seq + 1)
            .unwrap_or(1);
        self.goal_ledger.push(GoalLedgerEntry {
            seq,
            at_ms,
            op,
        });
        self.invalidate_sub_goal_graph_cache();
        seq
    }

    pub fn goal_ledger_last_seq(&self) -> u64 {
        self.goal_ledger.last().map(|entry| entry.seq).unwrap_or(0)
    }

    pub(crate) fn goal_verifier_ledger_seq(&self) -> u64 {
        self.goal_ledger
            .iter()
            .rev()
            .find(|entry| !matches!(entry.op, GoalLedgerOp::WorkProgressPublished { .. }))
            .map_or(0, |entry| entry.seq)
    }

    pub(crate) fn goal_verifier_owner_revision(&self) -> u64 {
        self.goal.as_ref().map_or(0, |goal| match &goal.owner {
            Some(refact_chat_api::GoalOwner::Task {
                ..
            }) => self.task_goal_verifier_revision.unwrap_or(goal.revision),
            _ => goal.revision,
        })
    }

    pub(crate) fn goal_status_changed_since(&self, seq: u64) -> bool {
        refact_chat_api::status_changed_since(&self.goal_ledger, seq)
    }

    pub fn clear_delivery_wake_sources(&mut self) {
        self.delivery_wake_sources.clear();
        self.landed_goal_wake = None;
    }

    pub(super) fn discard_superseded_goal_wake(&mut self) {
        if self.delivery_wake_sources.contains("goal")
            && !self
                .landed_goal_wake
                .as_ref()
                .is_some_and(|origin| self.goal_wake_origin().as_ref() == Some(origin))
        {
            self.delivery_wake_sources.remove("goal");
            self.landed_goal_wake = None;
            self.publish_work_metadata();
        }
    }

    pub fn suppress_delivery_wakes(&mut self) {
        // A stop cancels queued feed wakes outright: they never land as ordinary rows that could
        // interrupt a wait or ask for an answer, and their keys are never admitted again.
        crate::feeds::delivery::withdraw_wakes(self, None);
        self.clear_delivery_wake_sources();
        for delivery in self
            .pending_deliveries
            .iter_mut()
            .chain(self.runner_pending_deliveries.iter_mut())
        {
            delivery.wake = false;
        }
        self.mark_persisted_runtime_changed();
    }

    pub fn purge_goal_generated_wakes(&mut self) -> usize {
        self.supersede_goal_verification();
        self.delivery_wake_sources.remove("goal");
        self.landed_goal_wake = None;
        let mut suppressed = 0;
        for delivery in self
            .pending_deliveries
            .iter_mut()
            .chain(self.runner_pending_deliveries.iter_mut())
        {
            if delivery.wake && Self::is_goal_delivery(delivery) {
                delivery.wake = false;
                suppressed += 1;
            }
        }
        let mut commands = Vec::new();
        self.command_queue.retain(|request| {
            let remove = matches!(request.command, ChatCommand::Regenerate {})
                && (request.client_request_id.starts_with("goal-nudge-")
                    || request
                        .client_request_id
                        .starts_with("goal-verifier-regenerate-"));
            if remove {
                commands.push(request.client_request_id.clone());
            }
            !remove
        });
        for id in &commands {
            self.clear_queue_timestamp(id);
        }
        self.mark_persisted_runtime_changed();
        suppressed + commands.len()
    }

    pub fn stop_goal_on_manual_abort(&mut self) -> bool {
        let should_stop = self.goal.as_ref().is_some_and(|goal| {
            goal.active
                && matches!(
                    goal.status,
                    GoalStatus::Active
                        | GoalStatus::Verifying
                        | GoalStatus::BudgetExhausted
                        | GoalStatus::NoProgress
                )
        });
        if !should_stop {
            return false;
        }
        self.goal_set_status_reason(GoalStatus::Stopped, "manual_abort");
        self.goal_stopped_by_abort = true;
        self.add_message(event(
            EventSubkind::GoalPursuit,
            "chat.session",
            json!({"kind": "stopped", "trigger": "manual_abort"}),
            "Goal pursuit stopped: chat aborted.".to_string(),
        ));
        true
    }

    pub fn reactivate_goal_stopped_by_manual_abort(&mut self) -> bool {
        if !self.goal_stopped_by_abort
            && !self
                .goal
                .as_ref()
                .is_some_and(|goal| goal.stop_reason.as_deref() == Some("manual_abort"))
        {
            return false;
        }
        self.goal_stopped_by_abort = false;
        let can_reactivate = (self.project_goal_custody.is_none()
            || self.project_goal_run.is_some())
            && self
                .goal
                .as_ref()
                .is_some_and(|goal| goal.active && goal.status == GoalStatus::Stopped);
        if !can_reactivate {
            return false;
        }
        self.goal_set_status(GoalStatus::Active);
        self.add_message(event(
            EventSubkind::GoalPursuit,
            "chat.session",
            json!({"kind": "resumed", "trigger": "manual_abort_recovery"}),
            "Goal pursuit resumed.".to_string(),
        ));
        true
    }

    pub fn clear_goal_stopped_by_abort_marker(&mut self) {
        self.goal_stopped_by_abort = false;
        if self.goal.as_ref().is_some_and(|goal| {
            goal.status == GoalStatus::Stopped
                && goal.stop_reason.as_deref() == Some("manual_abort")
        }) {
            self.goal_set_status_reason(GoalStatus::Stopped, "goal_control");
        }
    }

    pub fn goal_push_attempt(&mut self, attempt: GoalAttempt) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        goal.goal_push_attempt(attempt.clone());
        self.goal_ledger_append(GoalLedgerOp::AttemptPushed {
            attempt,
        });
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    pub fn goal_push_event(&mut self, event: GoalEvent) -> bool {
        let Some(goal) = self.goal.as_mut() else {
            return false;
        };
        goal.goal_push_event(event.clone());
        self.goal_ledger_append(GoalLedgerOp::EventPushed {
            event,
        });
        self.mark_persisted_runtime_changed();
        self.emit_goal_status();
        true
    }

    pub(crate) fn rebuild_goal_projection_from_messages(&mut self) {
        let existing = self.goal.clone();
        let messages = if self.task_goal_messages.is_some() {
            self.try_accepted_control_projection()
                .map(|p| p.messages)
                .unwrap_or_else(|_| self.messages.clone())
        } else {
            self.messages.clone()
        };
        self.goal = goal_snapshot_from_messages(&messages, existing.as_ref());
        if let Some(goal) = &mut self.goal {
            if goal.owner.is_none() {
                goal.owner = Some(refact_chat_api::GoalOwner::Chat {
                    id: self.chat_id.clone(),
                });
            }
            if matches!(goal.owner, Some(refact_chat_api::GoalOwner::Task { .. })) {
                if let Some(existing) = &existing {
                    goal.revision = existing.revision;
                }
            }
        }
        self.refresh_goal_runtime_mirror();
        self.ensure_goal_ledger_installed();
    }

    pub(crate) fn ensure_goal_ledger_installed(&mut self) {
        let Some(goal) = self.goal.as_ref() else {
            return;
        };
        let version = goal.version;
        let already_installed = self.goal_ledger.iter().any(|entry| {
            matches!(&entry.op, GoalLedgerOp::Installed { version: installed, .. } if *installed == version)
        });
        if already_installed {
            return;
        }
        let initial_status = if goal.active {
            GoalStatus::Active
        } else {
            GoalStatus::Paused
        };
        let status = goal.status;
        let reason = goal.stop_reason.clone().unwrap_or_default();
        let (active, budget, criteria) = (goal.active, goal.budget.clone(), goal.criteria.clone());
        self.goal_ledger_append(GoalLedgerOp::Installed {
            version,
            active,
            budget,
            criteria,
        });
        if status != initial_status {
            self.goal_ledger_append(GoalLedgerOp::StatusChanged {
                from: initial_status,
                to: status,
                reason,
            });
        }
    }

    pub(crate) fn runtime_update_event(
        &self,
        state: SessionState,
        error: Option<String>,
        is_compressing: bool,
        compression_phase: Option<CompressionPhase>,
        compression_reason: Option<CompressionReason>,
    ) -> ChatEvent {
        ChatEvent::RuntimeUpdated {
            code_mode: self.runtime.code_mode.clone(),
            interruption: self.runtime.interruption.clone(),
            waiting_interruptible: self.runtime.waiting_interruptible,
            goal_active: self.goal_active,
            goal_status: self.goal_status,
            goal_turns_used: self.goal_turns_used,
            goal_tokens_used: self.goal_tokens_used,
            goal_no_progress_turns: self.goal_no_progress_turns,
            goal_projection: None,
            state,
            error,
            is_compressing,
            compression_phase,
            compression_reason,
        }
    }

    pub fn emit_goal_status(&mut self) {
        self.refresh_goal_runtime_mirror();
        let mut event = self.runtime_update_event(
            self.runtime.state,
            self.runtime.error.clone(),
            self.is_compressing,
            self.compression_phase,
            self.compression_reason,
        );
        if let ChatEvent::RuntimeUpdated {
            goal_projection, ..
        } = &mut event
        {
            *goal_projection = Some(Box::new(refact_chat_api::GoalProjectionUpdate {
                goal: self.goal.clone(),
            }));
        }
        self.emit(event);
    }

    pub(crate) fn set_code_mode_status(&mut self, status: Option<refact_chat_api::CodeModeStatus>) {
        if self.runtime.code_mode != status {
            self.runtime.code_mode = status;
            let event = self.runtime_update_event(
                self.runtime.state,
                self.runtime.error.clone(),
                self.is_compressing,
                self.compression_phase,
                self.compression_reason,
            );
            self.emit(event);
        }
    }

    pub(crate) fn invalidate_request_prefix(&mut self) {
        self.thread.frozen_request_prefix = None;
        self.thread.previous_response_id = None;
        self.reset_cache_guard_snapshot();
    }

    pub(crate) fn fresh_provider_context_tokens(&self) -> Option<usize> {
        if self.provider_usage_stale {
            return None;
        }
        self.provider_context_tokens
    }

    pub(crate) fn confirm_provider_usage(&mut self, message_id: &str) {
        self.provider_context_tokens = self
            .messages
            .last()
            .filter(|message| message.message_id == message_id)
            .and_then(super::context_rebuild::reported_context_tokens);
        if self.provider_context_tokens.is_some() {
            self.provider_usage_stale = false;
        }
    }

    pub fn reset_compaction_runtime_state(&mut self) {
        self.clear_stream_and_confirmation_timestamps();
        self.release_turn_only_state();
        self.pending_max_new_tokens_boost = None;
        self.thread.reactive_compact_attempts = None;
        self.thread.previous_response_id = None;
        self.reset_cache_guard_snapshot();
        self.provider_usage_stale = true;
        self.is_compressing = false;
        self.runtime.is_compressing = false;
        self.compression_phase = None;
        self.runtime.compression_phase = None;
        self.compression_reason = None;
        self.runtime.compression_reason = None;
        if let Some(token) = self.compression_abort_token.take() {
            token.cancel();
        }
        if let Some(abort_flag) = self.compression_abort_flag.take() {
            abort_flag.store(true, Ordering::SeqCst);
        }
        self.active_compression_attempt = None;
        self.compression_attempt_started_at_ms = None;
        self.refresh_goal_runtime_mirror();
    }

    pub(crate) fn reset_sent_provider_history(&mut self) {
        self.thread.sent_provider_history = None;
        self.thread.codex_developer_instructions = true;
        self.invalidate_request_prefix();
        self.openai_codex_websocket = Default::default();
        self.mark_persisted_runtime_changed();
    }

    pub fn replace_messages(&mut self, messages: Vec<ChatMessage>) {
        self.invalidate_ui_history();
        self.thread.sent_provider_history = None;
        self.thread.codex_developer_instructions = true;
        self.invalidate_instant_enrichment();
        self.persistence_history = super::persistence::history::History::from_slice(&messages);
        self.authors = super::author::authors(&messages);
        self.messages = messages;
        self.refresh_work_provenance();
        self.rebuild_goal_projection_from_messages();
        self.reset_compaction_runtime_state();
        self.increment_version();
        self.touch();
    }

    pub(crate) fn record_skill_rejection(
        &mut self,
        id: &str,
        origin: refact_chat_api::SkillActivationOrigin,
        reason: crate::ext::skill_load_diagnostics::Rejection,
    ) {
        let binding = crate::ext::skill_load_diagnostics::Binding::of(&self.effective_thread());
        self.skill_load_diagnostics.bind(binding);
        self.skill_load_diagnostics.rejected(id, origin, reason);
    }

    pub fn free_skill_slots(&self) -> usize {
        let occupied = self
            .thread
            .active_skills
            .iter()
            .flatten()
            .filter(|pin| pin.origin != refact_chat_api::SkillActivationOrigin::BuiltinStartup)
            .count();
        crate::ext::skill_activation::MAX_ACTIVE_SKILLS.saturating_sub(occupied)
    }

    pub fn apply_skill_activation(
        &mut self,
        activation: crate::ext::skill_activation::Activation,
    ) -> Result<bool, String> {
        let binding = crate::ext::skill_load_diagnostics::Binding::of(&self.effective_thread());
        self.skill_load_diagnostics.bind(binding);
        let mut pins = self.thread.active_skills.clone().unwrap_or_default();
        if let Some(index) = pins.iter().position(|pin| pin.id == activation.pin.id) {
            if pins[index] == activation.pin
                && self
                    .active_skill_instances
                    .iter()
                    .any(|active| active.same_binding(&activation))
            {
                return Ok(false);
            }
            pins[index] = activation.pin.clone();
        } else {
            if self.free_skill_slots() == 0 {
                self.skill_load_diagnostics.rejected(
                    &activation.pin.id,
                    activation.pin.origin,
                    crate::ext::skill_load_diagnostics::Rejection::LIMIT,
                );
                return Err(format!(
                    "This chat has reached the active skill limit ({0}/{0}). Use the skills already active; do not retry new activations until a slot is available.",
                    crate::ext::skill_activation::MAX_ACTIVE_SKILLS,
                ));
            }
            pins.push(activation.pin.clone());
        }
        self.active_skill_instances
            .retain(|active| active.pin.id != activation.pin.id);
        self.skill_load_diagnostics.activated(&activation.pin.id);
        self.active_skill_instances.push(activation);
        self.install_skill_pins(pins);
        Ok(true)
    }

    pub(crate) fn admit_skill_invocation(
        &mut self,
        activation: crate::ext::skill_activation::Activation,
    ) -> Result<bool, String> {
        if activation.requires_invocation() && self.pending_skill_invocation.is_some() {
            return Err("This reply already has a pending extended skill invocation".into());
        }
        let user_id = if activation.requires_invocation() {
            Some(
                self.messages
                    .iter()
                    .rfind(|m| m.role == "user")
                    .ok_or("Extended skill invocation requires an admitted user message")?
                    .message_id
                    .clone(),
            )
        } else {
            None
        };
        // A restored pin may need its runtime binding rebuilt. That is not a new
        // activation for the transcript if the durable pin is unchanged.
        let already_pinned = self
            .thread
            .active_skills
            .as_ref()
            .is_some_and(|pins| pins.contains(&activation.pin));
        let changed = self.apply_skill_activation(activation.clone())?;
        if let Some(user_id) = user_id {
            self.pending_skill_invocation = Some((activation, user_id));
        } else if changed
            && !already_pinned
            && activation.companion_dir.is_some()
            && activation.temporary_snapshot.is_none()
            && activation.remote.is_none()
        {
            // Embedded capabilities have no on-disk companion directory and are
            // outside this local inline transcript receipt contract.
            self.record_inline_skill_activation(&activation.pin);
        }
        Ok(changed)
    }

    fn record_inline_skill_activation(&mut self, pin: &refact_chat_api::ActiveSkill) {
        use refact_chat_api::{internal_roles, SkillActivationOrigin};
        if !matches!(
            pin.origin,
            SkillActivationOrigin::Slash | SkillActivationOrigin::Model
        ) {
            return;
        }
        // This is a transcript receipt, not a prompt snapshot or a grant. Never copy
        // rendered instructions, arguments, paths, or tool policy to this event.
        let mut receipt = internal_roles::event(
            internal_roles::EventSubkind::SystemNotice,
            "skill.activation",
            serde_json::json!({ "id": pin.id, "origin": pin.origin }),
            "",
        );
        receipt.extra.insert("_ui_only".into(), true.into());
        if pin.origin == SkillActivationOrigin::Model {
            self.queue_post_tool_side_effect(receipt);
        } else {
            self.add_message(receipt);
        }
    }

    pub fn install_skill_pins(&mut self, pins: Vec<refact_chat_api::ActiveSkill>) {
        self.active_skill_instances
            .sort_by_key(|active| pins.iter().position(|pin| pin.id == active.pin.id));
        self.thread.set_active_skills(pins);
        self.increment_version();
        self.emit_skill_projection();
    }

    pub fn emit_skill_projection(&mut self) {
        self.emit(ChatEvent::ThreadUpdated {
            params: serde_json::json!({
                "active_skill": self.thread.primary_skill(),
                "active_skills": self.thread.active_skills,
                "skills_status": self.thread.skills_status,
            }),
        });
    }

    pub fn skill_allows_tool(&self, name: &str) -> bool {
        // Restored pins have no authority before the first scoped revalidation.
        self.thread.active_skills.as_ref().is_none_or(|pins| {
            pins.len() == self.active_skill_instances.len()
                && pins
                    .iter()
                    .zip(&self.active_skill_instances)
                    .all(|(pin, skill)| pin == &skill.pin)
        }) && self
            .active_skill_instances
            .iter()
            .filter(|skill| skill.fork_agent.is_none())
            .all(|skill| skill.settings.allows(name))
    }

    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
        self.state_changed.notify_waiters();
        self.signal_task_monitor();
    }

    pub fn signal_task_monitor(&self) {
        if self.thread.task_meta.is_some() {
            if let Some(changed) = &self.task_monitor_changed {
                super::task_agent_monitor::signal(changed);
            }
        }
    }

    pub fn reset_cache_guard_snapshot(&mut self) {
        self.cache_guard_reset_generation = self.cache_guard_reset_generation.saturating_add(1);
        self.cache_guard_force_next = true;
    }

    pub fn mark_tool_started(&mut self) {
        let now = Instant::now();
        self.live_diagnostics.chat_progress = Some(now);
        self.last_tool_started_at = Some(now);
        self.last_tool_progress_at = None;
        self.last_activity = now;
        self.state_changed.notify_waiters();
    }

    // Older persistence fixtures inject timing without dispatching a tool. Resolve an
    // unambiguous fixture owner; production execution must supply its captured turn.
    #[cfg(test)]
    pub(crate) fn stamp_tool_call_timing(
        &mut self,
        tool_call_id: &str,
        started_at_ms: Option<u64>,
        completed_at_ms: Option<u64>,
    ) -> bool {
        let mut owners = self.messages.iter().filter(|m| {
            m.role == "assistant"
                && m.tool_calls
                    .as_ref()
                    .is_some_and(|calls| calls.iter().any(|c| c.id == tool_call_id))
        });
        let Some(owner) = owners.next() else {
            return false;
        };
        assert!(
            owners.next().is_none(),
            "fixture must supply a unique timing owner"
        );
        let id = owner.message_id.clone();
        self.stamp_tool_call_timing_for_turn(
            Some(&id),
            tool_call_id,
            started_at_ms,
            completed_at_ms,
        )
    }

    pub(super) fn stamp_tool_call_timing_for_turn(
        &mut self,
        assistant_message_id: Option<&str>,
        tool_call_id: &str,
        started_at_ms: Option<u64>,
        completed_at_ms: Option<u64>,
    ) -> bool {
        // None means no originating assistant was supplied. Some("") is a real
        // legacy assistant without an ID, not a wildcard for UUID-bearing messages.
        let Some(owner) = assistant_message_id else {
            return false;
        };
        let Some(start) = self.mutable_message_start() else {
            return false;
        };
        let mut updated_message = None;
        for (offset, message) in self.messages[start..].iter_mut().enumerate().rev() {
            if message.role != "assistant" || message.message_id != owner {
                continue;
            }
            let Some(tool_call) = message
                .tool_calls
                .as_mut()
                .and_then(|tool_calls| tool_calls.iter_mut().find(|call| call.id == tool_call_id))
            else {
                continue;
            };
            let mut changed = false;
            if tool_call.started_at_ms.is_none() && started_at_ms.is_some() {
                tool_call.started_at_ms = started_at_ms;
                changed = true;
            }
            if tool_call.completed_at_ms.is_none() && completed_at_ms.is_some() {
                tool_call.completed_at_ms = completed_at_ms;
                changed = true;
            }
            if changed {
                updated_message = Some((start + offset, message.clone()));
            }
            break;
        }
        let Some((index, message)) = updated_message else {
            return false;
        };
        self.refresh_persistence_message(index);
        self.increment_version();
        self.touch();
        self.emit(ChatEvent::MessageUpdated {
            message_id: message.message_id.clone(),
            message,
        });
        true
    }

    pub fn mark_tool_progress(&mut self) {
        let now = Instant::now();
        self.live_diagnostics.chat_progress = Some(now);
        self.last_tool_progress_at = Some(now);
        self.last_activity = now;
        self.state_changed.notify_waiters();
        self.signal_task_monitor();
    }

    fn mark_stream_delta(&mut self) {
        self.mark_stream_activity();
    }

    pub fn mark_stream_activity(&mut self) {
        let now = Instant::now();
        self.last_stream_delta_at = Some(now);
        self.last_activity = now;
        self.state_changed.notify_waiters();
        self.signal_task_monitor();
    }

    pub fn mark_persisted_runtime_changed(&mut self) {
        self.increment_version();
        self.touch();
    }

    pub fn is_pending_wake_up(&self) -> bool {
        self.runtime.state == SessionState::WaitingUserInput
            && self
                .wake_up_at
                .as_ref()
                .is_some_and(|deadline| *deadline > chrono::Utc::now())
    }

    pub fn is_idle(&self) -> bool {
        matches!(
            self.runtime.state,
            SessionState::Idle | SessionState::WaitingUserInput
        )
    }

    pub fn is_idle_for_cleanup(&self) -> bool {
        self.is_idle_to_close()
            && tokio::time::Instant::now().saturating_duration_since(self.last_activity.into())
                >= session_idle_timeout()
    }

    /// What the idle cleanup requires of a chat besides its inactivity timeout.
    pub fn is_idle_to_close(&self) -> bool {
        let is_idle_like = matches!(
            self.runtime.state,
            SessionState::Idle | SessionState::Completed | SessionState::WaitingUserInput
        );
        is_idle_like
            && self.runner_lease.is_none()
            && self.native_commands_in_flight.load(Ordering::SeqCst) == 0
            && !self.is_pending_wake_up()
            && self.command_queue.is_empty()
            && self.open_prompt_viewers().is_none()
    }

    /// Set while somebody watches a chat with an open prompt: whoever waits for the prompt's
    /// outcome is still served.
    pub(super) fn open_prompt_viewers(&self) -> Option<&broadcast::Sender<Arc<serde_json::Value>>> {
        (self.has_open_prompts() && self.ui_event_tx.receiver_count() > 0)
            .then_some(&self.ui_event_tx)
    }

    pub fn is_runner_owned_subagent_view(&self) -> bool {
        self.has_runner_lease()
    }

    pub fn has_runner_lease(&self) -> bool {
        self.runner_lease.is_some()
    }

    pub(crate) fn apply_custody_rebind(
        &mut self,
        new_meta: TaskMeta,
        parent: Option<String>,
        root: Option<String>,
    ) {
        let history_valid = self.has_runner_lease() && self.runner_history_unchanged();
        self.thread.task_meta = Some(new_meta);
        self.thread.parent_id = parent;
        self.thread.root_chat_id = root;
        self.increment_version();
        if history_valid && self.refresh_runner_history().is_err() {
            self.runner_message_digest = None;
        }
    }

    pub fn runner_owned_by(&self, token: Option<&str>) -> bool {
        self.runner_lease
            .as_ref()
            .is_some_and(|(owner, _)| token == Some(owner.as_str()))
    }

    fn runner_history_digest(&self) -> Result<[u8; 32], String> {
        use sha2::Digest;
        let mut messages = self.messages.clone();
        for call in messages
            .iter_mut()
            .filter_map(|message| message.tool_calls.as_mut())
            .flatten()
        {
            call.started_at_ms = None;
            call.completed_at_ms = None;
        }
        let bytes = serde_json::to_vec(&messages).map_err(|error| error.to_string())?;
        Ok(sha2::Sha256::digest(bytes).into())
    }

    pub fn refresh_runner_history(&mut self) -> Result<(), String> {
        self.runner_message_digest = Some(self.runner_history_digest()?);
        Ok(())
    }

    pub(crate) fn runner_history_unchanged(&self) -> bool {
        self.runner_message_digest.is_some_and(|expected| {
            self.runner_history_digest()
                .map(|digest| digest == expected)
                .unwrap_or(false)
        })
    }

    pub(crate) fn claim_runner(
        &mut self,
        token: String,
        abort: Arc<AtomicBool>,
    ) -> Result<String, String> {
        if self.runtime.interruption.is_some()
            || self.runner_lease.is_some()
            || self.native_commands_in_flight.load(Ordering::SeqCst) > 0
            || self.turn_depth > 0
            || matches!(
                self.runtime.state,
                SessionState::Generating | SessionState::ExecutingTools
            )
        {
            return Err("Child session already has an execution owner".into());
        }
        self.refresh_runner_history()?;
        self.runner_lease = Some((token.clone(), abort));
        self.runner_custody.epoch += 1;
        Ok(token)
    }

    /// The number of runner claims this chat has seen (see `RunnerCustody`).
    pub fn runner_epoch(&self) -> u64 {
        self.runner_custody.epoch
    }

    pub fn release_runner(&mut self, token: &str) {
        if self
            .runner_lease
            .as_ref()
            .is_some_and(|(owner, _)| owner == token)
        {
            self.runner_lease = None;
            self.state_changed.notify_waiters();
            self.runner_message_digest = None;
            if self.runtime.state == SessionState::Generating
                && !self.runtime.paused
                && self.runtime.pause_reasons.is_empty()
            {
                self.set_runtime_state(SessionState::Idle, None);
            }
            self.queue_notify.notify_one();
        }
    }

    pub fn mirror_runner_messages(&mut self, mut messages: Vec<ChatMessage>) {
        for message in &mut messages {
            if message.message_id.is_empty() {
                continue;
            }
            let Some(current) = self
                .messages
                .iter()
                .find(|current| current.message_id == message.message_id)
            else {
                continue;
            };
            for call in message.tool_calls.iter_mut().flatten() {
                if let Some(current_call) = current
                    .tool_calls
                    .iter()
                    .flatten()
                    .find(|current_call| current_call.id == call.id)
                {
                    call.started_at_ms = current_call.started_at_ms.or(call.started_at_ms);
                    call.completed_at_ms = current_call.completed_at_ms.or(call.completed_at_ms);
                }
            }
        }
        let append_only = messages.len() >= self.messages.len()
            && self
                .messages
                .iter()
                .zip(&messages)
                .all(|(old, new)| super::ui_history::same_row(old, new));
        if !append_only {
            self.invalidate_ui_history();
        }
        self.persistence_history = super::persistence::history::History::from_slice(&messages);
        self.authors = super::author::authors(&messages);
        self.messages = messages;
        if self.runner_lease.is_some() && self.refresh_runner_history().is_err() {
            self.runner_message_digest = None;
        }
        self.rebuild_goal_projection_from_messages();
        self.touch();
        self.emit_snapshot();
    }

    pub fn close_event_channel(&mut self) {
        if let Some(job) = self.background_skill_fork.take() {
            job.abort();
        }
        self.settings.get_mut().unwrap().cancel_prompt_hooks();
        self.invalidate_instant_enrichment();
        self.cancel_execution();
        self.live_diagnostics.clear_accepted();
        self.pending_context_rebuild = None;
        self.pending_mode_handoff = None;
        if let Some(token) = &self.compression_abort_token {
            token.cancel();
        }
        if let Some(flag) = &self.compression_abort_flag {
            flag.store(true, Ordering::SeqCst);
        }
        self.clear_discarded_queue_timestamps();
        self.clear_stream_and_confirmation_timestamps();
        self.release_turn_only_state();
        self.invalidate_review_readiness();
        self.temporary_skills.clear();
        self.closed = true;
        self.state_changed.notify_waiters();
        self.delivery_capacity.notify_waiters();
        self.publish_work_metadata();
        self.finish_prompts_on_close();
        self.runtime.interruption = None;
        self.closed_flag.store(true, Ordering::Relaxed);
        for handle in self.post_turn_task_handles.drain(..) {
            handle.abort();
        }
        let (new_tx, _) = broadcast::channel(limits().event_channel_capacity);
        self.event_tx = new_tx;
        self.ui_event_tx = broadcast::channel(limits().event_channel_capacity).0;
        self.queue_notify.notify_waiters();
    }

    pub fn track_post_turn_task(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.post_turn_task_handles
            .retain(|task| !task.is_finished());
        self.post_turn_task_handles.push(handle);
    }

    pub fn release_turn_only_state(&mut self) {
        self.pending_skill_invocation = None;
        self.skill_invocation = None;
        self.last_prompt_messages = Vec::new();
        self.tool_catalog = None;
        self.turn_tool_pool = None;
        self.paused_tool_binding = None;
        self.approval_wrapper_calls.clear();
        self.automation_approval_receipts.clear();
        self.post_turn_task_handles
            .retain(|task| !task.is_finished());
    }

    pub(crate) fn refresh_work_provenance(&mut self) {
        self.work_provenance = crate::coordination::provenance::WorkProvenance::from_message_count(
            self.messages.len(),
        );
    }

    pub fn emit(&mut self, event: ChatEvent) {
        self.emit_with_history_change(event, Default::default());
    }

    fn invalidate_ui_history(&mut self) {
        self.invalidate_ui_history_as(crate::chat::collaboration::history::Rewrite::All);
    }

    /// Moves the UI history revision and records which kept rows the change rewrote, so a
    /// discussion drafted against the previous revision can tell whether its anchor changed.
    fn invalidate_ui_history_as(&mut self, rewrite: crate::chat::collaboration::history::Rewrite) {
        let before = std::mem::replace(&mut self.ui_history_revision, Uuid::new_v4().to_string());
        crate::chat::collaboration::history::note_rewrite(
            &self.chat_id,
            &before,
            &self.ui_history_revision,
            rewrite,
        );
    }

    fn emit_history_change(&mut self, event: ChatEvent, index: Option<usize>) {
        use crate::chat::collaboration::history::Rewrite;
        self.invalidate_ui_history_as(match &event {
            ChatEvent::MessageUpdated {
                message_id, ..
            } => Rewrite::Rows(vec![message_id.clone()]),
            ChatEvent::MessageAdded {
                ..
            }
            | ChatEvent::MessageRemoved {
                ..
            }
            | ChatEvent::MessagesTruncated {
                ..
            } => Rewrite::Kept,
            _ => Rewrite::All,
        });
        self.emit_with_history_change(
            event,
            super::ui_history::Change {
                index,
                structural: true,
            },
        );
    }

    fn emit_with_history_change(
        &mut self,
        mut event: ChatEvent,
        change: super::ui_history::Change,
    ) {
        if let ChatEvent::ThreadUpdated {
            params,
        } = &mut event
        {
            super::handlers::instant_settings::project_thread_event(self, params);
        }
        match &event {
            ChatEvent::MessageAdded {
                ..
            }
            | ChatEvent::MessageUpdated {
                ..
            } => {
                self.work_provenance.observe(self.messages.len());
            }
            ChatEvent::Snapshot {
                ..
            } => self.refresh_work_provenance(),
            ChatEvent::MessageRemoved {
                ..
            }
            | ChatEvent::MessagesTruncated {
                ..
            } if !self
                .work_provenance
                .matches_message_count(self.messages.len()) =>
            {
                self.refresh_work_provenance();
            }
            _ => {}
        }
        if !matches!(
            &event,
            ChatEvent::StreamDelta { .. }
                | ChatEvent::TurnProgressUpdated { .. }
                | ChatEvent::FeedUpdated { .. }
        ) {
            self.publish_work_metadata();
        }
        let legacy = self.event_tx.receiver_count() > 0;
        let thread = self.ui_event_tx.receiver_count() > 0;
        if !legacy && !thread {
            if perf_diagnostics::is_enabled() {
                perf_diagnostics::record(
                    PerfComponent::SseBroadcast,
                    Some(&self.chat_id),
                    PerfOutcome::Skipped,
                    0,
                    None,
                    None,
                    None,
                );
            }
            return;
        }
        self.event_seq += 1;
        if thread {
            match super::ui_history::event_payload(self, self.event_seq, &mut event, change) {
                Ok(payload) => {
                    let _ = self.ui_event_tx.send(Arc::new(payload));
                }
                Err(e) => {
                    tracing::error!(chat_id = %self.chat_id, error = %e, "Failed to serialize chat thread event")
                }
            }
        }
        if !legacy {
            return;
        }
        let serialize_started_at = perf_diagnostics::is_enabled().then(Instant::now);
        let envelope = EventEnvelope {
            chat_id: self.chat_id.clone(),
            seq: self.event_seq,
            event,
        };
        match serde_json::to_string(&envelope) {
            Ok(json) => {
                let broadcast_started_at = serialize_started_at.map(|_| Instant::now());
                let size_bytes = serialize_started_at.map(|_| json.len() as u64);
                let receiver_count = serialize_started_at.map(|_| self.event_tx.receiver_count());
                let broadcast_result = self.event_tx.send(Arc::new(json));
                if let (
                    Some(serialize_started_at),
                    Some(broadcast_started_at),
                    Some(size_bytes),
                    Some(receiver_count),
                ) = (
                    serialize_started_at,
                    broadcast_started_at,
                    size_bytes,
                    receiver_count,
                ) {
                    let serialize_us = serialize_started_at
                        .elapsed()
                        .as_micros()
                        .try_into()
                        .unwrap_or(u64::MAX);
                    let broadcast_us = broadcast_started_at
                        .elapsed()
                        .as_micros()
                        .try_into()
                        .unwrap_or(u64::MAX);
                    self.record_sse_timing(
                        serialize_us,
                        broadcast_us,
                        size_bytes,
                        sse_broadcast_outcome(receiver_count, &broadcast_result),
                    );
                }
            }
            Err(e) => {
                if let Some(serialize_started_at) = serialize_started_at {
                    perf_diagnostics::record(
                        PerfComponent::SseSerialize,
                        Some(&self.chat_id),
                        PerfOutcome::Failure,
                        serialize_started_at
                            .elapsed()
                            .as_micros()
                            .try_into()
                            .unwrap_or(u64::MAX),
                        None,
                        None,
                        None,
                    );
                }
                tracing::error!("Failed to serialize SSE event for {}: {}", self.chat_id, e);
            }
        }
    }

    fn record_sse_timing(
        &self,
        serialize_us: u64,
        broadcast_us: u64,
        size_bytes: u64,
        broadcast_outcome: PerfOutcome,
    ) {
        perf_diagnostics::record(
            PerfComponent::SseSerialize,
            Some(&self.chat_id),
            PerfOutcome::Success,
            serialize_us,
            Some(size_bytes),
            None,
            None,
        );
        perf_diagnostics::record(
            PerfComponent::SseBroadcast,
            Some(&self.chat_id),
            broadcast_outcome,
            broadcast_us,
            None,
            None,
            None,
        );
    }

    pub fn upsert_background_agent(&mut self, agent: BackgroundAgentSummary) {
        if should_replace_background_agent(self.background_agents.get(&agent.agent_id), &agent) {
            self.background_agents.insert(agent.agent_id.clone(), agent);
        }
    }

    pub fn upsert_background_agents<I>(&mut self, agents: I)
    where
        I: IntoIterator<Item = BackgroundAgentSummary>,
    {
        for agent in agents {
            self.upsert_background_agent(agent);
        }
    }

    pub fn ui_checkpoint(&self) -> serde_json::Result<serde_json::Value> {
        super::ui_history::checkpoint(self, self.event_seq)
    }

    pub fn publish_persistence_status(
        &self,
        gcx: &crate::global_context::GlobalContext,
        key: &refact_runtime_api::event_bus::TopicKey,
        delta: bool,
    ) -> bool {
        use crate::event_bus_core::hub::Partition;

        !self.closed
            && self.persistence_source.as_ref().is_some_and(|source| {
                source
                    .with_current_status(|status| {
                        if delta {
                            gcx.event_bus.publish(
                                Partition::Project,
                                key.clone(),
                                status,
                                Some(status),
                            )
                        } else {
                            gcx.event_bus
                                .checkpoint(Partition::Project, key.clone(), status)
                        }
                        .is_ok()
                    })
                    .unwrap_or(false)
            })
    }

    pub fn subscribe_ui_thread(&self) -> broadcast::Receiver<Arc<serde_json::Value>> {
        self.ui_event_tx.subscribe()
    }

    pub(crate) fn emit_snapshot(&mut self) {
        let snapshot = if self.event_tx.receiver_count() > 0 {
            self.snapshot()
        } else {
            self.snapshot_without_messages()
        };
        self.emit(snapshot);
    }

    pub fn snapshot(&self) -> ChatEvent {
        let mut background_agents: Vec<_> = self.background_agents.values().cloned().collect();
        background_agents.sort_by(|a, b| {
            b.change_seq
                .cmp(&a.change_seq)
                .then(a.agent_id.cmp(&b.agent_id))
        });
        self.snapshot_with_background_agents(background_agents)
    }

    pub fn snapshot_with_background_agents(
        &self,
        background_agents: Vec<BackgroundAgentSummary>,
    ) -> ChatEvent {
        self.snapshot_with_background_agents_and_messages(
            background_agents,
            self.snapshot_messages(),
        )
    }

    pub(crate) fn snapshot_without_messages(&self) -> ChatEvent {
        let mut background_agents: Vec<_> = self.background_agents.values().cloned().collect();
        background_agents.sort_by(|a, b| {
            b.change_seq
                .cmp(&a.change_seq)
                .then(a.agent_id.cmp(&b.agent_id))
        });
        self.snapshot_with_background_agents_and_messages(background_agents, Vec::new())
    }

    pub(super) fn visible_history_draft(&self) -> Option<&ChatMessage> {
        if self.runtime.state != SessionState::Generating {
            return None;
        }
        self.draft_message
            .as_ref()
            .filter(|draft| has_displayable_assistant_content(draft))
    }

    pub(crate) fn snapshot_messages(&self) -> Vec<ChatMessage> {
        let mut messages = self.messages.clone();
        messages.extend(self.visible_history_draft().cloned());
        messages
    }

    fn snapshot_with_background_agents_and_messages(
        &self,
        background_agents: Vec<BackgroundAgentSummary>,
        messages: Vec<ChatMessage>,
    ) -> ChatEvent {
        let mut runtime = self.runtime.clone();
        apply_goal_runtime_projection(&mut runtime, self.goal.as_ref());
        runtime.is_compressing = self.is_compressing;
        runtime.compression_phase = self.compression_phase;
        runtime.compression_reason = self.compression_reason;
        runtime.queued_items = self.build_queued_items();
        runtime.queue_size = runtime.queued_items.len();
        // The frozen provider request is runtime/persistence state, not a client setting.
        let thread = ThreadParams {
            frozen_request_prefix: None,
            ..self.thread.clone()
        };
        ChatEvent::Snapshot {
            goal: self.goal.clone(),
            pending_questions: self.pending_questions.clone(),
            thread,
            settings_revision: Some(self.settings_revision()),
            runtime,
            messages,
            background_agents,
            browser: None,
            turn_progress: self.turn_progress(),
            submissions: self.submission_projections(),
        }
    }

    pub fn is_duplicate_request(&mut self, request_id: &str) -> bool {
        if self.has_seen_request(request_id) {
            return true;
        }
        self.remember_request_id(request_id);
        false
    }

    pub fn has_seen_request(&self, request_id: &str) -> bool {
        self.recent_request_ids_set.contains(request_id)
    }

    /// Whether this chat accepted the keyed start `request_id`, in this run of the engine or
    /// before it was saved: an accepted keyed start leaves a transcript marker that outlives
    /// the bounded in-memory set.
    pub fn has_accepted_key(&self, request_id: &str) -> bool {
        self.has_seen_request(request_id)
            || self
                .messages
                .iter()
                .any(|message| keyed_start_of(message) == Some(request_id))
    }

    pub fn remember_accepted_request(&mut self, request_id: &str) {
        if !self.has_seen_request(request_id) {
            self.remember_request_id(request_id);
        }
    }

    fn remember_request_id(&mut self, request_id: &str) {
        if self.recent_request_ids.len() >= limits().recent_request_ids_capacity {
            if let Some(evicted) = self.recent_request_ids.pop_front() {
                self.recent_request_ids_set.remove(&evicted);
            }
        }
        self.recent_request_ids.push_back(request_id.to_string());
        self.recent_request_ids_set.insert(request_id.to_string());
    }

    fn command_is_critical_for_queue(&self, command: &ChatCommand) -> bool {
        matches!(command, ChatCommand::Abort {})
            || (self.runtime.state == SessionState::Paused
                && matches!(
                    command,
                    ChatCommand::ToolDecision { .. } | ChatCommand::ToolDecisions { .. }
                ))
            || (self.runtime.state == SessionState::WaitingIde
                && matches!(command, ChatCommand::IdeToolResult { .. }))
    }

    fn command_interrupts_active_loop(command: &ChatCommand) -> bool {
        matches!(
            command,
            ChatCommand::UserMessage { .. }
                | ChatCommand::RetryFromIndex { .. }
                | ChatCommand::Regenerate {}
                | ChatCommand::UpdateMessage {
                    regenerate: true,
                    ..
                }
                | ChatCommand::RemoveMessage {
                    regenerate: true,
                    ..
                }
                | ChatCommand::Abort {}
        )
    }

    pub fn enqueue_command(&mut self, request: CommandRequest) -> EnqueueCommandOutcome {
        if self
            .recent_request_ids_set
            .contains(&request.client_request_id)
        {
            return EnqueueCommandOutcome::Duplicate;
        }
        let request_id = request.client_request_id.clone();
        let outcome = self.enqueue_accepted_command(request);
        if outcome == EnqueueCommandOutcome::Accepted {
            self.remember_request_id(&request_id);
        }
        outcome
    }

    pub(crate) fn invalidate_review_readiness(&mut self) {
        if let Some(pending) = self.review_readiness_pending.take() {
            pending.cancelled.store(true, Ordering::SeqCst);
        }
        self.review_readiness_resume_nonce = None;
        if let Some(pending) = self.verifier_readiness_pending.take() {
            pending.cancelled.store(true, Ordering::SeqCst);
        }
        self.verifier_readiness_resume_nonce = None;
    }

    /// Generic command admission. A Send is never admitted here: it requires an `AdmittedSend`.
    pub fn enqueue_accepted_command(&mut self, request: CommandRequest) -> EnqueueCommandOutcome {
        if let Err(outcome) = self.preflight_enqueue_command(&request) {
            return outcome;
        }
        self.commit_enqueue(request);
        EnqueueCommandOutcome::Accepted
    }

    /// The only way to queue a runnable Send: its settings pin and input digest travel with it.
    pub(crate) fn enqueue_admitted_send(
        &mut self,
        admitted: super::handlers::instant_settings::AdmittedSend,
    ) {
        let (request, pin, digest) = admitted.into_parts();
        let client_message_id = match &request.command {
            ChatCommand::UserMessage {
                client_message_id, ..
            } => client_message_id.clone(),
            _ => None,
        };
        {
            let state = self.settings.get_mut().unwrap();
            state.sends.remember_digest(
                &request.client_request_id,
                digest,
                pin.revision,
                client_message_id,
            );
            state.queued.insert(request.client_request_id.clone(), pin);
        }
        self.commit_enqueue(request);
        self.increment_version();
    }

    pub(crate) fn preflight_enqueue_command(
        &mut self,
        request: &CommandRequest,
    ) -> Result<(), EnqueueCommandOutcome> {
        if self.worker_restore_authority == WorkerRestoreAuthority::RetiredHistorical
            || matches!(request.command, ChatCommand::UserMessage { .. })
        {
            return Err(EnqueueCommandOutcome::Rejected);
        }
        if let Err(error) = super::queue::prepare_guarded_command(self, request) {
            super::queue::reject_guard(self, &request.client_request_id, error);
            return Err(EnqueueCommandOutcome::Rejected);
        }
        if self.command_queue_at_capacity() && !self.command_is_critical_for_queue(&request.command)
        {
            return Err(EnqueueCommandOutcome::Full);
        }
        Ok(())
    }

    fn commit_enqueue(&mut self, mut request: CommandRequest) {
        // A tool decision answers the pause that asks as it is admitted, the one its sender saw:
        // the queued command itself carries it (a client request id can be admitted again).
        if let ChatCommand::ToolDecision {
            admitted_pause, ..
        }
        | ChatCommand::ToolDecisions {
            admitted_pause, ..
        } = &mut request.command
        {
            *admitted_pause = Some(self.tool_pause_epoch);
        }
        // Human/control work supersedes a parked pre-model attempt, even before
        // its queued message changes the trajectory frontier.
        let progress_only = matches!(
            &request.command,
            ChatCommand::UpdateGoal {
                note: None,
                plan: None,
                progress: Some(_)
            }
        );
        if !progress_only {
            if self.review_readiness_pending.is_some()
                && matches!(request.command, ChatCommand::UserMessage { .. })
            {
                // That attempt's turn goes on with the message, or without it if it is given up.
                self.delivery_wake_sources.insert("queue-boundary");
            }
            self.invalidate_review_readiness();
        }
        if request.priority && !progress_only {
            self.commit_priority_command(request);
        } else {
            self.begin_queue_diagnostics_episode();
            self.command_enqueued_at
                .insert(request.client_request_id.clone(), Instant::now());
            self.command_queue.push_back(request);
            if !progress_only {
                self.interrupt_wait_for_delivery();
            }
            self.touch();
            self.emit_queue_update();
            self.queue_notify.notify_one();
        }
    }

    pub(crate) fn record_command_queue_wait(&mut self, client_request_id: &str) {
        self.record_command_queue_wait_at(client_request_id, Instant::now());
    }

    pub(crate) fn record_command_queue_wait_at(&mut self, client_request_id: &str, now: Instant) {
        self.live_diagnostics.queue_progress = Some(now);
        let Some(enqueued_at) = self.command_enqueued_at.remove(client_request_id) else {
            return;
        };
        if !perf_diagnostics::is_enabled() {
            return;
        }
        perf_diagnostics::record(
            PerfComponent::CommandQueueWait,
            Some(&self.chat_id),
            PerfOutcome::Success,
            now.duration_since(enqueued_at)
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX),
            None,
            None,
            Some(self.command_queue.len() as u64),
        );
    }

    pub(crate) fn clear_stream_and_confirmation_timestamps(&mut self) {
        self.stream_started_at = None;
        self.confirmation_paused_at = None;
    }

    pub(crate) fn clear_discarded_queue_timestamps(&mut self) {
        self.command_enqueued_at.clear();
        self.settings.get_mut().unwrap().queued.clear();
    }

    pub(crate) fn clear_queue_timestamp(&mut self, client_request_id: &str) {
        self.command_enqueued_at.remove(client_request_id);
        self.settings
            .get_mut()
            .unwrap()
            .queued
            .remove(client_request_id);
    }

    fn begin_queue_diagnostics_episode(&mut self) {
        if self.command_queue.is_empty()
            && self.pending_deliveries.is_empty()
            && self.runner_pending_deliveries.is_empty()
        {
            self.live_diagnostics.queue_progress = Some(Instant::now());
        }
    }

    pub fn add_message(&mut self, mut message: ChatMessage) {
        super::tools::redact_tool_message_urls(&mut message);
        // Legacy event producers must not insert ahead of an uncommitted draft
        // or between an assistant tool call and its results.
        if message.role == "event"
            && (self.draft_message.is_some()
                || self.has_pending_tool_result_window()
                || crate::chat::context_rebuild::compression_attempt_active(self))
        {
            self.begin_queue_diagnostics_episode();
            self.pending_deliveries.push_back(PendingDelivery::new(
                vec![message],
                PushMode::Append,
                "chat.session",
                false,
            ));
            self.emit_queue_update();
            self.mark_persisted_runtime_changed();
            return;
        }
        self.add_message_at_boundary(message);
    }

    #[cfg(test)]
    pub(crate) fn try_add_event_at_boundary(
        &mut self,
        message: ChatMessage,
    ) -> Option<ChatMessage> {
        if message.role != "event"
            || self.draft_message.is_some()
            || self.has_pending_tool_result_window()
            || crate::chat::context_rebuild::compression_attempt_active(self)
        {
            return None;
        }
        self.add_message_at_boundary(message);
        self.messages.last().cloned()
    }

    pub(crate) fn append_admitted_input(&mut self, message: ChatMessage) {
        self.add_message_at_boundary(message);
        self.note_prompt_appended();
    }

    fn add_message_at_boundary(&mut self, mut message: ChatMessage) {
        if let Some(signer) = super::author::signed_by(&message) {
            if self.authors.is_empty() && !self.messages.iter().any(super::author::is_notice) {
                self.add_message_at_boundary(super::author::notice());
            }
            super::author::observe(&mut self.authors, Some(signer));
        }
        super::tools::redact_tool_message_urls(&mut message);
        if message.message_id.is_empty() {
            message.message_id = Uuid::new_v4().to_string();
        }
        let affects_goal_tasks = crate::chat::goal_role::is_task_delta(&message)
            || (message.role == GOAL_ROLE
                && message
                    .extra
                    .get("goal")
                    .and_then(|goal| goal.get("tasks"))
                    .is_some());
        let affects_goal_plan = crate::chat::goal_role::is_plan_delta(&message);
        let affects_goal = message_affects_goal_projection(&message);
        if affects_goal {
            if let Some(controls) = &mut self.task_goal_messages {
                if !controls.iter().any(|m| m.message_id == message.message_id) {
                    controls.push(message.clone());
                }
            }
        }
        if message.role == "tool"
            && self.goal.is_some()
            && tool_result_counts_as_goal_evidence(&message, &self.messages)
        {
            self.goal_turn_evidence = true;
        }
        if message.role == "assistant" {
            self.provider_context_tokens = None;
        }
        let index = self.messages.len();
        self.persistence_history.insert(index, &message);
        self.messages.push(message.clone());
        if affects_goal {
            self.rebuild_goal_projection_from_messages();
        }
        self.emit(ChatEvent::MessageAdded {
            message,
            index,
        });
        self.increment_version();
        self.touch();
        if affects_goal_tasks {
            self.emit_snapshot();
        } else if affects_goal_plan && self.task_goal_messages.is_none() {
            self.emit_goal_status();
        }
    }

    pub fn queue_post_tool_side_effect(&mut self, message: ChatMessage) {
        self.post_tool_side_effects.push_back(message);
        self.touch();
    }

    fn latest_assistant_tool_call_window(
        &self,
        tool_call_id: Option<&str>,
    ) -> Option<(usize, Vec<String>)> {
        let start = self.mutable_message_start()?;
        history_patch::latest_tool_call_window(&self.messages, start, tool_call_id)
    }

    fn pending_tool_call_ids(&self) -> Vec<String> {
        self.mutable_message_start().map_or_else(Vec::new, |start| {
            super::delivery::pending_tool_call_ids(&self.messages, start)
        })
    }

    fn all_tool_call_ids_have_results_after(
        &self,
        assistant_index: usize,
        tool_call_ids: &[String],
    ) -> bool {
        let (result_ids, _) = super::delivery::tool_window_tail(&self.messages, assistant_index);
        tool_call_ids
            .iter()
            .all(|id| result_ids.contains(id.as_str()))
    }

    pub fn has_pending_tool_result_window(&self) -> bool {
        !self.pending_tool_call_ids().is_empty()
    }

    fn tool_result_window_closed_for_tool_call(&self, tool_call_id: &str) -> bool {
        if let Some((assistant_index, tool_call_ids)) =
            self.latest_assistant_tool_call_window(Some(tool_call_id))
        {
            self.all_tool_call_ids_have_results_after(assistant_index, &tool_call_ids)
        } else {
            !self.has_pending_tool_result_window()
        }
    }

    pub fn drain_post_tool_side_effects(&mut self) {
        if self.draft_message.is_some()
            || self.has_pending_tool_result_window()
            || crate::chat::context_rebuild::compression_attempt_active(self)
        {
            return;
        }
        let side_effects = std::mem::take(&mut self.post_tool_side_effects);
        // Settings notices are checked against the turn as the batch starts.
        let owner = side_effects
            .iter()
            .any(super::recovery::is_settings_notice)
            .then(|| super::recovery::current_owner_marker(self));
        let attempt = super::recovery::current_settings_attempt(self);
        for mut message in side_effects {
            if super::recovery::claim_side_effect(owner.as_ref(), attempt, &mut message) {
                self.add_message(message);
            }
        }
    }

    /// A queued settings notice lands at the next safe point of its own turn: at a terminal
    /// state, or at rest, the post-tool side effects drain with that drain's own guards and
    /// order. A terminal state that empties the queue releases the turn-only state it held.
    pub(crate) fn settle_settings_notices(&mut self) {
        if !super::recovery::has_queued_settings_notice(self) {
            return;
        }
        self.drain_post_tool_side_effects();
        if self.post_tool_side_effects.is_empty() && ends_turn(self.runtime.state) {
            self.release_turn_only_state();
        }
    }

    /// True when the whole turn (assistant plus the multi-step tool loop) has
    /// ended. `SessionState::Idle` alone is not enough: `tools.rs` briefly
    /// returns to `Idle` between steps of the same turn.
    pub fn turn_finished(&self) -> bool {
        self.runner_lease.is_none()
            && self.turn_depth == 0
            && matches!(
                self.runtime.state,
                SessionState::Idle
                    | SessionState::Completed
                    | SessionState::Interrupted
                    | SessionState::Error
                    | SessionState::WaitingUserInput
            )
    }

    /// Wait cancellation is separate from turn cancellation: real work in the same
    /// tool window must finish, and its assistant message must remain intact.
    pub fn begin_interruptible_wait(&mut self) {
        self.register_wait(false);
    }

    pub(super) fn register_wait(&mut self, quiet: bool) {
        if self.interruptible_waits == 0 {
            self.wait_interrupt_flag.store(false, Ordering::SeqCst);
            self.wait_interrupt_token = tokio_util::sync::CancellationToken::new();
        }
        self.interruptible_waits += 1;
        self.quiet_waits += usize::from(quiet);
        self.wait_tool_window_active = true;
        self.runtime.waiting_interruptible = true;
        self.emit_goal_status();
        self.interrupt_wait_for_delivery();
    }

    pub fn end_interruptible_wait(&mut self) {
        self.unregister_wait(false);
    }

    pub(super) fn unregister_wait(&mut self, quiet: bool) {
        self.quiet_waits -= usize::from(quiet);
        self.interruptible_waits = self.interruptible_waits.saturating_sub(1);
        self.runtime.waiting_interruptible = self.interruptible_waits > 0;
        self.emit_goal_status();
    }

    pub fn interrupt_wait_for_delivery(&mut self) {
        let mut interrupt = self.wait_tool_window_active && !self.command_queue.is_empty();
        if !interrupt && self.interruptible_waits > 0 {
            // A single normal waiter must retain the default behavior, including
            // when it joins a quiet wait after a notice has already been queued.
            let quiet = self.quiet_waits == self.interruptible_waits;
            for delivery in self
                .pending_deliveries
                .iter()
                .chain(&self.runner_pending_deliveries)
            {
                // Passive feed context waits for a request that was already planned.
                if delivery.source == super::delivery::VOICE_TRANSCRIPT
                    || delivery.source == crate::feeds::delivery::CONTEXT_SOURCE
                    || (delivery.source == "tool.wait" && delivery.after_tool_call_id.is_some())
                {
                    continue;
                }
                // Keep the ordinary post-result boundary and queue ordering even
                // when a notice does not cancel the wait.
                self.wait_delivery_boundary = true;
                if quiet
                    && delivery.informational_progress
                    && delivery.source == crate::agents::push::NOTICE_PROGRESS
                    && delivery.push != PushMode::Preempt
                {
                    continue;
                }
                interrupt = true;
                break;
            }
        }
        if interrupt {
            self.wait_delivery_boundary = true;
            self.wait_interrupt_flag.store(true, Ordering::SeqCst);
            self.wait_interrupt_token.cancel();
        }
    }

    pub(crate) fn yield_to_queued_commands_at_boundary(&mut self) -> bool {
        // Each admitted Send gets its own model request; a later Send never preempts it unsent.
        let current_send_unsent = {
            let settings = self.settings.lock().unwrap();
            settings.awaiting_dispatch.is_some() && !settings.dispatched
        };
        if self.command_queue.is_empty()
            || !(self.wait_delivery_boundary
                || (!current_send_unsent
                    && self.command_queue.iter().any(|request| {
                        !request.priority
                            && matches!(request.command, ChatCommand::UserMessage { .. })
                    }))
                || self.command_queue.iter().any(|request| {
                    request.priority
                        && (self.has_queued_settings_pin(&request.client_request_id)
                            || matches!(
                                request.command,
                                ChatCommand::AnswerQuestions { .. }
                                    | ChatCommand::SubmitQuestionResponse { .. }
                            ))
                }))
            || self.draft_message.is_some()
            || self.has_pending_tool_result_window()
            || self.interruptible_waits > 0
            || self.planner_paused()
            || !matches!(
                self.runtime.state,
                SessionState::Idle | SessionState::Generating | SessionState::ExecutingTools
            )
        {
            return false;
        }
        self.delivery_wake_sources.insert("queue-boundary".into());
        self.set_runtime_state(SessionState::Idle, None);
        self.queue_notify.notify_one();
        true
    }

    /// Whether a delivery with this `push` may land right now.
    ///
    /// * `Preempt` always may — the caller aborts the draft first.
    /// * `Append` needs no draft and a closed assistant + tool-result window,
    ///   so the provider-visible prefix stays append-only.
    /// * `WhenIdle` additionally needs the whole turn to be over.
    pub fn delivery_boundary_open(&self, push: PushMode) -> bool {
        if crate::chat::context_rebuild::compression_attempt_active(self) {
            return false;
        }
        match push {
            PushMode::Preempt => {
                !self.wait_tool_window_active
                    || (self.draft_message.is_none() && !self.has_pending_tool_result_window())
            }
            PushMode::Append => {
                self.draft_message.is_none() && !self.has_pending_tool_result_window()
            }
            PushMode::WhenIdle => {
                self.draft_message.is_none()
                    && !self.has_pending_tool_result_window()
                    && (self.turn_finished() || self.wait_delivery_boundary)
            }
        }
    }

    pub(crate) fn instant_enrichment_epoch(&self) -> u64 {
        self.instant_enrichment_epoch
    }

    pub(crate) fn invalidate_instant_enrichment(&mut self) {
        self.instant_enrichment_epoch = self.instant_enrichment_epoch.wrapping_add(1);
        self.instant_enrichment_results.clear();
        self.knowledge_followups = Default::default();
    }

    /// Takes a late lookup result only before `deadline`, the lookup's own, checked after the
    /// ticket so validation time counts against it.
    pub(crate) fn accept_instant_enrichment(
        &mut self,
        app: &crate::app_state::AppState,
        ticket: &super::instant_enrichment::InstantEnrichmentTicket,
        deadline: tokio::time::Instant,
        result: super::instant_enrichment::InstantEnrichmentResult,
    ) -> bool {
        const CAPACITY: usize = 8;
        if self.instant_enrichment_results.len() >= CAPACITY
            || !ticket.owns_turn(app, self)
            || tokio::time::Instant::now() >= deadline
        {
            return false;
        }
        self.instant_enrichment_results
            .push_back((ticket.clone(), result));
        self.drain_instant_enrichment(app)
    }

    pub(crate) fn drain_instant_enrichment(&mut self, app: &crate::app_state::AppState) -> bool {
        if !self.turn_finished()
            || self.runtime.interruption.is_some()
            || self.planner_paused()
            || !self.delivery_boundary_open(PushMode::Append)
        {
            return false;
        }
        let mut appended = false;
        while let Some((ticket, result)) = self.instant_enrichment_results.pop_front() {
            if !ticket.owns_turn(app, self) {
                continue;
            }
            let id = format!(
                "background-result:{}:{}",
                ticket.operation_id(),
                result.kind()
            );
            if self.messages.iter().any(|message| message.message_id == id) {
                continue;
            }
            let mut message = event(
                EventSubkind::BackgroundResult,
                "chat.enrichment",
                json!({ "operation_id": ticket.operation_id(), "kind": result.kind(),
                    "prompt_id": ticket.prompt_id(), "included_in_request": false }),
                result.ui_summary(),
            );
            message.message_id = id;
            message.extra.insert("_ui_only".into(), json!(true));
            self.add_message_at_boundary(message);
            appended = true;
        }
        appended
    }

    pub fn queue_post_tool_delivery(
        &mut self,
        mut delivery: PendingDelivery,
    ) -> Result<DeliveryOutcome, String> {
        delivery.after_tool_call_id = Some(
            self.latest_assistant_tool_call_window(None)
                .and_then(|(index, ids)| {
                    (!self.all_tool_call_ids_have_results_after(index, &ids))
                        .then(|| ids.last().cloned())
                        .flatten()
                })
                .unwrap_or_default(),
        );
        self.enqueue_delivery(delivery)
    }

    pub(crate) fn delivery_envelope_boundary_open(&self, delivery: &PendingDelivery) -> bool {
        if self.runtime.interruption.is_some()
            || self.planner_paused()
            || self.planner_pause_pending_tools
        {
            return false;
        }
        let kinds: HashSet<_> = delivery
            .messages
            .iter()
            .filter_map(Self::control_kind)
            .collect();
        if !kinds.is_empty()
            && self
                .pending_deliveries
                .iter()
                .take_while(|pending| pending.id != delivery.id)
                .filter(|pending| !delivery.supersedes(pending))
                .flat_map(|pending| pending.messages.iter())
                .chain(self.post_tool_side_effects.iter())
                .any(|message| Self::control_kind(message).is_some_and(|kind| kinds.contains(kind)))
        {
            return false;
        }
        if let Some(tool_call_id) = delivery.after_tool_call_id.as_deref() {
            if (tool_call_id.is_empty()
                && matches!(
                    self.runtime.state,
                    SessionState::Generating | SessionState::ExecutingTools
                ))
                || !self.delivery_boundary_open(PushMode::Append)
                || !self.tool_result_window_closed_for_tool_call(tool_call_id)
            {
                return false;
            }
        }
        self.delivery_boundary_open(delivery.push)
    }

    pub(super) fn knows_delivery_id(&self, id: &str) -> bool {
        self.delivered_delivery_ids.contains(id)
            || self.runner_custody.cancelled_deliveries.contains(id)
            || self.dropped_deliveries.iter().any(|known| known.id == id)
            || self
                .pending_deliveries
                .iter()
                .any(|pending| pending.id == id)
            || self
                .runner_pending_deliveries
                .iter()
                .any(|pending| pending.id == id)
    }

    fn is_goal_delivery(delivery: &PendingDelivery) -> bool {
        matches!(
            delivery.source.as_str(),
            "chat.goal_monitor" | "chat.goal_verifier"
        )
    }

    pub(super) fn goal_wake_origin(&self) -> Option<GoalWakeOrigin> {
        let goal = self.goal.as_ref()?;
        let controls = self.task_goal_messages.as_deref().unwrap_or(&self.messages);
        use sha2::Digest;

        super::goal_retention::landed_goal_base(controls, goal, |base| GoalWakeOrigin {
            incarnation: self.settings_revision().incarnation().to_string(),
            goal_message_id: base.message_id.clone(),
            goal_version: goal.version,
            goal_body_digest: sha2::Sha256::digest(base.content.content_text_only().as_bytes())
                .into(),
        })
    }

    /// Append one delivery's messages, stamping delivery provenance so dedupe
    /// and the UI survive a restart without the pending queue.
    pub(crate) fn append_delivery(&mut self, delivery: &PendingDelivery) -> bool {
        self.live_diagnostics.queue_progress = Some(Instant::now());
        if let Some(patch) = &delivery.thread_patch {
            let old_mode = self.thread.mode.clone();
            let (changed, sanitized) = super::queue::apply_live_setparams_patch(self, patch);
            if changed {
                self.emit(ChatEvent::ThreadUpdated {
                    params: sanitized,
                });
                self.increment_version();
            }
            if old_mode != self.thread.mode {
                self.add_message(event(
                    EventSubkind::ModeSwitch,
                    &delivery.source,
                    json!({"from": old_mode, "to": self.thread.mode}),
                    format!(
                        "Mode changed to {} by {}.",
                        self.thread.mode, delivery.source
                    ),
                ));
            }
        }
        let tail = super::delivery::delivery_tail(delivery);
        if delivery.wake {
            self.scheduled_skill_job = None;
            if delivery.source == "scheduler.cron" {
                let event = tail.iter().find_map(|m| {
                    m.extra.get("event").filter(|event| {
                        m.role == "event"
                            && event["subkind"] == "cron_fire"
                            && event["source"] == "scheduler.cron"
                    })
                });
                if let Some((job, user)) = event
                    .and_then(|event| event["payload"]["task_id"].as_str())
                    .zip(tail.iter().rfind(|m| m.role == "user"))
                {
                    self.scheduled_skill_job = Some((job.to_owned(), user.message_id.clone()));
                }
            }
        }
        for message in tail {
            self.add_message_at_boundary(message);
        }
        self.delivered_delivery_ids.insert(delivery.id.clone());
        if !delivery.wake {
            return false;
        }
        if Self::is_goal_delivery(delivery) {
            let Some(origin) = &delivery.goal_wake_origin else {
                return false;
            };
            if self.goal_wake_origin().as_ref() != Some(origin) {
                return false;
            }
            self.landed_goal_wake = Some(origin.clone());
            self.delivery_wake_sources.insert("goal");
        } else {
            self.delivery_wake_sources.insert("external");
        }
        true
    }

    /// Discard the in-flight draft and close interrupted tool calls for an
    /// urgent delivery, recording at most one cancellation note per preemption.
    fn preempt_for_delivery(&mut self, source: &str) {
        let had_draft = self.draft_message.is_some();
        let was_active = matches!(
            self.runtime.state,
            SessionState::Generating | SessionState::ExecutingTools
        );
        if !had_draft && !was_active {
            return;
        }
        self.abort_flag.store(true, Ordering::SeqCst);
        self.cancel_execution();
        self.user_interrupt_flag.store(true, Ordering::SeqCst);
        if let Some(draft) = self.draft_message.take() {
            self.emit(ChatEvent::StreamFinished {
                message_id: draft.message_id.clone(),
                finish_reason: Some("abort".to_string()),
            });
            self.emit(ChatEvent::MessageRemoved {
                message_id: draft.message_id,
            });
        }
        self.draft_usage = None;
        self.stream_started_at = None;
        self.clear_pending_tool_calls_for_interruption();
        self.add_message(event(
            EventSubkind::CancellationNote,
            "chat.delivery",
            json!({"reason": "preempt", "source": source}),
            format!("Answer interrupted by an urgent message from {source}."),
        ));
        self.set_runtime_state(SessionState::Idle, None);
    }

    /// Accept a delivery. Landing happens immediately when the requested
    /// boundary is already open, otherwise the delivery waits in
    /// `pending_deliveries` until `drain_pending_deliveries` sees its boundary.
    pub fn enqueue_delivery(
        &mut self,
        mut delivery: PendingDelivery,
    ) -> Result<DeliveryOutcome, String> {
        if self.worker_restore_authority == WorkerRestoreAuthority::RetiredHistorical {
            return Err("Retired task worker history is read-only".into());
        }
        if delivery.runner_recipient.is_some() {
            return Err("runner recipient is assigned at admission".into());
        }
        for message in &mut delivery.messages {
            super::tools::redact_tool_message_urls(message);
        }
        if self.closed {
            return Err("chat session is closed".to_string());
        }
        if delivery.deferred_job.is_some()
            && (!delivery.messages.is_empty()
                || delivery.thread_patch.is_some()
                || delivery.push != PushMode::Append
                || delivery.source != "tool_job.completed")
        {
            return Err("deferred tool job envelope must be source-free append-only".into());
        }
        if delivery.messages.is_empty() && delivery.deferred_job.is_none() {
            return Err("delivery must contain at least one message".to_string());
        }
        self.check_local_goal_import(&delivery.messages)?;
        if delivery
            .messages
            .iter()
            .any(|message| Self::control_kind(message).is_some())
        {
            self.try_accepted_control_projection()?;
        }
        if let Some(patch) = &delivery.thread_patch {
            let Some(fields) = patch.as_object() else {
                return Err("delivery thread_patch must be an object".into());
            };
            if fields
                .iter()
                .any(|(key, value)| !matches!(key.as_str(), "mode" | "model") || !value.is_string())
            {
                return Err(
                    "delivery thread_patch supports only string mode and model fields".into(),
                );
            }
        }
        if self.knows_delivery_id(&delivery.id) {
            return Ok(DeliveryOutcome::Duplicate);
        }
        let settings = crate::file_activity::settings();
        let now = delivery_now_ms();
        delivery.ensure_ttl_secs(now, settings.delivery_default_ttl_secs);
        if delivery.is_expired_at(now) {
            self.record_dropped_delivery(delivery.id.clone(), DeliveryStatus::Expired);
            return Ok(DeliveryOutcome::Expired);
        }
        let pending_count = self
            .pending_deliveries
            .iter()
            .filter(|pending| !delivery.supersedes(pending))
            .count();
        // A runner owns this chat's history (its run executes, or an accepted
        // one waits to start): a delivery never lands in it here. It waits in
        // this queue until the runner's next boundary imports it into the
        // runner's durable queue and appends it to the history it owns.
        let runner_owned = self.runner_lease.is_some();
        let preempt_now = !runner_owned
            && delivery.deferred_job.is_none()
            && delivery.push == PushMode::Preempt
            && self.delivery_envelope_boundary_open(&delivery);
        if self.delivery_queue_at_capacity(pending_count) && !preempt_now {
            return Err("chat delivery queue is full".to_string());
        }
        self.supersede_pending(&delivery);
        if delivery.wake && Self::is_goal_delivery(&delivery) {
            delivery.goal_wake_origin = self.goal_wake_origin();
        }

        if preempt_now {
            if !self.wait_tool_window_active {
                self.preempt_for_delivery(&delivery.source);
            }
            self.append_delivery(&delivery);
            self.emit_queue_update();
            self.mark_persisted_runtime_changed();
            return Ok(DeliveryOutcome::Delivered);
        }

        if !runner_owned
            && delivery.deferred_job.is_none()
            && self.delivery_envelope_boundary_open(&delivery)
            && !(self.wait_delivery_boundary && !self.pending_deliveries.is_empty())
        {
            self.append_delivery(&delivery);
            self.emit_queue_update();
            self.mark_persisted_runtime_changed();
            return Ok(DeliveryOutcome::Delivered);
        }

        self.begin_queue_diagnostics_episode();
        if delivery.source == "review.comment.user" && delivery.push == PushMode::Append {
            let index = self
                .pending_deliveries
                .iter()
                .position(|pending| {
                    pending.push == PushMode::Append && pending.source != "review.comment.user"
                })
                .unwrap_or(self.pending_deliveries.len());
            self.pending_deliveries.insert(index, delivery);
        } else {
            self.pending_deliveries.push_back(delivery);
        }
        self.interrupt_wait_for_delivery();
        self.emit_queue_update();
        self.mark_persisted_runtime_changed();
        Ok(DeliveryOutcome::Queued)
    }

    /// Land every pending delivery whose boundary is now open, in queue
    /// order. A blocked `when_idle` delivery never blocks a later `append` one,
    /// and nothing lands inside an open tool-result window.
    ///
    /// Returns `(delivered_ids, wake_requested)`.
    pub fn drain_pending_deliveries(&mut self) -> (Vec<String>, bool) {
        if self.pending_deliveries.is_empty() {
            return (Vec::new(), false);
        }
        // A delivery cancelled for good never lands, however it got queued.
        if !self.runner_custody.cancelled_deliveries.is_empty() {
            let cancelled = &self.runner_custody.cancelled_deliveries;
            self.pending_deliveries
                .retain(|pending| !cancelled.contains(&pending.id));
        }
        let mut delivered_ids = Vec::new();
        let mut wake = false;
        let expired = self.expire_pending_deliveries();
        // A runner-owned chat's queue is imported by its runner, never landed here.
        let runner_owned = self.runner_lease.is_some();
        loop {
            let Some(index) = self.pending_deliveries.iter().position(|pending| {
                !runner_owned
                    && pending.deferred_job.is_none()
                    && self.delivery_envelope_boundary_open(pending)
            }) else {
                break;
            };
            let Some(delivery) = self.pending_deliveries.remove(index) else {
                break;
            };
            self.delivery_capacity.notify_waiters();
            if self.delivered_delivery_ids.contains(&delivery.id) {
                continue;
            }
            if delivery.push == PushMode::Preempt && !self.wait_tool_window_active {
                self.preempt_for_delivery(&delivery.source);
            }
            wake |= self.append_delivery(&delivery);
            delivered_ids.push(delivery.id);
        }
        if !delivered_ids.is_empty() || expired {
            self.live_diagnostics.queue_progress = Some(Instant::now());
            self.emit_queue_update();
            self.mark_persisted_runtime_changed();
        }
        // Runner mirrors are consumed by the runner after importing tool results.
        if self.runner_pending_deliveries.is_empty()
            && !self.has_pending_tool_result_window()
            && self.interruptible_waits == 0
            && self.command_queue.is_empty()
        {
            self.wait_delivery_boundary = false;
        }
        (delivered_ids, wake)
    }

    /// Drop pending deliveries whose deadline passed. Returns whether anything
    /// was dropped. A late boundary never lands stale instructions.
    fn expire_pending_deliveries(&mut self) -> bool {
        let now = delivery_now_ms();
        let expired: Vec<String> = self
            .pending_deliveries
            .iter()
            .filter(|pending| pending.is_expired_at(now))
            .map(|pending| pending.id.clone())
            .collect();
        if expired.is_empty() {
            return false;
        }
        self.pending_deliveries
            .retain(|pending| !expired.contains(&pending.id));
        self.delivery_capacity.notify_waiters();
        for id in expired {
            self.record_dropped_delivery(id, DeliveryStatus::Expired);
        }
        true
    }

    /// A newer delivery with the same supersede key replaces older pending
    /// ones; the older ids are reported superseded rather than landing late.
    fn supersede_pending(&mut self, incoming: &PendingDelivery) {
        if incoming.supersede_key.is_none() {
            return;
        }
        let superseded: Vec<String> = self
            .pending_deliveries
            .iter()
            .filter(|pending| incoming.supersedes(pending))
            .map(|pending| pending.id.clone())
            .collect();
        if superseded.is_empty() {
            return;
        }
        self.pending_deliveries
            .retain(|pending| !superseded.contains(&pending.id));
        self.delivery_capacity.notify_waiters();
        for id in superseded {
            self.record_dropped_delivery(id, DeliveryStatus::Superseded);
        }
    }

    pub(crate) fn drop_sealed_delivery(&mut self, id: String) -> DeliveryOutcome {
        if self.knows_delivery_id(&id) {
            return DeliveryOutcome::Duplicate;
        }
        self.record_dropped_delivery(id, DeliveryStatus::Sealed);
        self.emit_queue_update();
        self.mark_persisted_runtime_changed();
        DeliveryOutcome::Sealed
    }

    pub fn record_dropped_delivery(&mut self, id: String, status: DeliveryStatus) {
        self.dropped_deliveries.retain(|known| known.id != id);
        self.dropped_deliveries.push_back(DeliveryStatusRecord {
            id,
            status,
        });
        let retention = crate::file_activity::settings().delivery_status_retention;
        while self.dropped_deliveries.len() > retention {
            self.dropped_deliveries.pop_front();
        }
    }

    /// Records that delivery `id` was cancelled for good in this chat's agent:
    /// the chat reports it ended, and never admits or lands it again.
    pub(crate) fn record_cancelled_delivery(&mut self, id: &str) {
        self.runner_custody
            .cancelled_deliveries
            .insert(id.to_string());
        if let Some(index) = self
            .pending_deliveries
            .iter()
            .position(|pending| pending.id == id)
        {
            self.pending_deliveries.remove(index);
            self.delivery_capacity.notify_waiters();
        }
        self.record_dropped_delivery(id.to_string(), DeliveryStatus::Failed);
        self.emit_queue_update();
        self.mark_persisted_runtime_changed();
    }

    /// Why still-pending delivery `delivery_id` cannot be cancelled now, if it
    /// cannot: it is a plan or goal control with dependent updates queued behind it.
    pub(crate) fn delivery_cancel_refusal(&self, delivery_id: &str) -> Option<String> {
        let index = self
            .pending_deliveries
            .iter()
            .position(|pending| pending.id == delivery_id)?;
        let kinds: HashSet<_> = self.pending_deliveries[index]
            .messages
            .iter()
            .filter_map(Self::control_kind)
            .collect();
        self.pending_deliveries
            .iter()
            .skip(index + 1)
            .flat_map(|pending| pending.messages.iter())
            .any(|message| Self::control_kind(message).is_some_and(|kind| kinds.contains(kind)))
            .then(|| {
                "pending plan/goal control has dependent updates; cancel later updates first"
                    .to_string()
            })
    }

    /// Removes the chat's copy of delivery `id` once it was moved into its
    /// agent's durable queue, where it lives on. Unlike a cancellation, nothing
    /// refuses the move. Returns whether the chat still had it.
    pub(crate) fn take_transferred_delivery(&mut self, id: &str) -> bool {
        let Some(index) = self
            .pending_deliveries
            .iter()
            .position(|pending| pending.id == id)
        else {
            return false;
        };
        self.pending_deliveries.remove(index);
        self.delivery_capacity.notify_waiters();
        self.record_dropped_delivery(id.to_string(), DeliveryStatus::Failed);
        self.emit_queue_update();
        self.mark_persisted_runtime_changed();
        true
    }

    /// Removes the still-pending deliveries `withdraw` picks without landing them: their producer
    /// cancelled them before any boundary read them (feed wakes on a stop). They stay known as
    /// failed, so the same id is never admitted again. Returns them in queue order.
    pub(crate) fn withdraw_pending_deliveries(
        &mut self,
        mut withdraw: impl FnMut(&PendingDelivery) -> bool,
    ) -> Vec<PendingDelivery> {
        let (withdrawn, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_deliveries)
            .into_iter()
            .partition(|delivery| withdraw(delivery));
        self.pending_deliveries = kept.into();
        if withdrawn.is_empty() {
            return withdrawn;
        }
        self.delivery_capacity.notify_waiters();
        for delivery in &withdrawn {
            self.record_dropped_delivery(delivery.id.clone(), DeliveryStatus::Failed);
        }
        self.emit_queue_update();
        self.mark_persisted_runtime_changed();
        withdrawn
    }

    /// Replaces the messages of delivery `id` while it is still pending: a newer revision of
    /// content nothing has read yet. False once it landed, left the queue, or without messages.
    pub(crate) fn refresh_pending_delivery(
        &mut self,
        id: &str,
        messages: Vec<ChatMessage>,
    ) -> bool {
        if messages.is_empty() {
            return false;
        }
        let Some(delivery) = self
            .pending_deliveries
            .iter_mut()
            .find(|delivery| delivery.id == id)
        else {
            return false;
        };
        delivery.messages = messages;
        for message in &mut delivery.messages {
            super::tools::redact_tool_message_urls(message);
        }
        self.emit_queue_update();
        self.mark_persisted_runtime_changed();
        true
    }

    /// Truthful lifecycle of a delivery id from this session's point of view.
    pub fn delivery_status(&self, delivery_id: &str) -> DeliveryStatus {
        if self.delivered_delivery_ids.contains(delivery_id) {
            return DeliveryStatus::Delivered;
        }
        if self
            .pending_deliveries
            .iter()
            .any(|pending| pending.id == delivery_id)
        {
            return DeliveryStatus::Pending;
        }
        self.dropped_deliveries
            .iter()
            .rev()
            .find(|known| known.id == delivery_id)
            .map(|known| known.status)
            .unwrap_or(DeliveryStatus::Unknown)
    }

    /// Reprioritize or cancel a still-pending delivery. Works while a
    /// generation is running, since the pending queue is independent of the
    /// command loop. Without a change, recheck at the current boundary without
    /// discarding the last definitive refusal.
    /// Returns whether the boundary is open, not whether clearance passed.
    pub fn update_pending_delivery(
        &mut self,
        delivery_id: &str,
        push: Option<PushMode>,
        cancel: bool,
    ) -> Result<bool, String> {
        let Some(index) = self
            .pending_deliveries
            .iter()
            .position(|pending| pending.id == delivery_id)
        else {
            if self.delivered_delivery_ids.contains(delivery_id) {
                return Err(format!("delivery '{delivery_id}' already delivered"));
            }
            return Err(format!("unknown pending delivery '{delivery_id}'"));
        };

        if cancel {
            let delivery_id = self.pending_deliveries[index].id.clone();
            if let Some(refusal) = self.delivery_cancel_refusal(&delivery_id) {
                return Err(refusal);
            }
            self.pending_deliveries.remove(index);
            self.delivery_capacity.notify_waiters();
            self.record_dropped_delivery(delivery_id, DeliveryStatus::Failed);
            self.emit_queue_update();
            self.mark_persisted_runtime_changed();
            return Ok(false);
        }

        let Some(push) = push else {
            return Ok(self.delivery_envelope_boundary_open(&self.pending_deliveries[index]));
        };
        if let Some(pending) = self.pending_deliveries.get_mut(index) {
            pending.push = push;
        }
        self.interrupt_wait_for_delivery();
        self.emit_queue_update();
        self.mark_persisted_runtime_changed();
        Ok(self.delivery_envelope_boundary_open(&self.pending_deliveries[index]))
    }

    /// Replace the runner-owned delivery mirror shown in queue snapshots. The
    /// background-agent registry stays authoritative; these are never drained
    /// by this session.
    pub fn set_runner_pending_deliveries(&mut self, deliveries: Vec<PendingDelivery>) {
        if self.runner_pending_deliveries == deliveries {
            return;
        }
        if !deliveries.is_empty() {
            self.begin_queue_diagnostics_episode();
        }
        if deliveries.len() < self.runner_pending_deliveries.len() {
            self.delivery_capacity.notify_waiters();
        }
        self.runner_pending_deliveries = deliveries;
        self.interrupt_wait_for_delivery();
        self.emit_queue_update();
    }

    /// Deliveries to persist: still-pending ones only (delivered batches live
    /// in the message history with their `extra.delivery` stamp).
    pub fn pending_deliveries_for_snapshot(&self) -> Vec<PendingDelivery> {
        let mut seen = HashSet::new();
        self.pending_deliveries
            .iter()
            .chain(self.runner_pending_deliveries.iter())
            .filter(|delivery| delivery.runner_recipient.is_none())
            .filter(|delivery| seen.insert(delivery.id.clone()))
            .cloned()
            .collect()
    }

    /// Restore pending deliveries from a trajectory, skipping any whose
    /// messages are already in history, preserving enqueue timestamps.
    pub fn restore_pending_deliveries(&mut self, deliveries: Vec<PendingDelivery>) {
        let keyed: Vec<String> = self
            .messages
            .iter()
            .filter_map(keyed_start_of)
            .map(str::to_string)
            .collect();
        for request_id in keyed {
            self.remember_accepted_request(&request_id);
        }
        self.delivered_delivery_ids.extend(
            self.messages
                .iter()
                .filter_map(delivery_id_of_message)
                .map(str::to_string),
        );
        let settings = crate::file_activity::settings();
        let now = delivery_now_ms();
        let mut seen: HashSet<String> = self
            .pending_deliveries
            .iter()
            .chain(self.runner_pending_deliveries.iter())
            .map(|delivery| delivery.id.clone())
            .collect();
        for mut delivery in deliveries {
            if delivery.runner_recipient.is_some()
                || (delivery.messages.is_empty() && delivery.deferred_job.is_none())
                || self.delivered_delivery_ids.contains(&delivery.id)
                || !seen.insert(delivery.id.clone())
            {
                continue;
            }
            delivery.ensure_restored_ttl_secs(now, settings.delivery_default_ttl_secs);
            if delivery.is_expired_at(now) {
                self.record_dropped_delivery(delivery.id, DeliveryStatus::Expired);
                continue;
            }
            self.supersede_pending(&delivery);
            if self.command_queue.is_empty()
                && self.pending_deliveries.is_empty()
                && self.runner_pending_deliveries.is_empty()
            {
                self.live_diagnostics.queue_progress = None;
            }
            self.pending_deliveries.push_back(delivery);
        }
    }

    pub fn merge_dropped_deliveries(&mut self, deliveries: Vec<DeliveryStatusRecord>) {
        for delivery in deliveries {
            self.record_dropped_delivery(delivery.id, delivery.status);
        }
    }

    pub fn dropped_deliveries_for_snapshot(&self) -> Vec<DeliveryStatusRecord> {
        self.dropped_deliveries.iter().cloned().collect()
    }

    pub fn record_ide_tool_result(
        &mut self,
        tool_call_id: String,
        content: String,
        tool_failed: bool,
    ) -> bool {
        if self.runtime.state != SessionState::WaitingIde || self.draft_message.is_some() {
            return false;
        }
        let pending = self.pending_tool_call_ids();
        if !pending.contains(&tool_call_id) {
            return false;
        }
        let ok = !tool_failed;
        self.add_message(ChatMessage {
            message_id: Uuid::new_v4().to_string(),
            role: "tool".to_string(),
            content: ChatContent::SimpleText(content.clone()),
            tool_call_id: tool_call_id.clone(),
            tool_failed: Some(tool_failed),
            ..Default::default()
        });
        self.queue_post_tool_side_effect(crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::IdeCallback,
            "ide.bridge",
            json!({"tool_call_id": tool_call_id.clone(), "ok": ok, "summary": content.clone()}),
            content,
        ));
        let completed = pending.len() == 1;
        if completed {
            self.drain_post_tool_side_effects();
        }
        completed
    }

    pub fn accepted_control_messages(&self) -> impl Iterator<Item = ChatMessage> {
        self.accepted_control_projection().messages.into_iter()
    }

    pub fn try_accepted_control_projection(&self) -> Result<ChatSession, String> {
        let mut projection = ChatSession::new(self.chat_id.clone());
        projection.thread = self.thread.clone();
        projection.goal = self.goal.clone();
        projection.goal_ledger = self.goal_ledger.clone();
        projection.messages = refact_core::active_context::active_context(&self.messages)
            .map_err(|error| error.to_string())?
            .messages;
        if let Some(controls) = &self.task_goal_messages {
            projection.messages.retain(|m| {
                !matches!(m.role.as_str(), "goal" | "plan")
                    && !matches!(
                        m.extra.get("event").unwrap_or(&serde_json::Value::Null)["subkind"]
                            .as_str(),
                        Some("goal_delta" | "plan_delta" | "goal_pursuit")
                    )
            });
            projection.messages.extend(controls.iter().cloned());
        }
        projection
            .messages
            .extend(self.post_tool_side_effects.iter().cloned());
        projection.messages.extend(
            self.pending_deliveries
                .iter()
                .flat_map(|delivery| delivery.messages.iter().cloned()),
        );
        let mut seen = HashSet::new();
        projection.messages.retain(|message| {
            Self::control_kind(message).is_some()
                && (message.message_id.is_empty() || seen.insert(message.message_id.clone()))
        });
        projection.messages = crate::chat::goal_role::import_legacy_plan(&projection.messages);
        Ok(projection)
    }

    pub fn try_active_history_with_accepted_controls(&self) -> Result<Vec<ChatMessage>, String> {
        let projection = self.try_accepted_control_projection()?;
        let mut messages = refact_core::active_context::active_context(&self.messages)
            .map_err(|error| error.to_string())?
            .messages;
        messages.retain(|message| Self::control_kind(message).is_none());
        messages.extend(projection.messages);
        Ok(messages)
    }

    /// Legacy callers cannot return an error; retain the invalid boundary so
    /// fallible control readers still reject it rather than treating it as empty.
    pub fn accepted_control_projection(&self) -> ChatSession {
        let mut projection = ChatSession::new(self.chat_id.clone());
        projection.thread = self.thread.clone();
        match self.try_accepted_control_projection() {
            Ok(projected) => return projected,
            Err(error) => {
                let mut boundary = ChatMessage::new("compression_report".into(), error.clone());
                boundary.extra.insert(
                    "compression_report".into(),
                    json!({"kind": "invalid_context"}),
                );
                projection.messages = vec![boundary];
                projection.runtime.state = SessionState::Error;
                projection.runtime.error = Some(error);
            }
        }
        projection
    }

    fn control_kind(message: &ChatMessage) -> Option<&'static str> {
        match message.role.as_str() {
            "plan" => Some("plan"),
            "goal" => Some("goal"),
            "event" => match message
                .extra
                .get("event")
                .and_then(|event| event.get("subkind"))
                .and_then(serde_json::Value::as_str)
            {
                Some("plan_delta") => Some("plan"),
                Some("goal_delta" | "goal_status" | "goal_verdict" | "goal_pursuit") => {
                    Some("goal")
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub(super) fn has_local_goal_controls(messages: &[ChatMessage]) -> bool {
        let has_control =
            |messages: &[ChatMessage]| messages.iter().any(|msg| Self::control_kind(msg).is_some());
        has_control(messages)
            || messages
                .iter()
                .filter(|message| refact_core::active_context::is_boundary_candidate(message))
                .any(|message| {
                    refact_core::active_context::parse_reconstruction_report(message)
                        .map_or(true, |report| has_control(&report.payload.messages))
                })
    }

    /// Whether this chat controls adopted durable goal work.
    pub fn controls_adopted_work(&self) -> bool {
        self.project_goal_custody.is_some()
    }

    pub(super) fn check_local_goal_import(&self, messages: &[ChatMessage]) -> Result<(), String> {
        if self.project_goal_custody.is_some() && Self::has_local_goal_controls(messages) {
            return Err(
                "this chat already controls a durable goal; cannot import competing goal controls"
                    .into(),
            );
        }
        Ok(())
    }

    pub fn install_plan(
        &mut self,
        mode: &str,
        body: &str,
    ) -> crate::chat::plan_role::PlanInstallReport {
        crate::chat::plan_role::install_plan(self, mode, body)
    }

    pub fn install_goal(
        &mut self,
        mode: &str,
        body: &str,
        active: bool,
        budget: GoalBudget,
    ) -> crate::chat::goal_role::GoalInstallReport {
        self.install_goal_with_criteria(mode, body, active, budget, Vec::new())
    }

    pub fn install_goal_with_criteria(
        &mut self,
        mode: &str,
        body: &str,
        active: bool,
        budget: GoalBudget,
        criteria: Vec<GoalCriterion>,
    ) -> crate::chat::goal_role::GoalInstallReport {
        if self
            .post_tool_side_effects
            .iter()
            .chain(
                self.pending_deliveries
                    .iter()
                    .flat_map(|delivery| delivery.messages.iter()),
            )
            .any(|message| message.role == GOAL_ROLE)
        {
            return crate::chat::goal_role::install_goal(self, mode, body, active, budget);
        }
        let installed_index = self.messages.len();
        let report = crate::chat::goal_role::install_goal(self, mode, body, active, budget);
        if self.messages.len() == installed_index {
            return report;
        }
        if !criteria.is_empty() {
            if let Some(message) = self
                .messages
                .iter_mut()
                .skip(installed_index)
                .rev()
                .find(|message| message.role == GOAL_ROLE)
            {
                if let Some(meta) = message
                    .extra
                    .get_mut("goal")
                    .and_then(|value| value.as_object_mut())
                {
                    meta.insert("criteria".to_string(), json!(criteria));
                }
            }
        }
        self.rebuild_goal_projection_from_messages();
        if !criteria.is_empty() {
            if let Some(goal) = self.goal.as_mut() {
                goal.criteria = criteria.clone();
            }
            self.goal_ledger_append(GoalLedgerOp::CriteriaSet {
                criteria,
            });
        }
        self.goal_stopped_by_abort = false;
        self.emit_goal_status();
        report
    }

    /// Insert into the active view: inside the reconstructed payload when a boundary
    /// hides the raw head, otherwise into the raw history at the same index.
    pub(super) fn insert_initial_context(
        &mut self,
        active_index: usize,
        message: ChatMessage,
    ) -> Result<refact_core::active_context::MessageOrigin, String> {
        if super::generation::provider_history_started(self) {
            return Err("Cannot insert initial context after provider history has started".into());
        }
        self.insert_active(active_index, message)
    }

    /// A repaired head starts a new provider history, just like a context rebuild.
    pub(super) fn reset_provider_history_for_repair(&mut self) {
        self.thread.claude_code_identity = None;
        self.reset_sent_provider_history();
        self.provider_usage_stale = true;
    }

    /// Apply an authorized repair to the active head without replacing the archived conversation.
    pub(super) fn install_governing_system(
        &mut self,
        context: impl IntoIterator<Item = ChatMessage>,
    ) -> Result<(), String> {
        self.repair_governing_system_message()?;
        for (index, message) in context.into_iter().enumerate() {
            self.insert_active(index + 1, message)?;
        }
        Ok(())
    }

    fn repair_governing_system_message(&mut self) -> Result<(), String> {
        use refact_core::active_context::MessageOrigin;
        let active = refact_core::active_context::active_context(&self.messages)
            .map_err(|error| error.to_string())?;
        let Some(head) = active
            .messages
            .first()
            .filter(|message| message.role == "system")
        else {
            return self
                .insert_active(0, super::prompts::base_system_message())
                .map(|_| ());
        };
        let mut message = head.clone();
        message.content = ChatContent::SimpleText(super::prompts::BASE_SYSTEM_PROMPT.into());
        let (messages, origin) =
            refact_core::active_context::replace_active_message(&self.messages, 0, message)
                .map_err(|error| error.to_string())?;
        self.persistence_history = super::persistence::history::History::from_slice(&messages);
        self.authors = super::author::authors(&messages);
        self.messages = messages;
        let index = match origin {
            MessageOrigin::Stored {
                message_index,
            } => message_index,
            MessageOrigin::ReportPayload {
                report_index, ..
            } => report_index,
        };
        let updated = self.messages[index].clone();
        self.emit_history_change(
            ChatEvent::MessageUpdated {
                message_id: updated.message_id.clone(),
                message: updated,
            },
            Some(index),
        );
        self.increment_version();
        self.touch();
        Ok(())
    }

    /// Inserts context for a new turn directly before its prompt, the last active message.
    pub(super) fn insert_turn_context(&mut self, message: ChatMessage) -> Result<(), String> {
        let active = refact_core::active_context::active_context(&self.messages)
            .map_err(|error| error.to_string())?;
        let index = active
            .messages
            .len()
            .checked_sub(1)
            .filter(|&index| active.messages[index].role == "user")
            .ok_or("the latest message is not a new prompt")?;
        self.insert_active(index, message).map(|_| ())
    }

    fn insert_active(
        &mut self,
        active_index: usize,
        message: ChatMessage,
    ) -> Result<refact_core::active_context::MessageOrigin, String> {
        use refact_core::active_context::MessageOrigin;
        let affects_goal = message_affects_goal_projection(&message);
        let (messages, origin) = refact_core::active_context::insert_active_message(
            &self.messages,
            active_index,
            message,
        )
        .map_err(|error| error.to_string())?;
        self.persistence_history = super::persistence::history::History::from_slice(&messages);
        self.authors = super::author::authors(&messages);
        self.messages = messages;
        if affects_goal {
            self.rebuild_goal_projection_from_messages();
        }
        match origin {
            MessageOrigin::Stored {
                message_index,
            } => {
                let event = ChatEvent::MessageAdded {
                    message: self.messages[message_index].clone(),
                    index: message_index,
                };
                if message_index + 1 < self.messages.len() {
                    self.emit_history_change(event, None);
                } else {
                    self.emit(event);
                }
            }
            MessageOrigin::ReportPayload {
                report_index, ..
            } => {
                let report = self.messages[report_index].clone();
                self.emit_history_change(
                    ChatEvent::MessageUpdated {
                        message_id: report.message_id.clone(),
                        message: report,
                    },
                    Some(report_index),
                );
            }
        }
        self.increment_version();
        self.touch();
        Ok(origin)
    }

    fn mutable_message_start(&self) -> Option<usize> {
        refact_core::active_context::active_context_mutable_start(&self.messages).ok()
    }

    pub fn update_message(&mut self, message_id: &str, message: ChatMessage) -> Option<usize> {
        self.update_message_with(message_id, false, |_| message)
    }

    pub(super) fn update_message_with(
        &mut self,
        message_id: &str,
        regenerate: bool,
        edit: impl FnOnce(&ChatMessage) -> ChatMessage,
    ) -> Option<usize> {
        let start = self.mutable_message_start()?;
        let (first, last) = refact_core::active_context::mutable_message_indices(
            &self.messages,
            start,
            message_id,
        )?;
        let message = edit(&self.messages[last]);
        if message.message_id != message_id
            || message.role != self.messages[last].role
            || message.role == "compression_report"
            || message.extra.contains_key("compression_report")
            || refact_core::active_context::is_legacy_summary(&message)
        {
            return None;
        }
        let idx = if regenerate { first } else { last };
        if regenerate && first != last {
            if let Some(id) = delivery_id_of_message(&self.messages[first])
                .filter(|id| Some(*id) != delivery_id_of_message(&message))
            {
                self.record_dropped_delivery(id.to_owned(), DeliveryStatus::Delivered);
            }
        }
        if super::generation::is_prompt_turn_message(&self.messages[idx])
            || super::generation::is_prompt_turn_message(&message)
        {
            self.invalidate_instant_enrichment();
        }
        let affects_goal = message_affects_goal_projection(&self.messages[idx])
            || message_affects_goal_projection(&message);
        self.persistence_history.replace(idx, &message);
        self.messages[idx] = message.clone();
        if affects_goal {
            self.rebuild_goal_projection_from_messages();
        }
        self.thread.previous_response_id = None;
        self.thread.sent_provider_history = None;
        self.thread.codex_developer_instructions = true;
        self.reset_cache_guard_snapshot();
        self.provider_usage_stale = true;
        self.emit_history_change(
            ChatEvent::MessageUpdated {
                message_id: message_id.to_string(),
                message,
            },
            Some(idx),
        );
        self.goal_reset_no_progress();
        self.increment_version();
        self.touch();
        Some(idx)
    }

    pub fn remove_message(&mut self, message_id: &str) -> Option<usize> {
        let start = self.mutable_message_start()?;
        if let Some((idx, last)) =
            refact_core::active_context::mutable_message_indices(&self.messages, start, message_id)
        {
            if idx != last {
                return None;
            }
            if super::generation::is_prompt_turn_message(&self.messages[idx]) {
                self.invalidate_instant_enrichment();
            }
            let msg = &self.messages[idx];
            let affects_goal = message_affects_goal_projection(msg);
            let role = msg.role.clone();
            let tool_call_ids: Vec<String> = msg
                .tool_calls
                .as_ref()
                .map(|tcs| tcs.iter().map(|tc| tc.id.clone()).collect())
                .unwrap_or_default();

            self.persistence_history.remove(idx);
            self.messages.remove(idx);
            if role == "user" {
                self.authors = super::author::authors(&self.messages);
            }
            if affects_goal {
                self.rebuild_goal_projection_from_messages();
            }
            self.thread.previous_response_id = None;
            self.thread.sent_provider_history = None;
            self.thread.codex_developer_instructions = true;
            self.reset_cache_guard_snapshot();
            self.provider_usage_stale = true;
            self.emit_history_change(
                ChatEvent::MessageRemoved {
                    message_id: message_id.to_string(),
                },
                Some(idx),
            );

            if role == "assistant" && !tool_call_ids.is_empty() {
                let tool_indices: Vec<usize> = self
                    .messages
                    .iter()
                    .enumerate()
                    .skip(start)
                    .filter(|(_, m)| m.role == "tool" && tool_call_ids.contains(&m.tool_call_id))
                    .map(|(index, _)| index)
                    .collect();

                for tool_idx in tool_indices.into_iter().rev() {
                    self.persistence_history.remove(tool_idx);
                    let message = self.messages.remove(tool_idx);
                    self.emit_history_change(
                        ChatEvent::MessageRemoved {
                            message_id: message.message_id,
                        },
                        Some(tool_idx),
                    );
                }
            }

            self.increment_version();
            self.touch();
            self.note_prompt_history_changed();
            return Some(idx);
        }
        None
    }

    pub fn truncate_messages(&mut self, from_index: usize) {
        if from_index < self.messages.len() {
            self.invalidate_instant_enrichment();
            self.persistence_history.truncate(from_index);
            self.messages.truncate(from_index);
            self.authors = super::author::authors(&self.messages);
            self.rebuild_goal_projection_from_messages();
            self.thread.previous_response_id = None;
            self.thread.sent_provider_history = None;
            self.thread.codex_developer_instructions = true;
            self.reset_cache_guard_snapshot();
            self.provider_usage_stale = true;
            self.emit_history_change(
                ChatEvent::MessagesTruncated {
                    from_index,
                },
                None,
            );
            self.increment_version();
            self.touch();
            self.note_prompt_history_changed();
        }
    }

    pub(crate) fn update_card_planner_pause(
        &mut self,
        task_id: &str,
        card_id: &str,
        pause: Option<(String, Option<String>)>,
    ) -> bool {
        if !self.thread.task_meta.as_ref().is_some_and(|meta| {
            meta.task_id == task_id
                && meta.card_id.as_deref() == Some(card_id)
                && meta.role == "agents"
        }) {
            return false;
        }
        if let Some((since, by)) = pause {
            self.set_planner_pause(since, by);
        } else {
            self.clear_planner_pause();
        }
        true
    }

    pub(crate) fn set_planner_pause(&mut self, since: String, by: Option<String>) {
        self.planner_pause_revision += 1;
        self.planner_pause = Some(PlannerPause {
            since,
            by,
        });
        self.queue_notify.notify_one();
    }

    pub(crate) fn clear_planner_pause(&mut self) -> bool {
        self.planner_pause_revision += 1;
        let cleared = self.planner_pause.take().is_some();
        if cleared {
            self.queue_notify.notify_one();
        }
        cleared
    }

    pub fn planner_paused(&self) -> bool {
        self.planner_pause.is_some()
    }

    pub(crate) fn planner_pause_at_boundary(&mut self) -> bool {
        if !self.planner_paused() {
            return false;
        }
        self.planner_pause_pending_tools |= self.has_pending_tool_result_window();
        if self.runtime.pause_reasons.is_empty() {
            self.set_runtime_state(SessionState::Idle, None);
        }
        true
    }

    pub fn set_runtime_state(&mut self, state: SessionState, error: Option<String>) {
        if matches!(
            state,
            SessionState::Completed
                | SessionState::Interrupted
                | SessionState::Error
                | SessionState::WaitingUserInput
        ) {
            self.live_diagnostics.clear_accepted();
        }
        let old_state = self.runtime.state;
        if old_state != state {
            self.state_changed.notify_waiters();
        }
        let old_error = self.runtime.error.clone();
        let should_clear_terminal_stream =
            is_terminal_runtime_state(state) && self.stream_started_at.is_some();
        let should_clear_terminal_compression = is_terminal_runtime_state(state)
            && (self.is_compressing
                || self.runtime.is_compressing
                || self.active_compression_attempt.is_some()
                || is_active_compression_phase(self.compression_phase)
                || is_active_compression_phase(self.runtime.compression_phase));
        let terminal = ends_turn(state);
        if old_state == state
            && old_error == error
            && !should_clear_terminal_stream
            && !should_clear_terminal_compression
        {
            // A settings notice queued since the transition must not wait for another one.
            if terminal {
                self.settle_settings_notices();
            }
            return;
        }

        let was_paused = old_state == SessionState::Paused;
        let had_pause_reasons = !self.runtime.pause_reasons.is_empty();

        if state == SessionState::ExecutingTools {
            self.mark_tool_started();
        } else if old_state == SessionState::ExecutingTools {
            self.last_tool_started_at = None;
            self.last_tool_progress_at = None;
        }
        if state == SessionState::Generating && old_state != SessionState::Generating {
            self.last_stream_delta_at = None;
        }
        if should_clear_terminal_stream {
            self.stream_started_at = None;
        }

        self.runtime.state = state;
        self.note_prompt_running();
        self.runtime.paused = state == SessionState::Paused;
        self.runtime.error = error.clone();
        self.runtime.queued_items = self.build_queued_items();
        self.runtime.queue_size = self.runtime.queued_items.len();
        if terminal && self.post_tool_side_effects.is_empty() {
            self.release_turn_only_state();
        }
        if should_clear_terminal_compression {
            if let Some(token) = self.compression_abort_token.take() {
                token.cancel();
            }
            if let Some(abort_flag) = self.compression_abort_flag.take() {
                abort_flag.store(true, Ordering::SeqCst);
            }
            self.is_compressing = false;
            self.runtime.is_compressing = false;
            self.active_compression_attempt = None;
            if is_active_compression_phase(self.compression_phase) {
                self.compression_phase = None;
                self.compression_reason = None;
            }
        }
        self.runtime.is_compressing = self.is_compressing;
        self.runtime.compression_phase = self.compression_phase;
        self.runtime.compression_reason = self.compression_reason;
        if terminal {
            self.settle_settings_notices();
        }
        self.refresh_goal_runtime_mirror();
        self.touch();

        if state != SessionState::Paused && (was_paused || had_pause_reasons) {
            self.complete_confirmation_wait();
            self.runtime.pause_reasons.clear();
            self.runtime.pause_id = None;
            self.runtime.auto_approved_tool_ids.clear();
            self.runtime.accepted_tool_ids.clear();
            self.runtime.paused_message_index = None;
            self.paused_tool_binding = None;
            self.emit(ChatEvent::PauseCleared {});
        }

        if old_state == SessionState::WaitingUserInput && state != SessionState::WaitingUserInput {
            let mut changed = false;
            if self.wake_up_at.is_some() {
                self.wake_up_at = None;
                changed = true;
            }
            if !self.waiting_for_card_ids.is_empty() {
                self.waiting_for_card_ids.clear();
                changed = true;
            }
            if changed {
                self.increment_version();
            }
        }

        let event = self.runtime_update_event(
            state,
            error.clone(),
            self.is_compressing,
            self.compression_phase,
            self.compression_reason,
        );
        self.emit(event);
        self.emit_trajectory_state_change();
        self.queue_notify.notify_waiters();
    }

    fn emit_trajectory_state_change(&self) {
        if self.thread.task_meta.is_some() {
            return;
        }
        if let Some(ref tx) = self.trajectory_events_tx {
            let state_str = match self.runtime.state {
                SessionState::Idle => "idle",
                SessionState::Generating => "generating",
                SessionState::ExecutingTools => "executing_tools",
                SessionState::Paused => "paused",
                SessionState::WaitingIde => "waiting_ide",
                SessionState::WaitingUserInput => "waiting_user_input",
                SessionState::Completed => "completed",
                SessionState::Interrupted => "interrupted",
                SessionState::Error => "error",
            };
            let effective_root = self
                .thread
                .root_chat_id
                .clone()
                .unwrap_or_else(|| self.chat_id.clone());
            let (task_id, task_role, agent_id, card_id) =
                task_context_from_task_meta(self.thread.task_meta.as_ref());
            let event = TrajectoryEvent {
                event_type: "updated".to_string(),
                persistence_pending: None,
                id: self.chat_id.clone(),
                updated_at: None,
                title: None,
                is_title_generated: None,
                session_state: Some(state_str.to_string()),
                error: self.runtime.error.clone(),
                message_count: Some(self.messages.len()),
                authors: None,
                parent_id: self.thread.parent_id.clone(),
                link_type: self.thread.link_type.clone(),
                root_chat_id: Some(effective_root),
                task_id,
                task_role,
                agent_id,
                card_id,
                model: Some(self.thread.model.clone()),
                mode: Some(self.thread.mode.clone()),
                worktree: self.thread.worktree.clone(),
                total_lines_added: None,
                total_lines_removed: None,
                tasks_total: None,
                tasks_done: None,
                tasks_failed: None,
                total_prompt_tokens: None,
                total_completion_tokens: None,
                total_tokens: None,
                total_cache_read_tokens: None,
                total_cache_creation_tokens: None,
                total_cost_usd: None,
                archived: None,
                unused: Some(!self.messages.iter().any(super::unused::is_use)),
            };
            let _ = tx.send(event);
        }
    }

    /// Queue rows for the UI: legacy command rows first, then pending
    /// deliveries owned by this session, then the runner-owned mirror.
    pub fn build_queued_items(&self) -> Vec<QueuedItem> {
        self.command_queue
            .iter()
            .map(|r| r.to_queued_item())
            .chain(
                self.pending_deliveries
                    .iter()
                    .map(QueuedItem::from_pending_delivery),
            )
            .chain(
                self.runner_pending_deliveries
                    .iter()
                    .map(QueuedItem::from_pending_delivery),
            )
            .collect()
    }

    pub fn emit_queue_update(&mut self) {
        self.runtime.queue_size = self.command_queue.len()
            + self.pending_deliveries.len()
            + self.runner_pending_deliveries.len();
        self.runtime.queued_items = self.build_queued_items();
        self.emit(ChatEvent::QueueUpdated {
            queue_size: self.runtime.queue_size,
            queued_items: self.runtime.queued_items.clone(),
        });
    }

    pub fn reprioritize_queued_command(&mut self, client_request_id: &str, priority: bool) -> bool {
        let Some(index) = self
            .command_queue
            .iter()
            .position(|request| request.client_request_id == client_request_id)
        else {
            return false;
        };
        if self.command_queue[index].priority == priority {
            return true;
        }
        let interrupts_active_loop =
            priority && Self::command_interrupts_active_loop(&self.command_queue[index].command);
        let active = matches!(
            self.runtime.state,
            SessionState::Generating | SessionState::ExecutingTools
        );
        if interrupts_active_loop
            && active
            && ((self.interruptible_waits == 0
                && !(self.wait_tool_window_active && self.has_pending_tool_result_window()))
                || matches!(self.command_queue[index].command, ChatCommand::Abort {}))
        {
            if !matches!(self.command_queue[index].command, ChatCommand::Abort {}) {
                self.stop_prompts(prompt_run::cancelled(prompt_run::SUPERSEDED));
            }
            self.abort_stream();
            self.clear_pending_tool_calls_for_interruption();
        }
        let Some(mut request) = self.command_queue.remove(index) else {
            return false;
        };
        request.priority = priority;
        if priority {
            let insert_pos = self
                .command_queue
                .iter()
                .position(|queued| !queued.priority)
                .unwrap_or(self.command_queue.len());
            self.command_queue.insert(insert_pos, request);
        } else {
            self.command_queue.push_back(request);
        }
        self.interrupt_wait_for_delivery();
        self.touch();
        self.emit_queue_update();
        self.queue_notify.notify_one();
        true
    }

    /// Try to insert a priority command before non-priority queued work.
    ///
    /// Accepted interrupting commands abort any active generation/tool loop before
    /// insertion. Duplicate or full-queue rejections leave the active loop and
    /// side effects untouched, so callers that add messages should do so only
    /// after receiving `Accepted`.
    pub fn enqueue_priority_command(
        &mut self,
        mut request: CommandRequest,
    ) -> EnqueueCommandOutcome {
        request.priority = true;
        self.enqueue_command(request)
    }

    pub fn enqueue_accepted_priority_command(
        &mut self,
        mut request: CommandRequest,
    ) -> EnqueueCommandOutcome {
        request.priority = true;
        if matches!(request.command, ChatCommand::UserMessage { .. }) {
            return EnqueueCommandOutcome::Rejected;
        }
        if let Err(error) = super::queue::prepare_guarded_command(self, &request) {
            super::queue::reject_guard(self, &request.client_request_id, error);
            return EnqueueCommandOutcome::Rejected;
        }
        if matches!(request.command, ChatCommand::Regenerate {})
            && self.command_queue.iter().any(|queued| {
                queued.priority && matches!(queued.command, ChatCommand::Regenerate {})
            })
        {
            self.touch();
            self.queue_notify.notify_one();
            return EnqueueCommandOutcome::Accepted;
        }
        if self.command_queue_at_capacity() && !self.command_is_critical_for_queue(&request.command)
        {
            return EnqueueCommandOutcome::Full;
        }
        self.commit_priority_command(request);
        EnqueueCommandOutcome::Accepted
    }

    fn commit_priority_command(&mut self, request: CommandRequest) {
        if matches!(request.command, ChatCommand::Regenerate {})
            && self.command_queue.iter().any(|queued| {
                queued.priority && matches!(queued.command, ChatCommand::Regenerate {})
            })
        {
            self.touch();
            self.queue_notify.notify_one();
            return;
        }
        let interrupts_active_loop = Self::command_interrupts_active_loop(&request.command);
        let active = matches!(
            self.runtime.state,
            SessionState::Generating | SessionState::ExecutingTools
        );
        if interrupts_active_loop
            && active
            && ((self.interruptible_waits == 0
                && !(self.wait_tool_window_active && self.has_pending_tool_result_window()))
                || matches!(request.command, ChatCommand::Abort {}))
        {
            if !matches!(request.command, ChatCommand::Abort {}) {
                self.stop_prompts(prompt_run::cancelled(prompt_run::SUPERSEDED));
            }
            self.abort_stream();
            self.clear_pending_tool_calls_for_interruption();
        }
        let insert_pos = self
            .command_queue
            .iter()
            .position(|r| !r.priority)
            .unwrap_or(self.command_queue.len());
        self.begin_queue_diagnostics_episode();
        self.command_enqueued_at
            .insert(request.client_request_id.clone(), Instant::now());
        self.command_queue.insert(insert_pos, request);
        self.interrupt_wait_for_delivery();
        self.touch();
        self.emit_queue_update();
        self.queue_notify.notify_one();
    }

    /// Pauses for `reasons` a batch of tool calls that was checked against `binding`: the approval
    /// resume runs the batch under it.
    pub(crate) fn set_paused_tool_batch(
        &mut self,
        reasons: Vec<PauseReason>,
        auto_approved_ids: Vec<String>,
        message_index: Option<usize>,
        binding: super::tools::ToolBatchBinding,
    ) {
        self.set_paused_with_reasons_and_auto_approved(reasons, auto_approved_ids, message_index);
        self.paused_tool_binding = message_index
            .and_then(|index| self.messages.get(index))
            .map(|message| (message.message_id.clone(), binding));
    }

    /// A pause whose batch binding is unknown: the approval resume checks the batch again.
    pub fn set_paused_with_reasons_and_auto_approved(
        &mut self,
        reasons: Vec<PauseReason>,
        auto_approved_ids: Vec<String>,
        message_index: Option<usize>,
    ) {
        self.paused_tool_binding = None;
        // A new ask: decisions queued for an earlier one do not answer it.
        self.tool_pause_epoch = self.tool_pause_epoch.wrapping_add(1);
        if perf_diagnostics::is_enabled() {
            let continues_existing_pause = self.runtime.state == SessionState::Paused
                && self.confirmation_paused_at.is_some()
                && self.runtime.pause_reasons.iter().any(|existing| {
                    reasons
                        .iter()
                        .any(|incoming| incoming.tool_call_id == existing.tool_call_id)
                });
            if continues_existing_pause {
                if let Some((_, tool_call_ids)) = self.confirmation_paused_at.as_mut() {
                    tool_call_ids.extend(reasons.iter().map(|reason| reason.tool_call_id.clone()));
                }
            } else {
                self.confirmation_paused_at = Some((
                    Instant::now(),
                    reasons
                        .iter()
                        .map(|reason| reason.tool_call_id.clone())
                        .collect(),
                ));
            }
        }
        let mut previous_wrappers = std::mem::take(&mut self.approval_wrapper_calls);
        self.approval_wrapper_calls = message_index
            .and_then(|index| self.messages.get(index))
            .and_then(|message| message.tool_calls.as_ref())
            .into_iter()
            .flatten()
            .filter(|call| {
                call.function.name == "agent_approval"
                    && (reasons.iter().any(|reason| reason.tool_call_id == call.id)
                        || auto_approved_ids.contains(&call.id))
            })
            .map(|call| {
                let original = previous_wrappers
                    .remove(&call.id)
                    .unwrap_or_else(|| call.clone());
                (call.id.clone(), original)
            })
            .collect();
        self.runtime.pause_reasons = reasons.clone();
        self.runtime.pause_id = Some(Uuid::new_v4().to_string());
        self.runtime.auto_approved_tool_ids = auto_approved_ids;
        self.runtime.accepted_tool_ids.clear();
        self.runtime.paused_message_index = message_index;
        self.emit(ChatEvent::PauseRequired {
            pause_id: self.runtime.pause_id.clone(),
            reasons,
        });
        self.set_runtime_state(SessionState::Paused, None);
    }

    pub fn start_stream(&mut self) -> Option<(String, Arc<AtomicBool>)> {
        if self.runtime.interruption.is_some() || self.runner_lease.is_some() {
            return None;
        }
        if self.yield_next_step() || self.prompt_turn_stopped() {
            return None;
        }
        if self.planner_pause_at_boundary() {
            return None;
        }
        if crate::chat::context_rebuild::compression_attempt_active(self)
            || self.pending_context_rebuild.is_some()
            || self.pending_mode_handoff.is_some()
            || refact_core::active_context::active_context_mutable_start(&self.messages).is_err()
            || self.runtime.state == SessionState::ExecutingTools
            || self.draft_message.is_some()
        {
            warn!("Attempted to start stream while already executing tools or draft exists");
            return None;
        }
        self.wait_delivery_boundary = false;
        self.wait_tool_window_active = false;
        self.delivery_wake_sources.remove("queue-boundary");
        self.abort_flag.store(false, Ordering::SeqCst);
        self.user_interrupt_flag.store(false, Ordering::SeqCst);
        self.begin_prompt_step();
        let message_id = Uuid::new_v4().to_string();
        self.draft_message = Some(ChatMessage {
            message_id: message_id.clone(),
            role: "assistant".to_string(),
            ..Default::default()
        });
        self.draft_usage = None;
        self.provider_context_tokens = None;
        self.stream_started_at = perf_diagnostics::is_enabled().then(Instant::now);
        self.set_runtime_state(SessionState::Generating, None);
        self.emit(ChatEvent::StreamStarted {
            message_id: message_id.clone(),
        });
        self.touch();
        Some((message_id, self.abort_flag.clone()))
    }

    pub fn emit_stream_delta(&mut self, ops: Vec<DeltaOp>) {
        self.emit_stream_delta_after_emit(ops, None);
    }

    #[cfg(test)]
    pub(crate) fn emit_stream_delta_at(&mut self, ops: Vec<DeltaOp>, now: Instant) {
        self.emit_stream_delta_after_emit(ops, Some(now));
    }

    fn emit_stream_delta_after_emit(&mut self, ops: Vec<DeltaOp>, now: Option<Instant>) {
        let (message_id, applied) = match &mut self.draft_message {
            Some(draft) => {
                let mut applied = false;
                for op in &ops {
                    match op {
                        DeltaOp::AppendContent {
                            text,
                        } => match &mut draft.content {
                            ChatContent::SimpleText(s) => {
                                if !text.is_empty() {
                                    s.push_str(text);
                                    applied = true;
                                }
                            }
                            _ => {
                                if !text.is_empty() {
                                    draft.content = ChatContent::SimpleText(text.clone());
                                    applied = true;
                                }
                            }
                        },
                        DeltaOp::AppendReasoning {
                            text,
                        } => {
                            if !text.is_empty() {
                                let reasoning =
                                    draft.reasoning_content.get_or_insert_with(String::new);
                                reasoning.push_str(text);
                                applied = true;
                            }
                        }
                        DeltaOp::SetReasoning {
                            text,
                        } => {
                            if !text.is_empty() && draft.reasoning_content.as_deref() != Some(text)
                            {
                                draft.reasoning_content = Some(text.clone());
                                applied = true;
                            }
                        }
                        DeltaOp::SetToolCalls {
                            tool_calls,
                        } => {
                            let had_tool_calls = draft
                                .tool_calls
                                .as_ref()
                                .map_or(false, |calls| !calls.is_empty());
                            if !tool_calls.is_empty() || had_tool_calls {
                                if let Ok(parsed) = serde_json::from_value(json!(tool_calls)) {
                                    draft.tool_calls = Some(parsed);
                                    applied = true;
                                }
                            }
                        }
                        DeltaOp::SetThinkingBlocks {
                            blocks,
                        } => {
                            let had_blocks = draft
                                .thinking_blocks
                                .as_ref()
                                .map_or(false, |current| !current.is_empty());
                            if !blocks.is_empty() || had_blocks {
                                draft.thinking_blocks = Some(blocks.clone());
                                applied = true;
                            }
                        }
                        DeltaOp::AddCitation {
                            citation,
                        } => {
                            if !citation.is_null() {
                                draft.citations.push(citation.clone());
                                applied = true;
                            }
                        }
                        DeltaOp::AddServerContentBlock {
                            block,
                        } => {
                            if !block.is_null() {
                                draft.server_content_blocks.push(block.clone());
                                applied = true;
                            }
                        }
                        DeltaOp::SetUsage {
                            usage,
                        } => {
                            if let Ok(u) = serde_json::from_value(usage.clone()) {
                                draft.usage = Some(u);
                                applied = true;
                            }
                        }
                        DeltaOp::MergeExtra {
                            extra,
                        } => {
                            if !extra.is_empty() {
                                draft.extra.extend(extra.clone());
                                applied = true;
                            }
                        }
                    }
                }
                (draft.message_id.clone(), applied)
            }
            None => return,
        };
        let meaningful = applied
            && ops.iter().any(|op| match op {
                DeltaOp::AppendContent {
                    text,
                }
                | DeltaOp::AppendReasoning {
                    text,
                }
                | DeltaOp::SetReasoning {
                    text,
                } => !text.is_empty(),
                DeltaOp::SetToolCalls {
                    tool_calls,
                } => !tool_calls.is_empty(),
                _ => false,
            });
        if meaningful {
            self.live_diagnostics
                .first_output(now.unwrap_or_else(Instant::now));
        }
        self.emit(ChatEvent::StreamDelta {
            message_id,
            ops,
        });
        if applied {
            if perf_diagnostics::is_enabled() {
                if let Some(started_at) = self.stream_started_at.take() {
                    let emitted_at = now.unwrap_or_else(Instant::now);
                    perf_diagnostics::record(
                        PerfComponent::StreamFirstDelta,
                        Some(&self.chat_id),
                        PerfOutcome::Success,
                        emitted_at
                            .duration_since(started_at)
                            .as_micros()
                            .try_into()
                            .unwrap_or(u64::MAX),
                        None,
                        None,
                        None,
                    );
                }
            }
            self.mark_stream_delta();
            if meaningful && self.persistence_source.is_some() {
                self.increment_version();
            }
        }
    }

    pub fn finish_stream(&mut self, finish_reason: Option<String>) {
        self.finish_stream_with_next_state(finish_reason, SessionState::Idle);
    }

    pub fn finish_stream_with_next_state(
        &mut self,
        finish_reason: Option<String>,
        next_state: SessionState,
    ) {
        self.stream_started_at = None;
        if let Some(mut draft) = self.draft_message.take() {
            let should_keep_draft = has_displayable_assistant_content(&draft);
            self.note_prompt_reply(
                finish_reason.as_deref(),
                should_keep_draft.then_some(&draft),
            );

            self.emit(ChatEvent::StreamFinished {
                message_id: draft.message_id.clone(),
                finish_reason: finish_reason.clone(),
            });

            if should_keep_draft {
                draft.finish_reason = finish_reason;
                if let Some(usage) = self.draft_usage.take() {
                    draft.usage = Some(usage);
                }
                self.add_message(draft);
            } else {
                tracing::warn!("Discarding empty assistant message");
                self.emit(ChatEvent::MessageRemoved {
                    message_id: draft.message_id,
                });
            }
        }
        self.draft_usage = None;
        self.set_runtime_state(next_state, None);
        if next_state != SessionState::ExecutingTools {
            self.release_turn_only_state();
        }
        self.touch();
    }

    /// Preserve accepted text before rebuilding, but never retain incomplete tool calls.
    pub fn finish_stream_for_rebuild(&mut self) {
        if let Some(mut draft) = self.draft_message.take() {
            self.emit(ChatEvent::StreamFinished {
                message_id: draft.message_id.clone(),
                finish_reason: Some("context_length".into()),
            });
            if !draft.content.content_text_only().trim().is_empty() {
                draft.tool_calls = None;
                draft.finish_reason = Some("context_length".into());
                draft.usage = self.draft_usage.take();
                self.add_message(draft);
            } else {
                self.emit(ChatEvent::MessageRemoved {
                    message_id: draft.message_id,
                });
            }
        }
        self.draft_usage = None;
        self.stream_started_at = None;
        self.set_runtime_state(SessionState::Idle, None);
    }

    pub fn archive_recovery(&mut self) {
        let Some(mut record) = self.runtime.recovery.clone() else {
            return;
        };
        if matches!(
            record.state,
            refact_core::recovery::RecoveryState::Waiting
                | refact_core::recovery::RecoveryState::Attempting
        ) {
            record.state = refact_core::recovery::RecoveryState::Cancelled;
            record.revision = record.revision.saturating_add(1);
            record.next_retry_at_ms = None;
            record.terminal_reason = Some("superseded".into());
        }
        self.stamp_recovery_record(&record);
    }

    fn stamp_recovery_record(&mut self, record: &refact_core::recovery::RecoveryRecord) {
        let mut stamped = record.clone();
        for attempt in &mut stamped.attempts {
            attempt.error = None;
        }
        let value = serde_json::to_value(&stamped).expect("recovery record is serializable");
        if let Some(index) = self.messages.iter().rposition(|message| {
            message.role == refact_chat_api::internal_roles::ERROR_ROLE
                && message
                    .extra
                    .get("recovery_operation_id")
                    .and_then(|v| v.as_str())
                    == Some(record.operation_id.as_str())
        }) {
            if self.messages[index].extra.get("recovery_record") != Some(&value) {
                self.messages[index]
                    .extra
                    .insert("recovery_record".into(), value);
                self.messages[index]
                    .extra
                    .insert("recovery_run_id".into(), serde_json::json!(record.run_id));
                self.refresh_persistence_message(index);
                self.increment_version();
                let message = self.messages[index].clone();
                self.emit(ChatEvent::MessageUpdated {
                    message_id: message.message_id.clone(),
                    message,
                });
            }
        } else if record.state != refact_core::recovery::RecoveryState::Succeeded {
            let diagnostic = if record.latest_error.raw_error.trim().is_empty() {
                &record.latest_error.title
            } else {
                &record.latest_error.raw_error
            };
            let mut message = make_ui_only_error_message(diagnostic);
            message.extra.insert(
                "error_info".into(),
                serde_json::to_value(&record.latest_error).expect("recovery error is serializable"),
            );
            message.extra.insert(
                "recovery_operation_id".into(),
                serde_json::json!(record.operation_id),
            );
            message
                .extra
                .insert("recovery_run_id".into(), serde_json::json!(record.run_id));
            message.extra.insert("recovery_record".into(), value);
            self.add_message(message);
        }
    }

    pub fn update_recovery(&mut self, recovery: Option<refact_core::recovery::RecoveryRecord>) {
        if let Some(record) = &recovery {
            self.stamp_recovery_record(record);
        }
        self.runtime.recovery = recovery.clone();
        self.emit(ChatEvent::RecoveryUpdated {
            recovery,
        });
        self.mark_persisted_runtime_changed();
        self.touch();
    }

    pub fn preserve_interrupted_recovery_output(&mut self) {
        if let Some(mut draft) = self.draft_message.take() {
            self.emit(ChatEvent::StreamFinished {
                message_id: draft.message_id.clone(),
                finish_reason: Some("interrupted".into()),
            });
            draft.tool_calls = None;
            draft.finish_reason = Some("interrupted".into());
            draft
                .extra
                .insert("_ui_only".into(), serde_json::Value::Bool(true));
            if draft.content.content_text_only().is_empty() {
                self.emit(ChatEvent::MessageRemoved {
                    message_id: draft.message_id,
                });
            } else {
                self.add_message(draft);
            }
        }
        self.draft_usage = None;
        self.stream_started_at = None;
    }

    pub fn clear_stream_for_retry(&mut self) {
        if let Some(draft) = self.draft_message.take() {
            self.emit(ChatEvent::MessageRemoved {
                message_id: draft.message_id,
            });
        }
        self.draft_usage = None;
        self.stream_started_at = None;
        self.set_runtime_state(SessionState::Idle, None);
        self.touch();
    }

    pub(crate) fn clear_unsent_preamble_for_rebind(&mut self) {
        let ids = self
            .messages
            .iter()
            .take_while(|m| m.role != "user")
            .filter(|m| {
                m.extra.get("_engine_unsent_preamble") == Some(&serde_json::Value::Bool(true))
            })
            .map(|m| m.message_id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.remove_message(&id);
        }
        self.empty_prompt_governance = None;
        self.invalidate_instant_enrichment();
    }

    pub(crate) fn add_recovery_notice(
        &mut self,
        code: super::notifications::RecoveryCode,
        delivery: super::notifications::DeliveryState,
        message: &str,
    ) -> String {
        let (message_id, request_id) = {
            let settings = self.settings.get_mut().unwrap();
            let message_id = settings.awaiting_message_id.clone().or_else(|| {
                self.messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "user")
                    .map(|m| m.message_id.clone())
            });
            let request_id = settings
                .awaiting_dispatch
                .as_ref()
                .map(|pin| pin.request_id.clone());
            (message_id, request_id)
        };
        let notice = super::notifications::recovery_notice(
            code,
            delivery,
            message,
            message_id.as_deref(),
            request_id.as_deref(),
        );
        let id = notice.message_id.clone();
        // Arm before add_message publishes the next goal deadline, even on Idle -> Idle.
        self.unsent_preamble_notice_id = matches!(
            (code, delivery),
            (
                super::notifications::RecoveryCode::PreambleUnavailable,
                super::notifications::DeliveryState::KnownUnsent
            )
        )
        .then(|| id.clone());
        self.add_message(notice);
        id
    }

    /// Finish only this generation action. Do not signal a global abort, touch subsequent
    /// commands, or turn a configuration failure into a pause or a runtime error.
    pub(super) fn finish_recoverable_reply(
        &mut self,
        code: super::notifications::RecoveryCode,
        delivery: super::notifications::DeliveryState,
        message: &str,
    ) -> Option<String> {
        if self.closed
            || self.execution_abort.load(Ordering::Acquire)
            || self.user_interrupt_flag.load(Ordering::Acquire)
        {
            return None;
        }
        self.preserve_interrupted_recovery_output();
        let notice = self.add_recovery_notice(code, delivery, message);
        self.note_prompt_undelivered(code, delivery, message);
        self.drop_turn_settings();
        self.set_runtime_state(SessionState::Idle, None);
        self.queue_notify.notify_one();
        Some(notice)
    }

    pub fn recovery_status(
        &self,
        gcx: &crate::global_context::GlobalContext,
    ) -> super::notifications::ChatRecoveryStatus {
        use super::notifications::{ChatRecoveryStatus, DeliveryState, RecoveryCode};
        // Only a notice for the current conversation frontier may authorize retry. A new user
        // message, assistant output, restored activity or queued command invalidates the claim.
        let latest_user = self.messages.iter().rev().find(|m| m.role == "user");
        let notice = self
            .messages
            .iter()
            .rev()
            .take_while(|m| m.role != "user" && m.role != "assistant" && m.role != "tool")
            .find_map(|m| {
                let event = m.extra.get("event")?;
                (m.role == "event" && event.get("source")?.as_str()? == "chat.recovery")
                    .then(|| (m, &event["payload"]))
            });
        let action_message_id = notice
            .and_then(|(_, p)| p["affected_action"]["user_message_id"].as_str())
            .map(str::to_owned);
        let code: Option<RecoveryCode> =
            notice.and_then(|(_, p)| serde_json::from_value(p["code"].clone()).ok());
        let in_flight = self.draft_message.is_some()
            || self.turn_depth != 0
            || self.has_pending_settings_dispatch();
        let delivery_state = if in_flight {
            DeliveryState::PossiblyDelivered
        } else if let Some(delivery) =
            notice.and_then(|(_, p)| serde_json::from_value(p["delivery_state"].clone()).ok())
        {
            delivery
        } else if self.messages.last().is_some_and(|m| m.role == "assistant") {
            DeliveryState::Delivered
        } else {
            DeliveryState::NoWork
        };
        let safe_retry = delivery_state == DeliveryState::KnownUnsent
            && code.is_some_and(|code| {
                !matches!(
                    code,
                    RecoveryCode::ContextRebuildRequired | RecoveryCode::PrivacyRestricted
                )
            })
            && action_message_id
                .as_ref()
                .is_some_and(|id| latest_user.is_some_and(|m| &m.message_id == id))
            && !self.closed
            && super::draft_settings::ordinary_thread(&self.thread)
            && self.thread.worktree.is_none()
            && !self.runtime.paused
            && self.runtime.pause_reasons.is_empty()
            && self.runtime.state == SessionState::Idle
            && self.command_queue.is_empty()
            && self.pending_deliveries.is_empty()
            && self.runner_lease.is_none();
        let worktree = self
            .thread
            .worktree
            .as_ref()
            .map(|worktree| worktree.root.clone());
        let project_root = worktree
            .or_else(|| self.work_project_root.clone())
            .or_else(|| {
                self.admission_scope
                    .as_ref()
                    .and_then(|scope| scope.root().map(std::path::Path::to_path_buf))
            });
        ChatRecoveryStatus {
            revision: self.trajectory_version,
            settings_revision: self.settings_revision().into(),
            notice_id: notice.map(|(m, _)| m.message_id.clone()),
            code,
            delivery_state,
            safe_retry,
            action_message_id,
            project_root,
            modes_policy_id: gcx
                .client_state_refresh
                .committed_project_modes(self.work_project_root.as_ref())
                .map(|modes| modes.policy_id),
            provider_discovery_sequence: gcx
                .published_chat_caps
                .load()
                .as_ref()
                .map(|caps| caps.discovery_sequence),
        }
    }

    /// Compare and enqueue without waiting for a provider. A repeat call cannot enqueue a
    /// duplicate, and a changed publication, settings revision or conversation fails closed.
    #[cfg(test)]
    pub(crate) fn retry_recoverable_reply(
        &mut self,
        gcx: &crate::global_context::GlobalContext,
        expected: &super::notifications::ChatRecoveryStatus,
    ) -> Result<(), &'static str> {
        let current = self.recovery_status(gcx);
        if &current != expected {
            return Err("recovery_revision_changed");
        }
        if !current.safe_retry || gcx.shutdown.is_cancelled() {
            return Err("retry_not_safe");
        }
        let outcome = self.enqueue_command(CommandRequest {
            author: None,
            command: ChatCommand::Regenerate {},
            client_request_id: format!(
                "recovery-retry-{}",
                current.notice_id.as_deref().ok_or("retry_not_safe")?
            ),
            priority: false,
            native_approval_guard: None,
            supervision_guard: None,
        });
        if outcome != EnqueueCommandOutcome::Accepted {
            return Err("retry_not_enqueued");
        }
        Ok(())
    }

    /// Append a ui-only error message, collapsing repeats: if the same error
    /// text was already the most recent error (allowing a few hidden `event`
    /// messages in between, e.g. goal nudges), bump its `repeat_count` and
    /// emit `MessageUpdated` instead of appending another copy.
    pub fn append_error_message_deduped(&mut self, error: &str) {
        self.append_error_message(make_ui_only_error_message(error));
    }

    pub(crate) fn error_artifact_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for message in self
            .messages
            .iter()
            .filter(|message| message.role == refact_chat_api::internal_roles::ERROR_ROLE)
        {
            message.message_id.hash(&mut hasher);
            message.content.content_text_only().hash(&mut hasher);
            for key in ["repeat_count", "recovery_run_id"] {
                message
                    .extra
                    .get(key)
                    .map(|v| v.to_string())
                    .hash(&mut hasher);
            }
            let record = message.extra.get("recovery_record");
            for key in ["run_id", "revision", "state"] {
                record
                    .and_then(|record| record.get(key))
                    .map(|v| v.to_string())
                    .hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    pub fn append_error_message(&mut self, message: ChatMessage) {
        let previous_len = self.messages.len();
        let index =
            refact_chat_api::diagnostics::append_error_message_deduped(&mut self.messages, message);
        if index < previous_len {
            self.refresh_persistence_message(index);
            let message = self.messages[index].clone();
            self.increment_version();
            self.emit_history_change(
                ChatEvent::MessageUpdated {
                    message_id: message.message_id.clone(),
                    message,
                },
                Some(index),
            );
            self.touch();
        } else if let Some(message) = self.messages.pop() {
            self.add_message(message);
        }
    }

    pub fn finish_stream_with_error(&mut self, error: String) {
        if let Some(mut draft) = self.draft_message.take() {
            if has_displayable_assistant_content(&draft) {
                self.emit(ChatEvent::StreamFinished {
                    message_id: draft.message_id.clone(),
                    finish_reason: Some("error".to_string()),
                });
                draft.finish_reason = Some("error".to_string());
                if let Some(usage) = self.draft_usage.take() {
                    draft.usage = Some(usage);
                }
                self.add_message(draft);
            } else {
                self.emit(ChatEvent::MessageRemoved {
                    message_id: draft.message_id,
                });
            }
        }
        self.stream_started_at = None;
        self.append_error_message_deduped(&error);
        self.set_runtime_state(SessionState::Error, Some(error.clone()));
        self.touch();

        // Store task_meta for async notification (need to clone before async)
        self.task_agent_error = Some(error);
    }

    /// Stop: the current turn, goal pursuit and every Send that still waits in the queue.
    pub(crate) fn apply_priority_abort(&mut self) {
        self.settings.get_mut().unwrap().cancel_prompt_hooks();
        self.apply_turn_abort();
    }

    /// Stop, except that the Sends in the queue still run.
    pub(crate) fn apply_turn_abort(&mut self) {
        let active_action = self.turn_depth != 0
            || self.runtime.state == refact_chat_api::SessionState::ExecutingTools
            || self.draft_message.is_some();
        self.interrupt_run(true);
        if !active_action && !self.stopped_early() {
            // The synchronous abort endpoint can be called between actions. Its response means
            // that cancellation is complete, so it cannot remain latched onto a later turn.
            self.abort_flag.store(false, Ordering::SeqCst);
            self.user_interrupt_flag.store(false, Ordering::SeqCst);
            self.begin_execution_origin();
        }
        self.stop_goal_on_manual_abort();
    }

    /// The run is the current turn alone: it stops generation, hooks, recovery and pending
    /// tool calls but leaves goal pursuit, assignments and other deliveries' wakes as they are.
    pub(crate) fn apply_run_abort(&mut self) {
        let between_runs = self.current_run().is_none()
            && !matches!(
                self.runtime.state,
                refact_chat_api::SessionState::Generating
                    | refact_chat_api::SessionState::ExecutingTools
            );
        let latched = (
            self.abort_flag.load(Ordering::SeqCst),
            self.user_interrupt_flag.load(Ordering::SeqCst),
        );
        self.settings.get_mut().unwrap().cancel_prompt_hooks();
        self.interrupt_run(false);
        if between_runs && !self.stopped_early() {
            // No turn ends to clear these again, and stopping a run never holds goal pursuit.
            self.abort_flag.store(latched.0, Ordering::SeqCst);
            self.user_interrupt_flag.store(latched.1, Ordering::SeqCst);
        }
    }

    fn interrupt_run(&mut self, suppress_wakes: bool) {
        if let Some(budget) = &self.recovery_budget {
            budget.cancel();
        }
        if let Some(mut record) = self.runtime.recovery.clone().filter(|r| {
            matches!(
                r.state,
                refact_core::recovery::RecoveryState::Waiting
                    | refact_core::recovery::RecoveryState::Attempting
            )
        }) {
            self.preserve_interrupted_recovery_output();
            record.state = refact_core::recovery::RecoveryState::Cancelled;
            record.revision += 1;
            record.next_retry_at_ms = None;
            record.terminal_reason = Some("cancelled".into());
            self.update_recovery(Some(record));
        }
        self.planner_pause_pending_tools = false;
        if suppress_wakes {
            self.suppress_delivery_wakes();
        }
        self.abort_stream();
        self.clear_pending_tool_calls_for_interruption();
    }

    /// After its work was handed to `to`, this chat keeps its transcript but no longer directs the
    /// work: the working copy is released and the goal reads as transferred.
    pub(crate) fn release_transferred_work(
        &mut self,
        key: &refact_work_core::WorkKey,
        to: &str,
    ) -> bool {
        if !self
            .project_goal_custody
            .as_ref()
            .is_some_and(|custody| custody.key == *key)
        {
            return false;
        }
        self.project_goal_custody = None;
        // An attempt still live here is dropped unsettled, so the next controller records it as
        // interrupted with uncertain effects instead of waiting on an owner that lost the work. A
        // turn still in flight keeps its execution proof, which no longer validates.
        self.project_goal_run = None;
        self.release_working_copy(Some(to));
        true
    }

    /// The working copy stops directing work the store has handed to `to`, or left without a
    /// controller when `to` is `None`; the transcript stays.
    pub(crate) fn release_working_copy(&mut self, to: Option<&str>) {
        if let Some(goal) = self.goal.as_mut() {
            goal.active = false;
            goal.transferred_to = to.map(str::to_owned);
        }
        match to {
            Some(to) => {
                self.goal_ledger_append(GoalLedgerOp::TransferredOut {
                    target_chat_id: to.to_owned(),
                });
                self.goal_set_status_reason(GoalStatus::Transferred, "transfer");
            }
            None => {
                self.goal_set_status_reason(GoalStatus::Paused, "work_unassigned");
            }
        }
    }

    /// The run currently in progress, if any.
    pub fn current_run(&self) -> Option<u64> {
        (self.turn_depth > 0).then_some(self.run_serial)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn saved_path_for_test(&self) -> Option<std::path::PathBuf> {
        self.persistence_binding
            .as_ref()
            .map(|binding| binding.0.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn project_goal_custody_for_test(
        &self,
    ) -> Option<&refact_work_core::store::goals::GoalWorkCustody> {
        self.project_goal_custody.as_ref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_project_goal_custody_for_test(
        &mut self,
        custody: Option<refact_work_core::store::goals::GoalWorkCustody>,
    ) {
        self.project_goal_custody = custody;
    }

    fn signal_stream_abort(&mut self) {
        self.scheduled_skill_job = None;
        if let Some(job) = self.background_skill_fork.take() {
            job.abort();
        }
        self.pending_skill_invocation = None;
        self.skill_invocation = None;
        self.settings.get_mut().unwrap().cancel_preparing_hook();
        self.drop_turn_settings();
        if let Some(token) = &self.compression_abort_token {
            token.cancel();
        }
        if let Some(flag) = &self.compression_abort_flag {
            flag.store(true, Ordering::SeqCst);
        }
        self.abort_flag.store(true, Ordering::SeqCst);
        self.cancel_execution();
        self.user_interrupt_flag.store(true, Ordering::SeqCst);
    }

    pub fn abort_stream(&mut self) {
        self.stop_prompts(prompt_run::cancelled(prompt_run::STOPPED));
        self.invalidate_instant_enrichment();
        self.invalidate_review_readiness();
        self.advance_current_turn_progress(refact_chat_api::TurnProgressStage::Cancelled);
        self.live_diagnostics.clear_accepted();
        self.pending_context_rebuild = None;
        self.pending_mode_handoff = None;
        self.signal_stream_abort();
        self.refresh_goal_runtime_mirror();
        if let Some(draft) = self.draft_message.take() {
            self.emit(ChatEvent::StreamFinished {
                message_id: draft.message_id.clone(),
                finish_reason: Some("abort".to_string()),
            });
            self.emit(ChatEvent::MessageRemoved {
                message_id: draft.message_id,
            });
        }
        self.draft_usage = None;
        self.stream_started_at = None;
        self.confirmation_paused_at = None;
        self.set_runtime_state(SessionState::Idle, None);
        self.release_turn_only_state();
        self.touch();
        self.queue_notify.notify_one();
    }

    pub fn clear_pending_tool_calls_for_interruption(&mut self) {
        self.close_pending_tool_calls("Tool call cancelled by interruption.");
    }

    pub(crate) fn close_tool_calls_cut_off_by_restart(&mut self) -> usize {
        self.close_pending_tool_calls(TOOL_CALL_CUT_OFF_BY_RESTART)
    }

    pub(crate) fn close_tool_calls_left_in_original(&mut self) {
        self.close_pending_tool_calls(TOOL_CALL_LEFT_IN_ORIGINAL);
    }

    pub(crate) fn close_tool_calls_skipped_by_stop(
        &mut self,
        batch: &[crate::call_validation::ChatToolCall],
    ) {
        for tool_call_id in self.pending_tool_call_ids() {
            if batch.iter().any(|call| call.id == tool_call_id) {
                self.add_message(ChatMessage {
                    role: "tool".into(),
                    content: ChatContent::SimpleText(TOOL_CALL_SKIPPED_BY_STOP.into()),
                    tool_call_id,
                    tool_failed: Some(true),
                    ..Default::default()
                });
            }
        }
    }

    fn close_pending_tool_calls(&mut self, content: &str) -> usize {
        let pending = self.pending_tool_call_ids();
        for tool_call_id in &pending {
            self.add_message(ChatMessage {
                role: "tool".into(),
                content: ChatContent::SimpleText(content.into()),
                tool_call_id: tool_call_id.clone(),
                tool_failed: Some(true),
                ..Default::default()
            });
        }
        pending.len()
    }

    pub fn discard_draft_for_pause(&mut self) {
        if let Some(draft) = self.draft_message.take() {
            self.emit(ChatEvent::MessageRemoved {
                message_id: draft.message_id,
            });
        }
        self.draft_usage = None;
        self.stream_started_at = None;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<String>> {
        self.event_tx.subscribe()
    }

    pub fn set_title(&mut self, title: String, is_generated: bool) {
        self.thread.title = title.clone();
        self.thread.is_title_generated = is_generated;
        self.increment_version();
        self.touch();
        if self.thread.task_meta.is_none() {
            self.emit_trajectory_title_change(title);
        }
    }

    pub fn set_title_from_trajectory_label(&mut self, title: String) {
        self.thread.title = title.clone();
        self.thread.is_title_generated = false;
        self.increment_version();
        self.touch();
        self.emit_trajectory_title_change(title);
    }

    pub(super) fn emit_trajectory_title_change(&self, title: String) {
        if let Some(ref tx) = self.trajectory_events_tx {
            let effective_root = self
                .thread
                .root_chat_id
                .clone()
                .unwrap_or_else(|| self.chat_id.clone());
            let (task_id, task_role, agent_id, card_id) =
                task_context_from_task_meta(self.thread.task_meta.as_ref());
            let event = TrajectoryEvent {
                event_type: "updated".to_string(),
                persistence_pending: Some(self.trajectory_dirty),
                id: self.chat_id.clone(),
                updated_at: Some(chrono::Utc::now().to_rfc3339()),
                title: Some(trajectory_meta_title(&title)),
                is_title_generated: Some(self.thread.is_title_generated),
                session_state: Some(self.runtime.state.to_string()),
                error: self.runtime.error.clone(),
                message_count: Some(self.messages.len()),
                authors: Some(self.authors.clone()),
                parent_id: self.thread.parent_id.clone(),
                link_type: self.thread.link_type.clone(),
                root_chat_id: Some(effective_root),
                task_id,
                task_role,
                agent_id,
                card_id,
                model: Some(self.thread.model.clone()),
                mode: Some(self.thread.mode.clone()),
                worktree: self.thread.worktree.clone(),
                total_lines_added: None,
                total_lines_removed: None,
                tasks_total: None,
                tasks_done: None,
                tasks_failed: None,
                total_prompt_tokens: None,
                total_completion_tokens: None,
                total_tokens: None,
                total_cache_read_tokens: None,
                total_cache_creation_tokens: None,
                total_cost_usd: None,
                archived: None,
                unused: Some(!self.messages.iter().any(super::unused::is_use)),
            };
            let _ = tx.send(event);
        }
    }

    /// Whether a queued tool decision, admitted against `admitted_pause`, answers the pause asking
    /// now. One admitted against an earlier ask (a call asked about again under the same id), or
    /// never admitted through the queue, does not.
    pub(crate) fn decision_answers_current_pause(&self, admitted_pause: Option<u64>) -> bool {
        admitted_pause == Some(self.tool_pause_epoch)
    }

    pub fn validate_tool_decision(&self, tool_call_id: &str) -> bool {
        self.runtime
            .pause_reasons
            .iter()
            .any(|r| r.tool_call_id == tool_call_id)
    }

    pub(super) fn add_tool_decision_event(
        &mut self,
        decision: &str,
        tool_call_ids: Vec<String>,
        scope: &str,
    ) {
        if tool_call_ids.is_empty() {
            return;
        }
        self.queue_post_tool_side_effect(tool_decision_message(decision, tool_call_ids, scope));
    }

    pub fn process_tool_decisions(
        &mut self,
        decisions: &[ToolDecisionItem],
    ) -> ToolDecisionOutcome {
        self.process_tool_decisions_with_reasons(decisions, &HashMap::new())
    }

    pub fn process_tool_decisions_with_reasons(
        &mut self,
        decisions: &[ToolDecisionItem],
        denial_reasons: &HashMap<String, String>,
    ) -> ToolDecisionOutcome {
        let mut accepted_ids = Vec::new();
        let mut denied_ids = Vec::new();
        let mut seen_ids = HashSet::new();

        for decision in decisions {
            if !seen_ids.insert(&decision.tool_call_id) {
                continue;
            }
            if !self.validate_tool_decision(&decision.tool_call_id) {
                warn!(
                    "Tool decision for unknown tool_call_id: {}",
                    decision.tool_call_id
                );
                continue;
            }
            if decision.accepted
                && !decisions
                    .iter()
                    .any(|other| other.tool_call_id == decision.tool_call_id && !other.accepted)
            {
                accepted_ids.push(decision.tool_call_id.clone());
            } else {
                denied_ids.push(decision.tool_call_id.clone());
            }
        }

        let before_len = self.runtime.pause_reasons.len();
        self.runtime.pause_reasons.retain(|r| {
            !accepted_ids.contains(&r.tool_call_id) && !denied_ids.contains(&r.tool_call_id)
        });
        let after_len = self.runtime.pause_reasons.len();

        if before_len > after_len && after_len == 0 {
            self.complete_confirmation_wait();
        }

        for denied_id in &denied_ids {
            let has_matching_tool_call = self
                .messages
                .iter()
                .rev()
                .find(|m| m.role == "assistant")
                .and_then(|m| m.tool_calls.as_ref())
                .map_or(false, |tcs| tcs.iter().any(|tc| &tc.id == denied_id));
            if !has_matching_tool_call {
                warn!(
                    "Denied tool_call_id {} not found in last assistant message, skipping synthesis",
                    denied_id
                );
                continue;
            }
            self.add_message(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(denial_reasons.get(denied_id).map_or_else(
                    || "Tool call denied by user.".to_string(),
                    |reason| format!("Tool call denied by PermissionDecision hook: {reason}"),
                )),
                tool_call_id: denied_id.clone(),
                ..Default::default()
            });
        }

        self.add_tool_decision_event("approve", accepted_ids.clone(), "once");
        self.add_tool_decision_event("reject", denied_ids.clone(), "once");
        self.drain_post_tool_side_effects();

        if before_len != after_len {
            self.touch();
            if self.runtime.pause_reasons.is_empty() {
                // The caller knows whether a cleared pause will continue into tool execution,
                // follow-up generation, or true idle. Keep the paused runtime state intact here
                // so the caller can publish exactly one non-idle/idle transition.
            } else {
                self.emit(ChatEvent::PauseRequired {
                    pause_id: self.runtime.pause_id.clone(),
                    reasons: self.runtime.pause_reasons.clone(),
                });
                let event = self.runtime_update_event(
                    self.runtime.state,
                    self.runtime.error.clone(),
                    self.is_compressing,
                    self.compression_phase,
                    self.compression_reason,
                );
                self.emit(event);
            }
        }

        ToolDecisionOutcome {
            accepted_ids,
            denied_ids,
        }
    }

    pub(crate) fn complete_confirmation_wait(&mut self) {
        self.complete_confirmation_wait_at(Instant::now());
    }

    pub(crate) fn complete_confirmation_wait_at(&mut self, now: Instant) {
        if !perf_diagnostics::is_enabled() {
            return;
        }
        let Some((paused_at, tool_call_ids)) = self.confirmation_paused_at.take() else {
            return;
        };
        perf_diagnostics::record(
            PerfComponent::ToolConfirmationWait,
            Some(&self.chat_id),
            PerfOutcome::Success,
            now.duration_since(paused_at)
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX),
            None,
            Some(tool_call_ids.len() as u64),
            None,
        );
    }
}

fn sse_broadcast_outcome(
    receiver_count: usize,
    result: &Result<usize, broadcast::error::SendError<Arc<String>>>,
) -> PerfOutcome {
    if result.is_ok() {
        PerfOutcome::Success
    } else if receiver_count == 0 {
        PerfOutcome::Skipped
    } else {
        PerfOutcome::Failure
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::{ChatCommand, CommandRequest};
    use super::*;
    use crate::call_validation::{ChatToolCall, ChatToolFunction};
    use crate::chat::perf_diagnostics::{self, MemoryPerfSink, PerfClock, PerfRecorder};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    #[tokio::test]
    async fn recovery_retry_is_revision_bound_and_requires_known_unsent() {
        use crate::chat::notifications::{DeliveryState, RecoveryCode};
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut session = ChatSession::new("recovery-cas".into());
        session.add_message(ChatMessage::new("user".into(), "ordered original".into()));
        let original = session.messages[0].message_id.clone();
        session.start_stream().expect("original generation");
        session.finish_recoverable_reply(
            RecoveryCode::AuthorityChanged,
            DeliveryState::PossiblyDelivered,
            "Configuration changed after dispatch.",
        );
        let status = session.recovery_status(&gcx);
        assert_eq!(status.delivery_state, DeliveryState::PossiblyDelivered);
        assert_eq!(status.action_message_id.as_deref(), Some(original.as_str()));
        assert_eq!(
            session.retry_recoverable_reply(&gcx, &status),
            Err("retry_not_safe")
        );
        assert!(session.command_queue.is_empty());
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert!(session.runtime.error.is_none());

        session.add_message(ChatMessage::new(
            "user".into(),
            "another ordered request".into(),
        ));
        session.finish_recoverable_reply(
            RecoveryCode::ProviderUnavailable,
            DeliveryState::KnownUnsent,
            "The configured model is unavailable.",
        );
        let stale = session.recovery_status(&gcx);
        assert!(stale.safe_retry);
        session.thread.temperature = Some(0.7);
        assert_eq!(
            session.retry_recoverable_reply(&gcx, &stale),
            Err("recovery_revision_changed")
        );
        let latest = session.recovery_status(&gcx);
        assert_eq!(session.retry_recoverable_reply(&gcx, &latest), Ok(()));
        assert_eq!(
            session.retry_recoverable_reply(&gcx, &latest),
            Err("recovery_revision_changed")
        );
        assert_eq!(session.command_queue.len(), 1);
        assert_eq!(session.messages[0].message_id, original);
    }

    #[test]
    fn cancelled_generation_cannot_poison_or_append_recovery_to_its_replacement() {
        use crate::chat::notifications::{DeliveryState, RecoveryCode};
        let mut session = ChatSession::new("cancelled-recovery".into());
        session.add_message(ChatMessage::new("user".into(), "keep me".into()));
        session.cancel_execution();
        session.finish_recoverable_reply(
            RecoveryCode::AuthorityChanged,
            DeliveryState::KnownUnsent,
            "Authority changed.",
        );
        assert_eq!(session.messages.len(), 1);
        assert!(session.runtime.error.is_none());
    }

    fn registered_session(chat_id: &str) -> Arc<AMutex<ChatSession>> {
        Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())))
    }

    #[test]
    fn provider_usage_anchors_only_after_reported_input_in_this_process() {
        let reply = |usage: Option<crate::call_validation::ChatUsage>| {
            let mut message = ChatMessage::new("assistant".into(), "reply".into());
            message.usage = usage;
            message
        };
        let reported = crate::call_validation::ChatUsage {
            prompt_tokens: 2,
            completion_tokens: 5,
            total_tokens: 900_007,
            cache_read_tokens: Some(900_000),
            ..Default::default()
        };
        let restored = ChatSession::new_with_trajectory(
            "restored".into(),
            vec![reply(Some(reported.clone()))],
            ThreadParams::default(),
            String::new(),
            None,
            Vec::new(),
            None,
        );
        assert!(!restored.provider_usage_stale);
        assert_eq!(restored.fresh_provider_context_tokens(), None);

        let mut session = ChatSession::new("live".into());
        session.provider_usage_stale = true;
        let mut generate = |usage: Option<crate::call_validation::ChatUsage>| {
            let mut message = reply(usage);
            message.message_id = format!("reply-{}", session.messages.len());
            let id = message.message_id.clone();
            session.messages.push(message);
            session.confirm_provider_usage(&id);
            session.fresh_provider_context_tokens().is_some()
        };
        assert!(!generate(None));
        assert!(!generate(
            Some(crate::call_validation::ChatUsage::default())
        ));
        assert!(generate(Some(reported.clone())));
        assert!(!generate(None));
        assert!(generate(Some(reported.clone())));

        session
            .messages
            .push(ChatMessage::new("user".into(), "no reply".into()));
        session.confirm_provider_usage("empty-reply");
        assert!(!session.fresh_provider_context_tokens().is_some());
        let older = session.messages.len() - 2;
        let older_id = session.messages[older].message_id.clone();
        session.messages.truncate(older + 1);
        session.provider_usage_stale = true;
        session.confirm_provider_usage("empty-reply");
        assert!(!session.fresh_provider_context_tokens().is_some());
        session.confirm_provider_usage(&older_id);
        assert!(session.fresh_provider_context_tokens().is_some());
        session.provider_usage_stale = true;
        assert!(!session.fresh_provider_context_tokens().is_some());
    }

    #[test]
    fn unconfirmed_replies_do_not_reuse_an_older_provider_count() {
        let mut session = ChatSession::new("unconfirmed-provider-usage".into());
        let mut reply = ChatMessage::new("assistant".into(), "provider reply".into());
        reply.usage = Some(crate::call_validation::ChatUsage {
            prompt_tokens: 100,
            completion_tokens: 25,
            cache_read_tokens: Some(50),
            cache_creation_tokens: Some(10),
            ..Default::default()
        });
        let record_reply = |session: &mut ChatSession| {
            session.add_message(reply.clone());
            let id = session.messages.last().unwrap().message_id.clone();
            session.confirm_provider_usage(&id);
            assert_eq!(session.fresh_provider_context_tokens(), Some(185));
        };

        record_reply(&mut session);
        session.add_message(ChatMessage::new("user".into(), "next question".into()));
        assert_eq!(session.fresh_provider_context_tokens(), Some(185));
        session.add_message(ChatMessage::new("assistant".into(), "local reply".into()));
        assert_eq!(session.fresh_provider_context_tokens(), None);

        record_reply(&mut session);
        session.start_stream().unwrap();
        session.finish_stream_with_error("request failed before a reply".into());
        assert_eq!(session.fresh_provider_context_tokens(), None);
    }

    #[tokio::test]
    async fn committed_owner_tracks_inserts_replacements_and_removals_without_strong_refs() {
        let store = create_sessions_map();
        let first = registered_session("owner");
        let first_weak = Arc::downgrade(&first);
        let strong_count = Arc::strong_count(&first);
        store.write().await.insert("owner".into(), first.clone());
        assert_eq!(Arc::strong_count(&first), strong_count + 1); // registry map only
        assert!(store.is_committed_owner("owner", &first));
        assert!(store
            .committed_session("owner")
            .is_some_and(|s| Arc::ptr_eq(&s, &first)));

        let first_guard = store.owner_guard("owner").unwrap();
        assert!(first_guard.is_owner(&first));
        assert!(first_guard.is_weak_owner(&first_weak));
        assert_eq!(Arc::strong_count(&first), strong_count + 1);
        drop(first_guard);

        let second = registered_session("owner");
        {
            let mut map = store.write().await;
            map.insert("owner".into(), second.clone());
        }
        assert!(!store.is_committed_owner("owner", &first));
        assert!(store.is_committed_owner("owner", &second));
        assert!(store.owner_guard("owner").unwrap().is_owner(&second));

        {
            let mut map = store.write().await;
            assert!(map.remove_if_owner("owner", &first).is_none());
            assert!(map.remove_if_owner("owner", &second).is_some());
        }
        assert!(store.owner_guard("owner").is_none());
        assert!(store.committed_session("owner").is_none());
    }

    #[tokio::test]
    async fn owner_guard_serializes_same_chat_but_not_unrelated_chat_mutations() {
        let store = create_sessions_map();
        let a = registered_session("a");
        let b = registered_session("b");
        {
            let mut map = store.write().await;
            map.insert("a".into(), a.clone());
            map.insert("b".into(), b.clone());
        }

        let guard = store.owner_guard("a").unwrap();
        assert!(guard.is_owner(&a));
        let mut map = store.write().await;
        map.insert("b".into(), registered_session("b"));
        // The write guard commits all modified slots on drop, but does not wait on A's read pin.
        drop(map);
        assert!(store.is_committed_owner("b", store.committed_session("b").as_ref().unwrap()));
        drop(guard);

        let guard = store.owner_guard("a").unwrap();
        let replacement = registered_session("a");
        let store_for_writer = store.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut map = futures::executor::block_on(store_for_writer.write());
            map.insert("a".into(), replacement.clone());
            drop(map);
            done_tx.send(replacement).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(done_rx.try_recv().is_err());
        assert!(guard.is_owner(&a));
        drop(guard);
        let replacement = done_rx.recv().unwrap();
        writer.join().unwrap();
        assert!(store.is_committed_owner("a", &replacement));
    }

    fn make_session() -> ChatSession {
        let mut session = ChatSession::new("test-chat".to_string());
        session.test_queue_capacity = Some(max_queue_size());
        session
    }

    #[test]
    fn new_sessions_accept_commands_and_deliveries_beyond_retired_count_caps() {
        let mut session = ChatSession::new("unlimited-counts".into());
        assert!(session.test_queue_capacity.is_none());
        session.start_stream().unwrap();
        session.active_compression_attempt = Some(1);
        for index in 0..150 {
            assert_eq!(
                session.enqueue_accepted_command(CommandRequest {
                    author: None,
                    native_approval_guard: None,
                    supervision_guard: None,
                    client_request_id: format!("command-{index}"),
                    priority: false,
                    command: ChatCommand::SetParams {
                        patch: json!({"temperature": 0.2})
                    },
                }),
                EnqueueCommandOutcome::Accepted
            );
            assert_eq!(
                session
                    .enqueue_delivery(delivery_fixture(
                        &format!("delivery-{index}"),
                        PushMode::WhenIdle
                    ))
                    .unwrap(),
                DeliveryOutcome::Queued
            );
        }
        assert_eq!(session.command_queue.len(), 150);
        assert_eq!(session.pending_deliveries.len(), 150);
    }

    #[test]
    fn execution_origin_stop_survives_turn_flag_reset() {
        let mut session = make_session();
        session.begin_execution_origin();
        let origin = session.execution_abort.clone();
        session.abort_stream();
        session.abort_flag.store(false, Ordering::SeqCst);
        session.user_interrupt_flag.store(false, Ordering::SeqCst);
        assert!(origin.load(Ordering::SeqCst));
        session.begin_execution_origin();
        assert!(!session.execution_abort.load(Ordering::SeqCst));
        assert!(!Arc::ptr_eq(&origin, &session.execution_abort));
        assert!(origin.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn stale_execution_stop_does_not_cancel_the_next_execution() {
        let mut session = make_session();
        session.begin_execution_origin();
        let stale = session.execution_cancellation.clone();
        session.begin_execution_origin();
        let current = session.execution_cancellation.clone();
        stale.cancel();
        assert!(stale.is_cancelled());
        assert!(!current.is_cancelled());
        let stopped = current.cancelled();
        tokio::pin!(stopped);
        assert!(futures::poll!(&mut stopped).is_pending());
        session.abort_stream();
        stopped.await;
    }

    #[test]
    fn execution_origin_later_stop_does_not_cancel_earlier_background_work() {
        let mut session = make_session();
        session.begin_execution_origin();
        let earlier = session.execution_abort.clone();
        session.begin_execution_origin();
        let current = session.execution_abort.clone();
        session.abort_stream();
        assert!(current.load(Ordering::SeqCst));
        assert!(!earlier.load(Ordering::SeqCst));
        session.abort_flag.store(false, Ordering::SeqCst);
        session.begin_execution_origin();
        let closing = session.execution_abort.clone();
        session.close_event_channel();
        assert!(closing.load(Ordering::SeqCst));
        assert!(!earlier.load(Ordering::SeqCst));
    }

    #[test]
    fn execution_origin_preserves_stop_before_context_construction() {
        let mut session = make_session();
        session.abort_stream();
        session.begin_execution_origin();
        let origin = session.execution_abort.clone();
        session.start_stream().unwrap();
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        assert!(origin.load(Ordering::SeqCst));
    }

    #[test]
    fn tool_and_process_publication_scrubs_urls_without_rewriting_other_messages() {
        let mut session = make_session();
        let secret_url = "https://user:FAKE@host/repo?q=1";
        let mut tool = ChatMessage::new(
            "tool".into(),
            json!({"output": secret_url, "path": "/home/test/file"}).to_string(),
        );
        tool.tool_call_id = "call".into();
        tool.tool_failed = Some(true);
        session.add_message(tool);
        let published = &session.messages[0];
        let output: serde_json::Value =
            serde_json::from_str(&published.content.content_text_only()).unwrap();
        assert_eq!(output["output"], "https://host/repo?q=1");
        assert_eq!(output["path"], "/home/test/file");
        assert_eq!(published.tool_failed, Some(true));
        assert_eq!(published.tool_call_id, "call");

        let process = event(
            EventSubkind::SystemNotice,
            "exec.subscribe",
            json!({"line": secret_url}),
            secret_url.to_string(),
        );
        session
            .enqueue_delivery(PendingDelivery::new(
                vec![process],
                PushMode::Append,
                "exec.subscribe",
                false,
            ))
            .unwrap();
        let published_event = session
            .messages
            .iter()
            .find(|message| message.role == "event")
            .unwrap();
        assert_eq!(
            published_event.extra["event"]["payload"]["line"],
            "https://host/repo?q=1"
        );
        let serialized = serde_json::to_string(&session.messages).unwrap();
        assert!(!serialized.contains("FAKE"));
        assert!(serialized.contains("https://host/repo?q=1"));

        let mut assistant = ChatMessage::new("assistant".into(), "ordinary".into());
        assistant.thinking_blocks = Some(vec![json!({"signature": secret_url})]);
        session.add_message(assistant);
        session.add_message(ChatMessage::new("user".into(), secret_url.into()));
        let assistant = &session.messages[session.messages.len() - 2];
        assert_eq!(
            assistant.thinking_blocks.as_ref().unwrap()[0]["signature"],
            secret_url
        );
        assert_eq!(
            session.messages.last().unwrap().content.content_text_only(),
            secret_url
        );
    }

    #[test]
    fn queued_sends_never_merge_or_cancel_the_running_turn() {
        let mut session = make_session();
        session.add_message(ChatMessage {
            message_id: "original-user".into(),
            role: "user".into(),
            content: ChatContent::SimpleText("first".into()),
            ..Default::default()
        });
        session.start_stream().unwrap();
        session.turn_depth = 1;
        for id in ["second", "third"] {
            crate::chat::enqueue_test_send(
                &mut session,
                crate::chat::queued_user_message(id, json!({"content": id})),
            );
        }
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        assert!(session.draft_message.is_some());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session
                .command_queue
                .iter()
                .map(|request| request.client_request_id.as_str())
                .collect::<Vec<_>>(),
            ["second", "third"]
        );
        assert!(
            session.has_queued_settings_pin("second") && session.has_queued_settings_pin("third")
        );
        assert_eq!(
            session.enqueue_command(crate::chat::queued_user_message(
                "raw",
                json!({"content": "raw"})
            )),
            EnqueueCommandOutcome::Rejected
        );
        assert_eq!(session.command_queue.len(), 2);
    }

    #[test]
    fn queued_send_preserves_thinking_and_yields_only_after_all_tool_results() {
        let mut session = make_session();
        session.add_message(ChatMessage {
            role: "user".into(),
            content: ChatContent::SimpleText("first".into()),
            ..Default::default()
        });
        session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::AppendReasoning {
            text: " ".into(),
        }]);
        let draft = session.draft_message.clone().unwrap();
        crate::chat::enqueue_test_send(
            &mut session,
            crate::chat::queued_user_message("next", json!({"content": "next"})),
        );
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        assert_eq!(
            session.draft_message.as_ref().unwrap().reasoning_content,
            draft.reasoning_content
        );
        assert!(!session.yield_to_queued_commands_at_boundary());
        session.draft_message = None;
        session.add_message(ChatMessage {
            role: "assistant".into(), tool_calls: Some(vec![
                serde_json::from_value(json!({"id":"a", "type":"function", "function":{"name":"cat", "arguments":"{}"}})).unwrap(),
                serde_json::from_value(json!({"id":"b", "type":"function", "function":{"name":"cat", "arguments":"{}"}})).unwrap(),
            ]), ..draft
        });
        session.add_message(ChatMessage {
            role: "tool".into(),
            tool_call_id: "a".into(),
            content: ChatContent::SimpleText("a result".into()),
            ..Default::default()
        });
        assert!(!session.yield_to_queued_commands_at_boundary());
        session.add_message(ChatMessage {
            role: "tool".into(),
            tool_call_id: "b".into(),
            content: ChatContent::SimpleText("b result".into()),
            ..Default::default()
        });
        assert!(session.yield_to_queued_commands_at_boundary());
        assert_eq!(session.messages[1].tool_calls.as_ref().unwrap().len(), 2);
        assert_eq!(session.runtime.state, SessionState::Idle);
    }

    #[test]
    fn priority_send_yields_only_at_a_closed_tool_window_never_into_one() {
        fn assistant_call(id: &str, name: &str) -> ChatMessage {
            ChatMessage {
                role: "assistant".into(),
                tool_calls: Some(vec![serde_json::from_value(json!({
                    "id": id, "type": "function", "function": {"name": name, "arguments": "{}"}
                }))
                .unwrap()]),
                ..Default::default()
            }
        }
        fn tool_result(id: &str) -> ChatMessage {
            ChatMessage {
                role: "tool".into(),
                tool_call_id: id.into(),
                content: ChatContent::SimpleText("result".into()),
                ..Default::default()
            }
        }
        for (history, closes_with) in [
            (vec![assistant_call("call_123", "cat")], Some("call_123")),
            (
                vec![
                    assistant_call("call_reused", "cat"),
                    tool_result("call_reused"),
                    ChatMessage::new("user".into(), "second".into()),
                    assistant_call("call_reused", "cat"),
                ],
                Some("call_reused"),
            ),
            (
                vec![assistant_call("srvtoolu_123", "web_search")],
                Some("srvtoolu_123"),
            ),
        ] {
            let mut session = make_session();
            session.add_message(ChatMessage::new("user".into(), "hello".into()));
            for message in history {
                session.add_message(message);
            }
            session.runtime.state = SessionState::ExecutingTools;
            session.wait_tool_window_active = true;
            crate::chat::enqueue_test_send(
                &mut session,
                crate::chat::queued_user_message(
                    "priority",
                    json!({"content": "urgent", "priority": true}),
                ),
            );
            assert!(!session.abort_flag.load(Ordering::SeqCst));
            assert!(!session.yield_to_queued_commands_at_boundary());
            assert_eq!(session.messages.last().unwrap().role, "assistant");
            if let Some(id) = closes_with {
                session.add_message(tool_result(id));
            }
            assert!(session.yield_to_queued_commands_at_boundary());
            assert!(session
                .messages
                .iter()
                .all(|m| m.content.content_text_only() != "urgent"));
            assert_eq!(session.command_queue.len(), 1);
        }
    }

    fn question_set(tool_call_id: &str) -> PendingQuestionSet {
        PendingQuestionSet {
            tool_call_id: tool_call_id.to_string(),
            questions: vec![
                PendingQuestion {
                    id: "yes".into(),
                    question_type: "yes_no".into(),
                    text: "Continue?".into(),
                    options: None,
                },
                PendingQuestion {
                    id: "one".into(),
                    question_type: "single_select".into(),
                    text: "Pick one".into(),
                    options: Some(vec!["a".into(), "b".into()]),
                },
                PendingQuestion {
                    id: "many".into(),
                    question_type: "multi_select".into(),
                    text: "Pick many".into(),
                    options: Some(vec!["a".into(), "b".into(), "c".into()]),
                },
                PendingQuestion {
                    id: "text".into(),
                    question_type: "free_text".into(),
                    text: "Explain".into(),
                    options: None,
                },
            ],
            asked_at_ms: 1,
            status: PendingQuestionStatus::Pending,
            answers: Vec::new(),
            resolution_id: None,
            response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
            response: None,
            turn_client: None,
        }
    }

    #[test]
    fn a_question_set_records_only_a_bounded_turn_client() {
        let fits = "c".repeat(refact_chat_api::MAX_CLIENT_MESSAGE_ID_CHARS);
        for (client, recorded) in [
            (fits.clone(), Some(fits.as_str())),
            (format!("{fits}c"), None),
            ("voice\nanswer".to_string(), None),
        ] {
            let mut session = ChatSession::new("bounded-turn-client".into());
            session.turn_client = Some(client.clone());
            session
                .register_pending_questions(question_set("ask"))
                .unwrap();
            assert_eq!(session.question_origin("ask"), recorded);
        }
    }

    #[test]
    fn an_oversized_answer_id_keeps_the_follow_up_question_within_the_checkpoint_budget() {
        let id = "r".repeat(600 * 1024);
        let mut session = ChatSession::new("oversized-answer-id".into());
        session
            .register_pending_questions(question_set("first"))
            .unwrap();
        session
            .answer_pending_questions("first", valid_question_answers(), id.clone())
            .unwrap();
        session.turn_client = Some(id);
        session
            .register_pending_questions(question_set("second"))
            .unwrap();
        assert_eq!(session.question_origin("second"), None);
        session.ui_checkpoint().unwrap();
    }

    fn valid_question_answers() -> Vec<QuestionAnswer> {
        vec![
            QuestionAnswer {
                id: "text".into(),
                answer: json!("because"),
            },
            QuestionAnswer {
                id: "many".into(),
                answer: json!(["b", "a", "b"]),
            },
            QuestionAnswer {
                id: "one".into(),
                answer: json!("a"),
            },
            QuestionAnswer {
                id: "yes".into(),
                answer: json!(true),
            },
        ]
    }

    #[test]
    fn pending_questions_validate_all_types_and_normalize_multi_select() {
        let mut session = make_session();
        session
            .register_pending_questions(question_set("ask-types"))
            .unwrap();
        assert!(session
            .answer_pending_questions("ask-types", valid_question_answers(), "r1".into())
            .unwrap());
        let set = &session.pending_questions[0];
        assert_eq!(set.status, PendingQuestionStatus::Answered);
        assert_eq!(
            set.answers
                .iter()
                .find(|answer| answer.id == "many")
                .unwrap()
                .answer,
            json!(["a", "b"])
        );
        assert!(!session
            .answer_pending_questions("ask-types", valid_question_answers(), "r1".into())
            .unwrap());
    }

    #[test]
    fn question_responses_preserve_dispositions_comments_and_retry_identity() {
        use refact_chat_api::{QuestionResponse, QuestionResponseItem, QuestionResponseValue};
        let mut session = make_session();
        session
            .register_pending_questions(question_set("response"))
            .unwrap();
        let mut response = QuestionResponse {
            answers: vec![
                QuestionResponseItem {
                    id: "one".into(),
                    value: QuestionResponseValue::Custom {
                        answer: "neither".into(),
                    },
                    explanation: "context".into(),
                },
                QuestionResponseItem {
                    id: "many".into(),
                    value: QuestionResponseValue::Answered {
                        answer: json!([]),
                    },
                    explanation: String::new(),
                },
                QuestionResponseItem {
                    id: "yes".into(),
                    value: QuestionResponseValue::Skipped,
                    explanation: String::new(),
                },
                QuestionResponseItem {
                    id: "text".into(),
                    value: QuestionResponseValue::Answered {
                        answer: json!("verbatim\ntext"),
                    },
                    explanation: String::new(),
                },
            ],
            overall_comments: "overall context".into(),
        };
        let encoded = serde_json::to_value(&response).unwrap();
        assert_eq!(
            serde_json::from_value::<QuestionResponse>(encoded).unwrap(),
            response
        );
        assert!(session
            .submit_question_response("response", 2, response.clone(), "r".into())
            .is_err());
        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
        assert!(session
            .submit_question_response("response", 1, response.clone(), "r".into())
            .unwrap());
        response.answers.reverse();
        assert!(!session
            .submit_question_response("response", 1, response.clone(), "retry".into())
            .unwrap());
        response.overall_comments.push('!');
        assert!(session
            .submit_question_response("response", 1, response, "other".into())
            .is_err());
        assert!(session
            .answer_pending_questions("response", valid_question_answers(), "old-client".into())
            .is_err());
        let saved = serde_json::to_string(&session.pending_questions[0]).unwrap();
        let restored: PendingQuestionSet = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.response, session.pending_questions[0].response);
        assert!(session.rollback_answered_questions("response", "r", None));
        assert!(session.pending_questions[0].response.is_none());
    }

    #[test]
    fn question_responses_reject_missing_duplicate_and_invalid_typed_values_atomically() {
        use refact_chat_api::{QuestionResponse, QuestionResponseItem, QuestionResponseValue};
        let mut session = make_session();
        session
            .register_pending_questions(question_set("invalid-response"))
            .unwrap();
        let base = QuestionResponse {
            answers: valid_question_answers()
                .into_iter()
                .map(|item| QuestionResponseItem {
                    id: item.id,
                    value: QuestionResponseValue::Answered {
                        answer: item.answer,
                    },
                    explanation: String::new(),
                })
                .collect(),
            overall_comments: String::new(),
        };
        let mut missing = base.clone();
        missing.answers.pop();
        let mut duplicate = base.clone();
        duplicate.answers[0].id = duplicate.answers[1].id.clone();
        let mut invalid = base.clone();
        invalid.answers[2].value = QuestionResponseValue::Answered {
            answer: json!("not-an-option"),
        };
        let mut empty = base.clone();
        empty.answers[0].value = QuestionResponseValue::Custom {
            answer: "  ".into(),
        };
        for response in [missing, duplicate, invalid, empty] {
            assert!(session
                .submit_question_response("invalid-response", 1, response, "r".into())
                .is_err());
            assert_eq!(
                session.pending_questions[0].status,
                PendingQuestionStatus::Pending
            );
            assert!(session.pending_questions[0].answers.is_empty());
        }
        let all_skipped = QuestionResponse {
            answers: base
                .answers
                .into_iter()
                .map(|mut item| {
                    item.value = QuestionResponseValue::Skipped;
                    item
                })
                .collect(),
            overall_comments: "decide for me".into(),
        };
        assert!(session
            .submit_question_response("invalid-response", 1, all_skipped, "r".into())
            .unwrap());
    }

    #[test]
    fn registered_questions_reach_subscribers_in_the_next_snapshot() {
        let mut session = make_session();
        let mut rx = session.subscribe();

        session
            .register_pending_questions(question_set("ask-live"))
            .unwrap();
        let snapshot = session.snapshot();
        session.emit(snapshot);

        let envelope: EventEnvelope =
            serde_json::from_str(rx.try_recv().unwrap().as_str()).unwrap();
        match envelope.event {
            ChatEvent::Snapshot {
                pending_questions, ..
            } => {
                assert_eq!(pending_questions.len(), 1);
                assert_eq!(pending_questions[0].tool_call_id, "ask-live");
                assert_eq!(pending_questions[0].status, PendingQuestionStatus::Pending);
            }
            _ => panic!("expected a Snapshot event carrying pending questions"),
        }
    }

    #[test]
    fn pending_questions_reject_invalid_answers_without_mutating_or_user_message() {
        let mut session = make_session();
        session
            .register_pending_questions(question_set("ask-invalid"))
            .unwrap();
        let mut answers = valid_question_answers();
        answers.push(QuestionAnswer {
            id: "unknown".into(),
            answer: json!(true),
        });
        assert!(session
            .answer_pending_questions("ask-invalid", answers, "r1".into())
            .is_err());
        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
        assert!(session.messages.is_empty());

        let mut invalid_options = question_set("ask-options");
        invalid_options.questions[1].options = Some(Vec::new());
        assert!(session.register_pending_questions(invalid_options).is_err());
    }

    #[test]
    fn pending_questions_preserve_tool_id_and_cancel_pending_only() {
        let mut session = make_session();
        session
            .register_pending_questions(question_set("ask-once"))
            .unwrap();
        session
            .answer_pending_questions("ask-once", valid_question_answers(), "r1".into())
            .unwrap();
        assert!(session
            .register_pending_questions(question_set("ask-once"))
            .is_err());
        assert!(!session.cancel_pending_questions());

        session
            .register_pending_questions(question_set("ask-cancel"))
            .unwrap();
        assert!(session.cancel_pending_questions());
        assert_eq!(
            session.pending_questions[1].status,
            PendingQuestionStatus::Cancelled
        );
        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Answered
        );
    }

    #[test]
    fn rollback_answered_questions_restores_pending_and_removes_staged_message() {
        let mut session = make_session();
        session
            .register_pending_questions(question_set("ask-rollback"))
            .unwrap();
        assert!(session
            .answer_pending_questions("ask-rollback", valid_question_answers(), "r1".into())
            .unwrap());
        let staged = ChatMessage {
            message_id: "staged-answer".into(),
            role: "user".into(),
            content: ChatContent::SimpleText("answer".into()),
            ..Default::default()
        };
        session.add_message(staged);
        let keeper = ChatMessage {
            message_id: "keeper".into(),
            role: "user".into(),
            content: ChatContent::SimpleText("earlier".into()),
            ..Default::default()
        };
        session.add_message(keeper);

        assert!(session.rollback_answered_questions("ask-rollback", "r1", Some("staged-answer")));

        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
        assert!(session.pending_questions[0].answers.is_empty());
        assert_eq!(session.pending_questions[0].resolution_id, None);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].message_id, "keeper");

        assert!(session
            .answer_pending_questions("ask-rollback", valid_question_answers(), "r2".into())
            .unwrap());
        assert_eq!(
            session.pending_questions[0].resolution_id.as_deref(),
            Some("r2")
        );
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn rollback_answered_questions_ignores_other_resolution_or_status() {
        let mut session = make_session();
        session
            .register_pending_questions(question_set("ask-mismatch"))
            .unwrap();
        assert!(!session.rollback_answered_questions("ask-mismatch", "r1", None));
        session
            .answer_pending_questions("ask-mismatch", valid_question_answers(), "r1".into())
            .unwrap();
        assert!(!session.rollback_answered_questions("ask-mismatch", "other", None));
        assert!(!session.rollback_answered_questions("ask-unknown", "r1", None));
        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Answered
        );
    }

    #[test]
    fn pending_question_resolved_history_is_bounded() {
        let mut session = make_session();
        for index in 0..65 {
            let id = format!("ask-{index}");
            session
                .register_pending_questions(question_set(&id))
                .unwrap();
            session
                .answer_pending_questions(&id, valid_question_answers(), format!("r-{index}"))
                .unwrap();
        }
        assert_eq!(session.pending_questions.len(), 64);
        assert_eq!(session.pending_questions[0].tool_call_id, "ask-1");
    }

    fn turn_memory_catalog() -> Arc<refact_runtime_api::ToolCatalogSnapshot> {
        let tools = (0..8)
            .map(|index| refact_tool_api::ToolDesc {
                name: format!("turn_memory_tool_{index}"),
                experimental: false,
                allow_parallel: true,
                description: "descriptor".repeat(256),
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
                display_name: format!("Turn memory tool {index}"),
                source: refact_tool_api::ToolSource {
                    source_type: refact_tool_api::ToolSourceType::Builtin,
                    config_path: String::new(),
                },
            })
            .collect::<Vec<_>>();
        let names = tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>();
        Arc::new(refact_runtime_api::ToolCatalogSnapshot {
            intent: refact_runtime_api::ToolCatalogIntent::Policy,
            index: refact_runtime_api::ToolRegistryIndex {
                tools,
                mcp_lazy_mode: false,
                mcp_total_count: 0,
                mcp_tool_index: Vec::new(),
            },
            policy: Vec::new(),
            aliases: refact_tool_api::build_registry_from_names(&names),
            mode_scope: None,
            chat_mcp: None,
        })
    }

    fn install_turn_memory_state(session: &mut ChatSession) {
        session.last_prompt_messages = vec![ChatMessage::new(
            "user".to_string(),
            "prepared prompt".repeat(16_384),
        )];
        session.tool_catalog = Some(turn_memory_catalog());
        session.turn_tool_pool = Some(refact_runtime_api::TurnToolPool::new(()));
    }

    fn assert_turn_memory_released(session: &ChatSession) {
        assert!(session.last_prompt_messages.is_empty());
        assert!(session.tool_catalog.is_none());
        assert!(session.turn_tool_pool.is_none());
    }

    struct TestClock {
        now: AtomicU64,
    }

    impl TestClock {
        fn new(now: u64) -> Self {
            Self {
                now: AtomicU64::new(now),
            }
        }
    }

    impl PerfClock for TestClock {
        fn now_us(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }
    }

    fn install_perf_recorder() -> (perf_diagnostics::TestRecorderGuard, Arc<MemoryPerfSink>) {
        let sink = Arc::new(MemoryPerfSink::new());
        let recorder = Arc::new(PerfRecorder::with_salt(
            Arc::new(TestClock::new(0)),
            sink.clone(),
            [9; 32],
        ));
        (perf_diagnostics::install_test_recorder(recorder), sink)
    }

    fn delivery_fixture(id: &str, push: PushMode) -> PendingDelivery {
        PendingDelivery::with_id(
            id,
            vec![event(
                EventSubkind::CancellationNote,
                "test",
                json!({}),
                id.to_string(),
            )],
            push,
            "test",
            true,
        )
    }

    #[test]
    fn delivery_goal_purge_preserves_unrelated_landed_wake() {
        for reverse in [false, true] {
            let mut session = make_session();
            let mut sources = vec!["chat.goal_monitor", "process.subscribe"];
            if reverse {
                sources.reverse();
            }
            for source in sources {
                let mut delivery = delivery_fixture(source, PushMode::Append);
                delivery.source = source.into();
                delivery.wake = true;
                session.enqueue_delivery(delivery).unwrap();
            }
            session.purge_goal_generated_wakes();
            assert_eq!(session.delivery_wake_sources, HashSet::from(["external"]));
            assert_eq!(session.messages.len(), 2);
        }
        let mut session = make_session();
        let mut delivery = delivery_fixture("goal", PushMode::Append);
        delivery.source = "chat.goal_verifier".into();
        delivery.wake = true;
        session.enqueue_delivery(delivery).unwrap();
        session.purge_goal_generated_wakes();
        assert!(session.delivery_wake_sources.is_empty());
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn delivery_ttl_expires_pending_work_instead_of_landing_it_late() {
        let mut session = make_session();
        session.turn_depth = 1;
        let mut stale = delivery_fixture("stale", PushMode::WhenIdle);
        stale.expires_at_ms = Some(delivery_now_ms().saturating_sub(1));
        assert_eq!(
            session.enqueue_delivery(stale).unwrap(),
            DeliveryOutcome::Expired
        );
        assert_eq!(session.delivery_status("stale"), DeliveryStatus::Expired);
        assert!(session.pending_deliveries.is_empty());
        let mut soon = delivery_fixture("soon", PushMode::WhenIdle);
        soon.expires_at_ms = Some(delivery_now_ms() + 50);
        assert_eq!(
            session.enqueue_delivery(soon).unwrap(),
            DeliveryOutcome::Queued
        );
        assert_eq!(session.delivery_status("soon"), DeliveryStatus::Pending);
        let durable = delivery_fixture("durable", PushMode::WhenIdle);
        assert_eq!(
            session.enqueue_delivery(durable).unwrap(),
            DeliveryOutcome::Queued
        );
        std::thread::sleep(std::time::Duration::from_millis(60));
        session.turn_depth = 0;
        assert_eq!(
            session.drain_pending_deliveries(),
            (vec!["durable".into()], true)
        );
        assert_eq!(session.delivery_status("soon"), DeliveryStatus::Expired);
        assert_eq!(
            session.delivery_status("durable"),
            DeliveryStatus::Delivered
        );
        assert_eq!(session.delivery_status("never"), DeliveryStatus::Unknown);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session
                .enqueue_delivery(delivery_fixture("soon", PushMode::Append))
                .unwrap(),
            DeliveryOutcome::Duplicate,
            "a terminal delivery id cannot be reused after expiry"
        );
    }

    #[test]
    fn newer_delivery_supersedes_pending_deliveries_with_the_same_key() {
        let mut session = make_session();
        session.turn_depth = 1;
        for id in ["steer-1", "steer-2"] {
            let mut delivery = delivery_fixture(id, PushMode::WhenIdle);
            delivery.supersede_key = Some("steer:card-1".into());
            assert_eq!(
                session.enqueue_delivery(delivery).unwrap(),
                DeliveryOutcome::Queued
            );
        }
        let mut other = delivery_fixture("steer-other", PushMode::WhenIdle);
        other.supersede_key = Some("steer:card-2".into());
        session.enqueue_delivery(other).unwrap();
        assert_eq!(
            session.delivery_status("steer-1"),
            DeliveryStatus::Superseded
        );
        assert_eq!(session.delivery_status("steer-2"), DeliveryStatus::Pending);
        assert_eq!(session.pending_deliveries.len(), 2);
        session.turn_depth = 0;
        let (delivered, _) = session.drain_pending_deliveries();
        assert_eq!(
            delivered,
            vec!["steer-2".to_string(), "steer-other".to_string()]
        );
        assert_eq!(session.messages.len(), 2);
        let mut late = delivery_fixture("steer-3", PushMode::Append);
        late.supersede_key = Some("steer:card-1".into());
        assert_eq!(
            session.enqueue_delivery(late).unwrap(),
            DeliveryOutcome::Delivered,
            "a delivered predecessor is history, not something to retract"
        );
        assert_eq!(
            session.delivery_status("steer-2"),
            DeliveryStatus::Delivered
        );
    }

    #[test]
    fn delivery_supersession_only_drops_the_same_logical_stream() {
        let mut session = make_session();
        session.turn_depth = 1;
        let keyed = |id: &str, key: Option<&str>| {
            let mut delivery = delivery_fixture(id, PushMode::WhenIdle);
            delivery.supersede_key = key.map(str::to_string);
            delivery
        };
        for delivery in [
            keyed("steer-card-1-old", Some("agent_steer:T-1")),
            keyed("steer-card-2", Some("agent_steer:T-2")),
            keyed("plain-message", None),
            keyed("question", Some("planner_qna:Q-7")),
        ] {
            assert_eq!(
                session.enqueue_delivery(delivery).unwrap(),
                DeliveryOutcome::Queued
            );
        }

        assert_eq!(
            session
                .enqueue_delivery(keyed("steer-card-1-new", Some("agent_steer:T-1")))
                .unwrap(),
            DeliveryOutcome::Queued
        );

        assert_eq!(
            session.delivery_status("steer-card-1-old"),
            DeliveryStatus::Superseded
        );
        for survivor in ["steer-card-2", "plain-message", "question"] {
            assert_eq!(
                session.delivery_status(survivor),
                DeliveryStatus::Pending,
                "{survivor} is a different logical stream and must survive"
            );
        }

        assert_eq!(
            session
                .enqueue_delivery(keyed("keyless-later", None))
                .unwrap(),
            DeliveryOutcome::Queued
        );
        assert_eq!(
            session.delivery_status("plain-message"),
            DeliveryStatus::Pending,
            "a keyless delivery supersedes nothing"
        );

        session.turn_depth = 0;
        assert_eq!(
            session.drain_pending_deliveries().0,
            vec![
                "steer-card-2".to_string(),
                "plain-message".to_string(),
                "question".to_string(),
                "steer-card-1-new".to_string(),
                "keyless-later".to_string(),
            ]
        );
    }

    #[test]
    fn delivery_expiry_and_supersession_never_wake_the_recipient() {
        let mut session = make_session();
        session.turn_depth = 1;
        let mut soon = delivery_fixture("soon", PushMode::WhenIdle);
        soon.expires_at_ms = Some(delivery_now_ms() + 40);
        let mut old_steer = delivery_fixture("old-steer", PushMode::WhenIdle);
        old_steer.supersede_key = Some("agent_steer:T-1".into());
        let mut new_steer = delivery_fixture("new-steer", PushMode::WhenIdle);
        new_steer.supersede_key = Some("agent_steer:T-1".into());
        new_steer.expires_at_ms = Some(delivery_now_ms() + 40);
        for delivery in [soon, old_steer, new_steer] {
            assert!(delivery.wake);
            session.enqueue_delivery(delivery).unwrap();
        }
        assert_eq!(
            session.delivery_status("old-steer"),
            DeliveryStatus::Superseded
        );
        assert!(session.delivery_wake_sources.is_empty());

        std::thread::sleep(std::time::Duration::from_millis(60));
        session.turn_depth = 0;
        assert_eq!(
            session.drain_pending_deliveries(),
            (Vec::new(), false),
            "expiring and superseding must never wake the recipient"
        );
        assert!(session.delivery_wake_sources.is_empty());
        assert!(session.messages.is_empty());
        assert_eq!(session.delivery_status("soon"), DeliveryStatus::Expired);
        assert_eq!(
            session.delivery_status("new-steer"),
            DeliveryStatus::Expired
        );

        let mut expired_at_enqueue = delivery_fixture("stale", PushMode::Append);
        expired_at_enqueue.expires_at_ms = Some(delivery_now_ms().saturating_sub(1));
        assert_eq!(
            session.enqueue_delivery(expired_at_enqueue).unwrap(),
            DeliveryOutcome::Expired
        );
        assert!(session.delivery_wake_sources.is_empty());
        assert!(session.messages.is_empty());
    }

    #[test]
    fn delivery_status_reports_unknown_once_the_dropped_audit_is_evicted() {
        let mut session = make_session();
        let retention = crate::file_activity::settings().delivery_status_retention;
        session.dropped_deliveries = (0..retention)
            .map(|index| DeliveryStatusRecord {
                id: format!("dropped-{index}"),
                status: DeliveryStatus::Expired,
            })
            .collect();
        assert_eq!(
            session.delivery_status("dropped-0"),
            DeliveryStatus::Expired
        );

        session.merge_dropped_deliveries(vec![DeliveryStatusRecord {
            id: "newest".to_string(),
            status: DeliveryStatus::Superseded,
        }]);

        assert_eq!(session.dropped_deliveries.len(), retention);
        assert_eq!(
            session.delivery_status("dropped-0"),
            DeliveryStatus::Unknown,
            "an evicted record must report unknown, never a fabricated outcome"
        );
        assert_eq!(
            session.delivery_status("dropped-1"),
            DeliveryStatus::Expired
        );
        assert_eq!(
            session.delivery_status("newest"),
            DeliveryStatus::Superseded
        );
        assert_eq!(
            session.delivery_status("never-seen"),
            DeliveryStatus::Unknown
        );
    }

    #[test]
    fn delivery_restore_keeps_the_original_lifetime_and_tolerates_legacy_records() {
        let ttl_ms = crate::file_activity::settings()
            .delivery_default_ttl_secs
            .saturating_mul(1000);
        let now = delivery_now_ms();

        let mut stale = delivery_fixture("stale", PushMode::Append);
        stale.enqueued_at_ms = now.saturating_sub(ttl_ms + 1_000);
        stale.expires_at_ms = None;
        let mut fresh = delivery_fixture("fresh", PushMode::WhenIdle);
        fresh.enqueued_at_ms = now.saturating_sub(1_000);
        fresh.expires_at_ms = None;
        let mut legacy: PendingDelivery = serde_json::from_value(json!({
            "id": "legacy",
            "messages": [serde_json::to_value(event(
                EventSubkind::CancellationNote,
                "test",
                json!({}),
                "legacy".to_string(),
            ))
            .unwrap()],
        }))
        .unwrap();
        assert_eq!(legacy.enqueued_at_ms, 0);
        assert!(legacy.expires_at_ms.is_none());
        legacy.push = PushMode::WhenIdle;

        let mut session = make_session();
        session.turn_depth = 1;
        session.restore_pending_deliveries(vec![stale, fresh, legacy]);

        assert_eq!(session.delivery_status("stale"), DeliveryStatus::Expired);
        assert_eq!(session.delivery_status("fresh"), DeliveryStatus::Pending);
        assert_eq!(session.delivery_status("legacy"), DeliveryStatus::Pending);
        let restored = session
            .pending_deliveries
            .iter()
            .find(|pending| pending.id == "fresh")
            .unwrap();
        assert_eq!(
            restored.expires_at_ms,
            Some(restored.enqueued_at_ms.saturating_add(ttl_ms)),
            "a restart must not hand a restored delivery a fresh lifetime"
        );
    }

    #[test]
    fn delivery_huge_ttl_saturates_instead_of_expiring_immediately() {
        let mut session = make_session();
        session.turn_depth = 1;
        let mut forever = delivery_fixture("forever", PushMode::WhenIdle);
        forever.set_ttl_secs(u64::MAX);
        assert_eq!(forever.expires_at_ms, Some(u64::MAX));

        assert_eq!(
            session.enqueue_delivery(forever).unwrap(),
            DeliveryOutcome::Queued
        );
        assert_eq!(session.delivery_status("forever"), DeliveryStatus::Pending);
        session.turn_depth = 0;
        assert_eq!(session.drain_pending_deliveries().0, vec!["forever"]);
    }

    #[test]
    fn a_run_stop_keeps_other_deliveries_wakes_and_a_chat_stop_clears_them() {
        let mut session = make_session();
        let mut landed = delivery_fixture("landed", PushMode::Append);
        landed.wake = true;
        session.enqueue_delivery(landed).unwrap();
        session.turn_depth = 1;
        let mut queued = delivery_fixture("queued", PushMode::WhenIdle);
        queued.wake = true;
        session.enqueue_delivery(queued).unwrap();
        let sources = session.delivery_wake_sources.clone();
        assert!(!sources.is_empty());

        session.apply_run_abort();
        assert_eq!(session.delivery_wake_sources, sources);
        assert_eq!(session.pending_deliveries.len(), 1);
        assert!(session.pending_deliveries[0].wake);

        session.apply_priority_abort();
        assert!(session.delivery_wake_sources.is_empty());
        assert!(!session.pending_deliveries[0].wake);
    }

    #[test]
    fn a_run_stop_between_runs_does_not_hold_goal_pursuit() {
        let mut session = make_session();
        session.install_goal("agent", "keep going", true, GoalBudget::default());
        session.apply_run_abort();
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        assert!(
            !session.user_interrupt_flag.load(Ordering::SeqCst),
            "nothing latches a later nudge"
        );
        session.turn_depth = 1;
        session.apply_run_abort();
        assert!(
            session.abort_flag.load(Ordering::SeqCst),
            "a run in flight is told to stop"
        );
    }

    #[test]
    fn delivery_manual_abort_suppresses_existing_wakes_but_accepts_future_wake() {
        let mut session = make_session();
        let mut landed = delivery_fixture("landed", PushMode::Append);
        landed.wake = true;
        session.enqueue_delivery(landed).unwrap();
        session.turn_depth = 1;
        let mut queued = delivery_fixture("queued", PushMode::WhenIdle);
        queued.wake = true;
        session.enqueue_delivery(queued.clone()).unwrap();
        session.suppress_delivery_wakes();
        session.abort_stream();
        assert!(session.delivery_wake_sources.is_empty());
        assert_eq!(session.pending_deliveries.len(), 1);
        assert!(!session.pending_deliveries[0].wake);
        session.turn_depth = 0;
        assert_eq!(
            session.drain_pending_deliveries(),
            (vec!["queued".into()], false)
        );
        assert_eq!(session.messages.len(), 2);
        assert_eq!(
            session.enqueue_delivery(queued).unwrap(),
            DeliveryOutcome::Duplicate
        );
        assert!(session.delivery_wake_sources.is_empty());
        let mut future = delivery_fixture("future", PushMode::Append);
        future.wake = true;
        session.enqueue_delivery(future).unwrap();
        assert!(!session.delivery_wake_sources.is_empty());
    }

    #[test]
    fn deferred_job_refs_never_land_through_synchronous_paths() {
        let mut session = make_session();
        let mut delivery = PendingDelivery::with_id(
            "native-ref",
            vec![],
            PushMode::Append,
            "tool_job.completed",
            false,
        );
        delivery.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
            job_id: "job".into(),
            revision: 4,
            chat_id: session.chat_id.clone(),
            tool_call_id: "call".into(),
            tool_name: "cat".into(),
            model: "model".into(),
            turn_id: "turn".into(),
        });
        assert_eq!(
            session.enqueue_delivery(delivery.clone()).unwrap(),
            DeliveryOutcome::Queued
        );
        assert!(session.drain_pending_deliveries().0.is_empty());
        assert!(session.drain_pending_deliveries().0.is_empty());
        assert!(session.messages.is_empty());
        assert_eq!(session.pending_deliveries.len(), 1);
        let saved = serde_json::to_string(&session.pending_deliveries_for_snapshot()).unwrap();
        let mut restored = make_session();
        restored.restore_pending_deliveries(serde_json::from_str(&saved).unwrap());
        assert_eq!(restored.pending_deliveries.len(), 1);
        assert_eq!(
            restored.pending_deliveries[0].deferred_job,
            delivery.deferred_job
        );
        assert!(restored.drain_pending_deliveries().0.is_empty());
        assert!(restored.messages.is_empty());
    }

    #[test]
    fn delivery_post_tool_policies_and_ui_edits_preserve_protocol() {
        for push in [PushMode::Preempt, PushMode::Append, PushMode::WhenIdle] {
            let mut session = make_session();
            session.turn_depth = 1;
            session.start_stream().unwrap();
            session.emit_stream_delta(vec![DeltaOp::SetToolCalls {
                tool_calls: vec![json!({"id":"sleep","type":"function","function":{"name":"wait","arguments":"{\"target\":{\"kind\":\"duration\",\"duration_ms\":30000},\"description\":\"Wait briefly\"}"}})],
            }]);
            session.finish_stream_with_next_state(
                Some("tool_calls".into()),
                SessionState::ExecutingTools,
            );
            assert_eq!(
                session
                    .queue_post_tool_delivery(delivery_fixture("tick", push))
                    .unwrap(),
                DeliveryOutcome::Queued
            );
            let saved = serde_json::to_value(session.pending_deliveries_for_snapshot()).unwrap();
            assert_eq!(saved[0]["after_tool_call_id"], "sleep");
            assert!(!session
                .update_pending_delivery("tick", Some(PushMode::Preempt), false)
                .unwrap());
            assert!(session.drain_pending_deliveries().0.is_empty());
            assert!(!session.abort_flag.load(Ordering::SeqCst));
            session
                .update_pending_delivery("tick", Some(push), false)
                .unwrap();
            session.add_message(ChatMessage {
                role: "tool".into(),
                tool_call_id: "sleep".into(),
                content: ChatContent::SimpleText("slept".into()),
                ..Default::default()
            });
            if push == PushMode::WhenIdle {
                assert!(session.drain_pending_deliveries().0.is_empty());
                session.turn_depth = 0;
                session.set_runtime_state(SessionState::Idle, None);
            }
            assert_eq!(session.drain_pending_deliveries().0, vec!["tick"]);
            assert_eq!(session.messages[1].role, "tool");
            assert_eq!(session.messages[1].content.content_text_only(), "slept");
            assert!(session.pending_deliveries.is_empty());
        }
    }

    #[test]
    fn interruptible_wait_delivery_closes_window_before_fifo_release() {
        for push in [PushMode::Append, PushMode::WhenIdle] {
            for already_queued in [false, true] {
                let mut session = make_session();
                session.turn_depth = 1;
                session.start_stream().unwrap();
                session.emit_stream_delta(vec![DeltaOp::SetToolCalls {
                    tool_calls: vec![
                        json!({"id":"wait","type":"function","function":{"name":"wait","arguments":"{\"target\":{\"kind\":\"duration\",\"duration_ms\":30000},\"description\":\"Wait briefly\"}"}}),
                        json!({"id":"work","type":"function","function":{"name":"shell","arguments":"{}"}}),
                    ],
                }]);
                session.finish_stream_with_next_state(
                    Some("tool_calls".into()),
                    SessionState::ExecutingTools,
                );
                if already_queued {
                    session
                        .enqueue_delivery(delivery_fixture("first", push))
                        .unwrap();
                }
                session.begin_interruptible_wait();
                assert!(session.runtime.waiting_interruptible);
                assert_eq!(
                    serde_json::to_value(&session.runtime).unwrap()["waiting_interruptible"],
                    true
                );
                if !already_queued {
                    session
                        .enqueue_delivery(delivery_fixture("first", push))
                        .unwrap();
                }
                session
                    .enqueue_delivery(delivery_fixture("second", PushMode::Append))
                    .unwrap();
                assert!(session.wait_interrupt_flag.load(Ordering::SeqCst));
                assert!(!session.abort_flag.load(Ordering::SeqCst));
                assert!(!session.user_interrupt_flag.load(Ordering::SeqCst));
                session.end_interruptible_wait();
                assert!(!session.runtime.waiting_interruptible);
                for id in ["wait", "work"] {
                    session.add_message(ChatMessage {
                        role: "tool".into(),
                        tool_call_id: id.into(),
                        content: ChatContent::SimpleText("result".into()),
                        ..Default::default()
                    });
                    if id == "wait" {
                        assert!(session.drain_pending_deliveries().0.is_empty());
                    }
                }
                assert_eq!(
                    session.drain_pending_deliveries(),
                    (vec!["first".into(), "second".into()], true)
                );
                assert_eq!(session.drain_pending_deliveries(), (vec![], false));
                assert!(!session.wait_delivery_boundary);
                assert_eq!(
                    session
                        .messages
                        .iter()
                        .map(|m| m.role.as_str())
                        .collect::<Vec<_>>(),
                    vec!["assistant", "tool", "tool", "event", "event"]
                );
                session
                    .enqueue_delivery(delivery_fixture("later", PushMode::WhenIdle))
                    .unwrap();
                assert!(session.drain_pending_deliveries().0.is_empty());
            }
        }
    }

    #[test]
    fn queued_commands_yield_waits_only_after_sibling_results() {
        for arrival in ["natural", "before", "during", "after"] {
            let already_queued = arrival == "before";
            let mut session = make_session();
            session.turn_depth = 1;
            session.start_stream().unwrap();
            session.emit_stream_delta(vec![DeltaOp::SetToolCalls {
                tool_calls: vec![
                    json!({"id":"wait","type":"function","function":{"name":"wait","arguments":"{}"}}),
                    json!({"id":"work","type":"function","function":{"name":"shell","arguments":"{}"}}),
                ],
            }]);
            session.finish_stream_with_next_state(
                Some("tool_calls".into()),
                SessionState::ExecutingTools,
            );
            let request = CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "queued".into(),
                priority: !already_queued,
                command: ChatCommand::Regenerate {},
            };
            if already_queued {
                assert_eq!(
                    session.enqueue_command(request.clone()),
                    EnqueueCommandOutcome::Accepted
                );
            }
            session.begin_interruptible_wait();
            if matches!(arrival, "after" | "natural") {
                session.end_interruptible_wait();
            }
            if !already_queued && arrival != "natural" {
                assert_eq!(
                    session.enqueue_command(request),
                    EnqueueCommandOutcome::Accepted
                );
            }
            if !matches!(arrival, "after" | "natural") {
                assert!(session.wait_interrupt_flag.load(Ordering::SeqCst));
            }
            assert!(!session.abort_flag.load(Ordering::SeqCst));
            assert!(!session.user_interrupt_flag.load(Ordering::SeqCst));
            assert_eq!(session.messages[0].tool_calls.as_ref().unwrap().len(), 2);
            if !matches!(arrival, "after" | "natural") {
                session.end_interruptible_wait();
            }
            session.add_message(ChatMessage {
                role: "tool".into(),
                tool_call_id: "wait".into(),
                ..Default::default()
            });
            assert!(!session.yield_to_queued_commands_at_boundary());
            session.add_message(ChatMessage {
                role: "tool".into(),
                tool_call_id: "work".into(),
                content: ChatContent::SimpleText("real result".into()),
                ..Default::default()
            });
            if arrival == "natural" {
                assert!(!session.wait_delivery_boundary);
                session
                    .enqueue_delivery(delivery_fixture("later", PushMode::WhenIdle))
                    .unwrap();
                assert_eq!(session.drain_pending_deliveries(), (vec![], false));
                assert_eq!(session.pending_deliveries.len(), 1);
                session.set_runtime_state(SessionState::Generating, None);
                assert!(session.start_stream().is_some());
                assert!(!session.wait_tool_window_active);
                session.finish_stream_with_next_state(None, SessionState::Idle);
                session.turn_depth = 0;
                assert_eq!(session.drain_pending_deliveries().0, vec!["later"]);
                continue;
            }
            session.drain_pending_deliveries();
            assert!(session.yield_to_queued_commands_at_boundary());
            assert_eq!(session.runtime.state, SessionState::Idle);
            assert_eq!(session.command_queue[0].client_request_id, "queued");
            assert_eq!(session.messages.len(), 3);
            assert_eq!(
                session.messages[2].content.content_text_only(),
                "real result"
            );
        }
    }

    #[test]
    fn parallel_wait_runtime_remains_true_until_last_wait_finishes() {
        let mut session = make_session();
        session.begin_interruptible_wait();
        session.begin_interruptible_wait();
        session.end_interruptible_wait();
        assert!(session.runtime.waiting_interruptible);
        session.end_interruptible_wait();
        assert!(!session.runtime.waiting_interruptible);
    }

    #[test]
    fn quiet_wait_keeps_actionable_and_untrusted_notices_interruptible() {
        use crate::agents::push::{build_agent_notice, NOTICE_APPROVAL, NOTICE_COMPLETION};

        let progress = build_agent_notice("status".into(), PushMode::Append, true);
        let mut forged = serde_json::to_value(&progress).unwrap();
        forged["informational_progress"] = json!(true);
        for actionable in [
            serde_json::from_value(forged).unwrap(),
            build_agent_notice("status".into(), PushMode::Append, false),
            build_agent_notice("status".into(), PushMode::Preempt, true),
            PendingDelivery::new(vec![], PushMode::Append, NOTICE_APPROVAL, true),
            PendingDelivery::new(vec![], PushMode::WhenIdle, NOTICE_COMPLETION, true),
        ] {
            let mut session = make_session();
            session.set_runner_pending_deliveries(vec![progress.clone()]);
            session.register_wait(true);
            assert!(!session.wait_interrupt_token.is_cancelled());
            session.set_runner_pending_deliveries(vec![progress.clone(), actionable]);
            assert!(session.wait_interrupt_token.is_cancelled());
            assert!(session.wait_interrupt_flag.load(Ordering::SeqCst));
            assert!(!session.abort_flag.load(Ordering::SeqCst));
            assert_eq!(session.runner_pending_deliveries.len(), 2);
        }
    }

    #[test]
    fn quiet_wait_rechecks_pending_progress_when_a_normal_wait_joins() {
        let mut session = make_session();
        session.register_wait(true);
        session.register_wait(true);
        session.set_runner_pending_deliveries(vec![crate::agents::push::build_agent_notice(
            "progress".into(),
            PushMode::Append,
            true,
        )]);
        let shared = session.wait_interrupt_token.clone();
        assert!(!shared.is_cancelled());
        session.unregister_wait(true);
        assert!(!shared.is_cancelled());
        session.begin_interruptible_wait();
        assert!(shared.is_cancelled());
        session.end_interruptible_wait();
        session.unregister_wait(true);
        session.register_wait(true);
        assert!(!session.wait_interrupt_token.is_cancelled());
        assert!(!session.wait_interrupt_flag.load(Ordering::SeqCst));
    }

    #[test]
    fn all_child_notices_yield_wait_without_aborting_turn() {
        let mut session = make_session();
        session.turn_depth = 1;
        session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::SetToolCalls {
            tool_calls: vec![json!({"id":"wait-child","type":"function","function":{"name":"wait","arguments":"{}"}})],
        }]);
        session
            .finish_stream_with_next_state(Some("tool_calls".into()), SessionState::ExecutingTools);
        session.begin_interruptible_wait();
        let mut notice = delivery_fixture("child-notice", PushMode::Append);
        notice.source = crate::agents::push::NOTICE_PROGRESS.into();
        assert_eq!(
            session.enqueue_delivery(notice).unwrap(),
            DeliveryOutcome::Queued
        );
        assert!(session.wait_interrupt_flag.load(Ordering::SeqCst));
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        assert_eq!(session.pending_deliveries.len(), 1);
        session.pending_deliveries.clear();
        for source in [
            crate::agents::push::NOTICE_SPAWN,
            crate::agents::push::NOTICE_SIBLING,
            crate::agents::push::NOTICE_NOTICE,
            crate::agents::push::NOTICE_COMPLETION,
            crate::agents::push::NOTICE_ERROR,
        ] {
            let mut actionable = delivery_fixture(source, PushMode::Append);
            actionable.source = source.into();
            session.wait_interrupt_flag.store(false, Ordering::SeqCst);
            assert_eq!(
                session.enqueue_delivery(actionable).unwrap(),
                DeliveryOutcome::Queued
            );
            assert!(
                session.wait_interrupt_flag.load(Ordering::SeqCst),
                "{source}"
            );
            session
                .pending_deliveries
                .retain(|delivery| delivery.id != source);
        }
        session.wait_interrupt_flag.store(false, Ordering::SeqCst);
        let mut preempt = delivery_fixture("child-preempt", PushMode::Preempt);
        preempt.source = crate::agents::push::NOTICE_NOTICE.into();
        assert_eq!(
            session.enqueue_delivery(preempt).unwrap(),
            DeliveryOutcome::Queued
        );
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        assert!(session.wait_interrupt_flag.load(Ordering::SeqCst));
    }

    #[test]
    fn custody_rebind_preserves_runner_fence_without_laundering_history() {
        let mut session = make_session();
        session.add_message(ChatMessage::new("user".into(), "retained".into()));
        session
            .claim_runner("runner".into(), Arc::new(AtomicBool::new(false)))
            .unwrap();
        let meta = TaskMeta {
            task_id: "task".into(),
            role: "agents".into(),
            planner_chat_id: Some("new".into()),
            ..Default::default()
        };
        let version = session.trajectory_version;
        session.apply_custody_rebind(meta.clone(), Some("new".into()), Some("new".into()));
        assert!(session.trajectory_version > version);
        assert!(session.runner_history_unchanged());
        assert!(session.runner_owned_by(Some("runner")));
        session.messages[0].content = ChatContent::SimpleText("foreign".into());
        session.apply_custody_rebind(meta, Some("next".into()), Some("next".into()));
        assert!(!session.runner_history_unchanged());
    }

    #[test]
    fn interrupted_marker_blocks_delivery_and_stream_even_while_paused() {
        for state in [SessionState::Interrupted, SessionState::Paused] {
            let mut session = make_session();
            session.runtime.interruption = Some(refact_chat_api::BoardInterruption {
                condition: "stale_board_attempt/execution_replaced".into(),
                expected: Some("old".into()),
                actual: Some("new".into()),
                owner_chat_id: Some("planner".into()),
                at: "2026-01-01T00:00:00Z".into(),
            });
            session.set_runtime_state(state, None);
            assert_eq!(
                session
                    .enqueue_delivery(delivery_fixture("wake", PushMode::Preempt))
                    .unwrap(),
                DeliveryOutcome::Queued
            );
            assert!(session.drain_pending_deliveries().0.is_empty());
            assert!(session.messages.is_empty());
            assert!(session.start_stream().is_none());
            assert!(session
                .claim_runner("runner".into(), Arc::new(AtomicBool::new(false)))
                .is_err());
            assert_eq!(session.runtime.state, state);
            assert!(session.runtime.interruption.is_some());
        }
    }

    #[test]
    fn runner_timing_is_telemetry_not_history_authority() {
        let mut session = make_session();
        session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::SetToolCalls {
            tool_calls: vec![
                json!({"id":"call","type":"function","function":{"name":"cat","arguments":"{}"}}),
            ],
        }]);
        session.finish_stream_with_next_state(Some("tool_calls".into()), SessionState::Idle);
        session
            .claim_runner("runner".into(), Arc::new(AtomicBool::new(false)))
            .unwrap();
        assert!(session.stamp_tool_call_timing("call", Some(10), None));
        assert!(session.stamp_tool_call_timing("call", None, Some(20)));
        assert!(session.runner_history_unchanged());
        assert!(session.runner_owned_by(Some("runner")));
        assert!(!session.runner_owned_by(Some("stale")));
        session.messages[0].tool_calls.as_mut().unwrap()[0]
            .function
            .arguments = "foreign".into();
        session.messages[0].tool_calls.as_mut().unwrap()[0].completed_at_ms = None;
        assert!(!session.runner_history_unchanged());
        assert!(session.stamp_tool_call_timing("call", None, Some(40)));
        assert!(!session.runner_history_unchanged());
        session.messages[0].tool_calls.as_mut().unwrap()[0]
            .function
            .arguments = "{}".into();
        assert!(session.runner_history_unchanged());
        session.messages[0].content = ChatContent::SimpleText("foreign text".into());
        session.messages[0].tool_calls.as_mut().unwrap()[0].completed_at_ms = None;
        assert!(session.stamp_tool_call_timing("call", None, Some(50)));
        assert!(!session.runner_history_unchanged());
        session.messages[0].message_id.clear();
        let mut incoming = session.messages.clone();
        incoming[0].tool_calls.as_mut().unwrap()[0].started_at_ms = None;
        incoming[0].tool_calls.as_mut().unwrap()[0].completed_at_ms = None;
        session.mirror_runner_messages(incoming);
        let call = &session.messages[0].tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.started_at_ms, None);
        assert_eq!(call.completed_at_ms, None);
    }

    #[test]
    fn delivery_append_waits_for_stream_and_all_tool_results() {
        let mut session = make_session();
        session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::SetToolCalls {
            tool_calls: vec![
                json!({"id":"one","type":"function","function":{"name":"cat","arguments":"{}"}}),
                json!({"id":"two","type":"function","function":{"name":"cat","arguments":"{}"}}),
            ],
        }]);
        let delivery = delivery_fixture("append", PushMode::Append);
        assert_eq!(
            session.enqueue_delivery(delivery).unwrap(),
            DeliveryOutcome::Queued
        );
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        assert!(session.messages.is_empty());
        session
            .finish_stream_with_next_state(Some("tool_calls".into()), SessionState::ExecutingTools);
        assert!(session.drain_pending_deliveries().0.is_empty());
        for id in ["one", "two"] {
            session.add_message(ChatMessage {
                role: "tool".into(),
                tool_call_id: id.into(),
                content: ChatContent::SimpleText("result".into()),
                ..Default::default()
            });
            if id == "one" {
                assert!(session.drain_pending_deliveries().0.is_empty());
            }
        }
        assert_eq!(
            session.drain_pending_deliveries(),
            (vec!["append".to_string()], true)
        );
        assert_eq!(
            session
                .messages
                .iter()
                .map(|m| m.role.as_str())
                .collect::<Vec<_>>(),
            vec!["assistant", "tool", "tool", "event"]
        );
    }

    #[test]
    fn delivery_when_idle_waits_for_whole_turn_and_edits_apply_now() {
        let mut session = make_session();
        session.turn_depth = 1;
        session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "answer".into(),
        }]);
        session
            .enqueue_delivery(delivery_fixture("idle", PushMode::WhenIdle))
            .unwrap();
        session.finish_stream(Some("stop".into()));
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert!(session.drain_pending_deliveries().0.is_empty());
        session.turn_depth = 0;
        assert_eq!(session.drain_pending_deliveries().0, vec!["idle"]);
        session.start_stream().unwrap();
        session
            .enqueue_delivery(delivery_fixture("cancel", PushMode::Append))
            .unwrap();
        assert!(!session
            .update_pending_delivery("cancel", None, true)
            .unwrap());
        assert!(session.pending_deliveries.is_empty());
        session
            .enqueue_delivery(delivery_fixture("edit", PushMode::WhenIdle))
            .unwrap();
        assert!(session
            .update_pending_delivery("edit", Some(PushMode::Preempt), false)
            .unwrap());
        assert_eq!(session.drain_pending_deliveries().0, vec!["edit"]);
        assert!(session.draft_message.is_none());
        assert!(session.abort_flag.load(Ordering::SeqCst));
    }

    #[test]
    fn delivery_preempt_discards_draft_once_and_preserves_accepted_work() {
        let mut session = make_session();
        session.turn_depth = 1;
        session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "discard me".into(),
        }]);
        session
            .enqueue_delivery(delivery_fixture("b", PushMode::Append))
            .unwrap();
        session
            .enqueue_delivery(delivery_fixture("c", PushMode::WhenIdle))
            .unwrap();
        session.queue_post_tool_side_effect(event(
            EventSubkind::CancellationNote,
            "legacy",
            json!({}),
            "keep me",
        ));
        let capacity = max_pending_deliveries(&crate::file_activity::settings());
        for n in 2..capacity {
            assert_eq!(
                session
                    .enqueue_delivery(delivery_fixture(&format!("queued-{n}"), PushMode::WhenIdle))
                    .unwrap(),
                DeliveryOutcome::Queued
            );
        }
        assert_eq!(session.pending_deliveries.len(), capacity);
        let accepted = session.pending_deliveries.clone();
        let urgent = delivery_fixture("a", PushMode::Preempt);
        assert_eq!(
            session.enqueue_delivery(urgent.clone()).unwrap(),
            DeliveryOutcome::Delivered
        );
        let count = session.messages.len();
        let seq = session.event_seq;
        assert_eq!(
            session.enqueue_delivery(urgent).unwrap(),
            DeliveryOutcome::Duplicate
        );
        assert_eq!(session.event_seq, seq);
        assert_eq!(session.messages.len(), count);
        assert!(session.draft_message.is_none());
        assert_eq!(session.pending_deliveries, accepted);
        assert_eq!(session.post_tool_side_effects.len(), 1);
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|m| m.extra.get("delivery").is_none())
                .count(),
            1
        );
        assert_eq!(session.drain_pending_deliveries().0, vec!["b"]);
        session.turn_depth = 0;
        assert_eq!(
            session.drain_pending_deliveries().0,
            accepted
                .iter()
                .skip(1)
                .map(|delivery| delivery.id.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn delivery_thread_patch_is_validated_and_applied_only_at_boundary() {
        let mut session = make_session();
        session.thread.model = "old".into();
        session.start_stream().unwrap();
        let mut delivery = delivery_fixture("patch", PushMode::Append);
        delivery.thread_patch = Some(json!({"model": "new"}));
        session.enqueue_delivery(delivery).unwrap();
        assert_eq!(session.thread.model, "old");
        session.finish_stream(Some("stop".into()));
        session.drain_pending_deliveries();
        assert_eq!(session.thread.model, "new");
        let mut invalid = delivery_fixture("invalid", PushMode::Preempt);
        invalid.thread_patch = Some(json!({"model": 123}));
        let seq = session.event_seq;
        assert!(session.enqueue_delivery(invalid).is_err());
        assert_eq!(session.event_seq, seq);
    }

    #[test]
    fn delivery_full_and_invalid_rejections_have_no_side_effects() {
        for compressing in [false, true] {
            let mut session = make_session();
            session.add_message(ChatMessage::new("user".into(), "accepted prefix".into()));
            session.start_stream().unwrap();
            session.emit_stream_delta(vec![DeltaOp::AppendContent {
                text: "pending draft".into(),
            }]);
            if compressing {
                session.active_compression_attempt = Some(1);
            } else {
                session.set_planner_pause("held".into(), Some("planner".into()));
            }
            assert!(!session
                .delivery_envelope_boundary_open(&delivery_fixture("probe", PushMode::Preempt)));
            let capacity = max_pending_deliveries(&crate::file_activity::settings());
            assert!(capacity > 0);
            let mut first = delivery_fixture("0", PushMode::Append);
            first.supersede_key = Some("steering".into());
            assert_eq!(
                session.enqueue_delivery(first).unwrap(),
                DeliveryOutcome::Queued
            );
            for n in 1..capacity {
                assert_eq!(
                    session
                        .enqueue_delivery(delivery_fixture(&format!("{n}"), PushMode::Preempt))
                        .unwrap(),
                    DeliveryOutcome::Queued
                );
            }
            let accepted = session.pending_deliveries.clone();
            let prefix = serde_json::to_value(&session.messages).unwrap();
            let draft = serde_json::to_value(&session.draft_message).unwrap();
            let seq = session.event_seq;
            let version = session.trajectory_version;
            let activity = session.last_activity;
            for push in [PushMode::Append, PushMode::Preempt] {
                assert_eq!(
                    session.enqueue_delivery(delivery_fixture("overflow", push)),
                    Err("chat delivery queue is full".into())
                );
            }
            let mut empty = delivery_fixture("empty", PushMode::Preempt);
            empty.messages.clear();
            empty.supersede_key = Some("steering".into());
            assert_eq!(
                session.enqueue_delivery(empty),
                Err("delivery must contain at least one message".into())
            );
            assert_eq!(session.pending_deliveries, accepted);
            assert_eq!(session.delivery_status("overflow"), DeliveryStatus::Unknown);
            assert!(session.dropped_deliveries.is_empty());
            assert!(session.delivered_delivery_ids.is_empty());
            assert!(session.delivery_wake_sources.is_empty());
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), prefix);
            assert_eq!(serde_json::to_value(&session.draft_message).unwrap(), draft);
            assert_eq!(session.runtime.state, SessionState::Generating);
            assert!(!session.abort_flag.load(Ordering::SeqCst));
            assert!(!session.user_interrupt_flag.load(Ordering::SeqCst));
            assert_eq!(session.event_seq, seq);
            assert_eq!(session.trajectory_version, version);
            assert_eq!(session.last_activity, activity);
            assert!(session.drain_pending_deliveries().0.is_empty());
            assert_eq!(session.pending_deliveries, accepted);

            let mut replacement = delivery_fixture("replacement", PushMode::Preempt);
            replacement.supersede_key = Some("steering".into());
            let mut expired = replacement.clone();
            expired.id = "expired".into();
            expired.expires_at_ms = Some(0);
            assert_eq!(
                session.enqueue_delivery(expired).unwrap(),
                DeliveryOutcome::Expired
            );
            assert_eq!(session.pending_deliveries, accepted);
            assert_eq!(
                session.enqueue_delivery(replacement.clone()).unwrap(),
                DeliveryOutcome::Queued
            );
            assert_eq!(session.pending_deliveries.len(), capacity);
            assert_eq!(session.delivery_status("0"), DeliveryStatus::Superseded);
            assert_eq!(session.pending_deliveries.back().unwrap().id, "replacement");
            assert_eq!(
                session
                    .pending_deliveries
                    .iter()
                    .take(capacity - 1)
                    .cloned()
                    .collect::<Vec<_>>(),
                accepted.iter().skip(1).cloned().collect::<Vec<_>>()
            );
            let seq = session.event_seq;
            assert_eq!(
                session.enqueue_delivery(replacement).unwrap(),
                DeliveryOutcome::Duplicate
            );
            assert_eq!(session.event_seq, seq);
            assert!(!session
                .update_pending_delivery("replacement", None, true)
                .unwrap());
            assert_eq!(session.pending_deliveries.len(), capacity - 1);
            assert_eq!(
                session.delivery_status("replacement"),
                DeliveryStatus::Failed
            );
            assert_eq!(
                session
                    .enqueue_delivery(delivery_fixture("overflow", PushMode::Preempt))
                    .unwrap(),
                DeliveryOutcome::Queued
            );
            assert_eq!(session.pending_deliveries.len(), capacity);
            assert_eq!(session.delivery_status("overflow"), DeliveryStatus::Pending);
            assert_eq!(session.planner_paused(), !compressing);
            assert_eq!(session.active_compression_attempt, compressing.then_some(1));
        }
    }

    #[test]
    fn delivery_legacy_event_cannot_retroactively_change_provider_prefix() {
        let mut session = make_session();
        session.add_message(ChatMessage {
            role: "user".into(),
            content: ChatContent::SimpleText("hello".into()),
            ..Default::default()
        });
        let prefix = serde_json::to_value(&session.messages).unwrap();
        session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "answer".into(),
        }]);
        session.add_message(event(
            EventSubkind::CancellationNote,
            "legacy",
            json!({}),
            "notice",
        ));
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), prefix);
        assert_eq!(session.pending_deliveries_for_snapshot().len(), 1);
        let delivery_id = session.pending_deliveries[0].id.clone();
        session.finish_stream(Some("stop".into()));
        assert_eq!(
            session.drain_pending_deliveries().0,
            vec![delivery_id.clone()]
        );
        assert_eq!(
            delivery_id_of_message(session.messages.last().unwrap()),
            Some(delivery_id.as_str())
        );
        assert_eq!(
            session
                .messages
                .iter()
                .map(|m| m.role.as_str())
                .collect::<Vec<_>>(),
            vec!["user", "assistant", "event"]
        );
    }

    #[test]
    fn reprioritize_queued_command_is_idempotent_without_side_effects() {
        let mut session = make_session();
        session.command_queue.extend([
            CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "first".to_string(),
                priority: true,
                command: ChatCommand::Regenerate {},
            },
            CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "target".to_string(),
                priority: true,
                command: ChatCommand::Regenerate {},
            },
            CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "last".to_string(),
                priority: false,
                command: ChatCommand::Regenerate {},
            },
        ]);
        let last_activity = session.last_activity;
        let event_seq = session.event_seq;
        let mut events = session.subscribe();

        assert!(session.reprioritize_queued_command("target", true));

        assert_eq!(
            session
                .command_queue
                .iter()
                .map(|request| request.client_request_id.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "target", "last"]
        );
        assert_eq!(session.last_activity, last_activity);
        assert_eq!(session.event_seq, event_seq);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn promoting_user_message_interrupts_active_tools_and_preserves_request() {
        let mut session = make_session();
        session.runtime.state = SessionState::ExecutingTools;
        session.messages.push(ChatMessage {
            message_id: "assistant-with-tool".to_string(),
            role: "assistant".to_string(),
            tool_calls: Some(vec![ChatToolCall {
                id: "pending-tool".to_string(),
                index: Some(0),
                tool_type: "function".to_string(),
                function: ChatToolFunction {
                    name: "shell".to_string(),
                    arguments: "{}".to_string(),
                },
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        });
        let content = json!([
            {"type": "text", "text": "look"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,payload"}}
        ]);
        let attachments = vec![json!({"name": "image.png", "mime": "image/png"})];
        let context_files = vec![json!({"file_name": "context.md", "file_content": "details"})];
        session.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "promoted-request".to_string(),
            priority: false,
            command: ChatCommand::UserMessage {
                content: content.clone(),
                attachments: attachments.clone(),
                context_files: context_files.clone(),
                suppress_auto_enrichment: true,
                client_message_id: None,
                app_context_ids: Vec::new(),
            },
        });

        let prefix = serde_json::to_vec(&session.messages).unwrap();
        assert!(session.reprioritize_queued_command("promoted-request", true));

        assert_eq!(session.runtime.state, SessionState::Idle);
        assert!(session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert_cancelled_suffix(&session, 1, &prefix, &["pending-tool"]);
        let request = session.command_queue.front().unwrap();
        assert_eq!(request.client_request_id, "promoted-request");
        assert!(request.priority);
        match &request.command {
            ChatCommand::UserMessage {
                content: actual_content,
                attachments: actual_attachments,
                context_files: actual_context_files,
                suppress_auto_enrichment,
                ..
            } => {
                assert_eq!(actual_content, &content);
                assert_eq!(actual_attachments, &attachments);
                assert_eq!(actual_context_files, &context_files);
                assert!(*suppress_auto_enrichment);
            }
            command => panic!("expected user message, got {command:?}"),
        }
    }

    #[test]
    fn perf_diagnostics_partial_tool_decisions_preserve_pause_until_final_resolution() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, sink) = install_perf_recorder();
        let mut session = make_session();
        let paused_at = Instant::now();
        session.runtime.pause_reasons = vec![make_pause_reason("tc1"), make_pause_reason("tc2")];
        session.runtime.state = SessionState::Paused;
        let expected_ids = HashSet::from(["tc1".to_string(), "tc2".to_string()]);
        session.confirmation_paused_at = Some((paused_at, expected_ids.clone()));

        session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc1".to_string(),
            accepted: true,
        }]);

        assert_eq!(
            session.confirmation_paused_at,
            Some((paused_at, expected_ids))
        );
        assert!(sink
            .events()
            .iter()
            .all(|event| event.component != "tool.confirmation_wait"));

        session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc2".to_string(),
            accepted: false,
        }]);

        let events: Vec<_> = sink
            .events()
            .into_iter()
            .filter(|event| event.component == "tool.confirmation_wait")
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].item_count, Some(2));
        assert!(session.confirmation_paused_at.is_none());
    }

    #[test]
    fn abort_stream_preserves_surviving_queue_timestamps() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, _) = install_perf_recorder();
        let mut session = make_session();
        session.enqueue_accepted_command(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "queued".to_string(),
            priority: false,
            command: ChatCommand::Regenerate {},
        });

        session.abort_stream();

        assert!(session.command_enqueued_at.contains_key("queued"));
    }

    #[test]
    fn abort_stream_clears_stream_and_confirmation_timestamps() {
        let mut session = make_session();
        let now = Instant::now();
        session.stream_started_at = Some(now);
        session.confirmation_paused_at = Some((now, HashSet::from(["tc1".to_string()])));
        session.runtime.pause_reasons = vec![make_pause_reason("tc1")];
        session.runtime.state = SessionState::Paused;

        session.abort_stream();

        assert!(session.stream_started_at.is_none());
        assert!(session.confirmation_paused_at.is_none());
        assert!(session.runtime.pause_reasons.is_empty());
    }

    #[test]
    fn perf_diagnostics_overlapping_confirmation_uses_union_count() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, sink) = install_perf_recorder();
        let mut session = make_session();
        let paused_at = Instant::now();
        session.runtime.state = SessionState::Paused;
        session.runtime.pause_reasons = vec![make_pause_reason("tc1")];
        session.confirmation_paused_at = Some((paused_at, HashSet::from(["tc1".to_string()])));

        session.set_paused_with_reasons_and_auto_approved(
            vec![make_pause_reason("tc1"), make_pause_reason("tc2")],
            Vec::new(),
            None,
        );
        session.process_tool_decisions(&[
            ToolDecisionItem {
                tool_call_id: "tc1".to_string(),
                accepted: true,
            },
            ToolDecisionItem {
                tool_call_id: "tc2".to_string(),
                accepted: true,
            },
        ]);

        let waits: Vec<_> = sink
            .events()
            .into_iter()
            .filter(|event| event.component == PerfComponent::ToolConfirmationWait.as_str())
            .collect();
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].item_count, Some(2));
    }

    #[test]
    fn unrelated_pause_starts_a_new_confirmation_episode() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, _) = install_perf_recorder();
        let mut session = make_session();
        let paused_at = Instant::now();
        session.runtime.state = SessionState::Paused;
        session.runtime.pause_reasons = vec![make_pause_reason("tc1")];
        session.confirmation_paused_at = Some((paused_at, HashSet::from(["tc1".to_string()])));

        session.set_paused_with_reasons_and_auto_approved(
            vec![make_pause_reason("tc2")],
            Vec::new(),
            None,
        );

        assert_ne!(
            session.confirmation_paused_at,
            Some((paused_at, HashSet::from(["tc1".to_string()])))
        );
        assert_eq!(
            session
                .confirmation_paused_at
                .map(|(_, tool_call_ids)| tool_call_ids.len()),
            Some(1)
        );
    }

    #[test]
    fn reset_compaction_preserves_surviving_queue_timestamps() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, _) = install_perf_recorder();
        let mut session = make_session();
        session.enqueue_accepted_command(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "queued".to_string(),
            priority: false,
            command: ChatCommand::Regenerate {},
        });

        session.reset_compaction_runtime_state();

        assert!(session.command_enqueued_at.contains_key("queued"));
    }

    #[test]
    fn close_event_channel_clears_runtime_timestamps() {
        let mut session = make_session();
        let now = Instant::now();
        session
            .command_enqueued_at
            .insert("queued".to_string(), now);
        session.stream_started_at = Some(now);
        session.confirmation_paused_at = Some((now, HashSet::from(["tc1".to_string()])));
        session.close_event_channel();

        assert!(session.command_enqueued_at.is_empty());
        assert!(session.stream_started_at.is_none());
        assert!(session.confirmation_paused_at.is_none());
    }

    #[test]
    fn perf_diagnostics_sse_broadcast_with_receiver_is_successful() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, sink) = install_perf_recorder();
        let mut session = make_session();
        let mut receiver = session.subscribe();

        session.emit(ChatEvent::PauseCleared {});

        assert!(receiver.try_recv().is_ok());
        let broadcast = sink
            .events()
            .into_iter()
            .find(|event| event.component == PerfComponent::SseBroadcast.as_str())
            .unwrap();
        assert_eq!(broadcast.outcome, PerfOutcome::Success.as_str());
    }

    #[test]
    fn perf_diagnostics_sse_broadcast_after_receiver_disconnect_is_failure() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, sink) = install_perf_recorder();
        let session = make_session();
        let (sender, _) = broadcast::channel(1);
        let receiver = sender.subscribe();
        let receiver_count = sender.receiver_count();
        drop(receiver);
        let result = sender.send(Arc::new("event".to_string()));

        assert!(result.is_err());
        session.record_sse_timing(0, 0, 0, sse_broadcast_outcome(receiver_count, &result));

        let broadcast = sink
            .events()
            .into_iter()
            .find(|event| event.component == PerfComponent::SseBroadcast.as_str())
            .unwrap();
        assert_eq!(broadcast.outcome, PerfOutcome::Failure.as_str());
    }

    mod goal_budget {
        use super::*;

        fn budget() -> GoalBudget {
            GoalBudget {
                supervised: true,
                max_turns: Some(5),
                max_minutes: Some(2),
                max_tokens: Some(100),
                max_cost_cents: None,
                cooldown_ms: 1_500,
                no_progress_token_threshold: 10,
                no_progress_turns: Some(2),
                explicit: false,
            }
        }

        fn snapshot() -> GoalSnapshot {
            GoalSnapshot {
                owner: None,
                revision: 0,
                plan: None,
                tasks: None,
                content: "ship it".to_string(),
                version: 1,
                active: true,
                status: GoalStatus::Active,
                budget: budget(),
                progress: GoalProgress {
                    started_at_ms: 1_000,
                    ..Default::default()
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

        fn usage(total_tokens: usize, completion_tokens: usize) -> ChatUsage {
            ChatUsage {
                prompt_tokens: total_tokens.saturating_sub(completion_tokens),
                completion_tokens,
                total_tokens,
                cache_creation_tokens: None,
                cache_read_tokens: None,
                metering_usd: None,
            }
        }

        #[test]
        fn budget_exhaustion_by_turns_tokens_minutes_and_no_progress() {
            let mut by_turns = snapshot();
            by_turns.progress.turns_used = by_turns.budget.max_turns.unwrap();
            assert_eq!(
                by_turns.goal_budget_exhaustion_status_at(1_000),
                Some(GoalStatus::BudgetExhausted)
            );

            let mut by_tokens = snapshot();
            by_tokens.progress.tokens_used = by_tokens.budget.max_tokens.unwrap();
            assert_eq!(
                by_tokens.goal_budget_exhaustion_status_at(1_000),
                Some(GoalStatus::BudgetExhausted)
            );

            let by_minutes = snapshot();
            assert_eq!(
                by_minutes.goal_budget_exhaustion_status_at(121_000),
                Some(GoalStatus::BudgetExhausted)
            );

            let mut by_no_progress = snapshot();
            by_no_progress.progress.no_progress_turns =
                by_no_progress.budget.no_progress_turns.unwrap();
            assert_eq!(
                by_no_progress.goal_budget_exhaustion_status_at(1_000),
                Some(GoalStatus::NoProgress)
            );
        }

        #[test]
        fn default_budget_never_exhausts() {
            let mut goal = snapshot();
            goal.budget = GoalBudget::default();
            goal.progress.turns_used = u32::MAX;
            goal.progress.tokens_used = u64::MAX;
            goal.progress.no_progress_turns = u32::MAX;
            goal.progress.started_at_ms = 1;

            assert_eq!(goal.goal_budget_exhaustion_status_at(u64::MAX), None);
            assert!(goal.goal_can_pursue_at(u64::MAX));
        }

        #[test]
        fn zero_budget_limits_are_disabled() {
            let mut goal = snapshot();
            goal.budget.max_turns = Some(0);
            goal.budget.max_minutes = Some(0);
            goal.budget.max_tokens = Some(0);
            goal.budget.no_progress_turns = Some(0);
            goal.progress.turns_used = u32::MAX;
            goal.progress.tokens_used = u64::MAX;
            goal.progress.no_progress_turns = u32::MAX;
            goal.progress.started_at_ms = 1;

            assert_eq!(goal.goal_budget_exhaustion_status_at(u64::MAX), None);
            assert!(goal.goal_can_pursue_at(u64::MAX));
        }

        #[test]
        fn goal_can_pursue_matrix_across_statuses() {
            let mut goal = snapshot();
            assert!(goal.goal_can_pursue_at(1_000));

            for status in [
                GoalStatus::Verifying,
                GoalStatus::Paused,
                GoalStatus::Completed,
                GoalStatus::Stopped,
                GoalStatus::BudgetExhausted,
                GoalStatus::NoProgress,
                GoalStatus::Transferred,
            ] {
                goal.status = status;
                assert!(!goal.goal_can_pursue_at(1_000), "{status:?}");
            }

            goal.status = GoalStatus::Active;
            goal.active = false;
            assert!(!goal.goal_can_pursue_at(1_000));

            goal.active = true;
            goal.progress.turns_used = goal.budget.max_turns.unwrap();
            assert!(!goal.goal_can_pursue_at(1_000));
        }

        #[test]
        fn no_progress_counts_low_output_and_resets_on_progress_or_edit() {
            let mut session = make_session();
            session.install_goal("agent", "ship it", true, budget());

            assert!(session.goal_record_progress_from_usage(&usage(20, 3)));
            assert_eq!(session.goal.as_ref().unwrap().progress.no_progress_turns, 1);
            assert_eq!(session.goal_status, Some(GoalStatus::Active));

            session.goal_record_progress_from_usage(&usage(20, 4));
            assert_eq!(session.goal.as_ref().unwrap().progress.no_progress_turns, 2);
            assert_eq!(session.goal_status, Some(GoalStatus::NoProgress));
            assert!(!session.goal_can_pursue());

            session.goal_record_progress_from_usage(&usage(20, 12));
            assert_eq!(session.goal.as_ref().unwrap().progress.no_progress_turns, 0);
            assert_eq!(session.goal_status, Some(GoalStatus::Active));

            session.goal_record_progress_from_usage(&usage(20, 1));
            assert_eq!(session.goal.as_ref().unwrap().progress.no_progress_turns, 1);
            let user = ChatMessage {
                message_id: "user-edit".to_string(),
                role: "user".to_string(),
                content: ChatContent::SimpleText("before".to_string()),
                ..Default::default()
            };
            session.add_message(user.clone());
            let mut updated = user;
            updated.content = ChatContent::SimpleText("after".to_string());
            session.update_message("user-edit", updated);

            assert_eq!(session.goal.as_ref().unwrap().progress.no_progress_turns, 0);
        }

        #[test]
        fn manual_no_progress_reset_restores_active_gate() {
            let mut session = make_session();
            session.install_goal("agent", "ship it", true, budget());
            session.goal_record_progress_from_usage(&usage(20, 1));
            session.goal_record_progress_from_usage(&usage(20, 1));
            assert_eq!(session.goal_status, Some(GoalStatus::NoProgress));

            assert!(session.goal_reset_no_progress());

            assert_eq!(session.goal.as_ref().unwrap().progress.no_progress_turns, 0);
            assert_eq!(session.goal_status, Some(GoalStatus::Active));
            assert!(session.goal_can_pursue());
        }

        #[test]
        fn stop_goal_on_manual_abort_stops_pursuable_statuses() {
            for status in [
                GoalStatus::Active,
                GoalStatus::Verifying,
                GoalStatus::BudgetExhausted,
                GoalStatus::NoProgress,
            ] {
                let mut session = make_session();
                session.install_goal("agent", "ship it", true, budget());
                session.goal_set_status(status);

                assert!(session.stop_goal_on_manual_abort(), "{status:?}");

                assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
                assert!(session.messages.iter().any(|message| {
                    message.role == "event"
                        && message
                            .extra
                            .get("event")
                            .and_then(|event| event.get("payload"))
                            .and_then(|payload| payload.get("kind"))
                            .and_then(|kind| kind.as_str())
                            == Some("stopped")
                }));
            }
        }

        #[test]
        fn stop_goal_on_manual_abort_leaves_held_or_terminal_statuses_untouched() {
            for status in [
                GoalStatus::Paused,
                GoalStatus::Stopped,
                GoalStatus::Completed,
                GoalStatus::Transferred,
            ] {
                let mut session = make_session();
                session.install_goal("agent", "ship it", true, budget());
                session.goal_set_status(status);

                assert!(!session.stop_goal_on_manual_abort(), "{status:?}");
                assert_eq!(session.goal_status, Some(status));
            }
        }

        #[test]
        fn a_run_stop_leaves_goal_pursuit_while_a_chat_stop_ends_it() {
            let mut session = make_session();
            session.install_goal("agent", "ship it", true, budget());
            session.goal_set_status(GoalStatus::Active);

            session.apply_run_abort();
            assert_eq!(session.goal_status, Some(GoalStatus::Active));
            assert!(!session.goal_stopped_by_abort);

            session.apply_priority_abort();
            assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
            assert!(session.goal_stopped_by_abort);
        }

        #[test]
        fn a_run_identity_is_not_inherited_by_the_next_run() {
            let mut session = make_session();
            assert_eq!(session.current_run(), None, "no run before a turn starts");
            session.turn_depth = 1;
            session.run_serial = 41;
            assert_eq!(session.current_run(), Some(41));
            session.turn_depth = 0;
            assert_eq!(session.current_run(), None, "an ended run is not current");
        }

        #[test]
        fn run_tokens_never_repeat_the_previous_run_and_stay_json_exact() {
            use crate::chat::generation::{next_run_serial, run_serial_from};
            let max = (1u64 << 53) - 1;
            assert_eq!(run_serial_from(0, 0), 1, "zero is never a token");
            assert_eq!(
                run_serial_from(0, 1),
                2,
                "a collision with the previous run moves on"
            );
            assert_eq!(
                run_serial_from(u64::MAX, max),
                1,
                "the largest token wraps to a non-zero one"
            );
            assert_eq!(
                run_serial_from(u64::MAX, 7),
                max,
                "tokens are cut to 53 bits"
            );
            let mut previous = 0;
            for _ in 0..1000 {
                let token = next_run_serial(previous);
                assert!(token != 0 && token != previous && token <= max);
                previous = token;
            }
        }

        #[test]
        fn keyed_starts_stay_recognised_after_the_chat_is_reopened() {
            let mut session = make_session();
            session.add_message(crate::chat::keyed_start_marker(
                "engine-key-abc",
                "turn",
                "caller",
            ));
            let mut reopened = make_session();
            reopened.messages = session.messages.clone();
            assert!(!reopened.has_seen_request("engine-key-abc"));
            assert!(
                reopened.has_accepted_key("engine-key-abc"),
                "the transcript marker decides"
            );
            reopened.restore_pending_deliveries(Vec::new());
            assert!(reopened.has_seen_request("engine-key-abc"));
            assert!(!reopened.has_accepted_key("engine-key-other"));
        }

        #[test]
        fn a_keyed_start_marker_is_never_shown_to_a_model_and_survives_a_model_switch() {
            let marker = crate::chat::keyed_start_marker("engine-key-abc", "turn", "caller");
            assert!(refact_core::chat_types::is_never_model_visible(&marker));
            let mut messages = vec![
                ChatMessage::new("user".to_string(), "hello".to_string()),
                marker,
            ];
            crate::chat::trajectory_ops::sanitize_messages_for_model_switch(&mut messages);
            assert!(
                messages
                    .iter()
                    .any(|message| crate::chat::session::keyed_start_of(message)
                        == Some("engine-key-abc")),
                "the key stays durable across a model switch"
            );
        }

        #[test]
        fn reactivate_goal_stopped_by_manual_abort_restores_active_status() {
            let mut session = make_session();
            session.install_goal("agent", "ship it", true, budget());
            assert!(session.stop_goal_on_manual_abort());

            assert!(session.reactivate_goal_stopped_by_manual_abort());

            assert_eq!(session.goal_status, Some(GoalStatus::Active));
            assert!(!session.goal_stopped_by_abort);
            assert!(session.messages.iter().any(|message| {
                message.role == "event"
                    && message
                        .extra
                        .get("event")
                        .and_then(|event| event.get("payload"))
                        .and_then(|payload| payload.get("kind"))
                        .and_then(|kind| kind.as_str())
                        == Some("resumed")
            }));
        }

        #[test]
        fn reactivate_goal_stopped_by_manual_abort_is_noop_without_marker() {
            let mut session = make_session();
            session.install_goal("agent", "ship it", true, budget());
            session.goal_set_status(GoalStatus::Stopped);

            assert!(!session.reactivate_goal_stopped_by_manual_abort());
            assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
        }

        #[test]
        fn explicit_goal_control_clears_manual_abort_marker() {
            let mut session = make_session();
            session.install_goal("agent", "ship it", true, budget());
            assert!(session.stop_goal_on_manual_abort());
            assert!(session.goal_stopped_by_abort);

            session.clear_goal_stopped_by_abort_marker();

            assert!(!session.goal_stopped_by_abort);
            assert!(!session.reactivate_goal_stopped_by_manual_abort());
            assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
        }

        #[test]
        fn verifier_attempt_counts_turn_and_tokens_without_no_progress() {
            let mut session = make_session();
            session.install_goal("agent", "ship it", true, budget());

            assert!(session.goal_record_verifier_attempt(42));

            let goal = session.goal.as_ref().unwrap();
            assert_eq!(goal.progress.turns_used, 1);
            assert_eq!(goal.progress.tokens_used, 42);
            assert_eq!(goal.progress.no_progress_turns, 0);
        }
    }

    mod goal_projection {
        use super::*;

        fn pursuit_event(at_ms: u64) -> ChatMessage {
            event(
                EventSubkind::GoalPursuit,
                "chat.goal_monitor",
                json!({
                    "kind": "nudge",
                    "trigger": "monitor",
                    "reason": "idle",
                    "at_ms": at_ms,
                    "account_progress": true,
                }),
                "Goal pursuit nudge: continue the active goal (monitor, idle).".to_string(),
            )
        }

        fn install(session: &mut ChatSession) {
            session.install_goal("agent", "ship it", true, GoalBudget::default());
        }

        fn pin_transfer_style_meta(session: &mut ChatSession) {
            let index = session
                .messages
                .iter()
                .position(|message| message.role == GOAL_ROLE)
                .unwrap();
            let meta = session.messages[index]
                .extra
                .get_mut("goal")
                .unwrap()
                .as_object_mut()
                .unwrap();
            meta.insert("status".to_string(), json!("active"));
            meta.insert("active".to_string(), json!(true));
            meta.insert(
                "progress".to_string(),
                json!({
                    "turns_used": 0,
                    "tokens_used": 0,
                    "started_at_ms": 111,
                    "no_progress_turns": 0,
                    "last_nudge_at_ms": 0,
                }),
            );
            meta.insert("attempts".to_string(), json!([]));
            meta.insert(
                "events".to_string(),
                json!([{
                    "at_ms": 1,
                    "kind": "goal_pursuit",
                    "text": "Goal ownership transferred from a to b.",
                }]),
            );
        }

        /// How the goal is told to the clients when `update` lands, with the text of its plan.
        fn announced(
            session: &mut ChatSession,
            update: Vec<ChatMessage>,
        ) -> Vec<(&'static str, String)> {
            let mut events = session.subscribe();
            let delivery = PendingDelivery::new(update, PushMode::Append, "test", false);
            session.enqueue_delivery(delivery).unwrap();
            std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|json| {
                    let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
                    let (kind, goal) = match envelope.event {
                        ChatEvent::Snapshot {
                            goal, ..
                        } => ("snapshot", goal),
                        ChatEvent::RuntimeUpdated {
                            goal_projection: Some(projection),
                            ..
                        } => ("status", projection.goal),
                        _ => return None,
                    };
                    let plan = goal.and_then(|goal| goal.plan).unwrap_or_default();
                    Some((kind, plan.content))
                })
                .collect()
        }

        fn plan_update(session: &ChatSession, plan: serde_json::Value) -> Vec<ChatMessage> {
            let plan = serde_json::from_value(plan).unwrap();
            crate::chat::goal_role::prepare_goal_update(session, None, Some(&plan), "test").unwrap()
        }

        #[test]
        fn a_change_of_the_plan_is_announced_at_once_whatever_the_goal_does() {
            for status in [GoalStatus::Active, GoalStatus::Paused] {
                let mut session = make_session();
                install(&mut session);
                session.goal_set_status(status);

                let update = plan_update(&session, json!({"content": "1. Look"}));
                let told = announced(&mut session, update);
                assert_eq!(told, [("status", "1. Look".to_string())], "{status:?}");

                let update = plan_update(&session, json!({"note": "2. Fix"}));
                let told = announced(&mut session, update);
                let [("status", plan)] = &told[..] else {
                    panic!("{status:?}: {told:?}");
                };
                assert!(
                    plan.contains("1. Look") && plan.contains("2. Fix"),
                    "{plan}"
                );
                assert_eq!(session.goal.as_ref().unwrap().status, status);
            }
        }

        #[test]
        fn a_change_of_the_goal_is_announced_only_once() {
            let mut session = make_session();
            install(&mut session);
            let goal = session.messages[0].message_id.clone();
            let update = plan_update(&session, json!({"content": "1. Look"}));
            announced(&mut session, update);

            let tasks = json!({"target": "tasks", "goal_id": goal, "tasks": []});
            let tasks = crate::chat::internal_roles::goal_delta("test", tasks, "");
            let told = announced(&mut session, vec![tasks]);
            assert_eq!(told, [("snapshot", "1. Look".to_string())]);

            // The commit of the task has told it already.
            session.task_goal_messages = Some(session.messages.clone());
            let update = plan_update(&session, json!({"note": "2. Fix"}));
            assert!(announced(&mut session, update).is_empty());
            let plan = session.goal.as_ref().unwrap().plan.as_ref().unwrap();
            assert!(plan.content.contains("2. Fix"), "{}", plan.content);
        }

        #[test]
        fn rebuild_preserves_live_stop_over_pinned_meta() {
            let mut session = make_session();
            install(&mut session);
            pin_transfer_style_meta(&mut session);
            session.goal_set_status(GoalStatus::Stopped);

            session.add_message(pursuit_event(2_000));

            assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
            assert_eq!(session.goal.as_ref().unwrap().status, GoalStatus::Stopped);
        }

        #[test]
        fn rebuild_preserves_live_progress_counters_over_pinned_meta() {
            let mut session = make_session();
            install(&mut session);
            pin_transfer_style_meta(&mut session);
            session.goal_record_nudge(5_000);
            session.goal_note_no_progress_turn();
            session.goal_note_no_progress_turn();

            session.add_message(pursuit_event(6_000));

            let goal = session.goal.as_ref().unwrap();
            assert_eq!(goal.progress.no_progress_turns, 2);
            assert_eq!(goal.progress.last_nudge_at_ms, 5_000);
        }

        #[test]
        fn stopped_goal_survives_reload_with_persisted_snapshot() {
            let mut session = make_session();
            install(&mut session);
            pin_transfer_style_meta(&mut session);
            session.goal_set_status(GoalStatus::Stopped);
            let persisted = session.goal.clone();

            let reloaded =
                goal_snapshot_from_messages(&session.messages, persisted.as_ref()).unwrap();

            assert_eq!(reloaded.status, GoalStatus::Stopped);
        }

        #[test]
        fn fresh_load_seeds_from_pinned_meta_without_prior() {
            let mut session = make_session();
            install(&mut session);
            pin_transfer_style_meta(&mut session);

            let seeded = goal_snapshot_from_messages(&session.messages, None).unwrap();

            assert!(seeded.active);
            assert_eq!(seeded.status, GoalStatus::Active);
            assert_eq!(seeded.progress.started_at_ms, 111);
            assert_eq!(seeded.events.len(), 1);
        }

        #[test]
        fn goal_events_union_accumulates_new_messages_and_dedups() {
            let mut session = make_session();
            install(&mut session);
            session.add_message(pursuit_event(1_000));
            assert_eq!(session.goal.as_ref().unwrap().events.len(), 1);

            session.add_message(pursuit_event(2_000));
            assert_eq!(session.goal.as_ref().unwrap().events.len(), 2);

            session.rebuild_goal_projection_from_messages();
            assert_eq!(session.goal.as_ref().unwrap().events.len(), 2);
        }

        #[test]
        fn active_history_with_accepted_controls_keeps_each_control_once() {
            let mut session = make_session();
            install(&mut session);
            assert_eq!(session.messages.len(), 1);
            let goal = session.messages[0].message_id.clone();
            let mut user = ChatMessage::new("user".into(), "fix the card".into());
            user.message_id = "user-turn".into();
            let pursuit = pursuit_event(1_000);
            let mut assistant = ChatMessage::new("assistant".into(), "verified".into());
            assistant.message_id = "assistant-turn".into();
            let mut queued =
                crate::chat::internal_roles::goal_delta("test", json!({"seq": 1}), "queued delta");
            queued.message_id = "queued-control".into();
            let expected = [&user, &assistant]
                .map(|message| message.message_id.clone())
                .into_iter()
                .chain([goal, pursuit.message_id.clone(), queued.message_id.clone()])
                .collect::<Vec<_>>();
            for message in [user, pursuit, assistant] {
                session.add_message(message);
            }
            session.pending_deliveries.push_back(PendingDelivery::new(
                vec![queued],
                PushMode::WhenIdle,
                "test",
                false,
            ));

            let history = session.try_active_history_with_accepted_controls().unwrap();

            refact_core::active_context::active_context(&history).unwrap();
            let ids: Vec<String> = history.iter().map(|m| m.message_id.clone()).collect();
            assert_eq!(ids, expected);
        }
    }

    mod goal_ledger {
        use super::*;
        use refact_chat_api::{reduce_goal_ledger, GoalLedgerOp};

        fn install(session: &mut ChatSession) {
            session.install_goal("agent", "ship it", true, GoalBudget::default());
        }

        #[test]
        fn ledger_records_mutations_and_replay_matches_projection() {
            let mut session = make_session();
            install(&mut session);
            session.goal_record_progress_with_cost(120, true, 7);
            session.goal_note_no_progress_turn();
            session.goal_set_status_reason(GoalStatus::Stopped, "user stop");

            let state = reduce_goal_ledger(&session.goal_ledger).expect("ledger state");
            let goal = session.goal.as_ref().unwrap();

            assert_eq!(state.status, goal.status);
            assert_eq!(state.status, GoalStatus::Stopped);
            assert_eq!(state.stop_reason.as_deref(), Some("user stop"));
            assert_eq!(goal.stop_reason.as_deref(), Some("user stop"));
            assert_eq!(state.progress.turns_used, goal.progress.turns_used);
            assert_eq!(state.progress.tokens_used, 120);
            assert_eq!(state.progress.cost_used_cents, 7);
            assert_eq!(
                state.progress.no_progress_turns,
                goal.progress.no_progress_turns
            );
        }

        #[test]
        fn ledger_auto_installs_when_goal_message_arrives_without_helper() {
            let mut session = make_session();
            session.add_message(crate::chat::internal_roles::goal(
                "agent",
                1,
                "ship it",
                None,
                true,
                GoalBudget::default(),
            ));

            assert!(session.goal.is_some());
            assert!(session.goal_ledger.iter().any(|entry| matches!(
                entry.op,
                GoalLedgerOp::Installed {
                    version: 1,
                    ..
                }
            )));
        }

        fn lane(id: &str, criteria: &[&str]) -> refact_chat_api::SubGoalNode {
            refact_chat_api::SubGoalNode::new(id, id).with_criteria(criteria.to_vec())
        }

        fn met(id: &str, met: bool) -> refact_chat_api::CriterionVerdict {
            refact_chat_api::CriterionVerdict {
                id: id.to_string(),
                met,
                ..Default::default()
            }
        }

        #[test]
        fn a_child_reporting_done_prose_with_a_failed_criterion_blocks_the_parent() {
            let mut session = make_session();
            install(&mut session);
            session
                .declare_sub_goals(refact_chat_api::SubGoalDeclaration {
                    nodes: vec![lane("lint", &["c1"])],
                    edges: vec![refact_chat_api::SubGoalEdge::required(
                        refact_chat_api::ROOT_SUB_GOAL_ID,
                        "lint",
                    )],
                })
                .expect("declaration is valid");

            assert!(session.record_sub_goal_report(
                "lint",
                refact_chat_api::SubGoalReport {
                    claimed_outcome: refact_chat_api::SubGoalOutcome::Met,
                    criteria_verdicts: vec![met("c1", false)],
                    result_summary: "DONE — all green, ship it".to_string(),
                    reported_at_ms: 10,
                },
            ));

            let rollup = session.sub_goal_rollup();
            assert!(!rollup.parent_may_proceed());
            assert_eq!(
                rollup.lanes[0].outcome,
                refact_chat_api::SubGoalOutcome::Failed
            );

            let mut gates = crate::chat::evidence::GateOutcome::default();
            crate::chat::goal_verifier::merge_sub_goal_gates(&mut gates, &rollup);
            assert!(!gates.judge_allowed());
            assert!(gates.reasons()[0].contains("c1"));
        }

        #[test]
        fn required_lanes_met_by_verdicts_let_the_parent_proceed() {
            let mut session = make_session();
            install(&mut session);
            session
                .declare_sub_goals(refact_chat_api::SubGoalDeclaration {
                    nodes: vec![lane("lint", &["c1"])],
                    edges: vec![refact_chat_api::SubGoalEdge::required(
                        refact_chat_api::ROOT_SUB_GOAL_ID,
                        "lint",
                    )],
                })
                .expect("declaration is valid");
            session.record_sub_goal_report(
                "lint",
                refact_chat_api::SubGoalReport {
                    claimed_outcome: refact_chat_api::SubGoalOutcome::Met,
                    criteria_verdicts: vec![met("c1", true)],
                    result_summary: "it broke everything".to_string(),
                    reported_at_ms: 10,
                },
            );

            let rollup = session.sub_goal_rollup();
            assert!(rollup.parent_may_proceed());

            let mut gates = crate::chat::evidence::GateOutcome::default();
            crate::chat::goal_verifier::merge_sub_goal_gates(&mut gates, &rollup);
            assert!(gates.judge_allowed());
        }

        #[test]
        fn repeated_sub_goal_report_keeps_ledger_and_bounded_summary() {
            let mut session = make_session();
            install(&mut session);
            session
                .declare_sub_goals(refact_chat_api::SubGoalDeclaration {
                    nodes: vec![lane("lint", &["c1"])],
                    edges: vec![],
                })
                .unwrap();
            let report = refact_chat_api::SubGoalReport {
                reported_at_ms: 10,
                result_summary: "界".repeat(3_000),
                ..Default::default()
            };
            assert!(session.record_sub_goal_report("lint", report.clone()));
            let prefix = serde_json::to_value(&session.goal_ledger).unwrap();
            let version = session.trajectory_version;
            assert!(!session.record_sub_goal_report("lint", report));
            assert_eq!(serde_json::to_value(&session.goal_ledger).unwrap(), prefix);
            assert_eq!(session.trajectory_version, version);
            let GoalLedgerOp::SubGoalReported {
                report, ..
            } = &session.goal_ledger.last().unwrap().op
            else {
                panic!("expected report");
            };
            assert_eq!(report.result_summary, "界".repeat(2_000));
        }

        #[test]
        fn declaring_a_cycle_is_rejected_and_writes_no_ledger_op() {
            let mut session = make_session();
            install(&mut session);
            session
                .declare_sub_goals(refact_chat_api::SubGoalDeclaration {
                    nodes: vec![lane("a", &[]), lane("b", &[])],
                    edges: vec![
                        refact_chat_api::SubGoalEdge::required(
                            refact_chat_api::ROOT_SUB_GOAL_ID,
                            "a",
                        ),
                        refact_chat_api::SubGoalEdge::required("a", "b"),
                    ],
                })
                .expect("declaration is valid");
            let before = session.goal_ledger.len();

            let error = session
                .declare_sub_goals(refact_chat_api::SubGoalDeclaration {
                    nodes: Vec::new(),
                    edges: vec![refact_chat_api::SubGoalEdge::required("b", "a")],
                })
                .expect_err("a cycle must be rejected");

            assert!(matches!(
                error,
                refact_chat_api::SubGoalDeclarationError::Cycle { .. }
            ));
            assert!(error.to_string().contains('a'));
            assert_eq!(session.goal_ledger.len(), before);
        }

        #[test]
        fn an_undispatched_optional_lane_does_not_block_and_reports_not_run() {
            let mut session = make_session();
            install(&mut session);
            session
                .declare_sub_goals(refact_chat_api::SubGoalDeclaration {
                    nodes: vec![lane("audit", &[])],
                    edges: vec![refact_chat_api::SubGoalEdge::optional(
                        refact_chat_api::ROOT_SUB_GOAL_ID,
                        "audit",
                    )],
                })
                .expect("declaration is valid");

            let rollup = session.sub_goal_rollup();
            assert!(rollup.parent_may_proceed());
            assert_eq!(
                rollup.optional_lanes()[0].outcome,
                refact_chat_api::SubGoalOutcome::NotRun
            );
            assert!(!rollup.optional_lanes()[0].dispatched);
        }

        #[test]
        fn reports_for_unknown_lanes_are_refused() {
            let mut session = make_session();
            install(&mut session);
            let before = session.goal_ledger.len();

            assert!(!session.record_sub_goal_report("ghost", Default::default()));
            assert!(!session.dispatch_sub_goal("ghost", None));
            assert!(!session.supersede_sub_goal("ghost", "gone"));
            assert_eq!(session.goal_ledger.len(), before);
        }

        #[test]
        fn a_goal_without_sub_goals_gates_exactly_as_before() {
            let mut session = make_session();
            install(&mut session);

            let rollup = session.sub_goal_rollup();
            assert!(rollup.parent_may_proceed());
            assert_eq!(rollup.required_total, 0);

            let mut gates = crate::chat::evidence::GateOutcome::default();
            crate::chat::goal_verifier::merge_sub_goal_gates(&mut gates, &rollup);
            assert_eq!(gates, crate::chat::evidence::GateOutcome::default());
        }

        #[test]
        fn auto_lane_creation_past_the_cap_refuses_explicitly() {
            let mut session = make_session();
            install(&mut session);
            let cap = crate::runtime_settings::auto_sub_goal_lane_cap();
            for index in 0..cap {
                let owner = refact_chat_api::SubGoalOwner::background_agent(format!("a{index}"));
                session
                    .ensure_and_dispatch_sub_goal_lane(owner, format!("child {index}"))
                    .expect("lane below the cap is opened");
            }
            let ledger_len = session.goal_ledger.len();

            let refusal = session
                .ensure_and_dispatch_sub_goal_lane(
                    refact_chat_api::SubGoalOwner::background_agent("overflow"),
                    "one too many".to_string(),
                )
                .expect_err("past the cap the lane must be refused");

            assert!(matches!(
                refusal,
                AutoSubGoalLaneRefusal::CapReached { lanes, cap: limit } if lanes == cap && limit == cap
            ));
            assert!(refusal.to_string().contains("runs untracked"));
            assert_eq!(session.goal_ledger.len(), ledger_len);
            assert_eq!(session.sub_goal_graph().nodes.len(), cap);
            assert!(session.sub_goal_rollup().parent_may_proceed());
        }

        #[test]
        fn an_auto_lane_is_refused_without_a_goal_and_reported_as_such() {
            let mut session = make_session();

            let refusal = session
                .ensure_and_dispatch_sub_goal_lane(
                    refact_chat_api::SubGoalOwner::background_agent("child"),
                    "child".to_string(),
                )
                .expect_err("a chat without a goal has no lanes");

            assert!(refusal.is_no_goal());
            assert!(session.goal_ledger.is_empty());
        }

        #[tokio::test]
        async fn two_concurrent_spawns_produce_exactly_one_lane_per_child() {
            let mut session = make_session();
            install(&mut session);
            let session_arc = Arc::new(AMutex::new(session));

            let mut handles = Vec::new();
            for agent_id in ["left", "right", "left", "right"] {
                let session_arc = session_arc.clone();
                handles.push(tokio::spawn(async move {
                    session_arc
                        .lock()
                        .await
                        .ensure_and_dispatch_sub_goal_lane(
                            refact_chat_api::SubGoalOwner::background_agent(agent_id),
                            agent_id.to_string(),
                        )
                        .expect("lane is opened")
                }));
            }
            for handle in handles {
                handle.await.unwrap();
            }

            let session = session_arc.lock().await;
            let graph = session.sub_goal_graph();
            let mut lane_ids: Vec<_> = graph
                .nodes
                .iter()
                .map(|state| state.node.id.clone())
                .collect();
            lane_ids.sort();
            assert_eq!(lane_ids, vec!["agent:left", "agent:right"]);
            assert_eq!(
                session
                    .goal_ledger
                    .iter()
                    .filter(|entry| matches!(entry.op, GoalLedgerOp::SubGoalsDeclared { .. }))
                    .count(),
                2,
                "create-and-dispatch must be atomic: one declaration per child"
            );
            assert!(graph.nodes.iter().all(|state| state.dispatched));
            assert_eq!(
                session
                    .sub_goal_lane_for_owner(&refact_chat_api::SubGoalOwner::background_agent(
                        "left"
                    ))
                    .as_deref(),
                Some("agent:left")
            );
        }

        #[test]
        fn ledger_status_changed_since_guards_verification_epoch() {
            let mut session = make_session();
            install(&mut session);
            session.goal_set_status(GoalStatus::Verifying);
            let epoch = session.goal_ledger_last_seq();

            assert!(!session.goal_status_changed_since(epoch));
            session.goal_record_nudge(5_000);
            assert!(!session.goal_status_changed_since(epoch));

            session.goal_set_status_reason(GoalStatus::Stopped, "goal_control");
            assert!(session.goal_status_changed_since(epoch));
        }

        #[test]
        fn evidence_marks_turn_as_progress_despite_tiny_completion() {
            let mut session = make_session();
            install(&mut session);
            session.add_message(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText("edited file".to_string()),
                tool_call_id: "call-1".to_string(),
                ..Default::default()
            });
            assert!(session.goal_turn_evidence);

            session.goal_record_progress_from_usage(&ChatUsage {
                prompt_tokens: 10,
                completion_tokens: 3,
                total_tokens: 13,
                cache_read_tokens: None,
                cache_creation_tokens: None,
                metering_usd: None,
            });

            let goal = session.goal.as_ref().unwrap();
            assert_eq!(goal.progress.no_progress_turns, 0);
            assert!(!session.goal_turn_evidence);
        }

        #[test]
        fn exempt_or_failed_tool_results_do_not_mark_evidence() {
            let mut session = make_session();
            install(&mut session);
            let tool_call = |id: &str, name: &str| crate::call_validation::ChatToolCall {
                id: id.to_string(),
                index: None,
                function: crate::call_validation::ChatToolFunction {
                    arguments: "{}".to_string(),
                    name: name.to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            };
            session.add_message(ChatMessage {
                role: "assistant".to_string(),
                content: ChatContent::SimpleText(String::new()),
                tool_calls: Some(vec![
                    tool_call("call-sleep", "wait"),
                    tool_call("call-edit", "patch"),
                ]),
                ..Default::default()
            });

            session.add_message(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText("slept".to_string()),
                tool_call_id: "call-sleep".to_string(),
                ..Default::default()
            });
            assert!(!session.goal_turn_evidence);

            session.add_message(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText("boom".to_string()),
                tool_call_id: "call-edit".to_string(),
                tool_failed: Some(true),
                ..Default::default()
            });
            assert!(!session.goal_turn_evidence);

            session.add_message(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText("edited".to_string()),
                tool_call_id: "call-edit".to_string(),
                ..Default::default()
            });
            assert!(session.goal_turn_evidence);
        }

        #[test]
        fn max_cost_budget_exhausts_via_cost_accounting() {
            let mut session = make_session();
            session.install_goal(
                "agent",
                "ship it",
                true,
                GoalBudget {
                    supervised: true,
                    max_cost_cents: Some(10),
                    ..Default::default()
                },
            );

            session.goal_record_progress_with_cost(5, true, 12);

            assert_eq!(session.goal_status, Some(GoalStatus::BudgetExhausted));
        }
    }

    /// Creates a session with a small broadcast channel capacity, useful for
    /// triggering `RecvError::Lagged` quickly in tests without emitting
    /// thousands of events.
    fn make_session_with_capacity(capacity: usize) -> ChatSession {
        let (event_tx, _) = broadcast::channel::<Arc<String>>(capacity);
        let mut session = ChatSession::new("test-chat-small".to_string());
        session.event_tx = event_tx;
        session
    }

    #[test]
    fn turn_memory_no_tool_completion_releases_without_mutating_history() {
        let mut session = make_session();
        session.add_message(ChatMessage::new(
            "user".to_string(),
            "canonical".to_string(),
        ));
        install_turn_memory_state(&mut session);

        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "completed".to_string(),
        }]);
        session.finish_stream(None);

        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_turn_memory_released(&session);
        assert_eq!(
            session
                .messages
                .iter()
                .map(|message| message.content.content_text_only())
                .collect::<Vec<_>>(),
            vec!["canonical", "completed"]
        );
    }

    #[test]
    fn turn_memory_active_tool_confirmation_and_ide_waits_preserve_state() {
        let mut session = make_session();
        install_turn_memory_state(&mut session);

        session.set_runtime_state(SessionState::ExecutingTools, None);
        assert!(session.tool_catalog.is_some());
        assert!(session.turn_tool_pool.is_some());
        assert!(!session.last_prompt_messages.is_empty());

        session.set_paused_with_reasons_and_auto_approved(
            vec![make_pause_reason("tool-1")],
            Vec::new(),
            None,
        );
        assert!(session.tool_catalog.is_some());
        assert!(session.turn_tool_pool.is_some());
        assert!(!session.last_prompt_messages.is_empty());

        session.set_runtime_state(SessionState::WaitingIde, None);
        assert!(session.tool_catalog.is_some());
        assert!(session.turn_tool_pool.is_some());
        assert!(!session.last_prompt_messages.is_empty());
    }

    #[test]
    fn turn_memory_terminal_abort_error_restore_and_replacement_release_state() {
        let mut aborted = make_session();
        install_turn_memory_state(&mut aborted);
        aborted.abort_stream();
        assert_turn_memory_released(&aborted);

        let mut errored = make_session();
        install_turn_memory_state(&mut errored);
        errored.finish_stream_with_error("failed".to_string());
        assert_turn_memory_released(&errored);

        let mut replaced = make_session();
        install_turn_memory_state(&mut replaced);
        replaced.replace_messages(vec![ChatMessage::new(
            "user".to_string(),
            "restored".to_string(),
        )]);
        assert_turn_memory_released(&replaced);
        assert_eq!(replaced.messages[0].content.content_text_only(), "restored");
    }

    #[test]
    fn turn_memory_retry_keeps_prepared_context_until_a_terminal_boundary() {
        let mut session = make_session();
        install_turn_memory_state(&mut session);
        session.start_stream();

        session.clear_stream_for_retry();

        assert_eq!(session.runtime.state, SessionState::Idle);
        assert!(session.tool_catalog.is_some());
        assert!(session.turn_tool_pool.is_some());
        assert!(!session.last_prompt_messages.is_empty());

        session.start_stream();
        session.finish_stream(None);
        assert_turn_memory_released(&session);
    }

    #[test]
    fn turn_memory_fleet_releases_at_least_ninety_percent_after_completion() {
        for chat_count in crate::chat::perf_harness::TURN_MEMORY_FLEET_CHAT_COUNTS {
            let sessions = (0..chat_count)
                .map(|index| {
                    let mut session = ChatSession::new(format!("turn-memory-{chat_count}-{index}"));
                    session.add_message(ChatMessage::new(
                        "user".to_string(),
                        "canonical history".repeat(256),
                    ));
                    install_turn_memory_state(&mut session);
                    session
                })
                .collect::<Vec<_>>();
            let before = crate::chat::perf_harness::aggregate_turn_memory_retained_bytes(
                sessions
                    .iter()
                    .map(|session| session.retained_bytes_for_turn_memory()),
            );
            let canonical_before = before.canonical_messages;
            let mut completed = sessions;
            for session in &mut completed {
                session.start_stream();
                session.finish_stream(None);
            }
            let after = crate::chat::perf_harness::aggregate_turn_memory_retained_bytes(
                completed
                    .iter()
                    .map(|session| session.retained_bytes_for_turn_memory()),
            );

            assert_eq!(
                after.canonical_messages, canonical_before,
                "{chat_count} chats"
            );
            assert_eq!(after.last_prompt_messages, 0, "{chat_count} chats");
            assert_eq!(
                after.catalog_descriptors_and_aliases, 0,
                "{chat_count} chats"
            );
            assert_eq!(after.pool_vectors, 0, "{chat_count} chats");
            assert!(after.total() * 10 <= before.total(), "{chat_count} chats");
        }
    }

    #[tokio::test]
    async fn turn_memory_release_prunes_finished_handles_without_aborting_live_tasks() {
        let mut session = make_session();
        let finished = tokio::spawn(async {});
        tokio::task::yield_now().await;
        assert!(finished.is_finished());
        let live = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        });
        session.post_turn_task_handles.push(finished);
        session.post_turn_task_handles.push(live);

        session.release_turn_only_state();

        assert_eq!(session.post_turn_task_handles.len(), 1);
        assert!(!session.post_turn_task_handles[0].is_finished());
        session.post_turn_task_handles.pop().unwrap().abort();
    }

    #[test]
    fn new_with_trajectory_rehydrates_goal_without_transfer() {
        let goal_message = crate::chat::internal_roles::goal(
            "agent",
            1,
            "finish the migration",
            None,
            true,
            GoalBudget::default(),
        );
        let persisted_goal = GoalSnapshot {
            owner: None,
            revision: 0,
            plan: None,
            tasks: None,
            content: "persisted content".to_string(),
            work_progress: None,
            version: 1,
            active: true,
            status: GoalStatus::Active,
            budget: GoalBudget::default(),
            progress: GoalProgress {
                turns_used: 4,
                tokens_used: 1234,
                started_at_ms: 55,
                no_progress_turns: 1,
                last_nudge_at_ms: 77,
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
            sub_goals: Default::default(),
        };

        let session = ChatSession::new_with_trajectory(
            "goal-reload".to_string(),
            vec![goal_message],
            ThreadParams::default(),
            "2024-01-01T00:00:00Z".to_string(),
            None,
            Vec::new(),
            Some(persisted_goal.clone()),
        );

        let goal = session.goal.expect("goal projection");
        assert_eq!(goal.content, "finish the migration");
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.progress, persisted_goal.progress);
        assert_eq!(goal.transferred_from, None);
        assert_eq!(goal.transferred_to, None);
        assert!(session.goal_active);
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        assert_eq!(session.goal_turns_used, 4);
        assert_eq!(session.goal_tokens_used, 1234);
        assert_eq!(session.goal_no_progress_turns, 1);
        assert_eq!(session.event_seq, 0);
    }

    #[test]
    fn restored_active_goal_without_progress_keeps_unstarted_clock() {
        let goal_message = crate::chat::internal_roles::goal(
            "agent",
            1,
            "finish the migration",
            None,
            true,
            GoalBudget::default(),
        );

        let session = ChatSession::new_with_trajectory(
            "goal-unstarted-reload".to_string(),
            vec![goal_message],
            ThreadParams::default(),
            "2024-01-01T00:00:00Z".to_string(),
            None,
            Vec::new(),
            None,
        );

        let goal = session.goal.expect("goal projection");
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.progress.started_at_ms, 0);
    }

    #[test]
    fn restored_legacy_default_budget_heals_terminal_status() {
        let mut goal_message = crate::chat::internal_roles::goal(
            "agent",
            1,
            "finish the migration",
            None,
            true,
            GoalBudget::legacy_default_hard_limits(),
        );
        let goal_meta = goal_message.extra.get_mut("goal").unwrap();
        goal_meta["status"] = json!(GoalStatus::BudgetExhausted);

        let session = ChatSession::new_with_trajectory(
            "goal-legacy-budget-reload".to_string(),
            vec![goal_message],
            ThreadParams::default(),
            "2024-01-01T00:00:00Z".to_string(),
            None,
            Vec::new(),
            None,
        );

        let goal = session.goal.expect("goal projection");
        assert_eq!(goal.budget, GoalBudget::default());
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.progress.started_at_ms, 0);
    }

    #[test]
    fn restored_explicit_finite_exhausted_goal_stays_terminal() {
        let mut goal_message = crate::chat::internal_roles::goal(
            "agent",
            1,
            "finish the migration",
            None,
            true,
            GoalBudget {
                supervised: true,
                max_turns: Some(3),
                max_minutes: None,
                max_tokens: None,
                max_cost_cents: None,
                cooldown_ms: 1_500,
                no_progress_token_threshold: 50,
                no_progress_turns: None,
                explicit: true,
            },
        );
        let goal_meta = goal_message.extra.get_mut("goal").unwrap();
        goal_meta["status"] = json!(GoalStatus::BudgetExhausted);
        goal_meta["progress"] = json!(GoalProgress {
            turns_used: 3,
            ..Default::default()
        });

        let session = ChatSession::new_with_trajectory(
            "goal-explicit-budget-reload".to_string(),
            vec![goal_message],
            ThreadParams::default(),
            "2024-01-01T00:00:00Z".to_string(),
            None,
            Vec::new(),
            None,
        );

        let goal = session.goal.expect("goal projection");
        assert_eq!(goal.status, GoalStatus::BudgetExhausted);
        assert_eq!(goal.budget.max_turns, Some(3));
    }

    #[test]
    fn abort_preserves_goal_projection_and_runtime_mirror() {
        let mut session = make_session();
        session.install_goal("agent", "keep goal", true, GoalBudget::default());
        session.goal.as_mut().unwrap().progress.turns_used = 2;
        session.refresh_goal_runtime_mirror();

        session.abort_stream();

        assert!(session.goal.is_some());
        assert!(session.goal_active);
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        assert_eq!(session.goal_turns_used, 2);
        assert_eq!(session.runtime.goal_turns_used, 2);
    }

    #[test]
    fn test_emit_seq_stays_contiguous_across_subscribe_gap() {
        let mut session = make_session();

        session.emit(ChatEvent::PauseCleared {});
        assert_eq!(session.event_seq, 0);

        let mut rx = session.subscribe();
        let baseline = session.event_seq;

        session.emit(ChatEvent::PauseCleared {});
        let envelope: EventEnvelope =
            serde_json::from_str(rx.try_recv().unwrap().as_str()).unwrap();
        assert_eq!(envelope.seq, baseline + 1);

        drop(rx);
        session.emit(ChatEvent::PauseCleared {});
        assert_eq!(session.event_seq, baseline + 1);
    }

    #[test]
    fn test_emit_sends_correct_envelope() {
        let mut session = make_session();
        let mut rx = session.subscribe();
        session.emit(ChatEvent::PauseCleared {});
        let json = rx.try_recv().unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(envelope.chat_id, "test-chat");
        assert_eq!(envelope.seq, 1);
        assert!(matches!(envelope.event, ChatEvent::PauseCleared {}));
    }

    #[test]
    fn test_snapshot_includes_draft_when_generating() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "partial".into(),
        }]);
        let snap = session.snapshot();
        match snap {
            ChatEvent::Snapshot {
                messages,
                runtime,
                ..
            } => {
                assert_eq!(runtime.state, SessionState::Generating);
                assert_eq!(messages.len(), 1);
                match &messages[0].content {
                    ChatContent::SimpleText(s) => assert_eq!(s, "partial"),
                    _ => panic!("Expected SimpleText"),
                }
            }
            _ => panic!("Expected Snapshot"),
        }
    }

    #[test]
    fn test_snapshot_omits_empty_draft_when_generating() {
        let mut session = make_session();
        session.messages.push(ChatMessage {
            role: "user".into(),
            content: ChatContent::SimpleText("hi".into()),
            ..Default::default()
        });
        session.start_stream();

        let snap = session.snapshot();

        match snap {
            ChatEvent::Snapshot {
                messages,
                runtime,
                ..
            } => {
                assert_eq!(runtime.state, SessionState::Generating);
                assert_eq!(messages.len(), 1);
                assert_eq!(messages[0].role, "user");
            }
            _ => panic!("Expected Snapshot"),
        }
    }

    #[test]
    fn test_snapshot_omits_metadata_only_draft_when_generating() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![
            DeltaOp::SetUsage {
                usage: json!({
                    "prompt_tokens": 10,
                    "completion_tokens": 0,
                    "total_tokens": 10,
                }),
            },
            DeltaOp::MergeExtra {
                extra: serde_json::Map::from_iter([(
                    "openai_response_id".to_string(),
                    json!("resp_123"),
                )]),
            },
        ]);

        let snap = session.snapshot();

        match snap {
            ChatEvent::Snapshot {
                messages, ..
            } => {
                assert!(messages.is_empty());
            }
            _ => panic!("Expected Snapshot"),
        }
    }

    #[test]
    fn test_is_duplicate_request_detects_duplicates() {
        let mut session = make_session();
        assert!(!session.is_duplicate_request("req-1"));
        assert!(session.is_duplicate_request("req-1"));
        assert!(!session.is_duplicate_request("req-2"));
        assert!(session.is_duplicate_request("req-2"));
    }

    #[serial_test::serial(runtime_settings)]
    #[test]
    fn test_is_duplicate_request_caps_at_100() {
        let mut session = make_session();
        for i in 0..100 {
            session.is_duplicate_request(&format!("req-{}", i));
        }
        assert_eq!(session.recent_request_ids.len(), 100);
        session.is_duplicate_request("req-100");
        assert_eq!(session.recent_request_ids.len(), 100);
        assert!(!session.recent_request_ids.contains(&"req-0".to_string()));
        assert!(session.recent_request_ids.contains(&"req-100".to_string()));
    }

    #[test]
    fn test_add_message_preserves_existing_id() {
        let mut session = make_session();
        let msg = ChatMessage {
            message_id: "custom-id".into(),
            role: "user".into(),
            content: ChatContent::SimpleText("hi".into()),
            ..Default::default()
        };
        session.add_message(msg);
        assert_eq!(session.messages[0].message_id, "custom-id");
    }

    #[test]
    fn test_update_message_returns_index() {
        let mut session = make_session();
        let msg = ChatMessage {
            message_id: "m1".into(),
            role: "user".into(),
            content: ChatContent::SimpleText("original".into()),
            ..Default::default()
        };
        session.messages.push(msg);
        let updated = ChatMessage {
            message_id: "m1".into(),
            role: "user".into(),
            content: ChatContent::SimpleText("updated".into()),
            ..Default::default()
        };
        let idx = session.update_message("m1", updated);
        assert_eq!(idx, Some(0));
        match &session.messages[0].content {
            ChatContent::SimpleText(s) => assert_eq!(s, "updated"),
            _ => panic!("Expected SimpleText"),
        }
    }

    #[test]
    fn test_remove_message_returns_index() {
        let mut session = make_session();
        session.messages.push(ChatMessage {
            message_id: "m1".into(),
            ..Default::default()
        });
        session.messages.push(ChatMessage {
            message_id: "m2".into(),
            ..Default::default()
        });
        let idx = session.remove_message("m1");
        assert_eq!(idx, Some(0));
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].message_id, "m2");
    }

    #[test]
    fn test_truncate_messages() {
        let mut session = make_session();
        for i in 0..5 {
            session.messages.push(ChatMessage {
                message_id: format!("m{}", i),
                ..Default::default()
            });
        }
        session.truncate_messages(2);
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].message_id, "m1");
    }

    #[test]
    fn test_truncate_beyond_length_is_noop() {
        let mut session = make_session();
        session.messages.push(ChatMessage::default());
        let version_before = session.trajectory_version;
        session.truncate_messages(10);
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.trajectory_version, version_before);
    }

    #[test]
    fn test_start_stream_fails_if_executing_tools() {
        let mut session = make_session();
        session.set_runtime_state(SessionState::ExecutingTools, None);
        let result = session.start_stream();
        assert!(result.is_none());
    }

    #[test]
    fn test_emit_stream_delta_appends_content() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "Hello".into(),
        }]);
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: " World".into(),
        }]);
        let draft = session.draft_message.as_ref().unwrap();
        match &draft.content {
            ChatContent::SimpleText(s) => assert_eq!(s, "Hello World"),
            _ => panic!("Expected SimpleText"),
        }
    }

    #[test]
    fn test_emit_stream_delta_appends_reasoning() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendReasoning {
            text: "think".into(),
        }]);
        session.emit_stream_delta(vec![DeltaOp::AppendReasoning {
            text: "ing".into(),
        }]);
        let draft = session.draft_message.as_ref().unwrap();
        assert_eq!(draft.reasoning_content.as_ref().unwrap(), "thinking");
    }

    #[test]
    fn test_emit_stream_delta_replaces_reasoning() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendReasoning {
            text: "partial header".into(),
        }]);
        session.emit_stream_delta(vec![DeltaOp::SetReasoning {
            text: "completed reasoning body".into(),
        }]);

        let draft = session.draft_message.as_ref().unwrap();
        assert_eq!(
            draft.reasoning_content.as_deref(),
            Some("completed reasoning body")
        );
    }

    #[test]
    fn interruption_appends_each_pending_result_once() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["call_1", "call_2"]));
        let prefix = serde_json::to_vec(&session.messages).unwrap();

        session.clear_pending_tool_calls_for_interruption();

        assert_cancelled_suffix(&session, 1, &prefix, &["call_1", "call_2"]);
        let closed = serde_json::to_vec(&session.messages).unwrap();
        let version = session.trajectory_version;
        session.clear_pending_tool_calls_for_interruption();
        assert_eq!(serde_json::to_vec(&session.messages).unwrap(), closed);
        assert_eq!(session.trajectory_version, version);
    }

    #[test]
    fn interruption_keeps_answered_tool_calls_across_error_messages() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["answered", "pending"]));
        session.append_error_message_deduped("goal cannot resume");
        let mut result = make_tool_result("answered", "done");
        result.role = "diff".into();
        session.add_message(result);
        let prefix = serde_json::to_vec(&session.messages).unwrap();

        session.clear_pending_tool_calls_for_interruption();

        assert_cancelled_suffix(&session, 3, &prefix, &["pending"]);
    }

    #[test]
    fn interruption_ignores_historical_unanswered_calls_after_a_boundary() {
        for role in ["user", "assistant", "system", "event", "plan", "goal"] {
            let mut session = make_session();
            session.add_message(make_assistant_with_tool_calls(&["historical"]));
            session
                .messages
                .push(ChatMessage::new(role.into(), "next".into()));
            let prefix = serde_json::to_vec(&session.messages).unwrap();

            session.clear_pending_tool_calls_for_interruption();

            assert_cancelled_suffix(&session, 2, &prefix, &[]);
        }
    }

    #[test]
    fn append_error_message_uses_add_message_bookkeeping() {
        let mut session = make_session();
        let mut rx = session.subscribe();
        let version = session.trajectory_version;
        let mut message = make_ui_only_error_message("disk full");
        message.message_id.clear();

        session.append_error_message(message);

        assert_eq!(session.messages.len(), 1);
        assert!(!session.messages[0].message_id.is_empty());
        assert_eq!(session.trajectory_version, version + 1);
        assert!(session.trajectory_dirty);
        let mut added = None;
        while let Ok(json) = rx.try_recv() {
            let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
            if let ChatEvent::MessageAdded {
                message,
                index,
            } = envelope.event
            {
                added = Some((message.message_id, index));
            }
        }
        assert_eq!(
            added,
            Some((session.messages[0].message_id.clone(), 0)),
            "MessageAdded must carry the persisted id"
        );
    }

    #[test]
    fn interruption_direct_abort_finishes_running_wait_tool_card() {
        let mut session = make_session();
        session.set_runtime_state(SessionState::ExecutingTools, None);
        session.messages.push(ChatMessage {
            message_id: "assistant-with-sleep".to_string(),
            role: "assistant".to_string(),
            tool_calls: Some(vec![ChatToolCall {
                id: "sleep-call".to_string(),
                index: Some(0),
                tool_type: "function".to_string(),
                function: ChatToolFunction {
                    name: "wait".to_string(),
                    arguments: r#"{"target":{"kind":"duration","duration_ms":30000},"description":"Wait briefly"}"#.to_string(),
                },
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        });
        let prefix = serde_json::to_vec(&session.messages).unwrap();
        let mut events = session.subscribe();

        session.abort_stream();
        session.clear_pending_tool_calls_for_interruption();

        assert_eq!(session.runtime.state, SessionState::Idle);
        assert!(session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert_cancelled_suffix(&session, 1, &prefix, &["sleep-call"]);
        assert!(session.trajectory_dirty);
        let mut saw_sleep_cancelled = false;
        while let Ok(json) = events.try_recv() {
            let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
            match envelope.event {
                ChatEvent::MessageAdded {
                    message,
                    index,
                } => {
                    assert_eq!(index, 1);
                    assert_eq!(message.tool_call_id, "sleep-call");
                    assert_eq!(message.tool_failed, Some(true));
                    saw_sleep_cancelled = true;
                }
                ChatEvent::MessageUpdated {
                    ..
                }
                | ChatEvent::MessageRemoved {
                    ..
                } => {
                    panic!("interruption changed a committed message");
                }
                _ => {}
            }
        }
        assert!(saw_sleep_cancelled);
    }

    #[test]
    fn test_finish_stream_adds_message() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "done".into(),
        }]);
        session.finish_stream(Some("stop".into()));
        assert!(session.draft_message.is_none());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].finish_reason, Some("stop".into()));
        assert_eq!(session.runtime.state, SessionState::Idle);
    }

    #[test]
    fn test_finish_stream_can_continue_to_tools_without_idle() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::SetToolCalls {
            tool_calls: vec![json!({
                "id": "call_123",
                "type": "function",
                "function": {"name": "cat", "arguments": "{}"}
            })],
        }]);

        session
            .finish_stream_with_next_state(Some("tool_calls".into()), SessionState::ExecutingTools);

        assert!(session.draft_message.is_none());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.runtime.state, SessionState::ExecutingTools);
        assert!(session.messages[0]
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty()));
    }

    #[test]
    fn test_finish_stream_with_error_keeps_content() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "partial".into(),
        }]);
        session.finish_stream_with_error("timeout".into());
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].finish_reason, Some("error".into()));
        assert_eq!(session.messages[1].role, "error");
        assert!(crate::chat::diagnostics::is_ui_only_message(
            &session.messages[1]
        ));
        assert_eq!(session.runtime.state, SessionState::Error);
        assert_eq!(session.runtime.error, Some("timeout".into()));
        assert_eq!(
            session.messages[1]
                .extra
                .get("error_info")
                .and_then(|info| info.get("category"))
                .and_then(|category| category.as_str()),
            Some("ProviderTransient")
        );
    }

    #[test]
    fn test_finish_stream_with_error_keeps_structured_data() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::SetToolCalls {
            tool_calls: vec![
                json!({"id":"tc1","type":"function","function":{"name":"test","arguments":"{}"}}),
            ],
        }]);
        session.finish_stream_with_error("error".into());
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, "assistant");
        assert_eq!(session.messages[1].role, "error");
    }

    #[test]
    fn test_finish_stream_with_error_removes_empty_draft() {
        let mut session = make_session();
        let mut rx = session.subscribe();
        session.start_stream();
        session.finish_stream_with_error("error".into());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, "error");
        assert_eq!(session.messages[0].content.content_text_only(), "error");
        let mut found_removed = false;
        while let Ok(json) = rx.try_recv() {
            if let Ok(env) = serde_json::from_str::<EventEnvelope>(&json) {
                if matches!(env.event, ChatEvent::MessageRemoved { .. }) {
                    found_removed = true;
                }
            }
        }
        assert!(found_removed);
    }

    /// Otherwise clients keep a message that the chat does not have.
    #[test]
    fn an_interrupted_answer_without_text_is_removed() {
        let mut session = make_session();
        let mut rx = session.subscribe();
        session.start_stream();
        session.preserve_interrupted_recovery_output();
        assert!(session.messages.is_empty());
        let (mut begun, mut removed) = (Vec::new(), Vec::new());
        while let Ok(json) = rx.try_recv() {
            match serde_json::from_str::<EventEnvelope>(&json).map(|envelope| envelope.event) {
                Ok(ChatEvent::StreamStarted {
                    message_id,
                }) => begun.push(message_id),
                Ok(ChatEvent::MessageRemoved {
                    message_id,
                }) => removed.push(message_id),
                _ => {}
            }
        }
        assert_eq!(begun.len(), 1);
        assert_eq!(removed, begun);
    }

    #[test]
    fn test_finish_stream_with_error_trims_empty_draft() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "   \n".into(),
        }]);
        session.finish_stream_with_error("network failed".into());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, "error");
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "network failed"
        );
    }

    #[test]
    fn test_abort_stream() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "partial".into(),
        }]);
        session.abort_stream();
        assert!(session.draft_message.is_none());
        assert!(session.messages.is_empty());
        assert!(session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(session.runtime.state, SessionState::Idle);
    }

    #[test]
    fn enqueue_priority_command_interrupts_active_generation() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "partial".into(),
        }]);
        session.enqueue_priority_command(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "priority-regenerate".into(),
            priority: false,
            command: ChatCommand::Regenerate {},
        });

        assert!(session.draft_message.is_none());
        assert!(session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert!(session
            .user_interrupt_flag
            .load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_eq!(session.command_queue.len(), 1);
        assert!(session.command_queue[0].priority);
        assert!(matches!(
            session.command_queue[0].command,
            ChatCommand::Regenerate {}
        ));
    }

    #[test]
    fn duplicate_priority_command_does_not_interrupt_active_generation() {
        let mut session = make_session();
        session.is_duplicate_request("priority-regenerate");
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "partial".into(),
        }]);

        let outcome = session.enqueue_priority_command(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "priority-regenerate".into(),
            priority: false,
            command: ChatCommand::Regenerate {},
        });

        assert_eq!(outcome, EnqueueCommandOutcome::Duplicate);
        assert!(!session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(session.runtime.state, SessionState::Generating);
        assert!(session.command_queue.is_empty());
    }

    #[test]
    fn full_priority_command_does_not_interrupt_active_generation() {
        let mut session = make_session();
        for i in 0..max_queue_size() {
            session.command_queue.push_back(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: format!("queued-{i}"),
                priority: true,
                command: ChatCommand::SetParams {
                    patch: json!({"temperature": i}),
                },
            });
        }
        session.emit_queue_update();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "partial".into(),
        }]);

        let outcome = session.enqueue_priority_command(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "priority-regenerate-full".into(),
            priority: false,
            command: ChatCommand::Regenerate {},
        });

        assert_eq!(outcome, EnqueueCommandOutcome::Full);
        assert!(!session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(session.runtime.state, SessionState::Generating);
        assert_eq!(session.command_queue.len(), max_queue_size());
        assert!(!session
            .recent_request_ids_set
            .contains("priority-regenerate-full"));
    }

    #[test]
    fn full_queue_abort_still_interrupts_active_generation() {
        let mut session = make_session();
        session.add_message(ChatMessage::new("user".into(), "accepted prefix".into()));
        for i in 0..max_queue_size() {
            session.command_queue.push_back(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: format!("queued-{i}"),
                priority: true,
                command: ChatCommand::SetParams {
                    patch: json!({"temperature": i}),
                },
            });
        }
        session.emit_queue_update();
        session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "partial".into(),
        }]);
        session.set_planner_pause("held".into(), Some("planner".into()));
        session.active_compression_attempt = Some(1);
        let compression_abort = Arc::new(AtomicBool::new(false));
        session.compression_abort_flag = Some(compression_abort.clone());
        let capacity = max_pending_deliveries(&crate::file_activity::settings());
        for i in 0..capacity {
            assert_eq!(
                session
                    .enqueue_delivery(delivery_fixture(&format!("preempt-{i}"), PushMode::Preempt))
                    .unwrap(),
                DeliveryOutcome::Queued
            );
        }
        assert_eq!(
            session.enqueue_delivery(delivery_fixture("overflow", PushMode::Preempt)),
            Err("chat delivery queue is full".into())
        );
        assert!(!session.abort_flag.load(Ordering::SeqCst));
        let pending = session.pending_deliveries.clone();
        let commands = serde_json::to_value(&session.command_queue).unwrap();
        let prefix = serde_json::to_value(&session.messages).unwrap();

        let outcome = session.enqueue_priority_command(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "priority-abort-full".into(),
            priority: false,
            command: ChatCommand::Abort {},
        });

        assert_eq!(outcome, EnqueueCommandOutcome::Accepted);
        assert!(session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert!(compression_abort.load(Ordering::SeqCst));
        assert!(session.draft_message.is_none());
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_eq!(session.command_queue.len(), max_queue_size() + 1);
        assert_eq!(
            serde_json::to_value(
                session
                    .command_queue
                    .iter()
                    .take(max_queue_size())
                    .collect::<Vec<_>>()
            )
            .unwrap(),
            commands
        );
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), prefix);
        assert_eq!(session.pending_deliveries, pending);
        assert!(session.planner_paused());
        assert!(session.drain_pending_deliveries().0.is_empty());
        assert_eq!(session.pending_deliveries, pending);
        assert!(session
            .recent_request_ids_set
            .contains("priority-abort-full"));
    }

    #[test]
    fn enqueue_priority_abort_interrupts_active_generation() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "partial".into(),
        }]);

        session.enqueue_priority_command(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "priority-abort".into(),
            priority: false,
            command: ChatCommand::Abort {},
        });

        assert!(session.draft_message.is_none());
        assert!(session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert!(matches!(
            session.command_queue[0].command,
            ChatCommand::Abort {}
        ));
    }

    #[test]
    fn interruption_priority_command_cancels_unanswered_tool_calls() {
        let mut session = make_session();
        session.set_runtime_state(SessionState::ExecutingTools, None);
        session.messages.push(ChatMessage {
            message_id: "assistant-with-tools".into(),
            role: "assistant".into(),
            tool_calls: Some(vec![ChatToolCall {
                id: "tool-pending".into(),
                index: Some(0),
                function: ChatToolFunction {
                    name: "cat".into(),
                    arguments: "{}".into(),
                },
                tool_type: "function".into(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        });

        let prefix = serde_json::to_vec(&session.messages).unwrap();
        assert_eq!(
            session.enqueue_priority_command(crate::chat::queued_user_message(
                "raw-priority-user",
                json!({"content": "interrupt"}),
            )),
            EnqueueCommandOutcome::Rejected
        );
        assert!(!session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        crate::chat::enqueue_test_send(
            &mut session,
            crate::chat::queued_user_message(
                "priority-user",
                json!({"content": "interrupt", "priority": true}),
            ),
        );

        assert!(session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_cancelled_suffix(&session, 1, &prefix, &["tool-pending"]);
        assert!(session.command_queue[0].priority);
    }

    #[test]
    fn interruption_priority_command_preserves_answered_tool_calls() {
        let mut session = make_session();
        session.set_runtime_state(SessionState::ExecutingTools, None);
        session.messages.push(ChatMessage {
            message_id: "assistant-with-tools".into(),
            role: "assistant".into(),
            tool_calls: Some(vec![
                ChatToolCall {
                    id: "tool-answered".into(),
                    index: Some(0),
                    function: ChatToolFunction {
                        name: "cat".into(),
                        arguments: "{}".into(),
                    },
                    tool_type: "function".into(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                },
                ChatToolCall {
                    id: "tool-pending".into(),
                    index: Some(1),
                    function: ChatToolFunction {
                        name: "tree".into(),
                        arguments: "{}".into(),
                    },
                    tool_type: "function".into(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                },
            ]),
            ..Default::default()
        });
        session.messages.push(crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::Tick,
            "tool.sleep",
            json!({"elapsed_ms": 5_000, "remaining_ms": 25_000}),
            "tick".to_string(),
        ));
        session.messages.push(ChatMessage {
            role: "tool".into(),
            tool_call_id: "tool-answered".into(),
            content: ChatContent::SimpleText("done".into()),
            ..Default::default()
        });
        let prefix = serde_json::to_vec(&session.messages).unwrap();

        session.enqueue_priority_command(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "priority-regenerate".into(),
            priority: false,
            command: ChatCommand::Regenerate {},
        });

        assert_cancelled_suffix(&session, 3, &prefix, &["tool-pending"]);
    }

    #[test]
    fn snapshot_includes_cached_background_agents() {
        let mut session = make_session();
        let agent = BackgroundAgentSummary {
            agent_id: "bgagent-cached".into(),
            parent_chat_id: session.chat_id.clone(),
            child_chat_id: Some("child-chat".into()),
            kind: "subagent".into(),
            status: "completed".into(),
            title: "Cached agent".into(),
            progress: None,
            step_count: 2,
            last_activity: None,
            target_files: vec![],
            edited_files: vec![],
            diff_summary: None,
            conflict_summary: None,
            result_summary: Some("done".into()),
            error: None,
            started_at: None,
            finished_at: Some("2026-05-28T00:00:00Z".into()),
            change_seq: 7,
            ..BackgroundAgentSummary::default()
        };
        session
            .background_agents
            .insert(agent.agent_id.clone(), agent.clone());

        let snapshot = session.snapshot();

        match snapshot {
            ChatEvent::Snapshot {
                background_agents, ..
            } => assert_eq!(background_agents, vec![agent]),
            _ => panic!("Expected Snapshot"),
        }
    }

    #[test]
    fn stale_background_agent_update_does_not_replace_terminal_status() {
        let mut session = make_session();
        let completed = BackgroundAgentSummary {
            agent_id: "bgagent-cached".into(),
            parent_chat_id: session.chat_id.clone(),
            child_chat_id: Some("child-chat".into()),
            kind: "subagent".into(),
            status: "completed".into(),
            title: "Cached agent".into(),
            progress: None,
            step_count: 2,
            last_activity: None,
            target_files: vec![],
            edited_files: vec![],
            diff_summary: None,
            conflict_summary: None,
            result_summary: Some("done".into()),
            error: None,
            started_at: None,
            finished_at: Some("2026-05-28T00:00:00Z".into()),
            change_seq: 7,
            ..BackgroundAgentSummary::default()
        };
        let stale_running = BackgroundAgentSummary {
            status: "running".into(),
            finished_at: None,
            result_summary: None,
            change_seq: 6,
            ..completed.clone()
        };
        session.upsert_background_agent(completed.clone());
        session.upsert_background_agent(stale_running);

        let cached = session.background_agents.get("bgagent-cached").unwrap();
        assert_eq!(cached.status, "completed");
        assert_eq!(cached.change_seq, 7);
    }

    #[test]
    fn same_sequence_background_agent_update_keeps_non_terminal_existing() {
        let mut session = make_session();
        let running = BackgroundAgentSummary {
            agent_id: "bgagent-cached".into(),
            parent_chat_id: session.chat_id.clone(),
            child_chat_id: Some("child-chat".into()),
            kind: "subagent".into(),
            status: "running".into(),
            title: "Cached agent".into(),
            progress: Some("Applying patch".into()),
            step_count: 2,
            last_activity: None,
            target_files: vec![],
            edited_files: vec![],
            diff_summary: None,
            conflict_summary: None,
            result_summary: None,
            error: None,
            started_at: None,
            finished_at: None,
            change_seq: 7,
            ..BackgroundAgentSummary::default()
        };
        let stale_running = BackgroundAgentSummary {
            progress: Some("Queued".into()),
            ..running.clone()
        };
        session.upsert_background_agent(running.clone());
        session.upsert_background_agent(stale_running);

        let cached = session.background_agents.get("bgagent-cached").unwrap();
        assert_eq!(cached.progress.as_deref(), Some("Applying patch"));
    }

    #[test]
    fn set_runtime_state_idle_clears_active_compression_same_state() {
        let mut session = make_session();
        session.is_compressing = false;
        session.runtime.is_compressing = false;
        session.compression_phase = Some(CompressionPhase::Checking);
        session.runtime.compression_phase = Some(CompressionPhase::Checking);
        session.compression_attempt_generation = 1;
        session.active_compression_attempt = Some(1);
        let mut rx = session.subscribe();
        let before = session.last_activity;
        std::thread::sleep(std::time::Duration::from_millis(10));

        session.set_runtime_state(SessionState::Idle, None);

        assert!(!session.is_compressing);
        assert!(!session.runtime.is_compressing);
        assert_eq!(session.compression_phase, None);
        assert_eq!(session.runtime.compression_phase, None);
        assert_eq!(session.active_compression_attempt, None);
        assert!(session.last_activity > before);

        let json = rx.try_recv().unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        match envelope.event {
            ChatEvent::RuntimeUpdated {
                state,
                is_compressing,
                compression_phase,
                ..
            } => {
                assert_eq!(state, SessionState::Idle);
                assert!(!is_compressing);
                assert_eq!(compression_phase, None);
            }
            other => panic!("expected RuntimeUpdated, got {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn set_runtime_state_terminal_clears_active_running_compression() {
        let mut session = make_session();
        session.runtime.state = SessionState::Generating;
        session.is_compressing = true;
        session.runtime.is_compressing = true;
        session.compression_phase = Some(CompressionPhase::Running);
        session.runtime.compression_phase = Some(CompressionPhase::Running);
        session.compression_attempt_generation = 7;
        session.active_compression_attempt = Some(7);
        let mut rx = session.subscribe();

        session.set_runtime_state(SessionState::Completed, None);

        assert_eq!(session.runtime.state, SessionState::Completed);
        assert!(!session.is_compressing);
        assert!(!session.runtime.is_compressing);
        assert_eq!(session.compression_phase, None);
        assert_eq!(session.runtime.compression_phase, None);
        assert_eq!(session.active_compression_attempt, None);

        let json = rx.try_recv().unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        match envelope.event {
            ChatEvent::RuntimeUpdated {
                state,
                is_compressing,
                compression_phase,
                ..
            } => {
                assert_eq!(state, SessionState::Completed);
                assert!(!is_compressing);
                assert_ne!(compression_phase, Some(CompressionPhase::Running));
                assert_ne!(compression_phase, Some(CompressionPhase::Checking));
            }
            other => panic!("expected RuntimeUpdated, got {other:?}"),
        }
    }

    #[test]
    fn set_runtime_state_terminal_preserves_terminal_compression_phase() {
        let mut session = make_session();
        session.runtime.state = SessionState::Generating;
        session.compression_phase = Some(CompressionPhase::Applied);
        session.compression_reason = None;
        session.runtime.compression_phase = Some(CompressionPhase::Applied);
        session.runtime.compression_reason = None;
        let mut rx = session.subscribe();

        session.set_runtime_state(SessionState::Idle, None);

        assert!(!session.is_compressing);
        assert!(!session.runtime.is_compressing);
        assert_eq!(session.compression_phase, Some(CompressionPhase::Applied));
        assert_eq!(
            session.runtime.compression_phase,
            Some(CompressionPhase::Applied)
        );

        let json = rx.try_recv().unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        match envelope.event {
            ChatEvent::RuntimeUpdated {
                is_compressing,
                compression_phase,
                ..
            } => {
                assert!(!is_compressing);
                assert_eq!(compression_phase, Some(CompressionPhase::Applied));
            }
            other => panic!("expected RuntimeUpdated, got {other:?}"),
        }
    }

    #[test]
    fn set_runtime_state_terminal_clears_active_compression_attempt_token() {
        let mut session = make_session();
        session.compression_attempt_generation = 3;
        session.active_compression_attempt = Some(3);
        let mut rx = session.subscribe();

        session.set_runtime_state(SessionState::Idle, None);

        assert_eq!(session.compression_attempt_generation, 3);
        assert_eq!(session.active_compression_attempt, None);
        let json = rx.try_recv().unwrap();
        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
        match envelope.event {
            ChatEvent::RuntimeUpdated {
                state,
                is_compressing,
                ..
            } => {
                assert_eq!(state, SessionState::Idle);
                assert!(!is_compressing);
            }
            other => panic!("expected RuntimeUpdated, got {other:?}"),
        }
    }

    #[test]
    fn test_set_runtime_state_clears_wake_up_at_and_marks_dirty() {
        let mut session = make_session();
        session.runtime.state = SessionState::WaitingUserInput;
        session.wake_up_at = Some(chrono::Utc::now());
        session.trajectory_dirty = false;

        session.set_runtime_state(SessionState::Idle, None);

        assert!(session.wake_up_at.is_none());
        assert!(session.trajectory_dirty);
    }

    #[test]
    fn replace_messages_resets_compaction_runtime_state() {
        let mut session = make_session();
        session.last_prompt_messages =
            vec![ChatMessage::new("user".to_string(), "old".to_string())];
        session.thread.previous_response_id = Some("resp-old".to_string());
        session.cache_guard_force_next = false;
        session.trajectory_dirty = false;

        session.replace_messages(vec![ChatMessage::new(
            "user".to_string(),
            "new".to_string(),
        )]);

        assert!(session.last_prompt_messages.is_empty());
        assert!(session.thread.previous_response_id.is_none());
        assert!(session.cache_guard_force_next);
        assert!(session.trajectory_dirty);
    }

    #[test]
    fn turn_tool_pool_clears_when_a_turn_is_replaced_or_terminated() {
        let mut session = make_session();
        let pool = refact_runtime_api::TurnToolPool::new(());
        session.turn_tool_pool = Some(pool.clone());
        session.start_stream();

        session.set_runtime_state(SessionState::ExecutingTools, None);
        assert!(session.turn_tool_pool.is_some());

        session.finish_stream(None);
        assert!(session.turn_tool_pool.is_none());

        session.turn_tool_pool = Some(pool);
        session.replace_messages(Vec::new());
        assert!(session.turn_tool_pool.is_none());
    }

    #[test]
    fn leaving_waiting_user_input_clears_waiting_for_card_ids() {
        let mut session = make_session();
        session.runtime.state = SessionState::WaitingUserInput;
        session.waiting_for_card_ids = vec!["T-1".to_string(), "T-2".to_string()];
        session.trajectory_dirty = false;

        session.set_runtime_state(SessionState::Idle, None);

        assert!(session.waiting_for_card_ids.is_empty());
        assert!(session.trajectory_dirty);
    }

    #[test]
    fn waiting_planner_with_future_wake_up_survives_cleanup() {
        let mut session = make_session();
        session.runtime.state = SessionState::WaitingUserInput;
        session.wake_up_at = Some(chrono::Utc::now() + chrono::Duration::minutes(10));
        session.last_activity =
            Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);

        assert!(session.is_pending_wake_up());
        assert!(!session.is_idle_for_cleanup());
    }

    #[test]
    fn waiting_planner_with_past_wake_up_can_be_cleaned_up() {
        let mut session = make_session();
        session.runtime.state = SessionState::WaitingUserInput;
        session.wake_up_at = Some(chrono::Utc::now() - chrono::Duration::minutes(10));
        session.last_activity =
            Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);

        assert!(!session.is_pending_wake_up());
        assert!(session.is_idle_for_cleanup());
    }

    #[test]
    fn test_set_paused_with_reasons_and_auto_approved() {
        let mut session = make_session();
        let mut rx = session.subscribe();
        let reasons = vec![PauseReason {
            reason_type: "confirmation".into(),
            tool_name: "shell".into(),
            command: "shell".into(),
            rule: "ask".into(),
            tool_call_id: "tc1".into(),
            integr_config_path: None,
        }];
        session.set_paused_with_reasons_and_auto_approved(
            reasons.clone(),
            vec!["tc2".into()],
            Some(0),
        );
        assert_eq!(session.runtime.state, SessionState::Paused);
        assert_eq!(session.runtime.pause_reasons.len(), 1);
        assert_eq!(
            session.runtime.auto_approved_tool_ids,
            vec!["tc2".to_string()]
        );
        assert_eq!(session.runtime.paused_message_index, Some(0));
        let mut found_pause_required = false;
        while let Ok(json) = rx.try_recv() {
            if let Ok(env) = serde_json::from_str::<EventEnvelope>(&json) {
                if matches!(env.event, ChatEvent::PauseRequired { .. }) {
                    found_pause_required = true;
                }
            }
        }
        assert!(found_pause_required);
    }

    #[test]
    fn test_validate_tool_decision() {
        let mut session = make_session();
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "test".into(),
            tool_name: "test_tool".into(),
            command: "cmd".into(),
            rule: "rule".into(),
            tool_call_id: "tc1".into(),
            integr_config_path: None,
        });
        assert!(session.validate_tool_decision("tc1"));
        assert!(!session.validate_tool_decision("unknown"));
    }

    #[test]
    fn ide_tool_result_emits_event_not_user_message() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["call_ide_1"]));
        session.runtime.state = SessionState::WaitingIde;
        let mut rx = session.subscribe();

        assert!(session.record_ide_tool_result(
            "call_ide_1".to_string(),
            "The user accepted the changes.".to_string(),
            false,
        ));

        assert_eq!(role_sequence(&session), vec!["assistant", "tool", "event"]);
        assert_eq!(session.messages[1].tool_call_id, "call_ide_1");
        assert_eq!(session.messages[1].tool_failed, Some(false));
        let callback = &session.messages[2];
        assert_eq!(callback.extra["event"]["subkind"], json!("ide_callback"));
        assert_eq!(callback.extra["event"]["source"], json!("ide.bridge"));
        assert_eq!(
            callback.extra["event"]["payload"],
            json!({
                "tool_call_id": "call_ide_1",
                "ok": true,
                "summary": "The user accepted the changes."
            })
        );
        assert_eq!(
            callback.content.content_text_only(),
            "The user accepted the changes."
        );
        assert_eq!(session.runtime.state, SessionState::WaitingIde);

        let mut event_roles = Vec::new();
        while let Ok(json) = rx.try_recv() {
            let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
            if let ChatEvent::MessageAdded {
                message, ..
            } = envelope.event
            {
                event_roles.push(message.role);
            }
        }
        assert_eq!(
            event_roles,
            vec!["tool", crate::chat::internal_roles::EVENT_ROLE]
        );
    }

    #[test]
    fn process_tool_decisions_emits_runtime_updated_when_partial() {
        let mut session = make_session();
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "test".into(),
            tool_name: "test_tool".into(),
            command: "cmd".into(),
            rule: "rule".into(),
            tool_call_id: "tc1".into(),
            integr_config_path: None,
        });
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "test".into(),
            tool_name: "test_tool".into(),
            command: "cmd".into(),
            rule: "rule".into(),
            tool_call_id: "tc2".into(),
            integr_config_path: None,
        });
        session.runtime.pause_id = Some("asked".into());
        session.set_runtime_state(SessionState::Paused, None);
        let mut rx = session.subscribe();
        let before = session.last_activity;
        std::thread::sleep(std::time::Duration::from_millis(10));

        session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc1".into(),
            accepted: true,
        }]);

        assert_eq!(session.runtime.pause_reasons.len(), 1);
        assert!(session.last_activity > before);
        let mut saw_runtime_updated = false;
        let mut saw_pause_required = false;
        while let Ok(json) = rx.try_recv() {
            let env: EventEnvelope = serde_json::from_str(&json).unwrap();
            match env.event {
                ChatEvent::RuntimeUpdated {
                    state,
                    error,
                    ..
                } => {
                    assert_eq!(state, SessionState::Paused);
                    assert_eq!(error, None);
                    saw_runtime_updated = true;
                }
                ChatEvent::PauseRequired {
                    pause_id,
                    reasons,
                } => {
                    // The rest of the same ask.
                    assert_eq!(pause_id.as_deref(), Some("asked"));
                    assert_eq!(reasons.len(), 1);
                    assert_eq!(reasons[0].tool_call_id, "tc2");
                    saw_pause_required = true;
                }
                _ => {}
            }
        }
        assert!(saw_runtime_updated);
        assert!(saw_pause_required);
    }

    #[test]
    fn process_tool_decisions_no_change_no_event() {
        let mut session = make_session();
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "test".into(),
            tool_name: "test_tool".into(),
            command: "cmd".into(),
            rule: "rule".into(),
            tool_call_id: "tc1".into(),
            integr_config_path: None,
        });
        session.set_runtime_state(SessionState::Paused, None);
        let mut rx = session.subscribe();
        let before = session.last_activity;
        std::thread::sleep(std::time::Duration::from_millis(10));

        let outcome = session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "unknown".into(),
            accepted: true,
        }]);

        assert!(outcome.accepted_ids.is_empty());
        assert_eq!(session.runtime.pause_reasons.len(), 1);
        assert_eq!(session.last_activity, before);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_process_tool_decisions_denies() {
        let mut session = make_session();
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "test".into(),
            tool_name: "test_tool".into(),
            command: "cmd".into(),
            rule: "rule".into(),
            tool_call_id: "tc1".into(),
            integr_config_path: None,
        });
        session.set_runtime_state(SessionState::Paused, None);
        let outcome = session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc1".into(),
            accepted: false,
        }]);
        assert!(outcome.accepted_ids.is_empty());
        assert_eq!(outcome.denied_ids, vec!["tc1"]);
        assert!(session.runtime.pause_reasons.is_empty());
        assert_eq!(session.runtime.state, SessionState::Paused);
    }

    #[test]
    fn test_process_tool_decisions_leaves_final_state_to_caller() {
        let mut session = make_session();
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "test".into(),
            tool_name: "test_tool".into(),
            command: "cmd".into(),
            rule: "rule".into(),
            tool_call_id: "tc1".into(),
            integr_config_path: None,
        });
        session.set_runtime_state(SessionState::Paused, None);
        session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc1".into(),
            accepted: true,
        }]);
        assert!(session.runtime.pause_reasons.is_empty());
        assert_eq!(session.runtime.state, SessionState::Paused);
    }

    #[test]
    fn test_build_queued_items() {
        let mut session = make_session();
        session.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "req-1".into(),
            priority: false,
            command: ChatCommand::UserMessage {
                content: json!("hello"),
                attachments: vec![],
                context_files: vec![],
                suppress_auto_enrichment: false,
                client_message_id: None,
                app_context_ids: Vec::new(),
            },
        });
        session.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "req-2".into(),
            priority: true,
            command: ChatCommand::Abort {},
        });
        let items = session.build_queued_items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].client_request_id, "req-1");
        assert!(!items[0].priority);
        assert_eq!(items[0].command_type, "user_message");
        assert_eq!(items[1].client_request_id, "req-2");
        assert!(items[1].priority);
        assert_eq!(items[1].command_type, "abort");
    }

    #[test]
    fn test_snapshot_includes_queued_items() {
        let mut session = make_session();
        session.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "req-1".into(),
            priority: false,
            command: ChatCommand::UserMessage {
                content: json!("test"),
                attachments: vec![],
                context_files: vec![],
                suppress_auto_enrichment: false,
                client_message_id: None,
                app_context_ids: Vec::new(),
            },
        });
        let snap = session.snapshot();
        match snap {
            ChatEvent::Snapshot {
                runtime, ..
            } => {
                assert_eq!(runtime.queue_size, 1);
                assert_eq!(runtime.queued_items.len(), 1);
                assert_eq!(runtime.queued_items[0].client_request_id, "req-1");
            }
            _ => panic!("Expected Snapshot"),
        }
    }

    #[test]
    fn test_snapshot_includes_is_compressing() {
        let mut session = make_session();
        session.is_compressing = true;

        let snap = session.snapshot();

        match snap {
            ChatEvent::Snapshot {
                runtime, ..
            } => {
                assert!(runtime.is_compressing);
            }
            _ => panic!("Expected Snapshot"),
        }
    }

    #[tokio::test]
    async fn stream_delta_updates_last_activity() {
        let mut session = make_session();
        session.start_stream();
        let before = session.last_activity;

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "hello".into(),
        }]);

        assert!(session.last_activity > before);
    }

    #[tokio::test]
    async fn stream_delta_only_resets_stream_timestamp_not_tool_timestamp() {
        let mut session = make_session();
        session.set_runtime_state(SessionState::ExecutingTools, None);
        let tool_started = session.last_tool_started_at;
        session.mark_tool_progress();
        let tool_progress = session.last_tool_progress_at;
        session.set_runtime_state(SessionState::Idle, None);
        session.last_tool_started_at = tool_started;
        session.last_tool_progress_at = tool_progress;

        session.start_stream();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        session.emit_stream_delta(vec![DeltaOp::AppendContent {
            text: "hello".into(),
        }]);

        assert!(session.last_stream_delta_at.is_some());
        assert_eq!(session.last_tool_started_at, tool_started);
        assert_eq!(session.last_tool_progress_at, tool_progress);
    }

    #[tokio::test]
    async fn empty_stream_delta_does_not_update_last_activity() {
        let mut session = make_session();
        session.start_stream();
        let before = session.last_activity;

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        session.emit_stream_delta(vec![]);

        assert_eq!(session.last_activity, before);
    }

    #[test]
    fn test_finish_stream_keeps_server_content_blocks_only_message() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![
            DeltaOp::AddServerContentBlock {
                block: json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_test",
                    "name": "web_search",
                    "input": {"query": "test"}
                }),
            },
            DeltaOp::AddServerContentBlock {
                block: json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srvtoolu_test",
                    "content": [{"type": "web_search_result", "title": "Result", "url": "https://example.com"}]
                }),
            },
        ]);
        session.finish_stream(Some("stop".to_string()));

        assert_eq!(
            session.messages.len(),
            1,
            "Server-blocks-only assistant message should be preserved"
        );
        assert_eq!(session.messages[0].server_content_blocks.len(), 2);
        assert_eq!(session.messages[0].role, "assistant");
    }

    #[test]
    fn test_finish_stream_discards_truly_empty_message() {
        let mut session = make_session();
        session.start_stream();
        // No deltas at all
        session.finish_stream(Some("stop".to_string()));

        assert_eq!(
            session.messages.len(),
            0,
            "Truly empty assistant message should be discarded"
        );
    }

    #[test]
    fn test_finish_stream_discards_usage_only_message() {
        let mut session = make_session();
        session.start_stream();
        session.emit_stream_delta(vec![DeltaOp::SetUsage {
            usage: json!({
                "prompt_tokens": 10,
                "completion_tokens": 0,
                "total_tokens": 10,
            }),
        }]);

        session.finish_stream(Some("stop".to_string()));

        assert!(session.messages.is_empty());
    }

    #[test]
    fn test_finish_stream_emits_removal_for_metadata_only_message() {
        let mut session = make_session();
        let mut rx = session.subscribe();
        let (message_id, _) = session.start_stream().unwrap();
        session.emit_stream_delta(vec![DeltaOp::MergeExtra {
            extra: serde_json::Map::from_iter([(
                "openai_response_id".to_string(),
                json!("resp_123"),
            )]),
        }]);

        session.finish_stream(Some("stop".to_string()));

        assert!(session.messages.is_empty());
        let mut found_removed = false;
        while let Ok(json) = rx.try_recv() {
            if let Ok(env) = serde_json::from_str::<EventEnvelope>(&json) {
                if matches!(env.event, ChatEvent::MessageRemoved { message_id: id } if id == message_id)
                {
                    found_removed = true;
                }
            }
        }
        assert!(found_removed);
    }

    /// Regression test: after a broadcast::Receiver lags, the handler must
    /// re-subscribe (`rx = session.subscribe()`) before capturing `event_seq`
    /// for the recovery snapshot.  Without re-subscribing, the old receiver
    /// resumes from the oldest ring-buffer entry whose seq is *lower* than the
    /// snapshot seq, causing the frontend to silently drop every subsequent event.
    ///
    /// This test simulates the handler's Lagged recovery path and asserts that
    /// the first event received after the snapshot has seq == snapshot_seq + 1.
    #[tokio::test]
    async fn test_lagged_recovery_seq_monotonicity() {
        use tokio::sync::broadcast::error::RecvError;

        // Use a tiny channel capacity so we only need to emit a handful of
        // events to trigger Lagged rather than the default 4096+.
        const SMALL_CAP: usize = 8;
        let mut session = make_session_with_capacity(SMALL_CAP);

        // Subscribe a "slow" receiver that we will intentionally lag.
        let mut slow_rx = session.subscribe();

        // Emit capacity+1 events so slow_rx is guaranteed to lag.
        let overflow_count = SMALL_CAP + 1;
        for _ in 0..overflow_count {
            session.emit(ChatEvent::QueueUpdated {
                queue_size: 0,
                queued_items: vec![],
            });
        }

        // Confirm that slow_rx is lagged.
        assert!(
            matches!(slow_rx.recv().await, Err(RecvError::Lagged(_))),
            "slow_rx should be lagged after overflow"
        );

        // --- Simulate the handler's recovery path ---
        // After Lagged, the handler must:
        //   1. Lock the session
        //   2. Re-subscribe to get a fresh receiver
        //   3. Capture event_seq for the recovery snapshot
        //   4. Drop the lock
        //   5. Emit one more event (from some background task)
        //   6. Assert first recv() on fresh_rx has seq == snapshot_seq + 1

        // Step 2-3: re-subscribe while holding the "lock" (single-threaded here).
        let mut fresh_rx = session.subscribe();
        let snapshot_seq = session.event_seq;

        // Step 5: emit one more event (e.g. a RuntimeUpdated broadcast).
        session.emit(ChatEvent::QueueUpdated {
            queue_size: 0,
            queued_items: vec![],
        });

        // Step 6: the first event from fresh_rx must have seq == snapshot_seq + 1.
        let json = fresh_rx
            .recv()
            .await
            .expect("fresh_rx should receive an event");

        let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();

        assert_eq!(
            envelope.seq,
            snapshot_seq + 1,
            "First event after re-subscribe must have seq == snapshot_seq + 1, \
             got {} (snapshot_seq={}). \
             If seq < snapshot_seq the frontend drops all events forever.",
            envelope.seq,
            snapshot_seq
        );
    }

    #[test]
    fn test_new_with_trajectory_clears_active_skill() {
        let thread = ThreadParams {
            id: "t1".into(),
            active_skill: Some("leftover-skill".to_string()),
            ..Default::default()
        };
        let session = ChatSession::new_with_trajectory(
            "t1".into(),
            vec![],
            thread,
            "2024-01-01T00:00:00Z".into(),
            None,
            Vec::new(),
            None,
        );
        assert!(
            session.thread.active_skill.is_none(),
            "active_skill must be cleared on restore"
        );
    }

    #[test]
    fn test_duplicate_request_hashset_eviction_in_sync() {
        let mut session = make_session();
        for i in 0..100 {
            session.is_duplicate_request(&format!("req-{}", i));
        }
        session.is_duplicate_request("req-100");
        assert!(!session.recent_request_ids_set.contains("req-0"));
        assert!(session.recent_request_ids_set.contains("req-100"));
        assert_eq!(
            session.recent_request_ids.len(),
            session.recent_request_ids_set.len()
        );
    }

    fn make_assistant_with_tool_calls(ids: &[&str]) -> ChatMessage {
        use crate::call_validation::{ChatToolCall, ChatToolFunction};
        ChatMessage {
            role: "assistant".to_string(),
            tool_calls: Some(
                ids.iter()
                    .map(|id| ChatToolCall {
                        id: id.to_string(),
                        index: None,
                        function: ChatToolFunction {
                            name: "shell".to_string(),
                            arguments: "{}".to_string(),
                        },
                        tool_type: "function".to_string(),
                        extra_content: None,
                        started_at_ms: None,
                        completed_at_ms: None,
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn make_pause_reason(tool_call_id: &str) -> PauseReason {
        PauseReason {
            reason_type: "confirmation".into(),
            tool_name: "shell".into(),
            command: "shell".into(),
            rule: "ask".into(),
            tool_call_id: tool_call_id.into(),
            integr_config_path: None,
        }
    }

    fn make_tool_result(tool_call_id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".to_string(),
            tool_call_id: tool_call_id.to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            tool_failed: Some(false),
            ..Default::default()
        }
    }

    fn role_sequence(session: &ChatSession) -> Vec<&str> {
        session
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect()
    }

    fn assert_cancelled_suffix(
        session: &ChatSession,
        prefix_len: usize,
        prefix: &[u8],
        ids: &[&str],
    ) {
        assert_eq!(session.messages.len(), prefix_len + ids.len());
        let actual = serde_json::to_vec(&session.messages[..prefix_len]).unwrap();
        assert_eq!(actual.as_slice(), prefix);
        for (message, id) in session.messages[prefix_len..].iter().zip(ids) {
            assert_eq!(message.role, "tool");
            assert_eq!(message.tool_call_id.as_str(), *id);
            assert_eq!(message.tool_failed, Some(true));
            assert_eq!(
                message.content.content_text_only(),
                "Tool call cancelled by interruption."
            );
        }
        assert!(!session.has_pending_tool_result_window());
    }

    #[test]
    fn denied_tool_call_produces_synthetic_tool_result_message() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["tc1"]));
        session.runtime.pause_reasons.push(make_pause_reason("tc1"));
        session.set_runtime_state(SessionState::Paused, None);

        let outcome = session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc1".into(),
            accepted: false,
        }]);

        assert_eq!(outcome.denied_ids, vec!["tc1"]);
        assert!(outcome.accepted_ids.is_empty());
        let tool_msgs: Vec<_> = session
            .messages
            .iter()
            .filter(|m| m.role == "tool")
            .collect();
        assert_eq!(tool_msgs.len(), 1);
        assert_eq!(tool_msgs[0].tool_call_id, "tc1");
        assert_eq!(
            tool_msgs[0].content,
            ChatContent::SimpleText("Tool call denied by user.".to_string())
        );
    }

    #[test]
    fn denied_then_accepted_in_same_decision_batch_keeps_accepted_running() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["tc1", "tc2"]));
        session.runtime.pause_reasons.push(make_pause_reason("tc1"));
        session.runtime.pause_reasons.push(make_pause_reason("tc2"));
        session.set_runtime_state(SessionState::Paused, None);

        let outcome = session.process_tool_decisions(&[
            ToolDecisionItem {
                tool_call_id: "tc1".into(),
                accepted: false,
            },
            ToolDecisionItem {
                tool_call_id: "tc2".into(),
                accepted: true,
            },
        ]);

        assert_eq!(outcome.accepted_ids, vec!["tc2"]);
        assert_eq!(outcome.denied_ids, vec!["tc1"]);
        let tool_msgs: Vec<_> = session
            .messages
            .iter()
            .filter(|m| m.role == "tool")
            .collect();
        assert_eq!(tool_msgs.len(), 1);
        assert_eq!(tool_msgs[0].tool_call_id, "tc1");
    }

    #[test]
    fn all_denied_synthesizes_tool_result_and_leaves_state_to_caller() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["tc1"]));
        session.runtime.pause_reasons.push(make_pause_reason("tc1"));
        session.set_runtime_state(SessionState::Paused, None);

        let outcome = session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc1".into(),
            accepted: false,
        }]);

        assert_eq!(outcome.denied_ids, vec!["tc1"]);
        assert!(session.runtime.pause_reasons.is_empty());
        assert_eq!(session.runtime.state, SessionState::Paused);
        assert_eq!(
            session.messages.iter().filter(|m| m.role == "tool").count(),
            1
        );
    }

    #[test]
    fn denied_tool_call_unmatched_id_logs_warning_but_does_not_panic() {
        let mut session = make_session();
        session.runtime.pause_reasons.push(make_pause_reason("tc1"));
        session.set_runtime_state(SessionState::Paused, None);

        let outcome = session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc1".into(),
            accepted: false,
        }]);

        assert_eq!(outcome.denied_ids, vec!["tc1"]);
        assert!(session.messages.iter().all(|m| m.role != "tool"));
        assert!(session.runtime.pause_reasons.is_empty());
        assert_eq!(session.runtime.state, SessionState::Paused);
    }

    #[test]
    fn rejected_tool_decision_event_after_synthetic_tool_result() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["tc1"]));
        session.runtime.pause_reasons.push(make_pause_reason("tc1"));
        session.set_runtime_state(SessionState::Paused, None);

        session.process_tool_decisions(&[ToolDecisionItem {
            tool_call_id: "tc1".into(),
            accepted: false,
        }]);

        assert_eq!(role_sequence(&session), vec!["assistant", "tool", "event"]);
        assert_eq!(session.messages[1].tool_call_id, "tc1");
        assert_eq!(
            session.messages[2]
                .extra
                .get("event")
                .unwrap_or(&serde_json::Value::Null)["subkind"],
            json!("tool_decision")
        );
        assert_eq!(
            session.messages[2].extra["event"]["payload"]["decision"],
            json!("reject")
        );
    }

    #[test]
    fn mixed_approve_reject_defers_event_until_accepted_tool_result() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["tc1", "tc2"]));
        session.runtime.pause_reasons.push(make_pause_reason("tc1"));
        session.runtime.pause_reasons.push(make_pause_reason("tc2"));
        session.set_runtime_state(SessionState::Paused, None);

        session.process_tool_decisions(&[
            ToolDecisionItem {
                tool_call_id: "tc1".into(),
                accepted: false,
            },
            ToolDecisionItem {
                tool_call_id: "tc2".into(),
                accepted: true,
            },
        ]);

        assert_eq!(role_sequence(&session), vec!["assistant", "tool"]);
        assert_eq!(session.post_tool_side_effects.len(), 2);

        session.add_message(make_tool_result("tc2", "accepted result"));
        session.drain_post_tool_side_effects();

        assert_eq!(
            role_sequence(&session),
            vec!["assistant", "tool", "tool", "event", "event"]
        );
        assert_eq!(
            session.messages[3].extra["event"]["payload"]["decision"],
            json!("approve")
        );
        assert_eq!(
            session.messages[4].extra["event"]["payload"]["decision"],
            json!("reject")
        );
    }

    #[test]
    fn ide_callback_event_deferred_until_all_ide_tool_results_present() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["tc1", "tc2"]));
        session.runtime.state = SessionState::WaitingIde;

        let completed =
            session.record_ide_tool_result("tc1".to_string(), "first".to_string(), false);

        assert!(!completed);
        assert_eq!(role_sequence(&session), vec!["assistant", "tool"]);
        assert_eq!(session.runtime.state, SessionState::WaitingIde);
        assert_eq!(session.post_tool_side_effects.len(), 1);
        assert!(!session.record_ide_tool_result("tc1".into(), "duplicate".into(), false));
        assert_eq!(role_sequence(&session), vec!["assistant", "tool"]);
        assert_eq!(session.post_tool_side_effects.len(), 1);

        let completed =
            session.record_ide_tool_result("tc2".to_string(), "second".to_string(), false);

        assert!(completed);
        assert_eq!(
            role_sequence(&session),
            vec!["assistant", "tool", "tool", "event", "event"]
        );
        assert_eq!(session.runtime.state, SessionState::WaitingIde);
        assert!(session.post_tool_side_effects.is_empty());
        assert_eq!(
            session.messages[3]
                .extra
                .get("event")
                .unwrap_or(&serde_json::Value::Null)["subkind"],
            json!("ide_callback")
        );
        assert_eq!(
            session.messages[4]
                .extra
                .get("event")
                .unwrap_or(&serde_json::Value::Null)["subkind"],
            json!("ide_callback")
        );
    }

    #[test]
    fn ide_tool_completion_ignores_stale_reused_tool_result_ids() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["tc1"]));
        session.add_message(make_tool_result("tc1", "old result"));
        session.add_message(ChatMessage::new("user".to_string(), "again".to_string()));
        session.add_message(make_assistant_with_tool_calls(&["tc1", "tc2"]));
        session.runtime.state = SessionState::WaitingIde;

        let completed =
            session.record_ide_tool_result("tc2".to_string(), "second".to_string(), false);

        assert!(!completed);
        assert_eq!(session.post_tool_side_effects.len(), 1);
        assert!(session.record_ide_tool_result("tc1".into(), "current result".into(), false));
        assert_eq!(
            session.messages[5].content.content_text_only(),
            "current result"
        );
    }

    #[test]
    fn interruption_refuses_late_and_unmatched_ide_callbacks() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["cancelled"]));
        session.runtime.state = SessionState::WaitingIde;
        assert!(!session.record_ide_tool_result("unknown".into(), "late".into(), false));
        assert_eq!(role_sequence(&session), vec!["assistant"]);
        session.clear_pending_tool_calls_for_interruption();
        let closed = serde_json::to_vec(&session.messages).unwrap();
        assert!(!session.record_ide_tool_result("cancelled".into(), "late".into(), false));
        assert_eq!(serde_json::to_vec(&session.messages).unwrap(), closed);

        session.add_message(make_assistant_with_tool_calls(&["current"]));
        let current = serde_json::to_vec(&session.messages).unwrap();
        assert!(!session.record_ide_tool_result("cancelled".into(), "stale".into(), false));
        session.runtime.state = SessionState::ExecutingTools;
        assert!(!session.record_ide_tool_result("current".into(), "not waiting".into(), false));
        assert_eq!(serde_json::to_vec(&session.messages).unwrap(), current);
        assert!(session.post_tool_side_effects.is_empty());
    }

    #[test]
    fn interruption_cleanup_ignores_stale_reused_tool_result_ids() {
        let mut session = make_session();
        session.add_message(make_assistant_with_tool_calls(&["tc1"]));
        session.add_message(make_tool_result("tc1", "old result"));
        session.add_message(ChatMessage::new("user".to_string(), "again".to_string()));
        session.add_message(make_assistant_with_tool_calls(&["tc1", "tc2"]));
        session.add_message(make_tool_result("tc2", "current second result"));
        let prefix = serde_json::to_vec(&session.messages).unwrap();

        session.clear_pending_tool_calls_for_interruption();

        assert_cancelled_suffix(&session, 5, &prefix, &["tc1"]);
    }

    #[test]
    fn update_legacy_source_requires_explicit_rebuild() {
        let mut session = make_session();
        session.messages = summary_fixture_messages();
        let before = serde_json::to_value(&session.messages).unwrap();
        let replacement = ChatMessage::new("assistant".into(), "edited".into());
        assert!(session.update_message("source-id", replacement).is_none());
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
    }

    fn summary_fixture_messages() -> Vec<ChatMessage> {
        let mut source = ChatMessage::new("assistant".to_string(), "original answer".to_string());
        source.message_id = "source-id".to_string();
        let mut summary = ChatMessage::new("assistant".to_string(), "summary".to_string());
        summary.message_id = "summary-id".to_string();
        summary.summarization_tier = Some("llm_segment_summary".to_string());
        summary.extra.insert(
            "compression".to_string(),
            json!({
                "kind": "llm_segment_summary",
                "insert_mode": "source_preserving",
                "source_hash": "hash-1",
                "summarized_source_message_ids": ["source-id"],
            }),
        );
        let mut report = ChatMessage::new("compression_report".to_string(), "report".to_string());
        report.message_id = "report-id".to_string();
        report.extra.insert(
            "compression_report".to_string(),
            json!({ "kind": "chat_compression_report", "source_hash": "hash-1" }),
        );
        let mut unrelated_summary =
            ChatMessage::new("assistant".to_string(), "other summary".to_string());
        unrelated_summary.message_id = "other-summary-id".to_string();
        unrelated_summary.summarization_tier = Some("llm_segment_summary".to_string());
        unrelated_summary.extra.insert(
            "compression".to_string(),
            json!({
                "kind": "llm_segment_summary",
                "source_hash": "hash-2",
                "summarized_source_message_ids": ["other-source-id"],
            }),
        );
        let mut other_source =
            ChatMessage::new("assistant".to_string(), "other answer".to_string());
        other_source.message_id = "other-source-id".to_string();
        let mut user_msg = ChatMessage::new("user".to_string(), "question".to_string());
        user_msg.message_id = "user-id".to_string();
        vec![
            user_msg,
            other_source,
            unrelated_summary,
            report,
            summary,
            source,
        ]
    }

    #[test]
    fn remove_legacy_source_preserves_archive() {
        let mut session = make_session();
        session.messages = summary_fixture_messages();
        let before = serde_json::to_value(&session.messages).unwrap();
        assert!(session.remove_message("source-id").is_none());
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
    }

    #[test]
    fn truncate_preserves_legacy_summaries_and_blocks_generation() {
        let mut session = make_session();
        session.messages = summary_fixture_messages();
        let prefix = serde_json::to_value(&session.messages[..5]).unwrap();
        session.truncate_messages(5);
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), prefix);
        assert!(session.start_stream().is_none());
    }

    #[test]
    fn reset_compaction_runtime_state_clears_reactive_breaker_and_hashes() {
        let mut session = make_session();
        session.thread.reactive_compact_attempts = Some(2);
        session.pending_max_new_tokens_boost = Some(16_000);

        session.reset_compaction_runtime_state();

        assert_eq!(session.thread.reactive_compact_attempts, None);
        assert!(session.pending_max_new_tokens_boost.is_none());
    }
}

#[cfg(test)]
mod work_metadata_commit_tests {
    use super::*;

    #[test]
    fn work_metadata_publishes_pending_persistence_before_and_commit_after() {
        let publications =
            Arc::new(crate::coordination::catalog_cache::SessionPublications::default());
        let mut session = ChatSession::new("metadata-commit".into());
        session.work_catalog_publisher = Arc::downgrade(&publications);
        session.publish_work_metadata();
        let committed = session.work_catalog_signature.clone();
        assert!(!session.trajectory_dirty);

        session.increment_version();
        let pending = session.work_catalog_signature.clone();
        assert!(session.trajectory_dirty);
        assert_ne!(
            pending, committed,
            "the change must publish together with its pending persistence"
        );
        assert!(pending.ends_with("true]"), "{pending}");

        let version = session.trajectory_version;
        assert!(session.complete_trajectory_commit(version));
        assert!(!session.trajectory_dirty);
        assert_eq!(
            session.work_catalog_signature, committed,
            "the durable commit must publish again"
        );
        assert_eq!(
            publications.source_root_hint(&session.chat_id),
            Some(crate::coordination::scope::session_source_root(&session))
        );
    }
}

#[cfg(test)]
mod accepted_control_tests {
    use super::*;
    use crate::chat::{goal_role, internal_roles, plan_role};

    #[test]
    fn accepted_control_pending_base_delta_and_cancellation() {
        for kind in ["plan", "goal"] {
            let mut session = ChatSession::new("accepted".into());
            session.turn_depth = 1;
            let base = if kind == "plan" {
                internal_roles::plan("agent", 1, "base", None)
            } else {
                internal_roles::goal("agent", 1, "base", None, true, GoalBudget::default())
            };
            let base = PendingDelivery::new(vec![base], PushMode::WhenIdle, "test", false);
            let base_id = base.id.clone();
            session.enqueue_delivery(base).unwrap();
            if kind == "plan" {
                session.install_plan("agent", "replacement");
                assert!(plan_role::current_base_plan(&session).is_some());
            } else {
                session.install_goal("agent", "replacement", true, GoalBudget::default());
                assert!(goal_role::current_base_goal(&session).is_some());
            }
            assert!(session.messages.is_empty());
            let delta = if kind == "plan" {
                internal_roles::plan_delta("test", json!({"seq": 1}), "update")
            } else {
                internal_roles::goal_delta("test", json!({"seq": 1}), "update")
            };
            let delta = PendingDelivery::new(vec![delta], PushMode::WhenIdle, "test", false);
            let delta_id = delta.id.clone();
            session.enqueue_delivery(delta).unwrap();
            let projection = session.accepted_control_projection();
            let content = if kind == "plan" {
                plan_role::synthesize_current_plan(&projection)
            } else {
                goal_role::synthesize_current_goal(&projection)
            }
            .unwrap();
            assert!(content.starts_with("base"));
            assert!(content.ends_with("update"));
            assert!(session.drain_pending_deliveries().0.is_empty());
            assert!(session
                .update_pending_delivery(&base_id, None, true)
                .is_err());
            assert!(!session
                .update_pending_delivery(&delta_id, Some(PushMode::Preempt), false)
                .unwrap());
            assert!(session.messages.is_empty());
            session
                .update_pending_delivery(&delta_id, None, true)
                .unwrap();
            session
                .update_pending_delivery(&base_id, None, true)
                .unwrap();
            assert_eq!(session.accepted_control_messages().count(), 0);
            assert!(session.messages.is_empty());
        }
    }

    #[test]
    fn accepted_control_deduplicates_and_delivers_in_order() {
        let mut session = ChatSession::new("accepted".into());
        session.turn_depth = 1;
        let base = internal_roles::plan("agent", 1, "base", None);
        let mut delta = internal_roles::plan_delta("test", json!({"seq": 1}), "update");
        delta.message_id = "delta".into();
        session
            .enqueue_delivery(PendingDelivery::new(
                vec![base],
                PushMode::WhenIdle,
                "test",
                false,
            ))
            .unwrap();
        session
            .enqueue_delivery(PendingDelivery::new(
                vec![delta.clone()],
                PushMode::WhenIdle,
                "test",
                false,
            ))
            .unwrap();
        assert!(session.drain_pending_deliveries().0.is_empty());
        session.turn_depth = 0;
        assert_eq!(session.drain_pending_deliveries().0.len(), 2);
        session.queue_post_tool_side_effect(delta);
        session.queue_post_tool_side_effect(ChatMessage::new("user".into(), "not control".into()));
        assert_eq!(
            session
                .accepted_control_messages()
                .filter(|message| {
                    message.role == "plan"
                        || message
                            .extra
                            .get("event")
                            .and_then(|event| event.get("subkind"))
                            .and_then(serde_json::Value::as_str)
                            == Some("plan_delta")
                })
                .count(),
            2,
        );
        assert_eq!(session.messages[0].content.content_text_only(), "base");
        assert_eq!(session.messages[1].content.content_text_only(), "update");
    }
}

#[cfg(test)]
mod archival_mutation_tests {
    use super::*;
    use refact_core::active_context::{
        active_context, make_reconstruction_report, writeback_active_context,
        ReconstructionMetadata,
    };

    fn message(id: &str, role: &str, text: &str) -> ChatMessage {
        let mut message = ChatMessage::new(role.into(), text.into());
        message.message_id = id.into();
        message
    }

    fn session() -> ChatSession {
        let mut session = ChatSession::new("archive".into());
        let report = make_reconstruction_report(
            vec![message("payload", "user", "active context")],
            ReconstructionMetadata::default(),
        )
        .unwrap();
        session.messages = vec![
            message("archive", "user", "historical"),
            report,
            message("suffix", "user", "latest"),
        ];
        session
    }

    #[test]
    fn authoritative_report_and_archive_reject_generic_mutations() {
        let mut session = session();
        let before = serde_json::to_value(&session.messages).unwrap();
        let version = session.trajectory_version;
        let report_id = session.messages[1].message_id.clone();
        for id in ["archive", report_id.as_str()] {
            assert!(session.remove_message(id).is_none());
            assert!(session
                .update_message(id, message(id, "user", "edited"))
                .is_none());
        }
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        assert_eq!(session.trajectory_version, version);
        assert_eq!(
            active_context(&session.messages).unwrap().messages[0].message_id,
            "payload"
        );
    }

    #[test]
    fn snapshot_edits_address_the_visible_copy_without_exposing_an_old_row() {
        let mut session = session();
        session.messages.push(message("suffix", "user", "snapshot"));
        session.refresh_persistence_history();
        assert_eq!(
            session.update_message("suffix", message("suffix", "user", "edited")),
            Some(3)
        );
        assert_eq!(session.messages[2].content.content_text_only(), "latest");
        assert_eq!(
            active_context(&session.messages).unwrap().messages[1]
                .content
                .content_text_only(),
            "edited"
        );
        assert!(session.remove_message("suffix").is_none());
        assert_eq!(session.messages[3].content.content_text_only(), "edited");
    }

    #[test]
    fn suffix_edit_preserves_report_and_invalidates_captured_writeback() {
        let mut session = session();
        let original = active_context(&session.messages).unwrap();
        let archive = serde_json::to_value(&session.messages[..2]).unwrap();
        let version = session.trajectory_version;
        assert_eq!(
            session.update_message("suffix", message("suffix", "user", "edited")),
            Some(2)
        );
        assert!(session.trajectory_version > version);
        assert_eq!(
            serde_json::to_value(&session.messages[..2]).unwrap(),
            archive
        );
        assert!(
            writeback_active_context(&session.messages, &original, &original.messages).is_err()
        );
        assert_eq!(session.remove_message("suffix"), Some(2));
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), archive);
    }

    #[test]
    fn explicit_truncate_can_resume_pre_report_history() {
        let mut session = session();
        session.truncate_messages(1);
        assert_eq!(
            active_context(&session.messages).unwrap().messages[0].message_id,
            "archive"
        );
        assert!(session.start_stream().is_some());
    }

    #[test]
    fn invalid_boundary_preserves_goal_projection_and_rejects_install() {
        let mut session = ChatSession::new("invalid".into());
        session.install_goal("agent", "live goal", true, GoalBudget::default());
        let prior = serde_json::to_value(&session.goal).unwrap();
        let mut invalid = message("invalid", "compression_report", "broken");
        invalid.extra.insert(
            "compression_report".into(),
            json!({"kind":"reconstructed_history", "schema_version":999}),
        );
        session.messages.push(invalid);
        let before = serde_json::to_value(&session.messages).unwrap();
        session.rebuild_goal_projection_from_messages();
        assert_eq!(serde_json::to_value(&session.goal).unwrap(), prior);
        assert!(session.try_accepted_control_projection().is_err());
        assert!(crate::chat::goal_role::try_current_base_goal(&session).is_err());
        assert!(session
            .enqueue_delivery(PendingDelivery::new(
                vec![crate::chat::internal_roles::goal_delta(
                    "test",
                    json!({"seq": 1}),
                    "must not enqueue",
                )],
                PushMode::WhenIdle,
                "test",
                false,
            ))
            .is_err());
        assert!(session.pending_deliveries.is_empty());
        session.install_goal("agent", "must not install", true, GoalBudget::default());
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        assert!(session
            .enqueue_delivery(PendingDelivery::new(
                vec![crate::chat::internal_roles::goal_delta(
                    "test",
                    json!({"seq": 1}),
                    "must not enqueue",
                )],
                PushMode::Append,
                "test",
                false,
            ))
            .is_err());
        assert!(session.pending_deliveries.is_empty());
        assert!(session.start_stream().is_none());
    }

    #[test]
    fn payload_controls_and_queued_deltas_project_once_without_archived_controls() {
        use crate::chat::{goal_role, internal_roles, plan_role};
        for kind in ["goal", "plan"] {
            let mut session = session();
            let mut base = if kind == "goal" {
                internal_roles::goal("agent", 1, "active base", None, true, GoalBudget::default())
            } else {
                internal_roles::plan("agent", 1, "active base", None)
            };
            base.message_id = "base".into();
            let mut archived = base.clone();
            archived.message_id = "archived-control".into();
            archived.content = ChatContent::SimpleText("obsolete base".into());
            archived.extra.get_mut(kind).unwrap()["version"] = json!(99);
            let mut delta = if kind == "goal" {
                internal_roles::goal_delta("test", json!({"seq":1}), "payload delta")
            } else {
                internal_roles::plan_delta("test", json!({"seq":1}), "payload delta")
            };
            delta.message_id = "delta".into();
            session.messages = vec![
                archived,
                make_reconstruction_report(
                    vec![base, delta.clone()],
                    ReconstructionMetadata::default(),
                )
                .unwrap(),
            ];
            session.queue_post_tool_side_effect(delta);
            let mut queued = if kind == "goal" {
                internal_roles::goal_delta("test", json!({"seq":2}), "queued delta")
            } else {
                internal_roles::plan_delta("test", json!({"seq":2}), "queued delta")
            };
            queued.message_id = "queued".into();
            session.pending_deliveries.push_back(PendingDelivery::new(
                vec![queued],
                PushMode::WhenIdle,
                "test",
                false,
            ));
            let before = serde_json::to_value(&session.messages).unwrap();
            let projection = session.try_accepted_control_projection().unwrap();
            assert_eq!(
                projection
                    .messages
                    .iter()
                    .filter(|message| {
                        message.role == kind
                            || message
                                .extra
                                .get("event")
                                .and_then(|event| event.get("subkind"))
                                .and_then(serde_json::Value::as_str)
                                == Some(if kind == "goal" {
                                    "goal_delta"
                                } else {
                                    "plan_delta"
                                })
                    })
                    .count(),
                3,
            );
            let content = if kind == "goal" {
                assert_eq!(
                    goal_role::current_base_goal(&session).unwrap().message_id,
                    "base"
                );
                goal_role::synthesize_current_goal(&projection)
            } else {
                assert_eq!(
                    plan_role::try_current_base_plan(&session)
                        .unwrap()
                        .unwrap()
                        .message_id,
                    "base"
                );
                plan_role::synthesize_current_plan(&projection)
            }
            .unwrap();
            assert!(!content.contains("obsolete"));
            assert_eq!(content.matches("payload delta").count(), 1);
            assert_eq!(content.matches("queued delta").count(), 1);
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        }
    }

    #[test]
    fn transferred_goal_payload_writeback_preserves_archived_original() {
        use crate::chat::internal_roles;
        let mut session = session();
        let mut goal = internal_roles::goal("agent", 1, "live", None, true, GoalBudget::default());
        goal.message_id = "goal".into();
        session.messages = vec![
            goal.clone(),
            make_reconstruction_report(vec![goal], ReconstructionMetadata::default()).unwrap(),
        ];
        let archive = serde_json::to_value(&session.messages[0]).unwrap();
        let original = active_context(&session.messages).unwrap();
        let mut transformed = original.messages.clone();
        transformed[0].extra.get_mut("goal").unwrap()["active"] = json!(false);
        transformed[0].extra.get_mut("goal").unwrap()["status"] = json!("transferred");
        transformed[0].extra.get_mut("goal").unwrap()["transferred_to"] = json!("target");
        session.replace_messages(
            writeback_active_context(&session.messages, &original, &transformed).unwrap(),
        );
        assert_eq!(serde_json::to_value(&session.messages[0]).unwrap(), archive);
        assert_eq!(
            session.goal.as_ref().unwrap().status,
            GoalStatus::Transferred
        );
        assert_eq!(
            session.goal.as_ref().unwrap().transferred_to.as_deref(),
            Some("target")
        );
    }
}

#[cfg(test)]
mod feed_delivery_queue_tests {
    use super::*;
    use crate::feeds::delivery::{CONTEXT_SOURCE, WAKE_SOURCE};

    fn pending(id: &str, source: &str, wake: bool) -> PendingDelivery {
        PendingDelivery::with_id(
            id,
            vec![ChatMessage::new("user".into(), id.into())],
            PushMode::Append,
            source,
            wake,
        )
    }

    fn queue(session: &ChatSession) -> Vec<(&str, &str, bool)> {
        session
            .pending_deliveries
            .iter()
            .map(|delivery| {
                (
                    delivery.id.as_str(),
                    delivery.source.as_str(),
                    delivery.wake,
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn withdrawn_deliveries_leave_the_queue_but_stay_known() {
        let mut session = ChatSession::new("feed-queue".into());
        session.start_stream().unwrap();
        let queued = DeliveryOutcome::Queued;
        assert_eq!(
            session
                .enqueue_delivery(pending("plain", "test", true))
                .unwrap(),
            queued
        );
        let wake = pending("feed:f1:1", WAKE_SOURCE, true);
        assert_eq!(session.enqueue_delivery(wake).unwrap(), queued);

        let withdrawn =
            session.withdraw_pending_deliveries(|delivery| delivery.source == WAKE_SOURCE);
        assert_eq!(withdrawn.len(), 1);
        assert_eq!(withdrawn[0].id, "feed:f1:1");
        assert_eq!(queue(&session), vec![("plain", "test", true)]);
        assert_eq!(session.delivery_status("feed:f1:1"), DeliveryStatus::Failed);
        let again = pending("feed:f1:1", WAKE_SOURCE, true);
        assert_eq!(
            session.enqueue_delivery(again).unwrap(),
            DeliveryOutcome::Duplicate,
            "a withdrawn delivery is never admitted again"
        );
        assert!(session.withdraw_pending_deliveries(|_| false).is_empty());
    }

    #[tokio::test]
    async fn only_a_still_pending_delivery_is_refreshed() {
        let mut session = ChatSession::new("feed-refresh".into());
        session.start_stream().unwrap();
        session
            .enqueue_delivery(pending("feed:f1:2", WAKE_SOURCE, true))
            .unwrap();
        let newer = vec![ChatMessage::new("event".into(), "newer".into())];
        assert!(session.refresh_pending_delivery("feed:f1:2", newer.clone()));
        assert_eq!(
            session.pending_deliveries[0].messages[0]
                .content
                .content_text_only(),
            "newer"
        );
        assert_eq!(queue(&session), vec![("feed:f1:2", WAKE_SOURCE, true)]);
        assert!(!session.refresh_pending_delivery("missing", newer));
        assert!(!session.refresh_pending_delivery("feed:f1:2", vec![]));
    }

    #[tokio::test]
    async fn queued_feed_context_never_interrupts_a_wait() {
        let mut session = ChatSession::new("feed-wait".into());
        session.start_stream().unwrap();
        session.interruptible_waits = 1;
        let context = pending("context", CONTEXT_SOURCE, false);
        assert_eq!(
            session.enqueue_delivery(context).unwrap(),
            DeliveryOutcome::Queued
        );
        assert!(
            !session.wait_interrupt_flag.load(Ordering::SeqCst),
            "passive context waits for a planned request"
        );
        let ordinary = pending("ordinary", "test", false);
        assert_eq!(
            session.enqueue_delivery(ordinary).unwrap(),
            DeliveryOutcome::Queued
        );
        assert!(
            session.wait_interrupt_flag.load(Ordering::SeqCst),
            "an ordinary delivery still interrupts it"
        );
    }

    #[tokio::test]
    async fn suppressing_wakes_cancels_a_pending_feed_wake_outright() {
        let mut session = ChatSession::new("feed-stop".into());
        session.start_stream().unwrap();
        session
            .enqueue_delivery(pending("feed:f1:3", WAKE_SOURCE, true))
            .unwrap();
        session
            .enqueue_delivery(pending("other", "test", true))
            .unwrap();
        session.suppress_delivery_wakes();
        assert_eq!(
            queue(&session),
            vec![("other", "test", false)],
            "the feed wake is gone, not turned into an ordinary row"
        );
        assert_eq!(session.delivery_status("feed:f1:3"), DeliveryStatus::Failed);
    }
}
