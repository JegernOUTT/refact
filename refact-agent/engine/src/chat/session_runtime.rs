use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::Mutex as AMutex;
use tracing::{info, warn};

use crate::agents::types::AgentListFilter;
use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::exec::{ExecMode, ExecProcessFilter, ExecProcessSnapshot, ExecStatusKind};
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{HookPayload, get_project_dir_string, run_observation_hooks};

use super::session::{SessionsMap, should_replace_background_agent};
use super::types::*;
use super::types::session_idle_timeout;
use super::trajectories::first_system_prompt;

fn background_process_cleanup_modes(include_services: bool) -> Vec<ExecMode> {
    if include_services {
        vec![ExecMode::Background, ExecMode::Service]
    } else {
        vec![ExecMode::Background]
    }
}

pub async fn clean_background_processes_for_chat(
    app: AppState,
    chat_id: &str,
    include_services: bool,
) -> Result<Vec<ExecProcessSnapshot>, String> {
    let mut killed = Vec::new();
    for mode in background_process_cleanup_modes(include_services) {
        for status in [ExecStatusKind::Starting, ExecStatusKind::Running] {
            killed.extend(
                app.runtime
                    .exec_registry
                    .remove_by_owner(ExecProcessFilter {
                        chat_id: Some(chat_id.to_string()),
                        mode: Some(mode.clone()),
                        status: Some(status),
                        ..ExecProcessFilter::default()
                    })
                    .await?,
            );
        }
    }
    killed.sort_by(|a, b| a.meta.process_id.as_str().cmp(b.meta.process_id.as_str()));
    Ok(killed)
}

pub fn snapshot_with_agents(
    app: AppState,
    session: &ChatSession,
) -> impl std::future::Future<Output = (ChatEvent, Vec<BackgroundAgentSummary>)> + Send + 'static {
    snapshot_with_agents_mode(app, session, true)
}

pub fn snapshot_with_agents_mode(
    app: AppState,
    session: &ChatSession,
    include_messages: bool,
) -> impl std::future::Future<Output = (ChatEvent, Vec<BackgroundAgentSummary>)> + Send + 'static {
    let snapshot = if include_messages {
        session.snapshot()
    } else {
        session.snapshot_without_messages()
    };
    snapshot_event_with_agents(app, session, snapshot)
}

fn snapshot_event_with_agents(
    app: AppState,
    session: &ChatSession,
    mut snapshot: ChatEvent,
) -> impl std::future::Future<Output = (ChatEvent, Vec<BackgroundAgentSummary>)> + Send + 'static {
    let chat_id = session.chat_id.clone();
    let base_background_agents: HashMap<String, BackgroundAgentSummary> =
        session.background_agents.clone();
    async move {
        let browser =
            crate::wiring::integrations::browser_snapshot_for_chat(app.clone(), &chat_id).await;
        let mut background_agents = base_background_agents;
        let agents = app
            .agents
            .list_for_parent(&chat_id, AgentListFilter::default())
            .await;
        for agent in agents.iter().map(BackgroundAgentSummary::from) {
            if should_replace_background_agent(background_agents.get(&agent.agent_id), &agent) {
                background_agents.insert(agent.agent_id.clone(), agent);
            }
        }
        let mut background_agents: Vec<_> = background_agents.into_values().collect();
        background_agents.sort_by(|a, b| {
            b.change_seq
                .cmp(&a.change_seq)
                .then(a.agent_id.cmp(&b.agent_id))
        });
        if let ChatEvent::Snapshot {
            background_agents: snapshot_background_agents,
            browser: snapshot_browser,
            ..
        } = &mut snapshot
        {
            *snapshot_background_agents = background_agents.clone();
            *snapshot_browser = browser;
        }
        (snapshot, background_agents)
    }
}

async fn migrate_legacy_frozen_prefix_on_open(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) {
    let installed = {
        let mut session = session_arc.lock().await;
        // Loaded legacy prefixes are useful as read-time metadata, but must not
        // be installed or written until this chat actually requests a reply.
        if session.thread.model_contract_version < refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION {
            return;
        }
        let prefix = session.thread.frozen_request_prefix.as_ref();
        let needs_prefix = prefix.is_none();
        let needs_legacy_save = prefix
            .map(|prefix| prefix.tools_canonical.is_none() && prefix.system_prompt.is_some())
            .unwrap_or(false);
        if needs_prefix {
            let system_prompt = first_system_prompt(&session.messages);
            super::trajectories::ensure_frozen_prefix(&mut session, system_prompt, None).is_some()
        } else if needs_legacy_save {
            session.increment_version();
            true
        } else {
            false
        }
    };
    if installed {
        super::trajectories::maybe_save_trajectory_background(app, session_arc);
    }
}

async fn reconcile_loaded_card_pause(app: &AppState, session_arc: &Arc<AMutex<ChatSession>>) {
    let (meta, revision) = {
        let session = session_arc.lock().await;
        let Some(meta) = session
            .thread
            .task_meta
            .clone()
            .filter(|meta| meta.role == "agents")
        else {
            return;
        };
        (meta, session.planner_pause_revision)
    };
    let Some(card_id) = meta.card_id.as_deref() else {
        return;
    };
    let board = match crate::tasks::storage::load_board(app.gcx.clone(), &meta.task_id).await {
        Ok(board) => board,
        Err(error) => {
            warn!(
                "Failed to reconcile planner pause for {} card {card_id}: {error}",
                meta.task_id
            );
            return;
        }
    };
    let pause = board
        .get_card(card_id)
        .filter(|card| card.column == "doing")
        .and_then(|card| {
            card.paused_at
                .as_ref()
                .map(|since| (since.clone(), card.paused_by.clone()))
        });
    #[cfg(test)]
    super::planner_pause_load_race_tests::after_reconcile_board_read().await;

    let mut session = session_arc.lock().await;
    if session.planner_pause_revision == revision
        && session.update_card_planner_pause(&meta.task_id, card_id, pause)
    {
        session.planner_pause_at_boundary();
    }
}

#[cfg(test)]
tokio::task_local! {
    static EXECUTION_SNAPSHOT_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    pub(crate) static EXECUTION_FENCE_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static OPERATION_WAIT_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

pub(crate) async fn board_execution(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
) -> Result<
    Option<Arc<crate::agents::execution::RunExecution>>,
    crate::tasks::admission::ExecutionUnavailable,
> {
    let result = board_execution_inner(app, session_arc).await;
    if let Err(reason) = result {
        if reason.persistent() {
            let (meta, source) = {
                let session = session_arc.lock().await;
                (
                    session.thread.task_meta.clone(),
                    crate::coordination::scope::session_source_root(&session),
                )
            };
            let board = meta.as_ref().and_then(|meta| {
                app.gcx.task_card_states.execution_board(
                    &app.gcx.config_dir,
                    source.as_deref(),
                    &meta.task_id,
                )
            });
            let owner = board.as_ref().and_then(|board| board.owner_chat_id.clone());
            let (expected, actual) = match reason {
                crate::tasks::admission::ExecutionUnavailable::StaleBinding(
                    crate::tasks::admission::StaleReason::PlannerNotInCustody,
                ) => (
                    meta.as_ref().and_then(|meta| meta.planner_chat_id.clone()),
                    owner.clone(),
                ),
                crate::tasks::admission::ExecutionUnavailable::StaleBinding(
                    crate::tasks::admission::StaleReason::ClaimHeldByOther,
                ) => (
                    Some(session_arc.lock().await.chat_id.clone()),
                    board
                        .as_ref()
                        .and_then(|board| {
                            meta.as_ref()
                                .and_then(|meta| meta.card_id.as_deref())
                                .and_then(|id| board.card_claim(id))
                        })
                        .map(|claim| claim.claimant_chat_id.clone()),
                ),
                _ => (None, None),
            };
            let condition = reason.condition();
            tracing::warn!(target: "board_execution", condition, ?expected, ?actual, "stale board binding");
            session_arc.lock().await.runtime.interruption =
                Some(refact_chat_api::BoardInterruption {
                    condition,
                    expected,
                    actual,
                    owner_chat_id: owner,
                    at: chrono::Utc::now().to_rfc3339(),
                });
        }
    }
    if result.is_ok() {
        let mut session = session_arc.lock().await;
        if session.runtime.interruption.take().is_some()
            && session.runtime.state == SessionState::Interrupted
            && !session.runtime.paused
            && session.runtime.pause_reasons.is_empty()
            && !session.planner_paused()
        {
            session.set_runtime_state(SessionState::Idle, None);
        }
    }
    result
}

async fn board_execution_inner(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
) -> Result<
    Option<Arc<crate::agents::execution::RunExecution>>,
    crate::tasks::admission::ExecutionUnavailable,
> {
    use crate::tasks::admission::{current_execution, ExecutionUnavailable, StaleReason};

    let (chat_id, thread, source, closed, restored_pending_tools, abort) = {
        let session = session_arc.lock().await;
        if session.worker_restore_authority == WorkerRestoreAuthority::RetiredHistorical {
            return Err(ExecutionUnavailable::StaleBinding(
                StaleReason::CardBindingMismatch,
            ));
        }
        (
            session.chat_id.clone(),
            session.thread.clone(),
            crate::coordination::scope::session_source_root(&session),
            session.closed,
            session.board_restored_pending_tools,
            session.abort_flag.clone(),
        )
    };
    let Some(meta) = thread
        .task_meta
        .clone()
        .filter(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
    else {
        return Ok(None);
    };
    if let Some(agent_id) = app.agents.find_agent_id_by_child_chat_id(&chat_id).await {
        let session = session_arc.lock().await;
        let thread = &session.thread;
        if app
            .agent_executions
            .saved_config(&agent_id)
            .is_some_and(|config| {
                config.stateful
                    && config.chat_id.as_deref() == Some(chat_id.as_str())
                    && config.parent_id == thread.parent_id
                    && config.root_chat_id == thread.root_chat_id
                    && config.task_meta == thread.task_meta
            })
        {
            return Ok(None);
        }
        return Err(ExecutionUnavailable::StaleBinding(
            crate::tasks::admission::StaleReason::RunnerConfigMismatch,
        ));
    }
    let execution = current_execution(app, &chat_id).map_err(|reason| {
        if restored_pending_tools && reason == ExecutionUnavailable::Missing {
            return ExecutionUnavailable::PendingToolReconciliation;
        }
        if reason == ExecutionUnavailable::Cancelled
            && (abort.load(Ordering::SeqCst) || app.runtime.shutdown_flag.load(Ordering::Relaxed))
        {
            tracing::debug!(chat_id = %chat_id, "Local abort/shutdown interrupted execution admission");
            ExecutionUnavailable::Held
        } else {
            reason
        }
    })?;
    if restored_pending_tools {
        return Err(ExecutionUnavailable::PendingToolReconciliation);
    }
    #[cfg(test)]
    if let Ok((entered, resume)) = EXECUTION_SNAPSHOT_GATE.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
    }
    if closed || meta.task_id.is_empty() {
        return Err(ExecutionUnavailable::StaleBinding(
            StaleReason::SessionClosed,
        ));
    }
    if abort.load(Ordering::SeqCst) || app.runtime.shutdown_flag.load(Ordering::Relaxed) {
        return Err(ExecutionUnavailable::Held);
    }
    let committed_board = || {
        app.gcx
            .task_card_states
            .execution_board(&app.gcx.config_dir, source.as_deref(), &meta.task_id)
            .ok_or(ExecutionUnavailable::StaleBinding(
                StaleReason::BoardUnreadable,
            ))
    };
    let board = committed_board()?;
    let checked = validate_board_execution_binding(&board, &meta, &chat_id);
    #[cfg(test)]
    if let Ok((entered, resume)) = EXECUTION_FENCE_GATE.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
    }
    let session = session_arc.lock().await;
    let _owner = app
        .chat
        .sessions
        .owner_guard(&chat_id)
        .filter(|owner| owner.is_owner(session_arc))
        .ok_or(ExecutionUnavailable::StaleBinding(
            StaleReason::SessionReplaced,
        ))?;
    if abort.load(Ordering::SeqCst) || app.runtime.shutdown_flag.load(Ordering::Relaxed) {
        return Err(ExecutionUnavailable::Held);
    }
    let latest = committed_board()?;
    if Arc::ptr_eq(&board, &latest) {
        checked?;
    } else {
        validate_board_execution_binding(&latest, &meta, &chat_id)?;
    }
    if session.closed
        || session.chat_id != chat_id
        || !session
            .thread
            .task_meta
            .as_ref()
            .is_some_and(|current| custody_equivalent_meta(&latest, &meta, current))
        || crate::coordination::scope::session_source_root(&session) != source
    {
        return Err(ExecutionUnavailable::StaleBinding(
            crate::tasks::admission::StaleReason::SessionIdentityDrift,
        ));
    }
    let current = current_execution(app, &chat_id).map_err(|reason| {
        if reason == ExecutionUnavailable::Cancelled
            && (abort.load(Ordering::SeqCst) || app.runtime.shutdown_flag.load(Ordering::Relaxed))
        {
            tracing::debug!(
                chat_id = %chat_id,
                "Local abort/shutdown interrupted execution fence"
            );
            ExecutionUnavailable::Held
        } else {
            reason
        }
    })?;
    if !Arc::ptr_eq(&execution, &current) {
        return Err(ExecutionUnavailable::StaleBinding(
            crate::tasks::admission::StaleReason::ExecutionReplaced,
        ));
    }
    Ok(Some(execution))
}

fn validate_board_execution_binding(
    board: &crate::tasks::types::TaskBoard,
    meta: &TaskMeta,
    chat_id: &str,
) -> Result<(), crate::tasks::admission::ExecutionUnavailable> {
    use crate::tasks::admission::{ExecutionUnavailable, StaleReason};

    let planner = meta
        .planner_chat_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or(ExecutionUnavailable::StaleBinding(
            StaleReason::PlannerUnbound,
        ))?;
    if !board.planner_binding_is_current(planner) {
        return Err(ExecutionUnavailable::StaleBinding(
            StaleReason::PlannerNotInCustody,
        ));
    }
    let card = meta
        .card_id
        .as_deref()
        .and_then(|id| board.get_card(id))
        .filter(|card| card.column == "doing")
        .ok_or(ExecutionUnavailable::StaleBinding(
            StaleReason::CardNotDoing,
        ))?;
    let agent = meta.agent_id.as_deref().filter(|id| !id.is_empty()).ok_or(
        ExecutionUnavailable::StaleBinding(StaleReason::AgentUnbound),
    )?;
    let bound = if let Some(variants) = &card.ab_variants {
        variants.winner.is_none()
            && [&variants.a, &variants.b].iter().any(|variant| {
                variant.chat_id == chat_id && variant.agent_id == agent && variant.finish.is_none()
            })
    } else if !card.team_members.is_empty() {
        card.team_members
            .iter()
            .any(|member| member.agent_chat_id.as_deref() == Some(chat_id))
    } else {
        card.agent_chat_id.as_deref() == Some(chat_id) && card.assignee.as_deref() == Some(agent)
    };
    if !bound {
        return Err(ExecutionUnavailable::StaleBinding(
            StaleReason::CardBindingMismatch,
        ));
    }
    if card.ab_variants.is_none()
        && card.team_members.is_empty()
        && board
            .card_claim(&card.id)
            .is_some_and(|claim| claim.claimant_chat_id != chat_id)
    {
        return Err(ExecutionUnavailable::StaleBinding(
            StaleReason::ClaimHeldByOther,
        ));
    }
    Ok(())
}

fn custody_equivalent_meta(
    board: &crate::tasks::types::TaskBoard,
    before: &TaskMeta,
    current: &TaskMeta,
) -> bool {
    let mut projected = current.clone();
    projected.planner_chat_id = before.planner_chat_id.clone();
    projected == *before
        && current
            .planner_chat_id
            .as_deref()
            .is_some_and(|planner| board.planner_binding_is_current(planner))
}

pub(crate) fn interrupt_board_execution(
    session: &mut ChatSession,
    reason: crate::tasks::admission::ExecutionUnavailable,
) {
    if reason == crate::tasks::admission::ExecutionUnavailable::Held {
        return;
    }
    if !reason.persistent() {
        session.stream_started_at = None;
        let state = if session.runtime.paused
            || !session.runtime.pause_reasons.is_empty()
            || session.planner_paused()
        {
            SessionState::Paused
        } else {
            SessionState::WaitingUserInput
        };
        session.set_runtime_state(state, Some(reason.recovery_message()));
        return;
    }
    let state = if session.planner_paused()
        || session.runtime.paused
        || !session.runtime.pause_reasons.is_empty()
    {
        SessionState::Paused
    } else {
        SessionState::Interrupted
    };
    if session
        .runtime
        .interruption
        .as_ref()
        .map(|value| value.condition.as_str())
        != Some(reason.condition().as_str())
    {
        session.runtime.interruption = Some(refact_chat_api::BoardInterruption {
            condition: reason.condition(),
            expected: None,
            actual: None,
            owner_chat_id: session
                .thread
                .task_meta
                .as_ref()
                .and_then(|meta| meta.planner_chat_id.clone()),
            at: chrono::Utc::now().to_rfc3339(),
        });
    }
    session.stream_started_at = None;
    let mut message = reason.recovery_message();
    if let Some(detail) = &session.runtime.interruption {
        if detail.expected.is_some() || detail.actual.is_some() {
            message = message.replacen(
                ". No model",
                &format!(
                    " expected={} actual={}. No model",
                    detail.expected.as_deref().unwrap_or("none"),
                    detail.actual.as_deref().unwrap_or("none")
                ),
                1,
            );
        }
    }
    session.set_runtime_state(state, Some(message));
}

pub(crate) fn board_execution_interrupted(session: &ChatSession) -> bool {
    session.runtime.interruption.is_some()
}

pub(crate) struct BoardOperation {
    pub(crate) execution: Arc<crate::agents::execution::RunExecution>,
    _operation: crate::agents::execution::OperationGuard,
}

pub(crate) async fn begin_board_operation(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
) -> Result<Option<BoardOperation>, crate::tasks::admission::ExecutionUnavailable> {
    begin_board_operation_inner(app, session_arc, false).await
}

pub(crate) async fn begin_board_decision_operation(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
) -> Result<Option<BoardOperation>, crate::tasks::admission::ExecutionUnavailable> {
    begin_board_operation_inner(app, session_arc, true).await
}

async fn begin_board_operation_inner(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    confirmation: bool,
) -> Result<Option<BoardOperation>, crate::tasks::admission::ExecutionUnavailable> {
    use crate::tasks::admission::ExecutionUnavailable;

    let result = async {
        let Some(execution) = board_execution(app, session_arc).await? else {
            return Ok(None);
        };
        let (abort, cancellation) = {
            let session = session_arc.lock().await;
            if session.planner_paused() || (!confirmation && (session.runtime.paused || !session.runtime.pause_reasons.is_empty())) {
                return Err(ExecutionUnavailable::Held);
            }
            (session.abort_flag.clone(), session.execution_cancellation.clone())
        };
        #[cfg(test)]
        if let Ok((entered, resume)) = OPERATION_WAIT_GATE.try_with(Clone::clone) {
            entered.notify_one();
            resume.notified().await;
        }
        if abort.load(Ordering::SeqCst) || app.runtime.shutdown_flag.load(Ordering::Relaxed) {
            return Err(ExecutionUnavailable::Held);
        }
        let shutdown = &app.gcx.shutdown;
        let operation = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(ExecutionUnavailable::Held),
            _ = shutdown.cancelled() => return Err(ExecutionUnavailable::Held),
            result = execution.begin_operation() => result.map_err(|_| if abort.load(Ordering::SeqCst) { ExecutionUnavailable::Held } else { ExecutionUnavailable::Cancelled })?,
        };
        let current = board_execution(app, session_arc).await?
            .ok_or(ExecutionUnavailable::StaleBinding(crate::tasks::admission::StaleReason::ExecutionReplaced))?;
        if !Arc::ptr_eq(&execution, &current) {
            return Err(ExecutionUnavailable::StaleBinding(crate::tasks::admission::StaleReason::ExecutionReplaced));
        }
        Ok(Some(BoardOperation { execution: execution.clone(), _operation: operation }))
    }.await;
    if let Err(reason) = result.as_ref() {
        interrupt_board_execution(&mut *session_arc.lock().await, *reason);
    }
    result
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionOpenError {
    Closed,
    NotFound,
    Busy,
    DraftStale,
    DraftModesUnreadable(String),
    WorkerReplaced,
    WorkerIdentityInvalid,
    WorkerHistoryReadOnly,
    GoalRetained,
    GoalCustodyConflict,
    GoalCustodyUnavailable,
    SeedConflict {
        reason: &'static str,
        revision: refact_chat_api::versioned_settings::SettingsRevision,
    },
    Failed(String),
}

const SESSION_OPEN_FAILED_TEXT: &str = "chat could not be opened";
pub(crate) const SESSION_OPEN_DRAIN_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10);

impl SessionOpenError {
    pub(super) fn is_worker_custody_error(&self) -> bool {
        matches!(
            self,
            Self::WorkerReplaced | Self::WorkerIdentityInvalid | Self::WorkerHistoryReadOnly
        )
    }

    pub fn status_code(&self) -> axum::http::StatusCode {
        match self {
            Self::NotFound => axum::http::StatusCode::NOT_FOUND,
            Self::Closed | Self::Busy | Self::GoalCustodyUnavailable => {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            }
            Self::WorkerReplaced | Self::WorkerIdentityInvalid | Self::WorkerHistoryReadOnly => {
                axum::http::StatusCode::FORBIDDEN
            }
            Self::DraftStale
            | Self::DraftModesUnreadable(_)
            | Self::GoalRetained
            | Self::GoalCustodyConflict
            | Self::SeedConflict {
                ..
            } => axum::http::StatusCode::CONFLICT,
            Self::Failed(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn failed(chat_id: &str, detail: impl std::fmt::Display) -> Self {
        let detail = detail.to_string();
        warn!(%chat_id, %detail, "session open failed");
        Self::Failed(detail)
    }
}

impl std::fmt::Display for SessionOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("chat not found"),
            Self::Closed => f.write_str("chat is closing or the engine is shutting down; retry"),
            Self::Busy => f.write_str("chat lifecycle change in progress; retry"),
            Self::WorkerReplaced => f.write_str("this task worker was replaced by another attempt"),
            Self::WorkerIdentityInvalid => f.write_str("this task worker has invalid saved identity"),
            Self::WorkerHistoryReadOnly => f.write_str("retired task worker history is read-only"),
            Self::DraftStale => f.write_str("draft settings are no longer valid"),
            Self::DraftModesUnreadable(reason) => f.write_str(reason),
            Self::GoalRetained => f.write_str("this trajectory's goal was retained as project work; finish removing this copy and recover the goal from the project"),
            Self::GoalCustodyConflict => f.write_str("this chat has a trajectory goal and controls separate durable work; reconcile custody before opening it"),
            Self::GoalCustodyUnavailable => f.write_str("the project goal store is unavailable; restore access before opening the chat"),
            Self::SeedConflict { reason, .. } => f.write_str(reason),
            Self::Failed(_) => f.write_str(SESSION_OPEN_FAILED_TEXT),
        }
    }
}

impl std::error::Error for SessionOpenError {}

impl From<SessionOpenError> for String {
    fn from(error: SessionOpenError) -> Self {
        error.to_string()
    }
}

impl From<SessionOpenError> for crate::custom_error::ScratchError {
    fn from(error: SessionOpenError) -> Self {
        crate::custom_error::ScratchError::new(error.status_code(), error.to_string())
    }
}

pub(super) async fn lock_live_session_for_stop(
    sessions: &SessionsMap,
    chat_id: &str,
    shutdown: &tokio_util::sync::CancellationToken,
) -> Result<
    Option<(
        Arc<AMutex<ChatSession>>,
        tokio::sync::OwnedMutexGuard<ChatSession>,
    )>,
    SessionOpenError,
> {
    if reserved_for_delete(sessions, chat_id) {
        return Err(SessionOpenError::Busy);
    }
    let deadline = tokio::time::Instant::now() + SESSION_OPEN_DRAIN_TIMEOUT;
    let lock = async {
        loop {
            let existing = sessions.read().await.get(chat_id).cloned();
            let Some(arc) = existing else {
                return Ok(None);
            };
            let session = arc.clone().lock_owned().await;
            let Ok(registered) = sessions.try_read() else {
                // Never await the map while holding a session: removal can take the map first.
                drop(session);
                drop(sessions.read().await);
                continue;
            };
            if reserved_for_delete(sessions, chat_id) {
                return Err(SessionOpenError::Busy);
            }
            if !registered
                .get(chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, &arc))
            {
                continue;
            }
            if session.closed || session_restoring(sessions, &arc) {
                return Ok(None);
            }
            // Admission sees the registered incarnation under its session lock; the map is not
            // held through supervision revocation or cancellation.
            return Ok(Some((arc, session)));
        }
    };
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err(SessionOpenError::Closed),
        _ = tokio::time::sleep_until(deadline) => Err(SessionOpenError::Busy),
        result = lock => result,
    }
}

pub async fn get_or_create_session_with_trajectory(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
) -> Result<Arc<AMutex<ChatSession>>, SessionOpenError> {
    use futures::FutureExt;
    get_or_create_session_with_trajectory_body(app, sessions, chat_id)
        .boxed()
        .await
}

async fn get_or_create_session_with_trajectory_body(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
) -> Result<Arc<AMutex<ChatSession>>, SessionOpenError> {
    Box::pin(get_or_create_session(
        app,
        sessions,
        chat_id,
        SessionOpen::Ordinary,
    ))
    .await
    .map(|opened| opened.session)
}

pub(super) async fn open_ordinary_send_session(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
) -> Result<Arc<AMutex<ChatSession>>, SessionOpenError> {
    Box::pin(get_or_create_session(
        app,
        sessions,
        chat_id,
        SessionOpen::Send,
    ))
    .await
    .map(|opened| opened.session)
}

pub(super) struct OpenedSession {
    pub(super) session: Arc<AMutex<ChatSession>>,
    pub(super) created: bool,
}

pub(super) async fn open_chat_session(
    app: AppState,
    chat_id: &str,
    seed: Option<super::versioned_settings::OrdinaryPatch>,
) -> Result<OpenedSession, SessionOpenError> {
    let sessions = app.chat.sessions.clone();
    Box::pin(get_or_create_session(
        app,
        &sessions,
        chat_id,
        SessionOpen::ClientOpen(seed),
    ))
    .await
}

pub(super) async fn resume_existing_chat(
    app: AppState,
    chat_id: &str,
) -> Result<OpenedSession, SessionOpenError> {
    let sessions = app.chat.sessions.clone();
    if let Some(live) = sessions.committed_session(chat_id) {
        if super::trajectories::is_deleted(&app, &live).await {
            return Err(SessionOpenError::NotFound);
        }
    }
    Box::pin(get_or_create_session(
        app,
        &sessions,
        chat_id,
        SessionOpen::Resume,
    ))
    .await
}

pub(super) async fn open_draft_send_session(
    app: AppState,
    chat_id: &str,
    draft: super::draft_settings::DraftAdmission,
) -> Result<OpenedSession, SessionOpenError> {
    let sessions = app.chat.sessions.clone();
    Box::pin(get_or_create_session(
        app,
        &sessions,
        chat_id,
        SessionOpen::Draft(draft),
    ))
    .await
}

async fn get_or_create_session(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    request: SessionOpen<'_>,
) -> Result<OpenedSession, SessionOpenError> {
    if reserved_for_delete(sessions, chat_id) {
        return Err(SessionOpenError::Busy);
    }
    // Existing open sessions do not require a lifecycle transition. The committed-owner
    // index avoids taking the global map lock; a missing owner falls through to the serialized
    // lifecycle path, which handles restoration and replacement.
    let existing = sessions.committed_session(chat_id);
    if let Some(session) = existing {
        if !session_restoring(sessions, &session) && !session.lock().await.closed {
            if matches!(request, SessionOpen::ClientOpen(_) | SessionOpen::Resume) {
                let live = session.lock().await;
                if live.closed || !sessions.is_committed_owner(chat_id, &session) {
                    return Err(SessionOpenError::Busy);
                }
            }
            return Ok(OpenedSession {
                session,
                created: false,
            });
        }
    }
    Box::pin(open_session_owned(app, sessions, chat_id, request)).await
}

pub(super) enum FreshChatError {
    NotReady,
    StorageUnavailable(String),
    ReviewProjectRequired,
    Invalid(super::draft_settings::DraftError),
    Closing,
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static BEFORE_FRESH_CHAT_COMMIT: fn(&crate::global_context::GlobalContext);
    pub(super) static DRAFT_OPEN_SCOPE_HOOK: Box<dyn Fn(bool) + Send>;
    pub(super) static DRAFT_INSERT_PROBE_LOCK_HELD: std::cell::Cell<Option<bool>>;
    static WORKER_RESTORE_BEFORE_PUBLISH: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static FRESH_RESTORE_BEFORE_PUBLISH: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static WORKER_RESTORE_BACKING_LOCKED: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    /// Parks an idle cleanup after its idle check and claim, before its scope fence.
    pub static IDLE_CLEANUP_BEFORE_FENCE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

pub fn new_chat_owner() -> Option<ChatOwnerId> {
    crate::http::multiuser::current_account()
        .and_then(|account| ChatOwnerId::parse(account.id().as_str()))
}

pub(super) async fn create_fresh_ordinary_chat(
    app: &AppState,
    seed: Option<&super::versioned_settings::OrdinaryPatch>,
    title: Option<String>,
    open_review: bool,
) -> Result<
    (
        String,
        refact_chat_api::versioned_settings::SettingsRevision,
    ),
    FreshChatError,
> {
    create_ordinary_chat(app, seed, title, None, open_review).await
}

pub(super) async fn create_worker_recovery_chat(
    app: &AppState,
    source_root: std::path::PathBuf,
    history: Vec<ChatMessage>,
) -> Result<
    (
        String,
        refact_chat_api::versioned_settings::SettingsRevision,
    ),
    FreshChatError,
> {
    create_ordinary_chat(
        app,
        None,
        Some("Detached worker conversation".into()),
        Some((source_root, history)),
        false,
    )
    .await
}

async fn create_ordinary_chat(
    app: &AppState,
    seed: Option<&super::versioned_settings::OrdinaryPatch>,
    title: Option<String>,
    recovery_history: Option<(std::path::PathBuf, Vec<ChatMessage>)>,
    open_review: bool,
) -> Result<
    (
        String,
        refact_chat_api::versioned_settings::SettingsRevision,
    ),
    FreshChatError,
> {
    use std::collections::hash_map::Entry;

    use crate::client_state::refresh::effective_fresh_chat_root;

    if app.gcx.published_chat_caps.load().is_none() {
        crate::global_context::publish_startup_local_chat_caps(&app.gcx).await;
    }
    let storage_ready =
        |root: &std::path::Path, has_workspace: bool| -> Result<(), FreshChatError> {
            let mut storage = std::path::PathBuf::new();
            if has_workspace {
                storage.push(".refact");
            }
            storage.push("trajectories");
            let storage = super::trajectory_archive::checked_path(root, &storage)
                .map_err(FreshChatError::StorageUnavailable)?;
            if std::fs::symlink_metadata(&storage).is_ok_and(|metadata| !metadata.is_dir()) {
                return Err(FreshChatError::StorageUnavailable(format!(
                    "{} is not a directory",
                    storage.display()
                )));
            }
            Ok(())
        };
    let sessions = &app.chat.sessions;
    let mut checked = None;
    let (mut map, roots, modes, published, caps) = loop {
        if app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Err(FreshChatError::Closing);
        }
        let folders = app
            .gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone();
        let effective_root = effective_fresh_chat_root(&app.gcx, &folders);
        let modes = app
            .gcx
            .client_state_refresh
            .committed_chat_modes(effective_root.as_ref());
        let destination = match modes.as_ref() {
            Some(modes) => (modes.storage_root.clone(), modes.has_workspace),
            None => {
                let root = effective_root.as_ref().unwrap_or(&app.gcx.config_dir);
                let storage_root = dunce::canonicalize(root).map_err(|error| {
                    FreshChatError::StorageUnavailable(format!("{}: {error}", root.display()))
                });
                match storage_root {
                    Ok(storage_root) => (storage_root, effective_root.is_some()),
                    Err(error) => {
                        if *app.gcx.documents_state.workspace_folders.lock().unwrap() != folders
                            || effective_fresh_chat_root(&app.gcx, &folders) != effective_root
                        {
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
        };
        if checked
            .as_ref()
            .is_none_or(|(previous, _)| previous != &destination)
        {
            checked = Some((
                destination.clone(),
                storage_ready(&destination.0, destination.1),
            ));
        }
        let publication = app
            .gcx
            .published_chat_caps
            .load_full()
            .ok_or(FreshChatError::NotReady)?;
        let defaults = publication
            .project_defaults_for(effective_root.as_deref())
            .await;
        #[cfg(test)]
        let _ = BEFORE_FRESH_CHAT_COMMIT.try_with(|hook| hook(&app.gcx));
        let probed_again = effective_fresh_chat_root(&app.gcx, &folders);
        let map = sessions.fresh_entries().await;
        let roots = app.gcx.documents_state.workspace_folders.lock().unwrap();
        if app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Err(FreshChatError::Closing);
        }
        if *roots != folders || probed_again != effective_root {
            continue;
        }
        let modes = app
            .gcx
            .client_state_refresh
            .commit_shipped_chat_modes(effective_root, destination.0.clone());
        if modes.storage_root != destination.0 || modes.has_workspace != destination.1 {
            continue;
        }
        checked.take().unwrap().1?;
        let published = app
            .gcx
            .published_chat_caps
            .load_full()
            .ok_or(FreshChatError::NotReady)?;
        let caps = published.for_project(&defaults);
        break (map, roots, modes, published, caps);
    };
    let selected = seed
        .and_then(|patch| patch.model())
        .unwrap_or(&caps.defaults.chat_default_model);
    let authority = &app.gcx.provider_dispatch_authority;
    let pin = super::stream_core::PublishedProvider::published(selected, &published);
    let unavailable = || {
        FreshChatError::Invalid(super::draft_settings::DraftError::Unavailable(
            selected.into(),
        ))
    };
    let model = super::draft_settings::resolve_model(&caps, selected);
    // Only New Review opens before Send, so it may leave the default unresolved like a planner.
    let review_provider = open_review.then(|| authority.snapshot());
    let model = match &review_provider {
        Some(provider) => model.filter(|_| pin.matches(provider)),
        None => Some(model.ok_or_else(unavailable)?),
    };
    let mut candidate = ChatSession::new(String::new());
    let config = super::draft_settings::seed_fresh_thread(
        &mut candidate.thread,
        &caps,
        &modes.registry,
        seed,
        model.as_deref(),
    )
    .map_err(FreshChatError::Invalid)?;
    if candidate.thread.mode == "review" {
        if !modes.has_workspace {
            return Err(FreshChatError::ReviewProjectRequired);
        }
        if let Some(workflow) =
            crate::ext::skill_activation::StartupWorkflow::for_prompt("review", &config.prompt)
        {
            let pin = workflow.pin().map_err(FreshChatError::StorageUnavailable)?;
            candidate.thread.set_active_skills(vec![pin]);
        }
    }
    if let Some(title) = title {
        candidate.thread.title = title;
    }

    let (chat_id, slot) = loop {
        let chat_id = uuid::Uuid::new_v4().to_string();
        if reserved_for_delete(sessions, &chat_id) {
            continue;
        }
        if let Entry::Vacant(slot) = map.entry(chat_id.clone()) {
            break (chat_id, slot);
        }
    };
    candidate.chat_id.clone_from(&chat_id);
    candidate.thread.id.clone_from(&chat_id);
    candidate.thread.created_by = new_chat_owner();
    candidate.work_project_root = modes
        .has_workspace
        .then(|| dunce::simplified(&modes.storage_root).to_path_buf());
    candidate.settings.get_mut().unwrap().fresh_modes = Some(modes.clone());
    if !modes.has_workspace {
        candidate.admission_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Global);
    }
    candidate.trajectory_events_tx = Some(app.chat.trajectory_events_tx.clone());
    candidate.task_monitor_changed = Some(app.gcx.task_monitor_changed.clone());
    let detached = recovery_history.is_some();
    candidate.fresh_client_chat = !detached;
    if let Some((source_root, history)) = recovery_history {
        if !modes.has_workspace
            || dunce::simplified(&modes.storage_root) != dunce::simplified(&source_root)
        {
            return Err(FreshChatError::StorageUnavailable(
                "Select the worker's original project before detaching its text".into(),
            ));
        }
        for message in history {
            candidate.add_message(message);
        }
    }
    candidate.increment_version();
    let revision = candidate.settings_revision();
    let session = Arc::new(AMutex::new(candidate));
    let mut unpublished = session.try_lock().expect("fresh session is private");
    let result = 'commit: {
        let provider = review_provider.unwrap_or_else(|| authority.snapshot());
        if authority.is_closed() || (model.is_some() && !pin.matches(&provider)) {
            break 'commit Err(unavailable());
        }
        let result = super::trajectories::bind_fresh_writer(
            app,
            &mut unpublished,
            Arc::downgrade(&session),
            &modes.storage_root,
            modes.has_workspace,
        )
        .map_err(|error| {
            warn!(%chat_id, %error, "Could not queue the initial trajectory snapshot");
            FreshChatError::Closing
        });
        if result.is_ok() {
            app.gcx.draft_settings.retire(&chat_id);
            slot.insert(session.clone());
            unpublished.publish_scope_binding();
            map.scope_owner(&chat_id, &session, unpublished.scope_binding.clone());
            sessions.publish_fresh_entry(&mut unpublished);
        }
        result
    };
    drop(roots);
    result?;
    let thread = unpublished.thread.clone();
    let scope = crate::yaml_configs::mode_scope::ScopeBinding::of(&unpublished);
    drop(unpublished);
    drop(map);

    if !detached {
        let hook_app = app.clone();
        let hook_id = chat_id.clone();
        tokio::spawn(async move {
            let owner = crate::ext::hooks_runner::HookActivityOwner::capture(scope);
            let project_dir = get_project_dir_string(hook_app.clone()).await;
            let payload = HookPayload::new(&HookEvent::SessionStart, hook_id, project_dir)
                .credited_to(Some(owner));
            run_observation_hooks(hook_app, HookEvent::SessionStart, payload).await;
        });
    }
    let app = app.clone();
    let setup_id = chat_id.clone();
    tokio::spawn(async move {
        session.lock().await.signal_task_monitor();
        let _ = app
            .runtime
            .tool_jobs
            .delivery_destinations
            .send(setup_id.clone());
        schedule_idle_session(&app, setup_id, &session).await;
        let status = crate::yaml_configs::customization_registry::with_committed_modes(
            &app.gcx,
            Some(modes),
            super::generation::compute_code_mode_status(&app, &thread, None),
        )
        .await;
        let mut owner = session.lock().await;
        if !owner.closed && owner.messages.is_empty() && owner.settings_revision() == revision {
            owner.set_code_mode_status(status);
        }
    });
    Ok((chat_id, revision))
}

pub async fn create_fresh_session_with_params(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    params: &serde_json::Value,
) -> Result<Arc<AMutex<ChatSession>>, SessionOpenError> {
    if reserved_for_delete(sessions, chat_id) {
        return Err(SessionOpenError::Busy);
    }
    if sessions.read().await.contains_key(chat_id) {
        return Err(fresh_session_id_taken(chat_id));
    }
    Box::pin(open_session_owned(
        app,
        sessions,
        chat_id,
        SessionOpen::FreshWithParams(params),
    ))
    .await
    .map(|opened| opened.session)
}

pub(crate) async fn create_fresh_worker_session(
    app: AppState,
    request: refact_runtime_api::CreateSessionRequest,
) -> Result<(), SessionOpenError> {
    let sessions = app.chat.sessions.clone();
    let chat_id = request.chat_id.clone();
    if request.thread.id != chat_id {
        return Err(SessionOpenError::failed(
            &chat_id,
            "new session thread identity does not match",
        ));
    }
    Box::pin(open_session_owned(
        app,
        &sessions,
        &chat_id,
        SessionOpen::Worker(request),
    ))
    .await
    .map(|_| ())
}

enum SessionOpen<'a> {
    Ordinary,
    Send,
    Draft(super::draft_settings::DraftAdmission),
    ClientOpen(Option<super::versioned_settings::OrdinaryPatch>),
    Resume,
    Pinned(&'a super::trajectories::TrajectoryDiskPin),
    FreshWithParams(&'a serde_json::Value),
    Worker(refact_runtime_api::CreateSessionRequest),
}

fn fresh_session_id_taken(chat_id: &str) -> SessionOpenError {
    SessionOpenError::failed(chat_id, "the new chat ID already exists")
}

async fn open_session_owned(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    request: SessionOpen<'_>,
) -> Result<OpenedSession, SessionOpenError> {
    // The key is stable across replacement of the session Arc. Never await the
    // drain while holding the sessions map or a session lock: a job may need
    // either in order to finish. Dropping the pending transition reopens the
    // scope, so a bounded wait or a caller that goes away never leaves it closed.
    let key = app.runtime.tool_jobs.chat_scope_key(chat_id);
    let barrier = tokio::time::timeout(
        SESSION_OPEN_DRAIN_TIMEOUT,
        app.runtime
            .tool_jobs
            .scopes
            .begin_scope_change(std::slice::from_ref(&key)),
    )
    .await
    .unwrap_or(Err(crate::tool_jobs::ScopeChangeError::Busy));
    match barrier {
        Ok(transition) => {
            Box::pin(get_or_create_session_under_transition(
                app, sessions, chat_id, transition, request,
            ))
            .await
        }
        Err(error) => {
            warn!(%chat_id, ?error, "session open refused by job lifecycle barrier");
            Err(match error {
                crate::tool_jobs::ScopeChangeError::Busy
                | crate::tool_jobs::ScopeChangeError::Cancelled
                | crate::tool_jobs::ScopeChangeError::Unavailable {
                    ..
                } => SessionOpenError::Busy,
                crate::tool_jobs::ScopeChangeError::Closed => SessionOpenError::Closed,
                crate::tool_jobs::ScopeChangeError::InvalidKey => {
                    SessionOpenError::failed(chat_id, "invalid chat identity")
                }
            })
        }
    }
}

type RestoreInit = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

struct FinishOnDrop(Option<RestoreInit>, SessionsMap);

impl std::future::Future for FinishOnDrop {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        let Some(init) = self.0.as_mut() else {
            return std::task::Poll::Ready(());
        };
        let ready = init.as_mut().poll(cx);
        if ready.is_ready() {
            self.0 = None;
        }
        ready
    }
}

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        let Some(init) = self.0.take() else {
            return;
        };
        self.1 .2.detach(init);
    }
}

pub(super) async fn finish_lifecycle_on_drop<T: Send + 'static>(
    sessions: SessionsMap,
    commit: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, String> {
    let (reply, result) = tokio::sync::oneshot::channel();
    FinishOnDrop(
        Some(Box::pin(async move {
            let _ = reply.send(commit.await);
        })),
        sessions,
    )
    .await;
    result
        .await
        .map_err(|_| "The chat lifecycle operation could not finish".into())
}

pub(crate) const RESTORE_SHUTDOWN_BOUND: std::time::Duration = std::time::Duration::from_secs(5);
const RESTORE_ABORT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Restored-session initialisation owned by one sessions map: the set of sessions
/// still initialising and the tasks that finish initialisations whose opener went away.
#[derive(Default)]
pub struct RestoreTasks {
    restoring: std::sync::Mutex<std::collections::HashSet<usize>>,
    detached: std::sync::Mutex<DetachedRestores>,
    deleting: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Some delete does not hold its chat any more.
    released: tokio::sync::Notify,
}

/// A chat a delete holds from its last check to its unlink: while it is held, opening the chat
/// (a viewer, a command, a restore or a branch from it) is refused.
pub struct DeleteReservation {
    sessions: SessionsMap,
    chat_id: String,
}

impl Drop for DeleteReservation {
    fn drop(&mut self) {
        self.sessions
            .2
            .deleting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.chat_id);
        self.sessions.2.released.notify_waiters();
    }
}

/// `None` when another delete holds the chat already.
pub fn reserve_for_delete(sessions: &SessionsMap, chat_id: &str) -> Option<DeleteReservation> {
    sessions
        .2
        .deleting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(chat_id.to_string())
        .then(|| DeleteReservation {
            sessions: sessions.clone(),
            chat_id: chat_id.to_string(),
        })
}

pub(super) fn reserved_for_delete(sessions: &SessionsMap, chat_id: &str) -> bool {
    sessions
        .2
        .deleting
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(chat_id)
}

/// Waits while a delete holds the chat.
pub(super) async fn delete_is_over(sessions: &SessionsMap, chat_id: &str) {
    loop {
        let released = sessions.2.released.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        if !reserved_for_delete(sessions, chat_id) {
            return;
        }
        released.await;
    }
}

#[derive(Default)]
struct DetachedRestores {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    closed: bool,
}

impl RestoreTasks {
    fn detached(&self) -> std::sync::MutexGuard<'_, DetachedRestores> {
        let mut detached = self.detached.lock().unwrap_or_else(|e| e.into_inner());
        detached.tasks.retain(|task| !task.is_finished());
        detached
    }

    fn detach(&self, init: RestoreInit) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!("restored chat initialisation abandoned: no runtime");
            return;
        };
        let mut detached = self.detached();
        if detached.closed {
            drop(detached);
            warn!("restored chat initialisation abandoned: shutting down");
            return;
        }
        detached.tasks.push(handle.spawn(init));
    }

    /// Waits up to `bound` for detached initialisations, then aborts the rest.
    pub(crate) async fn shutdown(&self, bound: std::time::Duration) {
        let tasks = {
            let mut detached = self.detached();
            detached.closed = true;
            std::mem::take(&mut detached.tasks)
        };
        let mut tasks = tasks;
        let _ = tokio::time::timeout(bound, futures::future::join_all(tasks.iter_mut())).await;
        tasks.retain(|task| !task.is_finished());
        if tasks.is_empty() {
            return;
        }
        for task in &tasks {
            task.abort();
        }
        let aborted = tasks.len();
        let _ = tokio::time::timeout(
            RESTORE_ABORT_GRACE,
            futures::future::join_all(tasks.iter_mut()),
        )
        .await;
        let unfinished = tasks.iter().filter(|task| !task.is_finished()).count();
        warn!(
            aborted,
            unfinished, "restored chat initialisation aborted at shutdown"
        );
    }

    #[cfg(test)]
    pub(crate) fn tracked(&self) -> usize {
        self.detached().tasks.len()
    }
}

pub(super) fn session_restoring(
    sessions: &SessionsMap,
    session: &Arc<AMutex<ChatSession>>,
) -> bool {
    sessions
        .2
        .restoring
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(Arc::as_ptr(session) as usize))
}

struct RestoringMark(usize, std::sync::Weak<super::session::SessionStore>);

impl RestoringMark {
    fn new(sessions: &SessionsMap, session: &Arc<AMutex<ChatSession>>) -> Self {
        let key = Arc::as_ptr(session) as usize;
        sessions
            .2
            .restoring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key);
        Self(key, Arc::downgrade(sessions))
    }
}

impl Drop for RestoringMark {
    fn drop(&mut self) {
        if let Some(sessions) = self.1.upgrade() {
            sessions
                .2
                .restoring
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.0);
        }
    }
}

pub(super) fn restorable_worker(
    meta: Option<TaskMeta>,
    link_type: Option<&str>,
) -> Option<TaskMeta> {
    // Native subagents inherit task metadata; they are not the board worker.
    meta.filter(|meta| {
        matches!(meta.role.as_str(), "agent" | "agents")
            && !matches!(link_type, Some("subagent" | "delegate"))
            && !super::trajectories::is_internal_trace_link_type(link_type)
    })
}

pub(super) async fn lock_live_worker_open(
    app: &AppState,
    session: &mut ChatSession,
) -> Result<Option<crate::tasks::board_lock::BoardLockGuard>, SessionOpenError> {
    if session.worker_restore_authority == WorkerRestoreAuthority::RetiredHistorical {
        return Err(SessionOpenError::WorkerHistoryReadOnly);
    }
    let worker = restorable_worker(
        session.thread.task_meta.clone(),
        session.thread.link_type.as_deref(),
    );
    match worker {
        Some(worker) => {
            let binding = session.persistence_binding.as_ref();
            let path = binding.map(|(path, _)| path.as_path());
            let unsaved = binding.is_some_and(|(_, pin)| pin.is_none());
            let (guard, authority) =
                lock_worker_restore(app, &session.chat_id, &worker, path, unsaved).await?;
            if authority == WorkerRestoreAuthority::RetiredHistorical {
                // Restart owns shutdown of the old execution; don't close or
                // abort its session during a non-mutating custody lookup.
                return Err(SessionOpenError::WorkerHistoryReadOnly);
            }
            Ok(Some(guard))
        }
        None => Ok(None),
    }
}

async fn lock_worker_restore(
    app: &AppState,
    chat_id: &str,
    meta: &TaskMeta,
    path: Option<&std::path::Path>,
    allow_unsaved: bool,
) -> Result<
    (
        crate::tasks::board_lock::BoardLockGuard,
        WorkerRestoreAuthority,
    ),
    SessionOpenError,
> {
    use crate::tasks::custody::WorkerBindingError;
    crate::tasks::custody::lock_restored_worker_binding(
        app.gcx.clone(),
        meta,
        chat_id,
        path,
        allow_unsaved,
    )
    .await
    .map_err(|error| match error {
        WorkerBindingError::Replaced => SessionOpenError::WorkerReplaced,
        WorkerBindingError::InvalidIdentity => SessionOpenError::WorkerIdentityInvalid,
        WorkerBindingError::Unavailable(reason) => {
            warn!(%chat_id, %reason, "worker backing did not pass the custody check");
            SessionOpenError::WorkerIdentityInvalid
        }
    })
}

async fn check_unreserved_chat(app: &AppState, chat_id: &str) -> Result<(), SessionOpenError> {
    if app
        .agents
        .find_agent_id_by_child_chat_id(chat_id)
        .await
        .is_some()
        || crate::tasks::storage::worker_chat_reserved(app.gcx.clone(), chat_id)
            .await
            .map_err(|error| SessionOpenError::failed(chat_id, error))?
    {
        return Err(SessionOpenError::WorkerIdentityInvalid);
    }
    Ok(())
}

async fn get_or_create_session_under_transition(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    transition: crate::tool_jobs::ScopeChangeGuard,
    request: SessionOpen<'_>,
) -> Result<OpenedSession, SessionOpenError> {
    if reserved_for_delete(sessions, chat_id) {
        return Err(SessionOpenError::Busy);
    }
    let gcx = app.gcx.clone();
    let resume = matches!(request, SessionOpen::Resume);
    let client_open = matches!(request, SessionOpen::ClientOpen(_));
    let send_open = matches!(request, SessionOpen::Send);
    let (expected, fresh_params, seed, draft, worker) = match request {
        SessionOpen::Ordinary | SessionOpen::Send | SessionOpen::Resume => {
            (None, None, None, None, None)
        }
        SessionOpen::ClientOpen(seed) => (None, None, seed, None, None),
        SessionOpen::Pinned(pin) => (Some(pin), None, None, None, None),
        SessionOpen::FreshWithParams(params) => (None, Some(params), None, None, None),
        SessionOpen::Draft(draft) => (None, None, None, Some(draft), None),
        SessionOpen::Worker(worker) => (None, None, None, None, Some(worker)),
    };
    let worker_open = worker.is_some();
    let fresh_only = fresh_params.is_some() || worker_open;
    let maybe_existing = {
        let sessions_read = sessions.read().await;
        sessions_read.get(chat_id).cloned()
    };

    let mut stopped_worker = None;
    if let Some(session_arc) = maybe_existing {
        if fresh_only {
            return Err(fresh_session_id_taken(chat_id));
        }
        let (is_closed, worker, binding) = {
            let session = session_arc.lock().await;
            (
                session.closed,
                restorable_worker(
                    session.thread.task_meta.clone(),
                    session.thread.link_type.as_deref(),
                ),
                session.persistence_binding.clone(),
            )
        };
        if !is_closed {
            return Ok(OpenedSession {
                session: session_arc,
                created: false,
            });
        }
        if let Some(worker) = worker {
            let unsaved = binding.as_ref().is_some_and(|(_, pin)| pin.is_none());
            let path = binding.map(|(path, _)| path);
            // Keep the stopped owner in place until the replacement candidate
            // can be published. A restart may claim the board while it loads.
            let (_fence, authority) =
                lock_worker_restore(&app, chat_id, &worker, path.as_deref(), unsaved).await?;
            if authority == WorkerRestoreAuthority::RetiredHistorical {
                // Restart validates that this stopped Arc stays identical until
                // successor admission. Read it without publishing another owner.
                return Ok(OpenedSession {
                    session: session_arc,
                    created: false,
                });
            }
            stopped_worker = Some((session_arc, worker, path));
        } else {
            sessions
                .write()
                .await
                .remove_if_owner(chat_id, &session_arc);
        }
    }

    let trajectory_events_tx = app.chat.trajectory_events_tx.clone();

    let changed = || {
        SessionOpenError::failed(
            chat_id,
            "its file changed on disk since the change was planned",
        )
    };
    if let Some(pin) = expected {
        if pin.refreshed().await != *pin {
            return Err(changed());
        }
    }
    let saved = Box::pin(super::trajectories::find_session_restore_candidate(
        gcx.clone(),
        chat_id,
    ))
    .await
    .map_err(|_| SessionOpenError::WorkerIdentityInvalid)?;
    if (fresh_only || draft.is_some()) && saved.is_some() {
        return Err(if draft.is_some() {
            SessionOpenError::DraftStale
        } else {
            fresh_session_id_taken(chat_id)
        });
    }
    let worker_identity = if let Some(saved) = &saved {
        let meta = saved.task_meta();
        let worker = restorable_worker(meta.clone(), saved.link_type());
        if saved.is_worker_backing(gcx.clone()).await {
            let Some(meta) = meta.as_ref().filter(|meta| {
                matches!(meta.role.as_str(), "agent" | "agents")
                    && !meta.task_id.is_empty()
                    && meta.agent_id.as_deref().is_some_and(|id| !id.is_empty())
                    && meta.card_id.as_deref().is_some_and(|id| !id.is_empty())
            }) else {
                return Err(SessionOpenError::WorkerIdentityInvalid);
            };
            match saved.link_type() {
                None | Some("task_agent") => {}
                Some(kind @ ("subagent" | "delegate")) => {
                    let native = match app.agents.find_agent_id_by_child_chat_id(chat_id).await {
                        Some(id) => app.agents.get_any(&id).await.ok(),
                        None => None,
                    };
                    if !native.is_some_and(|record| {
                        record.kind.as_str() == kind
                            && record.child_chat_id.as_deref() == Some(chat_id)
                            && saved.parent_id() == Some(record.parent_chat_id.as_str())
                            && saved
                                .path()
                                .parent()
                                .and_then(|dir| dir.file_name())
                                .and_then(|id| id.to_str())
                                == meta.agent_id.as_deref()
                    }) {
                        return Err(SessionOpenError::WorkerIdentityInvalid);
                    }
                }
                _ => return Err(SessionOpenError::WorkerIdentityInvalid),
            }
        }
        if let Some((_, previous, _)) = &stopped_worker {
            if !worker.as_ref().is_some_and(|meta| {
                meta.task_id == previous.task_id
                    && meta.card_id == previous.card_id
                    && meta.agent_id == previous.agent_id
            }) {
                return Err(SessionOpenError::failed(
                    chat_id,
                    "the saved worker identity changed",
                ));
            }
        }
        if let Some(worker) = worker {
            let path = saved.path().to_owned();
            if stopped_worker
                .as_ref()
                .and_then(|(_, _, path)| path.as_ref())
                .is_some_and(|previous| previous != &path)
            {
                return Err(SessionOpenError::failed(
                    chat_id,
                    "the saved worker path changed",
                ));
            }
            drop(lock_worker_restore(&app, chat_id, &worker, Some(&path), false).await?);
            Some((worker, path))
        } else {
            None
        }
    } else if stopped_worker.is_some() {
        return Err(SessionOpenError::failed(
            chat_id,
            "the stopped worker has no saved trajectory",
        ));
    } else {
        None
    };
    let loaded = match saved {
        Some(saved) => {
            Box::pin(super::trajectories::load_trajectory_candidate(
                gcx.clone(),
                chat_id,
                saved,
            ))
            .await
        }
        None => None,
    };
    if worker_identity.is_some() && loaded.is_none() {
        return Err(SessionOpenError::failed(
            chat_id,
            "the saved worker could not be loaded",
        ));
    }
    if let Some(pin) = expected {
        let from_pin = loaded
            .as_ref()
            .is_some_and(|loaded| pin.path() == Some(loaded.source_path.as_path()));
        if !from_pin || pin.refreshed().await != *pin {
            return Err(changed());
        }
    }
    let (mut session, is_new, transition_repair_patch) = if let Some(mut loaded) = loaded {
        if loaded.transition_inactive {
            return Err(SessionOpenError::failed(
                chat_id,
                "Transition destination is inactive",
            ));
        }
        info!(
            "Loaded trajectory for chat {} with {} messages",
            chat_id,
            loaded.messages.len()
        );
        let work_project_root =
            crate::coordination::scope::restored_source_root(&app, &loaded.source_path).await;
        let modes = (send_open
            && loaded.thread.worktree.is_none()
            && super::draft_settings::ordinary_thread(&loaded.thread))
        .then(|| {
            let root = work_project_root.as_ref();
            let refresh = &gcx.client_state_refresh;
            refresh.committed_chat_modes(root).unwrap_or_else(|| {
                refresh.shipped_snapshot(root.cloned(), root.unwrap_or(&gcx.config_dir).clone())
            })
        });
        // A chat bound to no project root or worktree keeps the scope it was admitted in: its
        // storage's project, else the scope it recorded. A chat without provenance, also one in
        // global storage that recorded none, is admitted as base did, in the current new-chat
        // scope, once: that scope is saved with it.
        let mut admission_derived = false;
        let admission_scope = (work_project_root.is_none() && loaded.thread.worktree.is_none())
            .then(|| {
                use crate::yaml_configs::mode_scope::ModeScope;
                ModeScope::for_restored(&gcx, &loaded.source_path, loaded.admission_scope.as_ref())
                    .unwrap_or_else(|| {
                        admission_derived = true;
                        ModeScope::for_new_chat(&gcx)
                    })
            });
        let binding = crate::yaml_configs::mode_scope::ScopeBinding {
            worktree: loaded.thread.worktree.clone(),
            project_root: work_project_root.clone(),
            admitted: admission_scope.clone(),
        };
        // Defaults come from the scope that will govern the restored chat's turns.
        let scope = binding.resolve(&gcx);
        let empty_prompt_governance = loaded.empty_prompt_governance.take();
        crate::yaml_configs::customization_registry::with_committed_modes(
            &gcx,
            modes,
            super::trajectories::apply_mode_defaults_in_scope(
                gcx.clone(),
                &scope,
                &mut loaded.thread,
                loaded.auto_approve_editing_tools_present,
                loaded.auto_approve_dangerous_commands_present,
            ),
        )
        .await;
        let transition_identity_repaired = loaded.transition_identity_repaired;
        let transition_repair_patch = transition_identity_repaired.then(|| loaded.repair_patch());
        // Goal custody checks use the restored root computed above for the chat's scope.
        if let Some(root) = &work_project_root {
            let custody = super::goal_retention::retained_legacy_custody(root, chat_id, &loaded)
                .await
                .map_err(|error| SessionOpenError::failed(chat_id, error))?;
            if custody.is_some_and(|record| {
                record.origin_chat_id == chat_id
                    && record.controller_chat_id.as_deref() != Some(chat_id)
            }) {
                return Err(SessionOpenError::GoalRetained);
            }
        }
        let project_goal_custody = if super::draft_settings::ordinary_thread(&loaded.thread) {
            if let Some(root) = &work_project_root {
                super::goal_retention::controller_custody(root, chat_id)
                    .await
                    .map_err(|error| {
                        warn!(%chat_id, %error, "could not check project goal custody");
                        SessionOpenError::GoalCustodyUnavailable
                    })?
            } else {
                None
            }
        } else {
            None
        };
        if project_goal_custody.as_ref().is_some_and(|custody| {
            !super::goal_retention::local_goal_links_custody(
                &custody.key,
                &loaded.messages,
                loaded.goal.as_ref(),
            )
        }) {
            return Err(SessionOpenError::GoalCustodyConflict);
        }
        let persistence_binding = (loaded.source_path.clone(), loaded.source_pin);
        let persistence = loaded.persistence.take();
        if let Some(draft) = persistence
            .as_ref()
            .and_then(|metadata| metadata.interrupted_draft.as_ref())
            .and_then(super::trajectories::interrupted_draft_view)
        {
            loaded.messages.push(draft);
        }
        let restored_planner_path =
            crate::tasks::custody::is_saved_legacy_owner_candidate(chat_id, &loaded)
                .then_some(loaded.source_path);
        let mut session = ChatSession::new_with_trajectory(
            chat_id.to_string(),
            loaded.messages,
            loaded.thread,
            loaded.created_at,
            None,
            Vec::new(),
            loaded.goal,
        );
        session.persistence_binding = Some(persistence_binding);
        if let Some(persistence) = persistence {
            session.trajectory_version = persistence.version;
            session.trajectory_committed_version = persistence.version;
            session.restore_prompts(persistence.prompts);
        }
        session.work_project_root = work_project_root;
        if project_goal_custody.is_some()
            && session.goal.as_ref().is_some_and(|goal| {
                matches!(
                    goal.status,
                    refact_chat_api::GoalStatus::Active | refact_chat_api::GoalStatus::Verifying
                )
            })
        {
            // A reopened working copy has no live attempt; resuming claims a new one.
            session.goal_set_status_reason(
                refact_chat_api::GoalStatus::Paused,
                "adopted_goal_interrupted",
            );
        }
        session.project_goal_custody = project_goal_custody;
        session.admission_scope = admission_scope;
        session.empty_prompt_governance = empty_prompt_governance;
        session.publish_scope_binding();
        if admission_derived {
            // Pinned once: saved with the chat so a later workspace never re-derives it.
            session.increment_version();
        }
        session.restored_planner_path = restored_planner_path;
        session.restore_pending_deliveries(Vec::new());
        session.merge_dropped_deliveries(loaded.dropped_deliveries);
        for delivery in loaded.pending_deliveries {
            if !session.knows_delivery_id(&delivery.id) {
                session.record_dropped_delivery(
                    delivery.id,
                    refact_core::chat_types::DeliveryStatus::Unknown,
                );
            }
        }
        session.runtime.recovery = loaded.recovery;
        session.set_goal_ledger(loaded.goal_ledger);
        if session.project_goal_custody.is_none() {
            if let Some(root) = session.work_project_root.clone() {
                match super::goal_retention::handed_off_working_copy(
                    &root,
                    chat_id,
                    &session.messages,
                    session.goal.as_ref(),
                )
                .await
                {
                    Ok(Some(controller)) => session.release_working_copy(controller.as_deref()),
                    Ok(None) => {}
                    Err(error) => {
                        warn!(%chat_id, %error, "could not check whether the goal was handed off");
                        return Err(SessionOpenError::GoalCustodyUnavailable);
                    }
                }
            }
        }
        session.pending_questions = loaded.pending_questions;
        session.native_decision_receipts =
            crate::chat::decision_receipts::restored(loaded.native_decision_receipts);
        if let Some(pending) = loaded.pending_browser_decision {
            super::browser_decisions::expire_restored_browser_decision(&mut session, pending);
        }
        session.goal_verification_blocked_until_ms = loaded.goal_verification_blocked_until_ms;
        if session
            .thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
            && app
                .agents
                .find_agent_id_by_child_chat_id(chat_id)
                .await
                .is_none()
            && crate::tasks::admission::current_execution(&app, chat_id).is_err()
        {
            session.board_restored_pending_tools = session.has_pending_tool_result_window();
        }
        if transition_identity_repaired {
            session.increment_version();
        }
        (session, false, transition_repair_patch)
    } else if resume {
        check_unreserved_chat(&app, chat_id).await?;
        return Err(SessionOpenError::NotFound);
    } else {
        let mut s = ChatSession::new(chat_id.to_string());
        #[cfg(test)]
        if draft.is_some() {
            let _ = DRAFT_OPEN_SCOPE_HOOK.try_with(|hook| hook(false));
        }
        if draft.is_none() {
            s.work_project_root =
                crate::coordination::roots::resolve_source_workspace_root(gcx.clone(), None)
                    .await
                    .ok();
            if s.work_project_root.is_none() {
                s.admission_scope = Some(crate::yaml_configs::mode_scope::ModeScope::for_new_chat(
                    &gcx,
                ));
            }
        }
        s.increment_version();
        s.trajectory_dirty = false;
        (s, true, None)
    };

    let background_agents = app
        .agents
        .list_for_parent(chat_id, AgentListFilter::default())
        .await;
    session.upsert_background_agents(background_agents.iter().map(BackgroundAgentSummary::from));

    let send_modes = if send_open {
        session.select_send_modes(&gcx)
    } else {
        None
    };
    if is_new {
        session.thread.auto_enrichment_enabled = Some(true);
        session.thread.code_mode_enabled = Some(true);
        let scope = crate::yaml_configs::mode_scope::ModeScope::for_chat(
            &gcx,
            session.work_project_root.as_deref(),
            session.thread.worktree.as_ref(),
            session
                .thread
                .admission_scope
                .as_ref()
                .map(crate::yaml_configs::mode_scope::ModeScope::from_admission)
                .as_ref(),
        );
        if let Some(mode_config) =
            crate::yaml_configs::customization_registry::with_committed_modes(
                &gcx,
                send_modes.clone(),
                crate::yaml_configs::mode_scope::committed_mode_config(
                    &gcx,
                    &scope,
                    &session.thread.mode,
                    None,
                ),
            )
            .await
        {
            let defaults = &mode_config.thread_defaults;
            if let Some(v) = defaults.include_project_info {
                session.thread.include_project_info = v;
            }
            if let Some(v) = defaults.auto_approve_editing_tools {
                session.thread.auto_approve_editing_tools = v;
            }
            if let Some(v) = defaults.auto_approve_dangerous_commands {
                session.thread.auto_approve_dangerous_commands = v;
            }
        }
        if let Some(params) = fresh_params {
            super::queue::apply_setparams_patch(&mut session.thread, params);
        }
    }
    if let Some(worker) = worker {
        session.thread = worker.thread;
        let path = super::trajectories::snapshot_target_path(
            gcx.clone(),
            chat_id,
            session.thread.task_meta.as_ref(),
            session.thread.buddy_meta.is_some(),
            session.thread.root_chat_id.as_deref(),
            session.thread.link_type.as_deref(),
        )
        .await
        .map_err(|error| SessionOpenError::failed(chat_id, error))?;
        if tokio::fs::try_exists(&path)
            .await
            .map_err(|error| SessionOpenError::failed(chat_id, error))?
        {
            return Err(fresh_session_id_taken(chat_id));
        }
        session.persistence_binding = Some((path, None));
        for message in worker.messages {
            session.add_message(message);
        }
        session.increment_version();
    }

    if let Some(meta) = session
        .thread
        .task_meta
        .clone()
        .filter(|meta| meta.role == "agents")
    {
        if let Some(card_id) = meta.card_id.as_deref() {
            match crate::tasks::storage::load_board(gcx.clone(), &meta.task_id).await {
                Ok(board) => {
                    let pause = board
                        .get_card(card_id)
                        .filter(|card| card.column == "doing")
                        .and_then(|card| {
                            card.paused_at
                                .as_ref()
                                .map(|since| (since.clone(), card.paused_by.clone()))
                        });
                    session.update_card_planner_pause(&meta.task_id, card_id, pause);
                    session.planner_pause_at_boundary();
                }
                Err(error) => warn!("Failed to restore planner pause for {chat_id}: {error}"),
            }
        }
    }
    session.trajectory_events_tx = Some(trajectory_events_tx.clone());
    session.task_monitor_changed = Some(gcx.task_monitor_changed.clone());

    #[cfg(test)]
    super::planner_pause_load_race_tests::before_session_insert(&session).await;

    // A failed load of a disk-only trajectory does not make its ID eligible for a seed.
    let fresh_for_client = client_open
        && is_new
        && super::trajectories::find_trajectory_or_buddy_path(gcx.clone(), chat_id)
            .await
            .is_none();
    let draft_receipt = draft.as_ref().map(|draft| draft.receipt.clone());
    let draft_open = draft_receipt.is_some();
    session.fresh_client_chat = fresh_for_client;
    if let Some(draft) = draft {
        #[cfg(test)]
        let _ = DRAFT_OPEN_SCOPE_HOOK.try_with(|hook| hook(true));
        if !gcx.draft_settings.is_live(chat_id, &draft.receipt)
            || !super::draft_settings::ordinary_thread(&session.thread)
            || crate::agents::seal::seal_reason(&app, chat_id)
                .await
                .is_some()
        {
            return Err(SessionOpenError::DraftStale);
        }
        let folders = gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone();
        let modes = crate::client_state::refresh::activate_fresh_chat_modes(&gcx, &folders)
            .await
            .ok_or(SessionOpenError::DraftStale)?
            .map_err(|error| {
                if error.effective_project_root != draft.receipt.effective_project_root {
                    SessionOpenError::DraftStale
                } else {
                    SessionOpenError::DraftModesUnreadable(error.detail)
                }
            })?;
        if modes.effective_project_root != draft.receipt.effective_project_root {
            return Err(SessionOpenError::DraftStale);
        }
        let config = crate::yaml_configs::customization_registry::resolve_mode_for_model(
            &modes.registry,
            &draft.receipt.thread.mode,
            Some(&draft.receipt.thread.model),
        )
        .ok_or(SessionOpenError::DraftStale)?;
        // Ordinary fields come only from the confirmed preview. Permissions still
        // come from trusted mode configuration, never from a client patch.
        session.work_project_root = modes.effective_project_root.clone();
        if session.work_project_root.is_none() {
            // Admitted in the scope of the fresh-chat modes it was confirmed with.
            session.admission_scope = Some(if modes.has_workspace {
                crate::yaml_configs::mode_scope::ModeScope::Project(modes.storage_root.clone())
            } else {
                crate::yaml_configs::mode_scope::ModeScope::Global
            });
        }
        session.thread = draft.receipt.thread.clone();
        session.thread.auto_approve_editing_tools = config
            .thread_defaults
            .auto_approve_editing_tools
            .unwrap_or(false);
        session.thread.auto_approve_dangerous_commands = config
            .thread_defaults
            .auto_approve_dangerous_commands
            .unwrap_or(false);
        session.settings.get_mut().unwrap().draft_admission = Some(draft);
        session.settings_revision();
    }
    if is_new && !worker_open && session.thread.is_ownership_root() {
        session.thread.created_by = new_chat_owner();
    }
    let loaded_backing = if is_new {
        None
    } else {
        session.persistence_binding.clone()
    };
    let writer = if loaded_backing.is_some() {
        super::trajectories::prepare_live_writer(
            &app,
            &session.thread,
            session.persistence_binding.clone(),
        )
        .await
        .map_err(|error| SessionOpenError::failed(chat_id, error))?
    } else {
        None
    };
    let candidate = Arc::new(AMutex::new(session));
    // Apply to the unpublished candidate under the lifecycle transition. Concurrent opens
    // and commands cannot observe it until the seed and its revision are both installed.
    if let Some(seed) = seed.filter(|_| fresh_for_client) {
        Box::pin(super::handlers::apply_open_seed(&app, &candidate, seed)).await?;
    }
    let thread = candidate.lock().await.thread.clone();
    let code_mode = crate::yaml_configs::customization_registry::with_committed_modes(
        &gcx,
        send_modes,
        super::generation::compute_code_mode_status(&app, &thread, None),
    )
    .await;
    let candidate_scope = {
        let mut candidate = candidate.lock().await;
        candidate.runtime.code_mode = code_mode;
        candidate.publish_scope_binding();
        candidate.scope_binding.clone()
    };
    let draft_settings = &gcx.draft_settings;
    let workspace_folders = &gcx.documents_state.workspace_folders;
    let draft_scope = draft_receipt.as_ref().map(|_| {
        #[cfg(test)]
        let _ = DRAFT_INSERT_PROBE_LOCK_HELD.try_with(|observed| {
            observed.set(Some(
                super::trajectory_archive::trajectory_mutation_scope_held(),
            ));
        });
        let folders = workspace_folders.lock().unwrap().clone();
        let publication = crate::client_state::refresh::ScopePublications::capture(&gcx);
        let effective = crate::client_state::refresh::effective_fresh_chat_root(&gcx, &folders);
        (folders, effective, publication)
    });
    #[cfg(test)]
    if draft_open {
        crate::client_state::refresh::before_scope_commit("insert").await;
    }
    let insert_gcx = &gcx;
    let has_worker_identity = worker_identity.is_some();
    let restored_from_disk = loaded_backing.is_some();
    let staged_candidate = &candidate;
    let staged_app = &app;
    let stopped_worker_for_history = stopped_worker
        .as_ref()
        .map(|(session, _, _)| session.clone());
    let insert = |authority: WorkerRestoreAuthority| async move {
        let mut sessions_write = if has_worker_identity {
            sessions.try_write().map_err(|_| SessionOpenError::Busy)?
        } else {
            sessions.write().await
        };
        if restored_from_disk && reserved_for_delete(sessions, chat_id) {
            return Err(SessionOpenError::Busy);
        }
        // Published with the candidate when it becomes the owner; ignored otherwise.
        sessions_write.scope_owner(chat_id, staged_candidate, candidate_scope);
        if let Some((previous, _, _)) = stopped_worker.as_ref() {
            if !sessions_write
                .get(chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, previous))
            {
                return Err(SessionOpenError::Busy);
            }
        }
        if restored_from_disk {
            if stopped_worker.is_none() && sessions_write.contains_key(chat_id) {
                return Err(SessionOpenError::Busy);
            }
            let commit = || {
                let mut unpublished = staged_candidate
                    .try_lock()
                    .expect("restore candidate is still private");
                unpublished.worker_restore_authority = authority;
                if authority == WorkerRestoreAuthority::RetiredHistorical {
                    super::trajectories::retire_worker_writer(&mut unpublished);
                    if let Some(writer) = writer {
                        writer.revoke_previous(staged_app);
                    }
                } else if let Some(writer) = writer {
                    writer
                        .bind(
                            staged_app,
                            &mut unpublished,
                            Arc::downgrade(staged_candidate),
                        )
                        .map_err(|error| SessionOpenError::failed(chat_id, error))?;
                }
                drop(unpublished);
                let restoring = RestoringMark::new(sessions, staged_candidate);
                draft_settings.retire(chat_id);
                sessions_write.insert(chat_id.to_owned(), staged_candidate.clone());
                Ok((staged_candidate.clone(), true, Some(restoring)))
            };
            return commit();
        }
        Ok(match sessions_write.entry(chat_id.to_string()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                let roots = draft_receipt
                    .as_ref()
                    .map(|_| workspace_folders.lock().unwrap());
                if let (Some(receipt), Some(roots), Some((folders, effective, publication))) =
                    (&draft_receipt, &roots, &draft_scope)
                {
                    if *effective != receipt.effective_project_root
                        || !publication.scope_is_current(
                            insert_gcx,
                            effective.as_deref(),
                            folders,
                            roots,
                        )
                        || reserved_for_delete(sessions, chat_id)
                        || !draft_settings.is_live(chat_id, receipt)
                    {
                        return Err(SessionOpenError::DraftStale);
                    }
                }
                let arc = staged_candidate.clone();
                let restoring = RestoringMark::new(sessions, &arc);
                draft_settings.retire(chat_id);
                e.insert(arc.clone());
                (arc, true, Some(restoring))
            }
            std::collections::hash_map::Entry::Occupied(_) if fresh_only => {
                return Err(fresh_session_id_taken(chat_id));
            }
            std::collections::hash_map::Entry::Occupied(e) => (e.get().clone(), false, None),
        })
    };
    #[cfg(test)]
    if restored_from_disk {
        if let Ok((entered, resume)) = WORKER_RESTORE_BEFORE_PUBLISH.try_with(Clone::clone) {
            entered.notify_one();
            resume.notified().await;
        }
    }
    let (session_arc, inserted, restoring) = if let Some((path, pin)) = loaded_backing.as_ref() {
        // All materialized sessions publish only the bytes we staged under the
        // backing lock shared with cooperating writers. A worker also needs
        // the board fence, acquired after file I/O is complete. Board-held
        // saves try the backing nonblocking rather than waiting on restore.
        let _backing =
            match super::trajectories::lock_restore_backing_for_publication(path, *pin, expected)
                .await
            {
                Ok(Some(guard)) => guard,
                Ok(None) => return Err(changed()),
                Err(error) => return Err(SessionOpenError::failed(chat_id, error)),
            };
        #[cfg(test)]
        if has_worker_identity {
            if let Ok((entered, resume)) = WORKER_RESTORE_BACKING_LOCKED.try_with(Clone::clone) {
                entered.notify_one();
                resume.notified().await;
            }
        }
        let (_guard, authority) = match worker_identity.as_ref() {
            Some((meta, path)) => {
                let (guard, authority) =
                    lock_worker_restore(&app, chat_id, meta, Some(path), false).await?;
                (Some(guard), authority)
            }
            None => (None, WorkerRestoreAuthority::Current),
        };
        if authority == WorkerRestoreAuthority::RetiredHistorical {
            if let Some(previous) = stopped_worker_for_history {
                if !sessions.is_committed_owner(chat_id, &previous) {
                    return Err(SessionOpenError::Busy);
                }
                return Ok(OpenedSession {
                    session: previous,
                    created: false,
                });
            }
        }
        insert(authority).await?
    } else if expected.is_some() {
        return Err(changed());
    } else {
        #[cfg(test)]
        if let Ok((entered, resume)) = FRESH_RESTORE_BEFORE_PUBLISH.try_with(Clone::clone) {
            entered.notify_one();
            resume.notified().await;
        }
        super::trajectory_archive::with_trajectory_mutation_lock(async {
            // Staging can await model discovery. Do not publish a seeded candidate if a
            // trajectory was committed while it was still private; a retry can restore it.
            if super::trajectories::find_session_restore_candidate(gcx.clone(), chat_id)
                .await
                .map_err(|_| SessionOpenError::WorkerIdentityInvalid)?
                .is_some()
            {
                return Err(if draft_open {
                    SessionOpenError::DraftStale
                } else if worker_open {
                    fresh_session_id_taken(chat_id)
                } else {
                    SessionOpenError::Busy
                });
            }
            if !worker_open {
                check_unreserved_chat(&app, chat_id).await?;
            }
            insert(WorkerRestoreAuthority::Current).await
        })
        .await?
    };

    if inserted
        && session_arc.lock().await.worker_restore_authority
            == WorkerRestoreAuthority::RetiredHistorical
    {
        drop(restoring);
        drop(transition);
        schedule_idle_session(&app, chat_id.to_owned(), &session_arc).await;
        return Ok(OpenedSession {
            session: session_arc,
            created: false,
        });
    }
    if inserted {
        session_arc.lock().await.signal_task_monitor();
        if !restored_from_disk {
            let app = app.clone();
            let target = session_arc.clone();
            tokio::spawn(async move {
                if let Err(error) = super::trajectories::bind_live_writer(&app, &target).await {
                    warn!(%error, "Could not bind the live trajectory writer");
                }
            });
        }
    }
    if inserted && is_new {
        let app_hook = AppState::from_gcx(gcx.clone()).await;
        let chat_id_clone = chat_id.to_string();
        let scope = crate::yaml_configs::mode_scope::ScopeBinding::of(&*session_arc.lock().await);
        tokio::spawn(async move {
            let owner = crate::ext::hooks_runner::HookActivityOwner::capture(scope);
            let project_dir = get_project_dir_string(app_hook.clone()).await;
            let payload = HookPayload::new(&HookEvent::SessionStart, chat_id_clone, project_dir)
                .credited_to(Some(owner));
            run_observation_hooks(app_hook, HookEvent::SessionStart, payload).await;
        });
    }

    if inserted {
        let init = initialise_inserted_session(
            app.clone(),
            session_arc.clone(),
            chat_id.to_string(),
            is_new,
            transition_repair_patch,
            transition,
            restoring,
        );
        FinishOnDrop(Some(init), sessions.clone()).await;
        let _ = app
            .runtime
            .tool_jobs
            .delivery_destinations
            .send(chat_id.to_owned());
        schedule_idle_session(&app, chat_id.to_owned(), &session_arc).await;
    }

    Ok(OpenedSession {
        session: session_arc,
        created: inserted && fresh_for_client,
    })
}

#[cfg(test)]
pub(super) mod restore_init_hook {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    pub(crate) struct Hook {
        pub(crate) inserted: tokio::sync::Notify,
        pub(crate) release: tokio::sync::Notify,
    }

    fn hooks() -> &'static Mutex<HashMap<String, Arc<Hook>>> {
        static HOOKS: OnceLock<Mutex<HashMap<String, Arc<Hook>>>> = OnceLock::new();
        HOOKS.get_or_init(Default::default)
    }

    pub(crate) fn install(chat_id: &str) -> Arc<Hook> {
        let hook = Arc::new(Hook {
            inserted: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        hooks()
            .lock()
            .unwrap()
            .insert(chat_id.to_string(), hook.clone());
        hook
    }

    pub(super) async fn after_insert(chat_id: &str) {
        let hook = hooks().lock().unwrap().remove(chat_id);
        if let Some(hook) = hook {
            hook.inserted.notify_one();
            hook.release.notified().await;
        }
    }
}

fn initialise_inserted_session(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    chat_id: String,
    is_new: bool,
    transition_repair_patch: Option<super::trajectories::TrajectoryRepairPatch>,
    transition: crate::tool_jobs::ScopeChangeGuard,
    restoring: Option<RestoringMark>,
) -> RestoreInit {
    Box::pin(async move {
        #[cfg(test)]
        restore_init_hook::after_insert(&chat_id).await;
        reconcile_loaded_card_pause(&app, &session_arc).await;
        if !is_new {
            let task_id = session_arc
                .lock()
                .await
                .thread
                .task_meta
                .as_ref()
                .map(|meta| meta.task_id.clone());
            if let Some(task_id) = task_id {
                let _ = Box::pin(crate::tasks::custody::rebind_task_agents(
                    app.gcx.clone(),
                    &task_id,
                ))
                .await;
            }
            if let Err(reason) = Box::pin(board_execution(&app, &session_arc)).await {
                interrupt_board_execution(&mut *session_arc.lock().await, reason);
                drop(restoring);
                drop(transition);
                return;
            }
            {
                let mut session = session_arc.lock().await;
                if session.runtime.interruption.take().is_some()
                    && !session.runtime.paused
                    && session.runtime.pause_reasons.is_empty()
                    && !session.planner_paused()
                {
                    session.set_runtime_state(SessionState::Idle, None);
                }
            }
            Box::pin(finish_restored_open(
                app.clone(),
                session_arc.clone(),
                &chat_id,
                transition_repair_patch,
            ))
            .await;
        }
        drop(restoring);
        drop(transition);
    })
}

async fn finish_restored_open(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    chat_id: &str,
    transition_repair_patch: Option<super::trajectories::TrajectoryRepairPatch>,
) {
    let gcx = app.gcx.clone();
    if transition_repair_patch.is_none() {
        Box::pin(migrate_legacy_frozen_prefix_on_open(
            app.clone(),
            session_arc.clone(),
        ))
        .await;
    }
    if transition_repair_patch.is_some() {
        session_arc.lock().await.increment_version();
    }
    let version = session_arc.lock().await.trajectory_version;
    match Box::pin(crate::tasks::goal::hydrate_session_task_goal(
        gcx.clone(),
        &session_arc,
    ))
    .await
    {
        Ok(()) if session_arc.lock().await.trajectory_version != version => {
            super::trajectories::maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }
        Ok(()) => {}
        Err(error) => warn!(%chat_id, %error, "Task goal hydration on open refused"),
    }
    let agent_child = app
        .agents
        .find_agent_id_by_child_chat_id(chat_id)
        .await
        .is_some();
    let closed = {
        let mut session = session_arc.lock().await;
        if agent_child || super::cache_guard::is_non_interactive_thread(&session.thread) {
            0
        } else {
            session.close_tool_calls_cut_off_by_restart()
        }
    };
    if closed > 0 {
        info!(%chat_id, closed, "Closed tool calls a stopped engine left without results");
        super::trajectories::maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
    Box::pin(super::tool_job_delivery::report_orphan_receipts(
        &app,
        &session_arc,
    ))
    .await;
}

/// Outcome of restoring a chat from its stored trajectory. `Refused` means a trajectory
/// exists but the open was refused; callers must not treat that like a missing chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionRestore {
    Open,
    NoTrajectory,
    Refused(SessionOpenError),
}

/// True only when the chat is open afterwards. Production callers use
/// `restore_session_if_trajectory_exists`, which keeps a refusal distinct.
pub async fn try_restore_session_if_trajectory_exists(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
) -> bool {
    restore_session_if_trajectory_exists(app, sessions, chat_id).await == SessionRestore::Open
}

/// Restores a saved chat only from the exact file `pin` saw when a change was planned. Before
/// insertion, the file must still match and include any journaled prompt. A chat already open
/// is left to the caller's own checks.
pub async fn restore_session_if_unchanged(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    pin: &super::trajectories::TrajectoryDiskPin,
) -> SessionRestore {
    if reserved_for_delete(sessions, chat_id) {
        return SessionRestore::Refused(SessionOpenError::Busy);
    }
    let existing = sessions.read().await.get(chat_id).cloned();
    if let Some(session_arc) = existing {
        let is_closed = session_arc.lock().await.closed;
        if !is_closed && !session_restoring(sessions, &session_arc) {
            return SessionRestore::Open;
        }
    }
    if pin.path().is_none() {
        return SessionRestore::NoTrajectory;
    }
    match Box::pin(open_session_owned(
        app,
        sessions,
        chat_id,
        SessionOpen::Pinned(pin),
    ))
    .await
    {
        Ok(_) => SessionRestore::Open,
        Err(error) => SessionRestore::Refused(error),
    }
}

pub async fn restore_session_if_trajectory_exists(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
) -> SessionRestore {
    if reserved_for_delete(sessions, chat_id) {
        return SessionRestore::Refused(SessionOpenError::Busy);
    }
    let maybe_existing = {
        let sessions_read = sessions.read().await;
        sessions_read.get(chat_id).cloned()
    };

    if let Some(session_arc) = maybe_existing {
        let is_closed = session_arc.lock().await.closed;
        if !is_closed && !session_restoring(sessions, &session_arc) {
            return SessionRestore::Open;
        }
    }

    if Box::pin(super::trajectories::load_trajectory_for_chat(
        app.gcx.clone(),
        chat_id,
    ))
    .await
    .is_none()
    {
        return SessionRestore::NoTrajectory;
    }

    match get_or_create_session_with_trajectory(app, sessions, chat_id).await {
        Ok(_) => SessionRestore::Open,
        Err(error) => SessionRestore::Refused(error),
    }
}

pub async fn close_all_chat_sessions(
    app: AppState,
) -> Result<(), crate::tool_jobs::ScopeChangeError> {
    // Stop admission globally before taking a session snapshot. Drain without
    // holding session or map locks, since in-flight jobs may need either.
    app.runtime.tool_jobs.scopes.begin_shutdown();
    let restores = app.chat.sessions.2.shutdown(RESTORE_SHUTDOWN_BOUND);
    tokio::pin!(restores);
    loop {
        tokio::select! {
            _ = &mut restores => break,
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                warn!("shutdown waiting for restored chat initialisation");
                app.runtime.tool_jobs.scopes.log_blockers(None, "shutdown restores");
            }
        }
    }
    let readiness = crate::wiring::features::shutdown_review_readiness(app.gcx.clone());
    tokio::pin!(readiness);
    let readiness = loop {
        tokio::select! {
            result = &mut readiness => break result,
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                warn!("shutdown waiting for review readiness owners");
                app.runtime.tool_jobs.scopes.log_blockers(None, "shutdown readiness");
            }
        }
    };
    if let Err(error) = readiness {
        warn!(%error, "close_all_chat_sessions: readiness shutdown unresolved");
        return Err(crate::tool_jobs::ScopeChangeError::Busy);
    }
    app.runtime.tool_jobs.shutdown().await;
    if let Err(error) = app.runtime.tool_jobs.scopes.drain_shutdown().await {
        warn!(
            ?error,
            "close_all_chat_sessions: job effects unresolved; sessions left open"
        );
        return Err(error);
    }
    let sessions = app.chat.sessions.clone();
    let session_arcs: Vec<Arc<AMutex<ChatSession>>> = {
        let sessions_read = sessions.read().await;
        sessions_read.values().cloned().collect()
    };
    for session_arc in session_arcs {
        let lock_result =
            tokio::time::timeout(std::time::Duration::from_millis(500), session_arc.lock()).await;
        match lock_result {
            Ok(mut session) => {
                crate::automation::end_chat(&app, &session.chat_id);
                session.abort_stream();
                // Before the chat is closed, so that the final flush saves the outcomes.
                session.finish_prompts_on_close();
                session.close_event_channel(); // sets closed + closed_flag
                session.queue_notify.notify_waiters();
            }
            Err(_) => {
                // Could not acquire lock within timeout — notify_waiters best-effort
                // so the queue processor can eventually notice the shutdown flag.
                warn!(
                    "close_all_chat_sessions: session lock timeout, notifying waiters without lock"
                );
                session_arc
                    .try_lock()
                    .map(|s| s.queue_notify.notify_waiters())
                    .ok();
            }
        }
    }
    Ok(())
}

async fn cleanup_idle_session(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
) -> bool {
    if app.runtime.feeds.has_live(chat_id) || app.runtime.desktop.is_enabled(chat_id) {
        return false;
    }
    close_session_when(
        app,
        sessions,
        chat_id,
        session_arc,
        ChatSession::is_idle_for_cleanup,
    )
    .await
}

/// One pass of the idle-timeout cleanup the scheduler runs for `chat_id`.
#[cfg(any(test, feature = "test-support"))]
pub async fn cleanup_idle_session_for_test(
    app: AppState,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
) -> bool {
    cleanup_idle_session(app.clone(), &app.chat.sessions, chat_id, session_arc).await
}

pub async fn close_idle_session_now(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
    idle: fn(&ChatSession) -> bool,
) -> bool {
    close_session_when(app, sessions, chat_id, session_arc, idle).await
}

const LIVE_BUSY: &str = "The chat is busy or has unsaved changes; stop the run and wait for its save before removing it";

/// Waits until the chat's last turn has wound up and is saved, which is a moment after its last
/// message or a stop. An error when the chat works, or when this takes too long.
pub(super) async fn comes_to_rest(app: &AppState, chat_id: &str) -> Result<(), String> {
    let Some(live) = app.chat.sessions.read().await.get(chat_id).cloned() else {
        return Ok(());
    };
    // Nobody saves the changes of a chat that somebody else deleted.
    if super::trajectories::is_deleted(app, &live).await {
        return Ok(());
    }
    let changes = live.lock().await.state_changed.clone();
    let rest = async {
        loop {
            let changed = changes.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(rests) = rests(&*live.lock().await) {
                return rests;
            }
            changed.await;
        }
    };
    match tokio::time::timeout(SESSION_OPEN_DRAIN_TIMEOUT, rest).await {
        Ok(true) => Ok(()),
        _ => Err(LIVE_BUSY.into()),
    }
}

/// Whether nothing happens in the chat before its user does something. None while its last turn
/// winds up.
fn rests(session: &ChatSession) -> Option<bool> {
    let may_rest = match session.runtime.state {
        SessionState::Idle | SessionState::Completed | SessionState::Error => true,
        SessionState::WaitingUserInput => !session.waits_for_work(),
        SessionState::Paused => !session.runtime.pause_reasons.is_empty(),
        _ => false,
    };
    if !may_rest || session.has_runner_lease() {
        return Some(false);
    }
    let has_wound_up = session.turn_depth == 0
        && session.commands_taken == 0
        && session.command_queue.is_empty()
        && session.native_commands_in_flight.load(Ordering::SeqCst) == 0
        && session.open_prompt_waits_for_user()
        && !session.trajectory_dirty;
    has_wound_up.then_some(true)
}

/// Stops the chat's jobs and keeps new ones out while the chat is removed.
pub(super) async fn chat_lifecycle_guard(
    app: &AppState,
    chat_id: &str,
) -> Result<crate::tool_jobs::ScopeChangeGuard, String> {
    let key = app.runtime.tool_jobs.chat_scope_key(chat_id);
    let transition = tokio::time::timeout(
        SESSION_OPEN_DRAIN_TIMEOUT,
        app.runtime.tool_jobs.scopes.begin_scope_change(&[key]),
    )
    .await
    .map_err(|_| "A chat lifecycle change is in progress; retry removal")?
    .map_err(|_| "Could not acquire the chat lifecycle guard; retry removal")?;
    Ok(transition)
}

/// Closes the chat under the lock that also accepts a Send: whoever comes later finds it closed.
pub(super) async fn close_for_keep_work_removal(
    app: &AppState,
    chat_id: &str,
) -> Result<(), String> {
    let sessions = &app.chat.sessions;
    let Some(live) = sessions.read().await.get(chat_id).cloned() else {
        return Ok(());
    };
    let decisions = {
        let mut session = live.lock().await;
        if session.project_goal_custody.is_some() || rests(&session) != Some(true) {
            return Err(LIVE_BUSY.into());
        }
        // First, or the rest would be saved after the file is gone.
        if let Some(source) = session.persistence_source.take() {
            sessions.3.unbind(&source);
        }
        let decisions = super::queue::command_handlers::OpenDecisions::withdraw(app, &mut session);
        if !session.closed {
            session.close_event_channel();
        }
        session.queue_notify.notify_waiters();
        decisions
    };
    decisions.finish(app);
    let mut open = sessions.write().await;
    if open
        .get(chat_id)
        .is_some_and(|current| Arc::ptr_eq(current, &live))
    {
        open.remove(chat_id);
    }
    Ok(())
}

/// Holds a chat busy, as a native command does, while idle cleanup fences its
/// jobs: entering the fence cancels them, and `claim_runner` refuses while
/// this is held, so a resume accepted after the cleanup's idle check can never
/// lose its jobs to the fence. Released under the session lock in
/// `remove_session_if_safe`, right before the idle check that decides removal.
struct CleanupClaim(
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<tokio::sync::Notify>,
);

impl CleanupClaim {
    fn take(session: &ChatSession) -> Self {
        session
            .native_commands_in_flight
            .fetch_add(1, Ordering::SeqCst);
        Self(
            session.native_commands_in_flight.clone(),
            session.state_changed.clone(),
        )
    }
}

impl Drop for CleanupClaim {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
        self.1.notify_waiters();
    }
}

async fn close_session_when(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
    idle: fn(&ChatSession) -> bool,
) -> bool {
    let claim = {
        let session = session_arc.lock().await;
        // A busy chat (one a run owns, say) is never fenced: the fence cancels
        // the chat's jobs whether or not the chat is then closed.
        if session.trajectory_dirty || !idle(&session) {
            return false;
        }
        CleanupClaim::take(&session)
    };
    #[cfg(any(test, feature = "test-support"))]
    if let Ok((entered, release)) = IDLE_CLEANUP_BEFORE_FENCE.try_with(Clone::clone) {
        entered.notify_one();
        release.notified().await;
    }
    let key = app.runtime.tool_jobs.chat_scope_key(chat_id);
    let _transition = match app
        .runtime
        .tool_jobs
        .scopes
        .begin_scope_change(std::slice::from_ref(&key))
        .await
    {
        Ok(guard) => guard,
        Err(error) => {
            warn!(%chat_id, ?error, "idle cleanup refused by job lifecycle barrier");
            return false;
        }
    };
    remove_session_if_safe(sessions, chat_id, session_arc, idle, Some(claim)).await
}

#[cfg(test)]
async fn remove_idle_session_if_safe(
    sessions: &SessionsMap,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
) -> bool {
    remove_session_if_safe(
        sessions,
        chat_id,
        session_arc,
        ChatSession::is_idle_for_cleanup,
        None,
    )
    .await
}

async fn remove_session_if_safe(
    sessions: &SessionsMap,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
    idle: fn(&ChatSession) -> bool,
    claim: Option<CleanupClaim>,
) -> bool {
    const MAX_REMOVAL_STRONG_REFS: usize = 3;

    let mut sessions_write = sessions.write().await;
    let current_matches = sessions_write
        .get(chat_id)
        .map_or(false, |current| Arc::ptr_eq(current, &session_arc));
    if !current_matches {
        return false;
    }

    let safe_to_remove = {
        let Ok(mut session) = session_arc.try_lock() else {
            return false;
        };
        // Released under the session lock: nothing can take the chat between
        // the fence's claim ending and the idle check below.
        drop(claim);
        let max_refs = MAX_REMOVAL_STRONG_REFS
            + usize::from(session.queue_processor_running.load(Ordering::SeqCst));
        if session.trajectory_dirty || Arc::strong_count(&session_arc) > max_refs {
            return false;
        }
        // Closing wakes everybody who waits for the chat, so the lock is kept until it is decided.
        if !close_session_if(&mut session, idle) {
            return false;
        }
        // The outcome of a prompt that ended with the chat has to be saved first.
        let safe = !session.trajectory_dirty;
        if safe {
            if let Some(source) = session.persistence_source.take() {
                sessions.3.unbind(&source);
            }
        }
        safe
    };
    if safe_to_remove {
        sessions_write.remove(chat_id);
        return true;
    }
    false
}

#[cfg(test)]
fn close_idle_session_for_cleanup(session: &mut ChatSession) -> bool {
    close_session_if(session, ChatSession::is_idle_for_cleanup)
}

fn close_session_if(session: &mut ChatSession, idle: fn(&ChatSession) -> bool) -> bool {
    if !idle(session) {
        return false;
    }
    if !session.closed {
        session.close_event_channel();
    }
    session.queue_notify.notify_waiters();
    true
}

pub fn start_session_cleanup_task(app: AppState) {
    super::tool_job_delivery::ensure_bridge(&app);
    tokio::spawn(async move {
        let sessions: Vec<_> = app
            .chat
            .sessions
            .read()
            .await
            .iter()
            .map(|(id, session)| (id.clone(), session.clone()))
            .collect();
        for (chat_id, session) in sessions {
            schedule_idle_session(&app, chat_id, &session).await;
        }
    });
}

async fn schedule_idle_session(
    app: &AppState,
    chat_id: String,
    session: &Arc<AMutex<ChatSession>>,
) {
    let changes = {
        let mut session = session.lock().await;
        if session.idle_cleanup_scheduled {
            return;
        }
        session.idle_cleanup_scheduled = true;
        session.state_changed.clone()
    };
    let session = Arc::downgrade(session);
    let app = app.clone();
    tokio::spawn(async move {
        loop {
            let changed = changes.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let Some(live) = session.upgrade() else {
                return;
            };
            let (deadline, viewers) = {
                let live = live.lock().await;
                if live.closed {
                    return;
                }
                let deadline = if live.is_pending_wake_up() {
                    let until = live
                        .wake_up_at
                        .as_ref()
                        .and_then(|at| (*at - chrono::Utc::now()).to_std().ok());
                    until.map(|duration| tokio::time::Instant::now() + duration)
                } else {
                    live.is_idle_to_close()
                        .then(|| (live.last_activity + session_idle_timeout()).into())
                };
                (deadline, live.open_prompt_viewers().cloned())
            };
            drop(live);
            let due = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            // Viewers leave without a change of the chat.
            let left = async {
                match viewers {
                    Some(viewers) => viewers.closed().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = app.gcx.shutdown.cancelled() => return,
                _ = &mut changed => continue,
                _ = left => continue,
                _ = due => {},
            }
            let Some(live) = session.upgrade() else {
                return;
            };
            let scope = {
                let live = live.lock().await;
                if !live.is_idle_for_cleanup() {
                    continue;
                }
                crate::yaml_configs::mode_scope::ScopeBinding::of(&live)
            };
            if cleanup_idle_session(app.clone(), &app.chat.sessions, &chat_id, live).await {
                let owner = crate::ext::hooks_runner::HookActivityOwner::capture(scope);
                let project_dir = get_project_dir_string(app.clone()).await;
                let payload = HookPayload::new(&HookEvent::SessionEnd, chat_id, project_dir)
                    .credited_to(Some(owner));
                run_observation_hooks(app, HookEvent::SessionEnd, payload).await;
                return;
            }
            tokio::select! {
                _ = &mut changed => {},
                _ = app.gcx.shutdown.cancelled() => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::session::create_sessions_map;
    use super::super::types::{
        ChatCommand, CommandRequest, PauseReason, TaskMeta, session_idle_timeout,
    };
    use crate::call_validation::{ChatMessage, ChatToolCall, ChatToolFunction};
    use crate::exec::{ExecMode, ExecProcessId, ExecProcessMeta};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    use tokio::sync::Mutex as AMutex;

    fn make_session() -> ChatSession {
        ChatSession::new("test-chat".to_string())
    }

    #[tokio::test]
    async fn transfer_during_board_execution_keeps_active_attempt_admitted() {
        let (temp, app, task, chat, session, _) =
            crate::chat::task_agent_monitor::tests::setup_monitor_case(
                "doing",
                SessionState::Generating,
                std::time::Duration::ZERO,
                vec![],
            )
            .await;
        session.lock().await.work_project_root = Some(temp.path().to_path_buf());
        let mut config = crate::subchat::test_support::minimal_config(&chat, "planner-test");
        config.task_meta = session.lock().await.thread.task_meta.clone();
        app.agent_executions.remember_config("agent-1", config);
        crate::tasks::storage::update_board_atomic(app.gcx.clone(), &task, |board| {
            board.transfer_owner("planner-test", 1);
            Ok(())
        })
        .await
        .unwrap();
        crate::tasks::admission::reserve(&app, &chat, "test", "planner-test", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&chat)
            .await
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let pending_app = app.clone();
        let pending_session = session.clone();
        let gate = (entered.clone(), resume.clone());
        let pending = tokio::spawn(EXECUTION_SNAPSHOT_GATE.scope(gate, async move {
            board_execution(&pending_app, &pending_session).await
        }));
        entered.notified().await;
        crate::tasks::storage::update_board_atomic(app.gcx.clone(), &task, |board| {
            board.transfer_owner("successor", 2);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            crate::tasks::custody::rebind_task_agents(app.gcx.clone(), &task)
                .await
                .unwrap(),
            1
        );
        resume.notify_one();
        assert!(pending.await.unwrap().unwrap().is_some());
        let live = session.lock().await;
        assert_eq!(live.runtime.state, SessionState::Generating);
        assert!(live.runtime.interruption.is_none());
        drop(live);
        let task_dir = crate::tasks::storage::find_task_dir(app.gcx.clone(), &task)
            .await
            .unwrap();
        let held_board = crate::tasks::board_lock::acquire_board(&task_dir)
            .await
            .unwrap();
        let held_sessions = app.chat.sessions.write().await;
        let execution = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            board_execution(&app, &session),
        )
        .await
        .expect("board execution must not wait for unrelated registry writes")
        .unwrap();
        assert!(execution.is_some());
        drop(held_sessions);
        drop(held_board);
        let execution = crate::tasks::admission::current_execution(&app, &chat).unwrap();
        let wait = execution.begin_wait();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let abort = session.lock().await.abort_flag.clone();
        let pending_app = app.clone();
        let pending_session = session.clone();
        let pending = tokio::spawn(OPERATION_WAIT_GATE.scope(
            (entered.clone(), resume.clone()),
            async move {
                begin_board_operation(&pending_app, &pending_session)
                    .await
                    .map(|operation| operation.is_some())
            },
        ));
        entered.notified().await;
        abort.store(true, Ordering::SeqCst);
        resume.notify_one();
        assert!(matches!(
            pending.await.unwrap(),
            Err(crate::tasks::admission::ExecutionUnavailable::Held)
        ));
        assert!(session.lock().await.runtime.interruption.is_none());
        drop(wait);
        abort.store(false, Ordering::SeqCst);
        assert!(crate::tasks::admission::ExecutionUnavailable::Cancelled.persistent());
        let replacement = Arc::new(AMutex::new(ChatSession::new(chat.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.clone(), replacement);
        assert!(matches!(
            board_execution(&app, &session).await,
            Err(crate::tasks::admission::ExecutionUnavailable::StaleBinding(
                crate::tasks::admission::StaleReason::SessionReplaced,
            ))
        ));
        crate::tasks::admission::end(&chat).await;
    }

    #[test]
    fn transient_admission_does_not_install_interruption() {
        use crate::tasks::admission::{ExecutionUnavailable, StaleReason};
        for reason in [
            ExecutionUnavailable::Queued,
            ExecutionUnavailable::Acquiring,
            ExecutionUnavailable::StaleBinding(StaleReason::TaskDirUnavailable),
            ExecutionUnavailable::StaleBinding(StaleReason::BoardUnreadable),
        ] {
            let mut session = make_session();
            interrupt_board_execution(&mut session, reason);
            assert!(session.runtime.interruption.is_none(), "{reason:?}");
            assert_eq!(session.runtime.state, SessionState::WaitingUserInput);
        }
    }

    #[test]
    fn custody_successor_only_is_accepted_at_final_execution_fence() {
        let mut board = crate::tasks::types::TaskBoard::default();
        board.transfer_owner("before", 1);
        let before = TaskMeta {
            task_id: "task".into(),
            role: "agents".into(),
            agent_id: Some("agent".into()),
            card_id: Some("card".into()),
            planner_chat_id: Some("before".into()),
        };
        board.transfer_owner("after", 2);
        let mut after = before.clone();
        after.planner_chat_id = Some("after".into());
        assert!(custody_equivalent_meta(&board, &before, &after));
        after.agent_id = Some("foreign".into());
        assert!(!custody_equivalent_meta(&board, &before, &after));
        after = before.clone();
        after.planner_chat_id = Some("foreign".into());
        assert!(!custody_equivalent_meta(&board, &before, &after));
    }

    #[test]
    fn interruption_is_distinct_and_preserves_pause_reasons() {
        use crate::tasks::admission::{ExecutionUnavailable, StaleReason};
        let mut session = make_session();
        interrupt_board_execution(
            &mut session,
            ExecutionUnavailable::StaleBinding(StaleReason::TaskDirForeign),
        );
        assert_eq!(session.runtime.state, SessionState::Interrupted);
        assert_eq!(
            session.runtime.interruption.as_ref().unwrap().condition,
            "stale_board_attempt/task_dir_foreign"
        );
        assert!(board_execution_interrupted(&session));
        session.runtime.paused = true;
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "confirmation".into(),
            tool_name: "shell".into(),
            command: "true".into(),
            rule: "ask".into(),
            tool_call_id: "pending".into(),
            integr_config_path: None,
        });
        interrupt_board_execution(&mut session, ExecutionUnavailable::Missing);
        assert_eq!(session.runtime.state, SessionState::Paused);
        assert_eq!(session.runtime.pause_reasons.len(), 1);
        assert_eq!(session.runtime.pause_reasons[0].tool_call_id, "pending");
        assert!(board_execution_interrupted(&session));
    }

    async fn test_app_with_workspace(
        workspace: &std::path::Path,
    ) -> (crate::app_state::AppState, tempfile::TempDir) {
        test_app_with_workspace_auth(workspace, None).await
    }

    async fn test_app_with_workspace_auth(
        workspace: &std::path::Path,
        token: Option<&str>,
    ) -> (crate::app_state::AppState, tempfile::TempDir) {
        let config_dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            workspace.join("cache"),
            config_dir.path().to_path_buf(),
        )
        .await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = token.map(str::to_owned);
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.to_path_buf()];
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        (app, config_dir)
    }

    #[tokio::test]
    async fn worker_restore_rejects_cold_invalid_worker_backings() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx).await;
        let dir = root.join(".refact/tasks/task-1/trajectories/agents/old-agent");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let cases: &[(&str, &[u8])] = &[
            ("missing-meta", br#"{"id":"missing-meta","messages":[],"mode":"task_agent"}"#),
            ("malformed-meta", br#"{"id":"malformed-meta","messages":[],"task_meta":{"task_id":4}}"#),
            ("wrong-role", br#"{"id":"wrong-role","messages":[],"task_meta":{"task_id":"task-1","role":"planner"}}"#),
            ("missing-card", br#"{"id":"missing-card","messages":[],"link_type":"task_agent","task_meta":{"task_id":"task-1","role":"agents","agent_id":"old-agent"}}"#),
            ("wrong-card", br#"{"id":"wrong-card","messages":[],"link_type":"task_agent","task_meta":{"task_id":"task-1","role":"agents","card_id":"FOREIGN","agent_id":"old-agent"}}"#),
            ("forged-subagent", br#"{"id":"forged-subagent","messages":[],"link_type":"subagent","task_meta":{"task_id":"task-1","role":"agents","card_id":"T-1","agent_id":"old-agent"}}"#),
            ("forged-delegate", br#"{"id":"forged-delegate","messages":[],"link_type":"delegate","task_meta":{"task_id":"task-1","role":"agents","card_id":"T-1","agent_id":"old-agent"}}"#),
            ("truncated-json", br#"{"id":"truncated-json","messages":["#),
            ("malformed-messages", br#"{"id":"malformed-messages","messages":{},"task_meta":{"task_id":"task-1","role":"agents","card_id":"T-1","agent_id":"old-agent"}}"#),
        ];
        for &(id, bytes) in cases {
            let path = dir.join(format!("{id}.json"));
            tokio::fs::write(&path, bytes).await.unwrap();
            let response = crate::chat::handle_v1_chat_command_http(
                axum::extract::State(app.clone()),
                axum::extract::Path(id.into()),
                axum::http::HeaderMap::new(),
                axum::body::Bytes::from_static(
                    br#"{"type":"open_chat","client_request_id":"open-invalid"}"#,
                ),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
            let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
                "worker_custody_transfer"
            );
            assert!(app.chat.sessions.committed_session(id).is_none());
            assert!(!app.chat.sessions.3.has_chat_binding(id));
            assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_restore_refuses_unsafe_leaf_without_following_it() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx).await;
        let dir = root.join(".refact/tasks/task-1/trajectories/agents/old-agent");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = root.join("unrelated.json");
        tokio::fs::write(&target, b"unrelated").await.unwrap();
        std::os::unix::fs::symlink(&target, dir.join("symlink-leaf.json")).unwrap();
        tokio::fs::create_dir(dir.join("directory-leaf.json"))
            .await
            .unwrap();
        for id in ["symlink-leaf", "directory-leaf"] {
            assert!(matches!(
                open_chat_session(app.clone(), id, None).await,
                Err(SessionOpenError::WorkerIdentityInvalid)
            ));
            assert!(app.chat.sessions.committed_session(id).is_none());
            assert!(!app.chat.sessions.3.has_chat_binding(id));
        }
        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"unrelated");
        assert!(dir.join("directory-leaf.json").is_dir());
        assert!(tokio::fs::symlink_metadata(dir.join("symlink-leaf.json"))
            .await
            .unwrap()
            .is_symlink());
    }

    #[tokio::test]
    async fn worker_restore_rejects_same_chat_with_forged_team_agent() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "team-member-worker";
        crate::tasks::storage::update_board_atomic(gcx, "task-1", |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.column = "doing".into();
            card.team_members.push(crate::tasks::types::TeamMember {
                role: "implementer".into(),
                agent_chat_id: Some(id.into()),
                agent_id: Some("trusted-agent".into()),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap();
        let write = |agent: &'static str| {
            let root = root.clone();
            async move {
                let dir = root
                    .join(".refact/tasks/task-1/trajectories/agents")
                    .join(agent);
                tokio::fs::create_dir_all(&dir).await.unwrap();
                let path = dir.join(format!("{id}.json"));
                let value = serde_json::json!({"id":id,"messages":[],"link_type":"task_agent","task_meta":{
                    "task_id":"task-1","role":"agents","agent_id":agent,"card_id":"T-1","planner_chat_id":"planner"
                }});
                tokio::fs::write(&path, serde_json::to_vec(&value).unwrap())
                    .await
                    .unwrap();
                path
            }
        };
        let trusted = write("trusted-agent").await;
        let forged = write("untrusted-agent").await;
        let forged_meta = TaskMeta {
            task_id: "task-1".into(),
            role: "agents".into(),
            card_id: Some("T-1".into()),
            agent_id: Some("untrusted-agent".into()),
            planner_chat_id: Some("planner".into()),
        };
        assert!(matches!(
            lock_worker_restore(&app, id, &forged_meta, Some(&forged), false).await,
            Err(SessionOpenError::WorkerIdentityInvalid)
        ));
        assert!(app.chat.sessions.committed_session(id).is_none());
        tokio::fs::remove_file(&forged).await.unwrap();
        let opened = open_chat_session(app.clone(), id, None)
            .await
            .unwrap()
            .session;
        let live = opened.lock().await;
        assert_eq!(live.persistence_binding.as_ref().unwrap().0, trusted);
        assert!(live.persistence_source.is_some());
    }

    #[tokio::test]
    async fn worker_restore_missing_reserved_backing_never_creates_ordinary_chat() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let current = "agent-T-1-missing";
        let retired = "agent-T-1-retired-missing";
        for chat in [retired, current] {
            crate::tasks::storage::update_board_atomic(gcx.clone(), "task-1", |board| {
                let card = board.get_card_mut("T-1").unwrap();
                card.agent_chat_id = Some(chat.into());
                card.assignee = Some(chat.into());
                Ok(())
            })
            .await
            .unwrap();
        }
        let board_path = root.join(".refact/tasks/task-1/board.yaml");
        let board_before = tokio::fs::read(&board_path).await.unwrap();
        for id in [current, retired] {
            let resume = serde_json::to_vec(&serde_json::json!({
                "type": "open_chat", "client_request_id": "missing-resume",
                "resume_worker": app.gcx.event_bus_instance_id,
            }))
            .unwrap();
            for payload in [
                resume.as_slice(),
                br#"{"type":"open_chat","client_request_id":"missing-open"}"#.as_slice(),
                br#"{"type":"user_message","client_request_id":"missing-send","content":"do not run"}"#.as_slice(),
            ] {
                let response = crate::chat::handle_v1_chat_command_http(
                    axum::extract::State(app.clone()), axum::extract::Path(id.into()),
                    axum::http::HeaderMap::new(), axum::body::Bytes::copy_from_slice(payload),
                ).await.unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
                let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
                assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"], "worker_custody_transfer");
                assert!(app.chat.sessions.committed_session(id).is_none());
                assert!(!app.chat.sessions.3.has_chat_binding(id));
            }
        }
        assert_eq!(tokio::fs::read(&board_path).await.unwrap(), board_before);
        assert_eq!(
            super::super::trajectories::find_trajectory_or_buddy_path(gcx, current).await,
            None
        );
        assert!(
            open_chat_session(app, "genuinely-new-chat", None)
                .await
                .unwrap()
                .created
        );
    }

    #[tokio::test]
    async fn worker_restore_fresh_lookup_refuses_late_corrupt_worker_backing() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx).await;
        let id = "late-corrupt-worker";
        let dir = root.join(".refact/tasks/task-1/trajectories/agents/old");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(format!("{id}.json"));
        let bytes = b"{broken json";
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let open = FRESH_RESTORE_BEFORE_PUBLISH.scope(
            (entered.clone(), resume.clone()),
            open_chat_session(app.clone(), id, None),
        );
        let create = async {
            entered.notified().await;
            tokio::fs::write(&path, bytes).await.unwrap();
            resume.notify_one();
        };
        let (opened, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(open, create)
        })
        .await
        .unwrap();
        assert!(matches!(
            opened,
            Err(SessionOpenError::WorkerIdentityInvalid)
        ));
        assert!(app.chat.sessions.committed_session(id).is_none());
        assert!(!app.chat.sessions.3.has_chat_binding(id));
        assert_eq!(tokio::fs::read(path).await.unwrap(), bytes);
    }

    #[tokio::test]
    async fn reconnect_open_does_not_publish_a_session_reserved_for_deletion_during_restore() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config) = test_app_with_workspace(workspace.path()).await;
        let id = "resume-delete-race";
        let mut session = ChatSession::new(id.into());
        session.thread.is_title_generated = true;
        session.add_message(ChatMessage::new("user".into(), "preserve".into()));
        let snapshot = super::super::trajectories::trajectory_snapshot_from_session(&session);
        super::super::trajectories::save_trajectory_snapshot(app.gcx.clone(), snapshot)
            .await
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let open = WORKER_RESTORE_BEFORE_PUBLISH.scope(
            (entered.clone(), release.clone()),
            resume_existing_chat(app.clone(), id),
        );
        let reserve = async {
            entered.notified().await;
            let reservation = reserve_for_delete(&app.chat.sessions, id).unwrap();
            assert!(app.chat.sessions.read().await.get(id).is_none());
            release.notify_one();
            reservation
        };
        let (opened, reservation) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(open, reserve)
            })
            .await
            .unwrap();
        assert!(matches!(opened, Err(SessionOpenError::Busy)));
        assert!(app.chat.sessions.committed_session(id).is_none());
        assert!(!app.chat.sessions.3.has_chat_binding(id));
        drop(reservation);
        let reopened = resume_existing_chat(app, id).await.unwrap();
        assert!(!reopened.created);
        assert_eq!(
            reopened.session.lock().await.messages[0]
                .content
                .content_text_only(),
            "preserve"
        );
    }

    #[tokio::test]
    async fn worker_restore_ordinary_backing_change_refuses_stale_publication() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config) = test_app_with_workspace(workspace.path()).await;
        let id = "ordinary-restore-race";
        let mut session = ChatSession::new(id.into());
        // A placeholder title makes each save start a background title rewrite of the file,
        // which would race the restores below as an unrelated change on disk.
        session.thread.is_title_generated = true;
        session.add_message(ChatMessage::new("user".into(), "before".into()));
        let snapshot = super::super::trajectories::trajectory_snapshot_from_session(&session);
        super::super::trajectories::save_trajectory_snapshot(app.gcx.clone(), snapshot)
            .await
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let open = WORKER_RESTORE_BEFORE_PUBLISH.scope(
            (entered.clone(), resume.clone()),
            open_chat_session(app.clone(), id, None),
        );
        let save = async {
            entered.notified().await;
            session.add_message(ChatMessage::new("user".into(), "after".into()));
            let snapshot = super::super::trajectories::trajectory_snapshot_from_session(&session);
            super::super::trajectories::save_trajectory_snapshot(app.gcx.clone(), snapshot)
                .await
                .unwrap();
            resume.notify_one();
        };
        let (opened, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(open, save)
        })
        .await
        .unwrap();
        assert!(matches!(opened, Err(SessionOpenError::Failed(_))));
        assert!(app.chat.sessions.committed_session(id).is_none());
        assert!(!app.chat.sessions.3.has_chat_binding(id));
        let opened = open_chat_session(app.clone(), id, None)
            .await
            .unwrap()
            .session;
        assert_eq!(
            opened.lock().await.messages[1].content.content_text_only(),
            "after"
        );
    }

    #[tokio::test]
    async fn worker_restore_refuses_staged_bytes_after_persisted_custody_rebind() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "worker-rebind-race";
        crate::tasks::storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            board.transfer_owner("before", 1);
            board.transfer_owner("after", 2);
            let card = board.get_card_mut("T-1").unwrap();
            card.column = "doing".into();
            card.agent_chat_id = Some(id.into());
            card.assignee = Some("worker-agent".into());
            Ok(())
        })
        .await
        .unwrap();
        let dir = root.join(".refact/tasks/task-1/trajectories/agents/worker-agent");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(format!("{id}.json"));
        let value = serde_json::json!({"id":id,"messages":[],"link_type":"task_agent","parent_id":"before","task_meta":{
            "task_id":"task-1","role":"agents","agent_id":"worker-agent","card_id":"T-1","planner_chat_id":"before"
        }});
        tokio::fs::write(&path, serde_json::to_vec(&value).unwrap())
            .await
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let opened = WORKER_RESTORE_BEFORE_PUBLISH.scope(
            (entered.clone(), resume.clone()),
            open_chat_session(app.clone(), id, None),
        );
        let rebind = async {
            entered.notified().await;
            assert!(super::super::trajectories::rebind_persisted_task_agent(
                gcx.clone(),
                "task-1",
                id
            )
            .await
            .unwrap());
            resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(opened, rebind)
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(SessionOpenError::Failed(_))));
        assert!(app.chat.sessions.committed_session(id).is_none());
        assert!(!app.chat.sessions.3.has_chat_binding(id));
        let rebound: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(path).await.unwrap()).unwrap();
        assert_eq!(rebound["task_meta"]["planner_chat_id"], "after");
        assert_eq!(rebound["parent_id"], "after");
    }

    #[tokio::test]
    async fn worker_restore_registered_native_child_keeps_cold_reopen() {
        use crate::agents::types::{BgAgentKind, CreateAgentRequest};
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "registered-native-child";
        let parent = "board-parent";
        let (record, _, _) = app
            .agents
            .create(CreateAgentRequest {
                parent_chat_id: parent.into(),
                parent_root_chat_id: Some(parent.into()),
                parent_tool_call_id: None,
                kind: BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "Native child".into(),
                prompt: "inspect".into(),
                target_files: vec![],
                model: "test/model".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        app.agents
            .mark_running(&record.agent_id, id.into())
            .await
            .unwrap();
        let mut session = ChatSession::new(id.into());
        session.thread.task_meta = Some(TaskMeta {
            task_id: "task-1".into(),
            role: "agents".into(),
            card_id: Some("T-1".into()),
            agent_id: Some("old-agent".into()),
            planner_chat_id: Some("planner".into()),
        });
        session.thread.link_type = Some("subagent".into());
        session.thread.parent_id = Some(parent.into());
        session.thread.root_chat_id = Some(parent.into());
        // A placeholder title makes the save start a background title rewrite of the file,
        // which would race the reopen below as an unrelated change on disk.
        session.thread.is_title_generated = true;
        session.add_message(ChatMessage::new(
            "user".into(),
            "registered native history".into(),
        ));
        let snapshot = super::super::trajectories::trajectory_snapshot_from_session(&session);
        super::super::trajectories::save_trajectory_snapshot(gcx, snapshot)
            .await
            .unwrap();
        assert!(root
            .join(".refact/tasks/task-1/trajectories/agents/old-agent")
            .join(format!("{id}.json"))
            .is_file());
        assert!(app.chat.sessions.committed_session(id).is_none());
        let opened = open_chat_session(app.clone(), id, None)
            .await
            .unwrap()
            .session;
        assert!(app.chat.sessions.is_committed_owner(id, &opened));
        assert_eq!(
            opened.lock().await.messages[0].content.content_text_only(),
            "registered native history"
        );
    }

    #[tokio::test]
    async fn worker_restore_live_open_and_send_refuse_committed_replacement() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let chat_id = "old-live-worker";
        let select_worker = |chat: &'static str| {
            let gcx = gcx.clone();
            async move {
                crate::tasks::storage::update_board_atomic(gcx, "task-1", |board| {
                    let card = board.get_card_mut("T-1").unwrap();
                    card.column = "doing".into();
                    card.agent_chat_id = Some(chat.into());
                    card.assignee = Some(chat.into());
                    Ok(())
                })
                .await
                .unwrap();
            }
        };
        select_worker(chat_id).await;
        let mut session = ChatSession::new(chat_id.into());
        session.thread.task_meta = Some(TaskMeta {
            task_id: "task-1".into(),
            role: "agents".into(),
            card_id: Some("T-1".into()),
            agent_id: Some(chat_id.into()),
            planner_chat_id: Some("planner".into()),
        });
        session.thread.link_type = Some("task_agent".into());
        let dir = root
            .join(".refact/tasks/task-1/trajectories/agents")
            .join(chat_id);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(format!("{chat_id}.json"));
        session.persistence_binding = Some((path.clone(), None));
        let owner = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), owner.clone());
        let dispatch = |body: &'static [u8]| {
            crate::chat::handle_v1_chat_command_http(
                axum::extract::State(app.clone()),
                axum::extract::Path(chat_id.into()),
                axum::http::HeaderMap::new(),
                axum::body::Bytes::from_static(body),
            )
        };
        let open = br#"{"type":"open_chat","client_request_id":"open-live"}"#;
        let send = br#"{"type":"user_message","client_request_id":"send-live","content":"stale"}"#;
        assert_eq!(
            dispatch(open).await.unwrap().status(),
            axum::http::StatusCode::OK
        );
        assert!(app.chat.sessions.is_committed_owner(chat_id, &owner));
        // Hold the live mutex precisely at final send admission. A selected
        // worker should wait, not return a spurious 503 while it is held.
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let send_in_flight = super::super::handlers::SEND_BEFORE_FINAL_SESSION_LOCK.scope(
            (entered.clone(), resume.clone()),
            dispatch(
                br#"{"type":"user_message","client_request_id":"stable-live","content":"valid"}"#,
            ),
        );
        tokio::pin!(send_in_flight);
        let enter = async { entered.notified().await };
        tokio::select! {
            result = &mut send_in_flight => panic!("send finished before admission: {result:?}"),
            _ = enter => {}
        }
        let held = owner.lock().await;
        resume.notify_one();
        assert!(
            futures::poll!(&mut send_in_flight).is_pending(),
            "send must wait for the live owner"
        );
        // The matching board lock is still available while the send waits.
        let board_guard = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::tasks::board_lock::acquire_board(&root.join(".refact/tasks/task-1")),
        )
        .await
        .unwrap()
        .unwrap();
        drop(board_guard);
        drop(held);
        // This fixture has no board execution authority; existing terminal/
        // unavailable-seal checks may refuse it, but lock contention must not.
        let stable_response = send_in_flight.await.unwrap();
        assert_ne!(
            stable_response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );

        // The successor reaches the durable board before restart closes this Arc.
        select_worker("new-live-worker").await;
        let board_path = root.join(".refact/tasks/task-1/board.yaml");
        let before = tokio::fs::read(&board_path).await.unwrap();
        for (body, expected_status, field) in [
            (
                open.as_slice(),
                axum::http::StatusCode::OK,
                Some("worker_custody"),
            ),
            (send.as_slice(), axum::http::StatusCode::FORBIDDEN, None),
        ] {
            let response = dispatch(body).await.unwrap();
            assert_eq!(response.status(), expected_status);
            let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let notice = field.map_or(&payload, |field| &payload[field]);
            assert_eq!(notice["code"], "worker_custody_transfer");
            assert_eq!(notice["custody_state"], "transferred");
            assert_eq!(notice["execution_allowed"], false);
        }
        assert!(app.chat.sessions.is_committed_owner(chat_id, &owner));
        assert_eq!(tokio::fs::read(&board_path).await.unwrap(), before);
        let session = owner.lock().await;
        assert!(!session.closed);
        assert!(session.command_queue.is_empty());
        assert!(session.messages.is_empty());
        assert!(!session.has_seen_request("send-live"));
        assert!(session.persistence_source.is_none());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn worker_restore_refuses_changed_bytes_and_serializes_backing_writer() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "pinned-worker";
        crate::tasks::storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.agent_chat_id = Some(id.into());
            card.assignee = Some(id.into());
            Ok(())
        })
        .await
        .unwrap();
        let mut session = ChatSession::new(id.into());
        session.thread.task_meta = Some(TaskMeta {
            task_id: "task-1".into(),
            role: "agents".into(),
            card_id: Some("T-1".into()),
            agent_id: Some(id.into()),
            planner_chat_id: Some("planner".into()),
        });
        session.thread.link_type = Some("task_agent".into());
        // A placeholder title makes the save start a background title rewrite of the file,
        // which would race the restore below as an unrelated change on disk.
        session.thread.is_title_generated = true;
        session.add_message(ChatMessage::new("user".into(), "saved input".into()));
        let snapshot = super::super::trajectories::trajectory_snapshot_from_session(&session);
        super::super::trajectories::save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();
        let task_dir = root.join(".refact/tasks/task-1");
        let path = task_dir
            .join("trajectories/agents")
            .join(id)
            .join(format!("{id}.json"));
        let pin = super::super::trajectories::trajectory_disk_pin_at(Some(path.clone())).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let restore = WORKER_RESTORE_BEFORE_PUBLISH.scope(
            (entered.clone(), resume.clone()),
            restore_session_if_unchanged(app.clone(), &app.chat.sessions, id, &pin),
        );
        let save = async {
            entered.notified().await;
            let _guard = crate::tasks::board_lock::acquire_board(&task_dir)
                .await
                .unwrap();
            let _backing = super::super::trajectories::lock_trajectory_backing(&path)
                .await
                .unwrap();
            let mut json: serde_json::Value =
                serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
            json["title"] = serde_json::json!("changed after staging");
            tokio::fs::write(&path, serde_json::to_vec(&json).unwrap())
                .await
                .unwrap();
            drop(_backing);
            drop(_guard);
            resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(restore, save)
        })
        .await
        .unwrap();
        assert!(matches!(
            result,
            SessionRestore::Refused(SessionOpenError::Failed(_))
        ));
        assert!(app.chat.sessions.committed_session(id).is_none());
        assert!(!app.chat.sessions.3.has_chat_binding(id));

        let fresh = super::super::trajectories::trajectory_disk_pin_at(Some(path.clone())).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let restore = WORKER_RESTORE_BACKING_LOCKED.scope(
            (entered.clone(), resume.clone()),
            restore_session_if_unchanged(app.clone(), &app.chat.sessions, id, &fresh),
        );
        let contend = async {
            entered.notified().await;
            let board = crate::tasks::board_lock::acquire_board(&task_dir)
                .await
                .unwrap();
            // The board-held writer fails fast rather than waiting on restore.
            assert!(super::super::trajectories::lock_trajectory_backing(&path)
                .await
                .unwrap_err()
                .contains("SourceBusy"));
            assert!(app.chat.sessions.committed_session(id).is_none());
            assert!(!app.chat.sessions.3.has_chat_binding(id));
            drop(board);
            resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(restore, contend)
        })
        .await
        .unwrap();
        assert_eq!(result, SessionRestore::Open);
        let live = app.chat.sessions.committed_session(id).unwrap();
        let live = live.lock().await;
        assert_eq!(live.thread.title, "changed after staging");
        assert!(app
            .chat
            .sessions
            .3
            .is_current_unrevoked(live.persistence_source.as_ref().unwrap()));
    }

    #[tokio::test]
    async fn worker_restore_send_staging_does_not_hold_board_lock() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "pending-reload-worker";
        let task = "task-1";
        let set_worker = |worker: &'static str| {
            let gcx = gcx.clone();
            async move {
                crate::tasks::storage::update_board_atomic(gcx, task, |board| {
                    let card = board.get_card_mut("T-1").unwrap();
                    card.column = "doing".into();
                    card.agent_chat_id = Some(worker.into());
                    card.assignee = Some(worker.into());
                    Ok(())
                })
                .await
                .unwrap();
            }
        };
        set_worker(id).await;
        let mut session = ChatSession::new(id.into());
        session.thread.task_meta = Some(TaskMeta {
            task_id: task.into(),
            role: "agents".into(),
            card_id: Some("T-1".into()),
            agent_id: Some(id.into()),
            planner_chat_id: Some("planner".into()),
        });
        session.thread.link_type = Some("task_agent".into());
        // A placeholder title makes the save start a background title rewrite of the file,
        // which would race the restore below as an unrelated change on disk.
        session.thread.is_title_generated = true;
        session.add_message(ChatMessage::new("user".into(), "saved input".into()));
        let snapshot = super::super::trajectories::trajectory_snapshot_from_session(&session);
        super::super::trajectories::save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();
        let path = root
            .join(".refact/tasks/task-1/trajectories/agents")
            .join(id)
            .join(format!("{id}.json"));
        let before = tokio::fs::read(&path).await.unwrap();
        session.trajectory_dirty = false;
        session.set_runtime_state(SessionState::Idle, None);
        let source = TrajectorySourceIdentity::from_session_parts(&session.thread);
        let pending = ExternalReloadPending::update(source);
        session.external_reload_pending = Some(pending.clone());
        session.persistence_binding = Some((
            path.clone(),
            super::super::persistence::pin_for_bytes(&before),
        ));
        let owner = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), owner.clone());
        super::super::trajectories::bind_live_writer(&app, &owner)
            .await
            .unwrap();
        let writer = owner
            .lock()
            .await
            .persistence_source
            .as_ref()
            .unwrap()
            .clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let send = super::super::trajectories::OWN_RELOAD_LOAD_GATE.scope(
            (entered.clone(), resume.clone()),
            crate::chat::handle_v1_chat_command_http(
                axum::extract::State(app.clone()), axum::extract::Path(id.into()),
                axum::http::HeaderMap::new(),
                axum::body::Bytes::from_static(br#"{"type":"user_message","client_request_id":"staged-send","content":"stale"}"#),
            ),
        );
        let replace = async {
            entered.notified().await;
            set_worker("replacement-worker").await;
            resume.notify_one();
        };
        let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(send, replace)
        })
        .await
        .unwrap();
        let response = response.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
            "worker_custody_transfer"
        );
        assert_eq!(tokio::fs::read(path).await.unwrap(), before);
        assert!(app.chat.sessions.is_committed_owner(id, &owner));
        assert!(app.chat.sessions.3.is_current_unrevoked(&writer));
        let session = owner.lock().await;
        assert_eq!(session.external_reload_pending, Some(pending));
        assert!(session.command_queue.is_empty());
        assert!(!session.has_seen_request("staged-send"));
    }

    #[tokio::test]
    async fn worker_restore_authenticates_historical_card_from_board_not_trajectory() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "old-historical-worker";
        let initial_path = root.join(".refact/tasks/task-1/board.yaml");
        assert!(!tokio::fs::read_to_string(&initial_path)
            .await
            .unwrap()
            .contains("retired_workers:"));
        crate::tasks::storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            let mut other = crate::tasks::test_fixtures::test_card();
            other.id = "T-other".into();
            other.agent_chat_id = None;
            other.assignee = None;
            board.cards.push(other);
            let card = board.get_card_mut("T-1").unwrap();
            card.column = "failed".into();
            card.agent_chat_id = Some(id.into());
            card.assignee = Some("old-agent".into());
            Ok(())
        })
        .await
        .unwrap();
        let dir = root.join(".refact/tasks/task-1/trajectories/agents/old-agent");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(format!("{id}.json"));
        let json = |card: &str| {
            serde_json::json!({"id":id,"messages":[],"link_type":"task_agent", "task_meta":{
                "task_id":"task-1","role":"agents","card_id":card,"agent_id":"old-agent","planner_chat_id":"planner"
            }})
        };
        // No legacy index is required to inspect a currently board-bound worker.
        let valid = serde_json::to_vec(&json("T-1")).unwrap();
        tokio::fs::write(&path, &valid).await.unwrap();
        let legacy = crate::tasks::storage::load_board(gcx.clone(), "task-1")
            .await
            .unwrap();
        assert!(legacy.retired_workers.is_empty());
        let forged = serde_json::to_vec(&json("T-other")).unwrap();
        tokio::fs::write(&path, &forged).await.unwrap();
        assert!(matches!(
            open_chat_session(app.clone(), id, None).await,
            Err(SessionOpenError::WorkerIdentityInvalid)
        ));
        tokio::fs::write(&path, &valid).await.unwrap();
        let live = open_chat_session(app.clone(), id, None)
            .await
            .unwrap()
            .session;
        assert!(app
            .chat
            .sessions
            .write()
            .await
            .remove_if_owner(id, &live)
            .is_some());
        let old_writer = live
            .lock()
            .await
            .persistence_source
            .as_ref()
            .unwrap()
            .clone();

        crate::tasks::storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.agent_chat_id = Some("replacement".into());
            card.assignee = Some("replacement-agent".into());
            Ok(())
        })
        .await
        .unwrap();
        let historical = open_chat_session(app.clone(), id, None)
            .await
            .unwrap()
            .session;
        assert_eq!(
            historical.lock().await.worker_restore_authority,
            WorkerRestoreAuthority::RetiredHistorical
        );
        assert!(app
            .chat
            .sessions
            .write()
            .await
            .remove_if_owner(id, &historical)
            .is_some());
        tokio::fs::write(&path, &forged).await.unwrap();
        assert!(matches!(
            open_chat_session(app.clone(), id, None).await,
            Err(SessionOpenError::WorkerIdentityInvalid)
        ));
        assert!(app.chat.sessions.committed_session(id).is_none());
        assert!(!app.chat.sessions.3.is_current_unrevoked(&old_writer));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), forged);

        crate::tasks::storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            board.get_card_mut("T-1").unwrap().column = "planned".into();
            Ok(())
        })
        .await
        .unwrap();
        tokio::fs::write(&path, &valid).await.unwrap();
        let reopened = open_chat_session(app.clone(), id, None)
            .await
            .unwrap()
            .session;
        assert!(board_execution(&app, &reopened).await.is_err());
        let mut board = crate::tasks::storage::load_board(gcx.clone(), "task-1")
            .await
            .unwrap();
        assert_eq!(board.retired_workers[id].card_id, "T-1");
        assert!(board.card_claim("T-1").is_none());
        board.retired_workers.get_mut(id).unwrap().card_id = "T-other".into();
        assert!(
            crate::tasks::storage::save_board_checked(gcx, "task-1", board.rev, &board)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn worker_restore_rechecks_board_before_replacing_owner_and_writer() {
        let (gcx, _temp, root) = crate::tasks::test_fixtures::setup_repo_task().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let id = "historical-worker";
        let meta = TaskMeta {
            task_id: "task-1".into(),
            role: "agents".into(),
            card_id: Some("T-1".into()),
            agent_id: Some("old-agent".into()),
            planner_chat_id: Some("planner".into()),
        };
        let set_owner = |owner: &'static str, agent: &'static str| {
            let gcx = gcx.clone();
            async move {
                crate::tasks::storage::update_board_atomic(gcx, "task-1", move |board| {
                    let card = board.get_card_mut("T-1").unwrap();
                    card.column = "failed".into();
                    card.agent_chat_id = Some(owner.into());
                    card.assignee = Some(agent.into());
                    Ok(())
                })
                .await
                .unwrap();
            }
        };
        set_owner(id, "old-agent").await;
        let mut session = ChatSession::new(id.into());
        session.thread.task_meta = Some(meta.clone());
        session.thread.link_type = Some("task_agent".into());
        // A placeholder title makes the save start a background title rewrite of the file,
        // which would race the restore below as an unrelated change on disk.
        session.thread.is_title_generated = true;
        session.add_message(ChatMessage::new(
            "user".into(),
            "historical worker output".into(),
        ));
        let snapshot = super::super::trajectories::trajectory_snapshot_from_session(&session);
        super::super::trajectories::save_trajectory_snapshot(gcx.clone(), snapshot)
            .await
            .unwrap();
        let previous = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), previous.clone());
        super::super::trajectories::bind_live_writer(&app, &previous)
            .await
            .unwrap();
        let writer = previous
            .lock()
            .await
            .persistence_source
            .as_ref()
            .unwrap()
            .clone();
        previous.lock().await.close_event_channel();
        let path = root
            .join(".refact/tasks/task-1/trajectories/agents/old-agent")
            .join(format!("{id}.json"));
        let bytes = tokio::fs::read(&path).await.unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let opening = WORKER_RESTORE_BEFORE_PUBLISH.scope(
            (entered.clone(), resume.clone()),
            open_chat_session(app.clone(), id, None),
        );
        let replace = async {
            entered.notified().await;
            assert!(app.chat.sessions.is_committed_owner(id, &previous));
            set_owner("new-worker", "new-agent").await;
            resume.notify_one();
        };
        let (opened, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(opening, replace)
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&opened.unwrap().session, &previous));
        assert!(app.chat.sessions.is_committed_owner(id, &previous));
        assert_eq!(
            previous
                .lock()
                .await
                .persistence_source
                .as_ref()
                .unwrap()
                .id(),
            writer.id()
        );
        assert!(app.chat.sessions.3.is_current_unrevoked(&writer));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
        let board = crate::tasks::storage::load_board(gcx.clone(), "task-1")
            .await
            .unwrap();
        assert_eq!(
            board.get_card("T-1").unwrap().agent_chat_id.as_deref(),
            Some("new-worker")
        );

        // A claim alone is a fence, even before the successor has a primary binding.
        crate::tasks::storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.agent_chat_id = None;
            card.assignee = None;
            board
                .claim_card("T-1", "new-worker", "successor", "now".into())
                .map_err(crate::tasks::storage::violation_error)?;
            Ok(())
        })
        .await
        .unwrap();
        let board_path = root.join(".refact/tasks/task-1/board.yaml");
        let claimed = tokio::fs::read(&board_path).await.unwrap();
        assert!(Arc::ptr_eq(
            &open_chat_session(app.clone(), id, None)
                .await
                .unwrap()
                .session,
            &previous
        ));
        assert!(app.chat.sessions.is_committed_owner(id, &previous));
        assert_eq!(tokio::fs::read(&board_path).await.unwrap(), claimed);

        // The explicit failed-to-planned reset removes the replacement fence.
        // A foreign path remains invalid even when valid history is openable.
        crate::tasks::storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            board.get_card_mut("T-1").unwrap().column = "planned".into();
            Ok(())
        })
        .await
        .unwrap();
        let board = crate::tasks::storage::load_board(gcx.clone(), "task-1")
            .await
            .unwrap();
        assert!(board.card_claim("T-1").is_none());
        let foreign = path.with_file_name("other-worker.json");
        tokio::fs::write(&foreign, &bytes).await.unwrap();
        assert!(matches!(
            lock_worker_restore(&app, id, &meta, Some(&foreign), false).await,
            Err(SessionOpenError::WorkerIdentityInvalid)
        ));
        let identity = board
            .retired_workers
            .get(id)
            .expect("reset must retain trusted historical membership");
        assert_eq!(
            (identity.card_id.as_str(), identity.agent_id.as_str()),
            ("T-1", "old-agent")
        );
        let serialized = serde_yaml::to_string(&board).unwrap();
        let roundtrip: crate::tasks::types::TaskBoard = serde_yaml::from_str(&serialized).unwrap();
        assert_eq!(roundtrip.retired_workers, board.retired_workers);
        assert!(app
            .chat
            .sessions
            .write()
            .await
            .remove_if_owner(id, &previous)
            .is_some());
        let historical = open_chat_session(app.clone(), id, None)
            .await
            .unwrap()
            .session;
        assert!(!Arc::ptr_eq(&previous, &historical));
        assert!(app.chat.sessions.is_committed_owner(id, &historical));
        let historical = historical.lock().await;
        assert_eq!(
            historical.worker_restore_authority,
            WorkerRestoreAuthority::RetiredHistorical
        );
        assert!(historical.persistence_source.is_none());
        assert!(historical.persistence_binding.is_none());
        assert!(!app.chat.sessions.3.has_chat_binding(id));
        assert_eq!(
            historical.messages[0].content.content_text_only(),
            "historical worker output"
        );
        drop(historical);
        let board_before = tokio::fs::read(&board_path).await.unwrap();
        let commands: &[&[u8]] = &[
            br#"{"type":"user_message","client_request_id":"history-send","content":"stale"}"#,
            br#"{"type":"set_params","client_request_id":"history-settings","patch":{}}"#,
            br#"{"type":"abort","client_request_id":"history-abort"}"#,
        ];
        for &body in commands {
            let response = crate::chat::handle_v1_chat_command_http(
                axum::extract::State(app.clone()),
                axum::extract::Path(id.into()),
                axum::http::HeaderMap::new(),
                axum::body::Bytes::from_static(body),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
            let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
                "worker_custody_transfer"
            );
        }
        assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
        assert_eq!(tokio::fs::read(&board_path).await.unwrap(), board_before);
        assert!(!app.chat.sessions.3.has_chat_binding(id));
    }

    #[tokio::test]
    async fn open_waiting_on_running_job_returns_busy_and_leaves_scope_open() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "busy-open";
        let key = app.runtime.tool_jobs.chat_scope_key(chat_id);
        let lease = app
            .runtime
            .tool_jobs
            .scopes
            .acquire(
                &[key.clone()],
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .unwrap();
        assert!(SESSION_OPEN_DRAIN_TIMEOUT < std::time::Duration::from_secs(15));
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let error = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
            .await
            .err()
            .expect("an undrained job makes the open busy");
        assert!(started.elapsed() >= SESSION_OPEN_DRAIN_TIMEOUT);
        tokio::time::resume();
        assert_eq!(error, SessionOpenError::Busy);
        assert_eq!(
            error.status_code(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(app.chat.sessions.read().await.get(chat_id).is_none());
        app.runtime
            .tool_jobs
            .scopes
            .acquire(&[key], Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .expect("a timed-out open leaves the scope open")
            .settle();
        lease.settle();
        let session = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id),
        )
        .await
        .expect("open after drain is bounded")
        .unwrap();
        assert!(!session.lock().await.closed);

        app.runtime.tool_jobs.scopes.begin_shutdown();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, "other-chat"),
        )
        .await
        .expect("shutdown refusal is bounded")
        .err()
        .unwrap();
        assert_eq!(error, SessionOpenError::Closed);
        assert_eq!(
            error.status_code(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn dropped_open_waiting_for_drain_leaves_chat_openable() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "dropped-open";
        let key = app.runtime.tool_jobs.chat_scope_key(chat_id);
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lease = app
            .runtime
            .tool_jobs
            .scopes
            .acquire(&[key.clone()], cancel.clone())
            .unwrap();
        let mut open = Box::pin(get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !cancel.load(Ordering::Acquire) {
                assert!(futures::poll!(&mut open).is_pending());
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("open is waiting on the drain");
        drop(open);
        lease.settle();
        let session = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id),
        )
        .await
        .expect("chat stays openable after a dropped open")
        .unwrap();
        assert!(!session.lock().await.closed);
        let reopened =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        assert!(Arc::ptr_eq(&session, &reopened));
        app.runtime
            .tool_jobs
            .scopes
            .acquire(&[key], Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .expect("scope usable after the dropped open")
            .settle();
    }

    #[tokio::test]
    async fn concurrent_opens_of_one_chat_yield_one_session() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "concurrent-open";
        let opens = (0..8).map(|_| {
            let app = app.clone();
            tokio::spawn(async move {
                get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                    .await
            })
        });
        let sessions = futures::future::join_all(opens).await;
        let first = sessions[0].as_ref().unwrap().as_ref().unwrap().clone();
        for session in &sessions {
            assert!(Arc::ptr_eq(
                session.as_ref().unwrap().as_ref().unwrap(),
                &first
            ));
        }
        assert_eq!(app.chat.sessions.read().await.len(), 1);
    }

    #[test]
    fn failed_open_hides_inner_detail_from_public_text() {
        let error = SessionOpenError::Failed("/secret/path: disk exploded".into());
        assert_eq!(error.to_string(), SESSION_OPEN_FAILED_TEXT);
        let public: String = error.clone().into();
        assert!(!public.contains("secret"));
        let scratch: crate::custom_error::ScratchError = error.into();
        assert!(!scratch.message.contains("secret"));
        assert_eq!(
            scratch.status_code,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn reopening_closed_session_waits_for_old_job_without_holding_session_lock() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "reopen-waits-for-job";
        let old = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
        old.lock().await.close_event_channel();
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), old.clone());

        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let key = app.runtime.tool_jobs.chat_scope_key(chat_id);
        let lease = app
            .runtime
            .tool_jobs
            .scopes
            .acquire(&[key.clone()], cancel.clone())
            .unwrap();
        let reopening_app = app.clone();
        let reopening = tokio::spawn(async move {
            get_or_create_session_with_trajectory(
                reopening_app.clone(),
                &reopening_app.chat.sessions,
                chat_id,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !cancel.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reopen closes admission and requests cancellation");
        assert!(!reopening.is_finished());
        assert!(app
            .runtime
            .tool_jobs
            .scopes
            .acquire(&[key], cancel)
            .is_err());
        // A job completing under this lock must not deadlock the draining writer.
        let session = tokio::time::timeout(std::time::Duration::from_secs(5), old.lock())
            .await
            .expect("reopen must not hold the session lock");
        drop(session);
        lease.settle();
        let replacement = tokio::time::timeout(std::time::Duration::from_secs(5), reopening)
            .await
            .expect("reopen must finish after drain")
            .unwrap()
            .unwrap();
        assert!(!Arc::ptr_eq(&old, &replacement));
        assert!(!replacement.lock().await.closed);
    }

    #[tokio::test]
    async fn released_job_does_not_prevent_session_shutdown() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "shutdown-unknown-effects";
        let session = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let key = app.runtime.tool_jobs.chat_scope_key(chat_id);
        let lease = app
            .runtime
            .tool_jobs
            .scopes
            .acquire(
                &[key.clone()],
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .unwrap();
        drop(lease);
        close_all_chat_sessions(app.clone()).await.unwrap();
        assert!(session.lock().await.closed);
        assert!(app
            .runtime
            .tool_jobs
            .scopes
            .acquire(&[key], Arc::new(std::sync::atomic::AtomicBool::new(false)),)
            .is_err());
    }

    fn background_completion_meta(chat_id: &str) -> ExecProcessMeta {
        ExecProcessMeta::new(ExecMode::Background, "true".to_string())
            .with_process_id(ExecProcessId("exec_cleanup_order".to_string()))
            .with_chat_id(chat_id)
            .with_short_description("cleanup order".to_string())
    }

    #[tokio::test]
    async fn opening_a_transition_trajectory_repairs_response_identity() {
        let workspace = tempfile::tempdir().unwrap();
        let workspace_root =
            crate::files_correction::canonicalize_normalized_path(workspace.path().to_path_buf());
        let (app, _config_dir) = test_app_with_workspace(&workspace_root).await;
        let chat_id = "transition-identity-repair";
        let path = workspace_root
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let trajectory = serde_json::json!({
            "id": chat_id,
            "title": "Transition identity repair",
            "model": "model",
            "mode": "agent",
            "tool_use": "agent",
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:01Z",
            "include_project_info": true,
            "checkpoints_enabled": true,
            "link_type": "mode_transition",
            "previous_response_id": "resp-1",
            "messages": [{"message_id": "first", "role": "user", "content": "hello"}],
        });
        tokio::fs::write(&path, serde_json::to_string(&trajectory).unwrap())
            .await
            .unwrap();

        let session_arc =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();

        super::super::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        let rewritten = serde_json::from_str::<serde_json::Value>(
            &tokio::fs::read_to_string(&path).await.unwrap(),
        )
        .unwrap();
        assert!(rewritten.get("previous_response_id").is_none());
    }

    #[tokio::test]
    async fn cleanup_retains_dirty_session_then_evicts_saved_session() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "cleanup-saves-before-removal";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
            session.last_activity =
                Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        let (writer, path) =
            super::super::trajectories::hold_live_writer_for_test(&app, chat_id).await;
        assert!(
            !cleanup_idle_session(
                app.clone(),
                &app.chat.sessions,
                chat_id,
                session_arc.clone()
            )
            .await
        );
        let reattached =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        assert!(Arc::ptr_eq(&session_arc, &reattached));
        assert!(!path.exists());
        drop(reattached);
        drop(writer);
        super::super::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        assert!(
            cleanup_idle_session(
                app.clone(),
                &app.chat.sessions,
                chat_id,
                session_arc.clone(),
            )
            .await
        );

        assert!(app.chat.sessions.read().await.get(chat_id).is_none());
        assert!(
            super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat_id)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn cleanup_save_failure_keeps_session_mapped_and_open() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "cleanup-save-failure-keeps-session";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.thread.task_meta = Some(TaskMeta {
                task_id: "missing-task-for-save-failure".to_string(),
                role: "agents".to_string(),
                agent_id: Some("agent".to_string()),
                card_id: Some("card".to_string()),
                planner_chat_id: None,
            });
            session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
            session.last_activity =
                Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        assert!(
            !cleanup_idle_session(
                app.clone(),
                &app.chat.sessions,
                chat_id,
                session_arc.clone(),
            )
            .await
        );

        assert!(app.chat.sessions.read().await.get(chat_id).is_some());
        let session = session_arc.lock().await;
        assert!(!session.closed);
        assert!(session.trajectory_dirty);
    }

    #[tokio::test]
    async fn cleanup_keeps_session_when_completion_arrives_during_save() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "cleanup-keeps-completion-during-save";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
            session
                .queue_processor_running
                .store(true, Ordering::SeqCst);
            session.last_activity =
                Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        super::super::trajectories::maybe_save_trajectory_background(
            app.clone(),
            session_arc.clone(),
        );
        let process_id = app
            .runtime
            .exec_registry
            .register(background_completion_meta(chat_id), 4096)
            .await
            .meta
            .process_id;
        app.runtime
            .exec_registry
            .mark_started(&process_id)
            .await
            .unwrap();
        let mut completion_rx = app.runtime.exec_registry.subscribe_completion();
        app.runtime
            .exec_registry
            .mark_exited(&process_id, Some(0))
            .await
            .unwrap();
        let completion = completion_rx.recv().await.unwrap();
        crate::chat::notifications::handle_process_completion(app.gcx.clone(), completion).await;

        assert!(
            !cleanup_idle_session(
                app.clone(),
                &app.chat.sessions,
                chat_id,
                session_arc.clone(),
            )
            .await
        );

        let session = session_arc.lock().await;
        assert!(!session.closed);
        assert!(session.command_queue.is_empty());
        assert_eq!(session.delivery_wake_sources.len(), 1);
        assert!(session.last_activity.elapsed() <= session_idle_timeout());
        session
            .queue_processor_running
            .store(false, Ordering::SeqCst);
        drop(session);
        assert!(app.chat.sessions.read().await.get(chat_id).is_some());
        app.runtime.shutdown_flag.store(true, Ordering::Relaxed);
    }

    fn assistant_calls(ids: &[(&str, &str)]) -> ChatMessage {
        let mut message = ChatMessage::new("assistant".into(), String::new());
        message.tool_calls = Some(
            ids.iter()
                .map(|(id, name)| ChatToolCall {
                    id: (*id).into(),
                    index: None,
                    function: ChatToolFunction {
                        arguments: r#"{"command":"touch must-not-exist"}"#.into(),
                        name: (*name).into(),
                    },
                    tool_type: "function".into(),
                    extra_content: None,
                    started_at_ms: None,
                    completed_at_ms: None,
                })
                .collect(),
        );
        message
    }

    async fn store_and_forget(app: &crate::app_state::AppState, session: ChatSession) {
        let chat_id = session.chat_id.clone();
        let session_arc = Arc::new(AMutex::new(session));
        session_arc.lock().await.increment_version();
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        assert!(app.chat.sessions.read().await.get(&chat_id).is_none());
    }

    async fn retain_predecessor_goal(
        app: &AppState,
    ) -> (std::path::PathBuf, refact_work_core::WorkKey) {
        use super::super::goal_retention;

        let mut origin = ChatSession::new("predecessor".into());
        origin.add_message(ChatMessage::new(
            "user".into(),
            "private predecessor prompt".into(),
        ));
        origin.install_goal("agent", "Finish the migration", true, GoalBudget::default());
        store_and_forget(app, origin).await;
        let saved =
            super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), "predecessor")
                .await
                .unwrap();
        let (root, key, state) = goal_retention::prepare(app, saved).await.unwrap().unwrap();
        goal_retention::retain(&root, &key, "predecessor", state, ())
            .await
            .unwrap();
        (root, key)
    }

    async fn commit_receiver_custody(app: &AppState, receiver: &str) -> refact_work_core::WorkKey {
        use super::super::goal_retention;

        let (root, key) = retain_predecessor_goal(app).await;
        let (store, access) = goal_retention::open_store(&root).await.unwrap();
        let revision = store
            .get_goal_work(&access, &key)
            .await
            .unwrap()
            .unwrap()
            .revision;
        let destination = goal_retention::GoalDestination::test(&app.gcx, "trusted/model");
        goal_retention::adopt(
            &store,
            &access,
            &key,
            revision,
            receiver,
            100,
            &destination,
            (),
        )
        .await
        .unwrap();
        store.close().await.unwrap();
        key
    }

    #[tokio::test]
    async fn transfer_moves_work_to_one_receiver_and_releases_the_former_controller() {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use super::super::{goal_retention, trajectories};

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let model = "trusted/model";
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let (store_root, key) = retain_predecessor_goal(&app).await;
        let mut receivers = Vec::new();
        for id in ["first-receiver", "second-receiver", "third-receiver"] {
            let mut saved = ChatSession::new(id.into());
            saved.thread.model = model.into();
            saved.add_message(ChatMessage::new("user".into(), format!("{id} transcript")));
            store_and_forget(&app, saved).await;
            let receiver =
                get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
                    .await
                    .unwrap();
            trajectories::wait_live_writer_for_test(&app, &receiver).await;
            receivers.push(receiver);
        }
        let revision_of = || {
            let (store_root, key) = (store_root.clone(), key.clone());
            async move {
                let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
                let work = store.get_goal_work(&access, &key).await.unwrap().unwrap();
                store.close().await.unwrap();
                work
            }
        };
        let original = revision_of().await.revision;
        goal_retention::adopt_for_saved_receiver(
            &app,
            &receivers[0],
            &store_root,
            None,
            &key,
            original,
        )
        .await
        .unwrap();
        let adopted = revision_of().await.revision;
        {
            let mut former = receivers[0].lock().await;
            assert!(
                former.goal.is_none(),
                "adoption alone installs no working copy"
            );
            former.install_goal(
                "agent",
                "working copy of the adopted goal",
                true,
                GoalBudget::default(),
            );
        }

        let receipt = goal_retention::transfer_to_saved_receiver(
            &app,
            &receivers[1],
            &store_root,
            None,
            &key,
            adopted,
            "first-receiver",
        )
        .await
        .unwrap();
        assert!(matches!(
            receipt,
            goal_retention::AdoptionReceipt::Adopted { .. }
        ));
        let moved = revision_of().await;
        assert_eq!(moved.controller_chat_id.as_deref(), Some("second-receiver"));
        assert_eq!(moved.revision.custody, adopted.custody + 1);
        {
            let receiver = receivers[1].lock().await;
            let custody = receiver
                .project_goal_custody
                .as_ref()
                .expect("the receiver holds custody");
            assert_eq!(
                custody.controller_chat_id.as_deref(),
                Some("second-receiver")
            );
            assert_eq!(custody.revision, moved.revision);
            assert!(
                receiver.project_goal_run.is_none(),
                "nothing runs until the receiver resumes it"
            );
        }
        assert_eq!(
            moved.state["goal"]["status"], "paused",
            "the work waits paused for its new controller"
        );

        let late = goal_retention::transfer_to_saved_receiver(
            &app,
            &receivers[2],
            &store_root,
            None,
            &key,
            adopted,
            "first-receiver",
        )
        .await;
        assert!(
            late.is_err(),
            "a second transfer from the same revision loses"
        );
        assert_eq!(
            revision_of().await.controller_chat_id.as_deref(),
            Some("second-receiver")
        );

        let mut former = receivers[0].lock().await;
        assert!(
            former.project_goal_custody.is_none(),
            "the transfer released the former controller"
        );
        let goal = former.goal.as_ref().unwrap();
        assert!(!goal.active);
        assert_eq!(goal.status, refact_chat_api::GoalStatus::Transferred);
        assert_eq!(goal.transferred_to.as_deref(), Some("second-receiver"));
        assert!(
            !former.release_transferred_work(&key, "second-receiver"),
            "released once"
        );
    }

    /// Retained work that "current-controller" adopted, in a project whose caps trust the model
    /// the test chats use. The two folders must outlive the test.
    async fn work_directed_by_current_controller() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        AppState,
        std::path::PathBuf,
        refact_work_core::WorkKey,
    ) {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use super::super::{goal_retention, trajectories};

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, config) = test_app_with_workspace(&root).await;
        let model = "trusted/model";
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let (store_root, key) = retain_predecessor_goal(&app).await;
        let mut saved = ChatSession::new("current-controller".into());
        saved.thread.model = model.into();
        saved.add_message(ChatMessage::new(
            "user".into(),
            "controller transcript".into(),
        ));
        store_and_forget(&app, saved).await;
        let controller = get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "current-controller",
        )
        .await
        .unwrap();
        trajectories::wait_live_writer_for_test(&app, &controller).await;
        let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
        let revision = store
            .get_goal_work(&access, &key)
            .await
            .unwrap()
            .unwrap()
            .revision;
        store.close().await.unwrap();
        goal_retention::adopt_for_saved_receiver(
            &app,
            &controller,
            &store_root,
            None,
            &key,
            revision,
        )
        .await
        .unwrap();
        (workspace, config, app, store_root, key)
    }

    /// A former controller holding the working copy of `key` that resuming it as attempt 1
    /// installed.
    async fn former_controller_with_working_copy(
        store_root: &std::path::Path,
        key: &refact_work_core::WorkKey,
    ) -> ChatSession {
        let mut former = ChatSession::new("former-controller".into());
        former.thread.model = "trusted/model".into();
        former.add_message(ChatMessage::new("user".into(), "former transcript".into()));
        super::super::goal_retention::install_working_copy_for_test(
            &mut former,
            store_root,
            key,
            1,
        )
        .await;
        former
    }

    #[tokio::test]
    async fn a_reopened_former_controller_does_not_pursue_work_handed_to_another_chat() {
        let (_workspace, _config, app, store_root, key) =
            work_directed_by_current_controller().await;
        // The former controller's last save still holds its active working copy: the transfer
        // committed before its release was saved.
        let former = former_controller_with_working_copy(&store_root, &key).await;
        assert!(former.goal.as_ref().is_some_and(|goal| goal.active));
        store_and_forget(&app, former).await;

        let reopened = get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "former-controller",
        )
        .await
        .unwrap();
        let reopened = reopened.lock().await;
        assert!(reopened.project_goal_custody.is_none());
        let goal = reopened.goal.as_ref().unwrap();
        assert!(!goal.active, "the stale working copy is not pursued again");
        assert_eq!(goal.status, refact_chat_api::GoalStatus::Transferred);
        assert_eq!(goal.transferred_to.as_deref(), Some("current-controller"));
    }

    #[tokio::test]
    async fn a_fresh_goal_set_after_handing_work_over_survives_reopen() {
        let (_workspace, _config, app, store_root, key) =
            work_directed_by_current_controller().await;
        let mut former = former_controller_with_working_copy(&store_root, &key).await;
        former.release_working_copy(Some("current-controller"));
        former.install_goal(
            "agent",
            "fresh work of this chat",
            true,
            GoalBudget::default(),
        );
        store_and_forget(&app, former).await;

        let reopened = get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "former-controller",
        )
        .await
        .unwrap();
        let reopened = reopened.lock().await;
        let goal = reopened.goal.as_ref().unwrap();
        assert!(
            goal.active,
            "a goal set after the handover is this chat's own work"
        );
        assert_eq!(goal.status, refact_chat_api::GoalStatus::Active);
        assert_eq!(goal.transferred_to, None);
        assert!(
            super::super::goal_retention::session_work_id(&reopened)
                .is_some_and(|work| work.starts_with("goal:former-controller:")),
            "the chat directs its fresh goal"
        );
    }

    #[tokio::test]
    async fn a_former_controller_whose_copy_cannot_be_linked_is_not_left_active() {
        let (_workspace, _config, app, store_root, key) =
            work_directed_by_current_controller().await;
        let mut former = former_controller_with_working_copy(&store_root, &key).await;
        // The transcript keeps the resume but lost the goal's controls, so it cannot tell whether
        // the saved goal is the copy of the handed-on work.
        let first = former.messages.first().cloned().unwrap();
        let resume = former.messages.last().cloned().unwrap();
        former.messages = vec![first, resume];
        assert!(former.goal.as_ref().is_some_and(|goal| goal.active));
        store_and_forget(&app, former).await;

        let reopened = get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "former-controller",
        )
        .await
        .unwrap();
        let reopened = reopened.lock().await;
        let goal = reopened.goal.as_ref().expect("the saved goal is restored");
        assert!(
            !goal.active,
            "a copy that cannot be told apart from the work's is not pursued again"
        );
        assert_eq!(goal.transferred_to.as_deref(), Some("current-controller"));
    }

    #[tokio::test]
    async fn a_transfer_racing_a_live_attempt_leaves_it_interrupted_for_the_receiver() {
        use super::super::{goal_retention, trajectories};

        let (_workspace, _config, app, store_root, key) =
            work_directed_by_current_controller().await;
        let former = app
            .chat
            .sessions
            .read()
            .await
            .get("current-controller")
            .cloned()
            .unwrap();
        goal_retention::resume_saved_receiver_goal(&app, &former, &store_root, None)
            .await
            .unwrap();
        assert!(
            former.lock().await.project_goal_run.is_some(),
            "attempt 1 is live"
        );
        // A turn of attempt 1 is in flight, holding its execution proof.
        {
            let mut session = former.lock().await;
            let authority = session.project_goal_run.as_ref().unwrap().authority();
            let proof =
                crate::chat::goal_execution::GoalExecution::capture(authority, &former, &session)
                    .unwrap();
            assert!(proof.authority.validate().await.is_ok());
            session.project_goal_execution = Some(Arc::new(proof));
        }
        let mut saved = ChatSession::new("next-controller".into());
        saved.thread.model = "trusted/model".into();
        saved.add_message(ChatMessage::new("user".into(), "next transcript".into()));
        store_and_forget(&app, saved).await;
        let next = get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "next-controller",
        )
        .await
        .unwrap();
        trajectories::wait_live_writer_for_test(&app, &next).await;
        let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
        let revision = store
            .get_goal_work(&access, &key)
            .await
            .unwrap()
            .unwrap()
            .revision;
        store.close().await.unwrap();

        // chats.goal_control refuses a transfer while the attempt is live; a resume racing that
        // check still reaches the store's transfer.
        goal_retention::transfer_to_saved_receiver(
            &app,
            &next,
            &store_root,
            None,
            &key,
            revision,
            "current-controller",
        )
        .await
        .unwrap();
        assert!(
            former.lock().await.project_goal_run.is_none(),
            "the former controller let the attempt go"
        );
        let proof = former.lock().await.project_goal_execution.clone();
        let proof = proof.expect("the turn in flight keeps its proof, so nested turns stay fenced");
        assert!(
            proof.authority.validate().await.is_err(),
            "the kept proof no longer validates"
        );

        let resumed = goal_retention::resume_saved_receiver_goal(&app, &next, &store_root, None)
            .await
            .unwrap();
        assert_eq!(resumed["attempt"], 2, "{resumed}");
        assert_eq!(
            resumed["interrupted_attempt"], 1,
            "the handed-over attempt is left for reconciliation, not counted as finished: {resumed}"
        );
    }

    #[tokio::test]
    async fn prepared_adopted_run_has_one_owner_and_recovers_without_dispatch() {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use super::super::{goal_retention, trajectories};
        use refact_work_core::IntentState;

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let model = "trusted/model";
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps.clone()),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let (store_root, key) = retain_predecessor_goal(&app).await;
        let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
        let original = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        let mut saved = ChatSession::new("prepared-receiver".into());
        saved.thread.model = model.into();
        saved.add_message(ChatMessage::new(
            "user".into(),
            "receiver transcript".into(),
        ));
        store_and_forget(&app, saved).await;
        let receiver = get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "prepared-receiver",
        )
        .await
        .unwrap();
        trajectories::wait_live_writer_for_test(&app, &receiver).await;
        goal_retention::adopt_for_saved_receiver(
            &app,
            &receiver,
            &store_root,
            None,
            &key,
            original.revision,
        )
        .await
        .unwrap();

        let reservation = reserve_for_delete(&app.chat.sessions, "prepared-receiver").unwrap();
        let error = match goal_retention::prepare_saved_receiver_run(
            &app,
            "prepared-receiver",
            &store_root,
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("a deleting receiver claimed a durable attempt"),
        };
        assert!(error.contains("lifecycle"), "{error}");
        assert_eq!(
            store
                .get_goal_work(&access, &key)
                .await
                .unwrap()
                .unwrap()
                .last_attempt,
            0
        );
        assert!(store.list_run_intents(&access).await.unwrap().is_empty());
        drop(reservation);

        let (left, right) = tokio::join!(
            goal_retention::prepare_saved_receiver_run(&app, "prepared-receiver", &store_root),
            goal_retention::prepare_saved_receiver_run(&app, "prepared-receiver", &store_root),
        );
        let (attempt, authority) = match (left, right) {
            (Ok(winner), Err(_)) | (Err(_), Ok(winner)) => winner,
            _ => panic!("expected exactly one prepared owner"),
        };
        assert_eq!(attempt, 1);
        assert_eq!(
            store
                .get_goal_work(&access, &key)
                .await
                .unwrap()
                .unwrap()
                .last_attempt,
            1
        );
        assert!(store
            .get_run_intent(&access, &key.run(2))
            .await
            .unwrap()
            .is_none());
        assert!(matches!(
            authority.validate().await,
            Err(refact_work_core::store::goals::GoalWorkError::RunNotAcknowledged)
        ));
        let first = key.run(attempt);
        assert_eq!(
            store
                .get_run_intent(&access, &first)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Persisted
        );
        let origin_before_activation = receiver.lock().await.execution_abort.clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let activation =
            tokio::spawn(
                crate::coordination::launch_intents::AFTER_GOAL_INTENT_ADVANCE_COMMIT.scope(
                    (IntentState::Dispatched, entered.clone(), release.clone()),
                    {
                        let app = app.clone();
                        let receiver = receiver.clone();
                        async move {
                            goal_retention::activate_prepared_receiver_run(&app, &receiver).await
                        }
                    },
                ),
            );
        entered.notified().await;
        assert_eq!(
            store
                .get_run_intent(&access, &first)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Dispatched,
        );
        assert!(reserve_for_delete(&app.chat.sessions, "prepared-receiver").is_none());
        activation.abort();
        match activation.await {
            Err(error) => assert!(error.is_cancelled()),
            Ok(_) => panic!("cancelled activation returned to its caller"),
        }
        assert_eq!(app.chat.sessions.2.tracked(), 1);
        release.notify_one();
        while app.chat.sessions.2.tracked() != 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            store
                .get_run_intent(&access, &first)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Acknowledged,
        );
        {
            let live = receiver.lock().await;
            assert!(live.project_goal_run.is_some());
            assert!(origin_before_activation.load(Ordering::Acquire));
            assert!(!Arc::ptr_eq(
                &origin_before_activation,
                &live.execution_abort
            ));
        }
        let execution = goal_retention::activate_prepared_receiver_run(&app, &receiver)
            .await
            .unwrap();
        assert!(execution.with_live(&app, |_| ()).await.is_some());
        {
            let live = receiver.lock().await;
            assert_eq!(live.messages.len(), 1);
            assert_eq!(
                live.messages[0].content.content_text_only(),
                "receiver transcript"
            );
            assert!(live.goal.is_none());
            assert!(live.turn_finished());
            assert!(live.command_queue.is_empty());
            assert_eq!(
                live.project_goal_run.as_ref().and_then(|owner| owner.run()),
                Some(&first)
            );
        }
        let mut first_owner = receiver.lock().await.project_goal_run.take().unwrap();
        first_owner.settle().await.unwrap();
        assert_eq!(
            store
                .get_run_intent(&access, &first)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Terminal
        );
        assert!(execution.with_live(&app, |_| ()).await.is_none());

        let (second, _) =
            goal_retention::prepare_saved_receiver_run(&app, "prepared-receiver", &store_root)
                .await
                .unwrap();
        assert_eq!(second, 2);
        let second_run = key.run(second);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let activation =
            tokio::spawn(
                crate::coordination::launch_intents::AFTER_GOAL_INTENT_ADVANCE_COMMIT.scope(
                    (IntentState::Dispatched, entered.clone(), release),
                    {
                        let app = app.clone();
                        let receiver = receiver.clone();
                        async move {
                            goal_retention::activate_prepared_receiver_run(&app, &receiver).await
                        }
                    },
                ),
            );
        entered.notified().await;
        assert!(execution.origin.load(Ordering::Acquire));
        activation.abort();
        match activation.await {
            Err(error) => assert!(error.is_cancelled()),
            Ok(_) => panic!("cancelled activation returned to its caller"),
        }
        assert_eq!(app.chat.sessions.2.tracked(), 1);
        app.chat
            .sessions
            .2
            .shutdown(std::time::Duration::ZERO)
            .await;
        assert_eq!(app.chat.sessions.2.tracked(), 0);
        assert!(receiver.lock().await.project_goal_run.is_none());
        assert!(reserve_for_delete(&app.chat.sessions, "prepared-receiver").is_some());
        assert_eq!(
            store
                .get_run_intent(&access, &second_run)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Dispatched,
            "forced continuation shutdown must leave uncertainty for reconciliation",
        );
        let record_before_stop = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        goal_retention::stop_saved_receiver_goal(
            &app,
            "prepared-receiver",
            &store_root,
            None,
            key.clone(),
            record_before_stop.revision,
        )
        .await
        .unwrap();
        assert!(receiver.lock().await.project_goal_run.is_none());
        assert_eq!(
            store
                .get_run_intent(&access, &second_run)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Dispatched,
            "Stop must not fabricate terminal settlement for an unknown attempt",
        );
        let record = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert_eq!(record.last_attempt, 2);
        assert_eq!(
            receiver
                .lock()
                .await
                .project_goal_custody
                .as_ref()
                .map(|custody| custody.revision),
            Some(record.revision),
            "a durable stop refreshes the receiver's live custody copy",
        );
        let stale = goal_retention::resume_saved_receiver_goal(
            &app,
            &receiver,
            &store_root,
            Some((key.clone(), record_before_stop.revision)),
        )
        .await
        .unwrap_err();
        assert!(stale.contains("durable goal changed"), "{stale}");
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap().unwrap(),
            record,
            "a refused resume changes nothing",
        );
        store.close().await.unwrap();

        let (restarted, _config) = test_app_with_workspace(&root).await;
        crate::global_context::tests::install_stamped_caps(
            &restarted.gcx,
            Arc::new(caps.clone()),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let recovered = get_or_create_session_with_trajectory(
            restarted.clone(),
            &restarted.chat.sessions,
            "prepared-receiver",
        )
        .await
        .unwrap();
        let recovered = recovered.lock().await;
        assert!(recovered.project_goal_custody.is_some());
        assert!(recovered.project_goal_run.is_none());
        assert!(recovered.goal.is_none());
        assert!(recovered.turn_finished());
        assert_eq!(recovered.messages.len(), 1);
        drop(recovered);
        let (restarted_store, restarted_access) =
            goal_retention::open_store(&store_root).await.unwrap();
        assert_eq!(
            restarted_store
                .get_run_intent(&restarted_access, &second_run)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Dispatched,
        );
        assert_eq!(
            restarted_store
                .get_goal_work(&restarted_access, &key)
                .await
                .unwrap()
                .unwrap()
                .last_attempt,
            2,
        );
        let error = match goal_retention::prepare_saved_receiver_run(
            &restarted,
            "prepared-receiver",
            &store_root,
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("stopped work prepared another attempt"),
        };
        assert!(error.contains("explicitly paused"), "{error}");
        let reopened = restarted
            .chat
            .sessions
            .read()
            .await
            .get("prepared-receiver")
            .cloned()
            .unwrap();
        let current = restarted_store
            .get_goal_work(&restarted_access, &key)
            .await
            .unwrap()
            .unwrap();
        let resumed = goal_retention::resume_saved_receiver_goal(
            &restarted,
            &reopened,
            &store_root,
            Some((key.clone(), current.revision)),
        )
        .await
        .unwrap();
        assert_eq!(resumed["attempt"], 3, "{resumed}");
        assert_eq!(
            resumed["unreconciled_attempts"],
            serde_json::json!([2]),
            "{resumed}"
        );
        assert_eq!(
            restarted_store
                .get_run_intent(&restarted_access, &second_run)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Terminal,
        );
        let durable = restarted_store
            .get_goal_work(&restarted_access, &key)
            .await
            .unwrap()
            .unwrap();
        let ledger: Vec<refact_chat_api::GoalLedgerEntry> =
            serde_json::from_value(durable.state["ledger"].clone()).unwrap();
        assert_eq!(
            goal_retention::unreconciled_attempts(&ledger),
            vec![2],
            "the interrupted attempt is recorded in the durable goal, not only in this chat",
        );

        let shutdown_workspace = tempfile::tempdir().unwrap();
        let shutdown_project =
            crate::files_correction::canonicalize_normalized_path(shutdown_workspace.path().into());
        let (shutdown_app, _shutdown_config) = test_app_with_workspace(&shutdown_project).await;
        crate::global_context::tests::install_stamped_caps(
            &shutdown_app.gcx,
            Arc::new(caps),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let (shutdown_root, shutdown_key) = retain_predecessor_goal(&shutdown_app).await;
        let (shutdown_store, shutdown_access) =
            goal_retention::open_store(&shutdown_root).await.unwrap();
        let shutdown_record = shutdown_store
            .get_goal_work(&shutdown_access, &shutdown_key)
            .await
            .unwrap()
            .unwrap();
        let mut shutdown_saved = ChatSession::new("activation-shutdown-receiver".into());
        shutdown_saved.thread.model = model.into();
        shutdown_saved.add_message(ChatMessage::new("user".into(), "shutdown receiver".into()));
        store_and_forget(&shutdown_app, shutdown_saved).await;
        let shutdown_receiver = get_or_create_session_with_trajectory(
            shutdown_app.clone(),
            &shutdown_app.chat.sessions,
            "activation-shutdown-receiver",
        )
        .await
        .unwrap();
        trajectories::wait_live_writer_for_test(&shutdown_app, &shutdown_receiver).await;
        goal_retention::adopt_for_saved_receiver(
            &shutdown_app,
            &shutdown_receiver,
            &shutdown_root,
            None,
            &shutdown_key,
            shutdown_record.revision,
        )
        .await
        .unwrap();
        let (shutdown_attempt, _) = goal_retention::prepare_saved_receiver_run(
            &shutdown_app,
            "activation-shutdown-receiver",
            &shutdown_root,
        )
        .await
        .unwrap();
        let shutdown_run = shutdown_key.run(shutdown_attempt);
        let shutdown_origin = shutdown_receiver.lock().await.execution_abort.clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let activation =
            tokio::spawn(
                crate::coordination::launch_intents::AFTER_GOAL_INTENT_ADVANCE_COMMIT.scope(
                    (IntentState::Dispatched, entered.clone(), release.clone()),
                    {
                        let app = shutdown_app.clone();
                        let receiver = shutdown_receiver.clone();
                        async move {
                            goal_retention::activate_prepared_receiver_run(&app, &receiver).await
                        }
                    },
                ),
            );
        entered.notified().await;
        shutdown_app
            .runtime
            .shutdown_flag
            .store(true, Ordering::Release);
        release.notify_one();
        let error = match activation.await.unwrap() {
            Err(error) => error,
            Ok(_) => panic!("activation accepted after shutdown"),
        };
        assert!(error.contains("shutdown"), "{error}");
        {
            let live = shutdown_receiver.lock().await;
            assert!(live.project_goal_run.is_none());
            assert!(shutdown_origin.load(Ordering::Acquire));
            assert!(Arc::ptr_eq(&shutdown_origin, &live.execution_abort));
        }
        assert_eq!(
            shutdown_store
                .get_run_intent(&shutdown_access, &shutdown_run)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Acknowledged,
        );
        assert!(
            reserve_for_delete(&shutdown_app.chat.sessions, "activation-shutdown-receiver")
                .is_some()
        );
        shutdown_store.close().await.unwrap();
    }

    #[tokio::test]
    async fn adopted_goal_resumes_records_progress_and_settles_each_attempt() {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use super::super::{goal_retention, trajectories};
        use refact_chat_api::GoalStatus;
        use refact_work_core::IntentState;

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let model = "trusted/model";
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let (store_root, key) = retain_predecessor_goal(&app).await;
        let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
        let original = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        let mut saved = ChatSession::new("resumed-receiver".into());
        saved.thread.model = model.into();
        saved.add_message(ChatMessage::new(
            "user".into(),
            "receiver transcript".into(),
        ));
        store_and_forget(&app, saved).await;
        let receiver = get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "resumed-receiver",
        )
        .await
        .unwrap();
        trajectories::wait_live_writer_for_test(&app, &receiver).await;
        goal_retention::adopt_for_saved_receiver(
            &app,
            &receiver,
            &store_root,
            None,
            &key,
            original.revision,
        )
        .await
        .unwrap();
        let status = |state: &serde_json::Value| {
            serde_json::from_value::<GoalStatus>(state["goal"]["status"].clone()).unwrap()
        };

        let receipt =
            goal_retention::resume_saved_receiver_goal(&app, &receiver, &store_root, None)
                .await
                .unwrap();
        assert_eq!(receipt["attempt"], 1);
        assert!(receipt["interrupted_attempt"].is_null());
        let first = {
            let session = receiver.lock().await;
            let goal = session.goal.as_ref().unwrap();
            assert!(
                goal.content.contains("Finish the migration"),
                "{}",
                goal.content
            );
            assert_eq!(goal.status, GoalStatus::Active);
            assert!(!session.messages.iter().any(|message| {
                message
                    .content
                    .content_text_only()
                    .contains("private predecessor prompt")
            }));
            session.project_goal_run.as_ref().unwrap().authority()
        };
        let record = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert_eq!(record.last_attempt, 1);
        assert_eq!(status(&record.state), GoalStatus::Active);
        assert_eq!(
            store
                .get_run_intent(&access, &key.run(1))
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Acknowledged,
        );
        assert!(
            goal_retention::resume_saved_receiver_goal(&app, &receiver, &store_root, None)
                .await
                .unwrap_err()
                .contains("already running")
        );

        receiver
            .lock()
            .await
            .goal_set_status_reason(GoalStatus::Paused, "goal_control");
        crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), &receiver)
            .await
            .unwrap();
        let record = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert_eq!(status(&record.state), GoalStatus::Paused);
        assert_eq!(
            store
                .get_run_intent(&access, &key.run(1))
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Terminal,
        );
        assert!(receiver.lock().await.project_goal_run.is_none());
        assert_eq!(
            crate::tasks::goal::hydrate_session_task_goal_for_mutation(app.gcx.clone(), &receiver)
                .await
                .unwrap_err(),
            goal_retention::ADOPTED_GOAL_NOT_RUNNING,
        );

        let resume: refact_chat_api::CommandRequest = serde_json::from_value(serde_json::json!({
            "client_request_id": "resume-adopted", "type": "goal_control", "action": "resume",
        }))
        .unwrap();
        assert!(
            crate::chat::queue::run_command_for_test(app.clone(), receiver.clone(), resume).await
        );
        assert_eq!(
            store
                .get_goal_work(&access, &key)
                .await
                .unwrap()
                .unwrap()
                .last_attempt,
            2
        );
        assert!(receiver.lock().await.project_goal_run.is_some());
        assert_eq!(
            receiver
                .lock()
                .await
                .messages
                .iter()
                .filter(|message| message.role == "goal")
                .count(),
            1,
        );
        let current = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert!(first
            .update_state(current.revision.state, current.state.clone())
            .await
            .is_err());

        let abandoned = {
            let mut session = receiver.lock().await;
            session.project_goal_execution = None;
            session.project_goal_run.take()
        };
        drop(abandoned);
        let receipt =
            goal_retention::resume_saved_receiver_goal(&app, &receiver, &store_root, None)
                .await
                .unwrap();
        assert_eq!(receipt["attempt"], 3);
        assert_eq!(receipt["interrupted_attempt"], 2);
        assert_eq!(
            store
                .get_run_intent(&access, &key.run(2))
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Terminal,
        );
        let resumed = receiver
            .lock()
            .await
            .messages
            .iter()
            .rev()
            .find(|message| {
                message.role == "event"
                    && message.content.content_text_only().contains("interrupted")
            })
            .is_some();
        assert!(resumed);
        store.close().await.unwrap();
    }

    /// Release gate 1, headless: the parent that owns a goal delegates work and is deleted through
    /// the public route while the work keeps its records; a new controller adopts it through the
    /// public command route; the engine restarts mid-work; the controller recovers the goal and the
    /// outstanding request, a late write from the wrong attempt is rejected at the attempt
    /// authority every goal write goes through, and the controller hands off through update_goal
    /// with precisely what remains open.
    #[tokio::test]
    async fn release_gate_parent_loss_and_restart_recover_the_goal_and_fence_the_wrong_attempt() {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use super::super::{goal_retention, trajectories};
        use refact_chat_api::GoalStatus;

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let model = "trusted/model";
        let install_caps = |app: crate::app_state::AppState| async move {
            let mut caps = CodeAssistantCaps::default();
            caps.chat_models.insert(
                model.into(),
                Arc::new(ChatModelRecord {
                    base: BaseModelRecord {
                        id: model.into(),
                        enabled: true,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            );
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                Arc::new(caps),
                chrono::Utc::now().timestamp() as u64,
            )
            .await;
        };

        // The first engine: the parent owns the goal and has asked a worker for a review.
        let (app, _config) = test_app_with_workspace(&root).await;
        install_caps(app.clone()).await;
        use tower::ServiceExt;
        let route = |app: crate::app_state::AppState, request: axum::http::Request<hyper::Body>| async move {
            let response = crate::http::routers::v1::make_v1_router(app.clone())
                .with_state(app)
                .oneshot(request)
                .await
                .unwrap();
            let status = response.status();
            let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default(),
            )
        };
        let mut parent = ChatSession::new("predecessor".into());
        parent.add_message(ChatMessage::new(
            "user".into(),
            "private predecessor prompt".into(),
        ));
        parent.install_goal("agent", "Finish the migration", true, GoalBudget::default());
        store_and_forget(&app, parent).await;
        // The parent is deleted through the public route; its work stays.
        let (status, removed) = route(
            app.clone(),
            axum::http::Request::delete("/trajectories/predecessor?mode=keep_work")
                .body(hyper::Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{removed}");
        let key: refact_work_core::WorkKey =
            serde_json::from_value(removed["retained_goal"].clone()).unwrap();
        assert!(
            trajectories::find_trajectory_path(app.gcx.clone(), "predecessor")
                .await
                .is_none(),
            "the parent is gone"
        );
        let store_root = root.clone();
        let work = format!("goal:{}", key.id);
        let request = crate::chat::mail::create(
            &store_root,
            crate::chat::mail::MailKind::Request,
            "predecessor",
            "gate-worker",
            "review the migration plan",
            Some((work.as_str(), crate::chat::mail::WorkSide::Sender)),
        )
        .await
        .unwrap();
        let private = crate::chat::mail::create(
            &store_root,
            crate::chat::mail::MailKind::Request,
            "gate-worker",
            "predecessor",
            "a private aside to the departed parent",
            None,
        )
        .await
        .unwrap();
        let mut saved = ChatSession::new("gate-controller".into());
        saved.thread.model = model.into();
        saved.add_message(ChatMessage::new(
            "user".into(),
            "take over the migration".into(),
        ));
        store_and_forget(&app, saved).await;
        let controller = get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            "gate-controller",
        )
        .await
        .unwrap();
        trajectories::wait_live_writer_for_test(&app, &controller).await;
        let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
        let retained = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        // A new controller adopts the work through the public command route.
        let (status, adopted) = route(
            app.clone(),
            axum::http::Request::post("/chats/gate-controller/commands")
                .header("content-type", "application/json")
                .body(hyper::Body::from(
                    serde_json::json!({
                        "type": "adopt_goal_work", "client_request_id": "gate-adopt",
                        "work_id": key.to_string(), "custody_revision": retained.revision.custody,
                        "state_revision": retained.revision.state,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{adopted}");
        let first =
            goal_retention::resume_saved_receiver_goal(&app, &controller, &store_root, None)
                .await
                .unwrap();
        assert_eq!(first["attempt"], 1);
        let stale = controller
            .lock()
            .await
            .project_goal_run
            .as_ref()
            .unwrap()
            .authority();
        trajectories::wait_live_writer_for_test(&app, &controller).await;

        // The engine restarts mid-work: its live attempt dies with it, unsettled.
        let crashed = {
            let mut session = controller.lock().await;
            session.project_goal_execution = None;
            session.project_goal_run.take()
        };
        drop(crashed);
        drop(controller);
        drop(app);

        let (restarted, _config2) = test_app_with_workspace(&root).await;
        install_caps(restarted.clone()).await;
        let controller = get_or_create_session_with_trajectory(
            restarted.clone(),
            &restarted.chat.sessions,
            "gate-controller",
        )
        .await
        .unwrap();
        {
            let session = controller.lock().await;
            assert!(
                session.project_goal_run.is_none(),
                "a restart never resumes on its own"
            );
            assert_eq!(
                session.goal.as_ref().map(|goal| goal.status),
                Some(GoalStatus::Paused),
                "the reopened working copy waits for an explicit resume"
            );
        }
        // The new controller finds the outstanding request the way chats.requests does: by the
        // work it directs now, re-checked against the store, never by the departed parent's ID.
        assert_eq!(
            goal_retention::directed_work(&restarted, &store_root, "gate-controller")
                .await
                .unwrap(),
            Some(work.clone()),
        );
        let outstanding = crate::chat::mail::for_work(&store_root, &work)
            .await
            .unwrap();
        assert!(
            outstanding
                .iter()
                .any(|record| record.id == request.id && record.status.is_open()),
            "the outstanding request survives the parent and the restart"
        );
        assert!(
            !outstanding.iter().any(|record| record.id == private.id),
            "private mail to the departed parent is not forwarded"
        );
        assert_eq!(
            goal_retention::work_controller(&store_root, &work)
                .await
                .unwrap()
                .as_deref(),
            Some("gate-controller"),
            "the worker's answer routes to the new controller"
        );

        let second =
            goal_retention::resume_saved_receiver_goal(&restarted, &controller, &store_root, None)
                .await
                .unwrap();
        assert_eq!(second["attempt"], 2);
        assert_eq!(
            second["interrupted_attempt"], 1,
            "the interrupted attempt is reported, not replayed"
        );
        let current = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert!(
            stale
                .update_state(current.revision.state, current.state.clone())
                .await
                .is_err(),
            "a late result from the wrong attempt cannot write the goal"
        );

        // The controller hands off through update_goal with what remains open; nothing pretends
        // to be verified.
        {
            use crate::tools::tools_description::Tool;
            let ccx = Arc::new(AMutex::new(
                crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                    restarted.clone(),
                    16384,
                    20,
                    false,
                    vec![],
                    "gate-controller".into(),
                    None,
                    model.into(),
                    None,
                    None,
                )
                .await,
            ));
            let args = std::collections::HashMap::from([(
                "fact".to_string(),
                serde_json::json!({"kind": "handed_off", "open_gaps": [format!("awaiting reply to {}", request.id)]}),
            )]);
            crate::tools::tool_update_goal::ToolUpdateGoal {
                config_path: String::new(),
            }
            .tool_execute(ccx, &"handoff-call".to_string(), &args)
            .await
            .unwrap();
        }
        let facts = super::super::goal_role::work_facts(controller.lock().await.goal.as_ref());
        assert!(facts["handed_off"]["open_gaps"][0]
            .as_str()
            .unwrap()
            .contains(&request.id));
        assert!(facts.get("verified_on_target").is_none());
        let finished = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert_eq!(finished.state["goal"]["status"], "paused");
        assert_eq!(
            finished.controller_chat_id.as_deref(),
            Some("gate-controller")
        );
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn public_adoption_competes_and_recovers_without_starting_a_turn() {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use super::super::{goal_retention, trajectories};

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        const TOKEN: &str = "fixture-worker-token";
        let (app, _config) = test_app_with_workspace_auth(&root, Some(TOKEN)).await;
        let model = "trusted/model";
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let (store_root, key) = retain_predecessor_goal(&app).await;
        let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
        let original = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        let create = |id: &'static str| async {
            let mut saved = ChatSession::new(id.into());
            saved.thread.model = model.into();
            saved.add_message(ChatMessage::new("user".into(), id.into()));
            store_and_forget(&app, saved).await;
            let receiver =
                get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
                    .await
                    .unwrap();
            trajectories::wait_live_writer_for_test(&app, &receiver).await;
            receiver
        };
        let left = create("receiver-left").await;
        let right = create("receiver-right").await;
        let foreign = tempfile::tempdir().unwrap();
        let error = goal_retention::adopt_for_saved_receiver(
            &app,
            &left,
            foreign.path(),
            None,
            &key,
            original.revision,
        )
        .await
        .unwrap_err();
        assert!(error.contains("outside the authorized project"), "{error}");
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap(),
            Some(original.clone())
        );

        let body = serde_json::json!({
            "type": "adopt_goal_work", "client_request_id": "adopt-once",
            "work_id": key.to_string(), "custody_revision": original.revision.custody,
            "state_revision": original.revision.state,
        });
        use tower::ServiceExt;
        let request = |app: AppState,
                       id: String,
                       body: serde_json::Value,
                       token: Option<&'static str>| async move {
            let mut request = axum::http::Request::post(format!("/chats/{id}/commands"))
                .header("content-type", "application/json");
            if let Some(token) = token {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            let response = crate::http::routers::v1::make_v1_router(app.clone())
                .with_state(app)
                .oneshot(request.body(hyper::Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            )
        };
        let call = |app, id, body| request(app, id, body, Some(TOKEN));
        use axum::http::StatusCode;
        for token in [None, Some("incorrect-token")] {
            let (status, result) =
                request(app.clone(), "receiver-left".into(), body.clone(), token).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{result}");
            assert_eq!(result["code"], "unauthorized");
            assert_eq!(
                store.get_goal_work(&access, &key).await.unwrap(),
                Some(original.clone())
            );
        }
        assert_eq!(
            call(app.clone(), "not-open".into(), body.clone()).await.0,
            StatusCode::CONFLICT
        );
        assert!(!app.chat.sessions.read().await.contains_key("not-open"));

        let caps = app.gcx.caps_state.read().await.caps.clone().unwrap();
        let mut disabled = (*caps).clone();
        Arc::make_mut(disabled.chat_models.get_mut(model).unwrap())
            .base
            .enabled = false;
        let install_caps = |caps| {
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                caps,
                chrono::Utc::now().timestamp() as u64,
            )
        };
        install_caps(Arc::new(disabled)).await;
        let (status, refused) = call(app.clone(), "receiver-left".into(), body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert!(refused["error"]
            .as_str()
            .unwrap()
            .contains("available model"));
        assert!(left.lock().await.project_goal_custody.is_none());
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap(),
            Some(original.clone())
        );
        install_caps(caps.clone()).await;
        app.gcx.client_state_refresh.caps_changed();
        let (status, refused) = call(app.clone(), "receiver-left".into(), body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert!(refused["error"].as_str().unwrap().contains("model catalog"));
        assert!(left.lock().await.project_goal_custody.is_none());
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap(),
            Some(original.clone())
        );
        install_caps(caps.clone()).await;

        let generation = app.gcx.client_state_refresh.caps_generation();
        app.gcx.providers.write().await.add(Box::new(
            crate::providers::instance::ProviderInstance::from_inner(
                "new-provider",
                Box::new(crate::providers::custom::CustomProvider::default()),
            ),
        ));
        assert_eq!(app.gcx.client_state_refresh.caps_generation(), generation);
        let (status, refused) = call(app.clone(), "receiver-left".into(), body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert!(refused["error"].as_str().unwrap().contains("model catalog"));
        assert!(left.lock().await.project_goal_custody.is_none());
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap(),
            Some(original.clone())
        );
        install_caps(caps).await;

        let mut stale = body.clone();
        stale["state_revision"] = serde_json::json!(original.revision.state + 1);
        assert_eq!(
            call(app.clone(), "receiver-left".into(), stale).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap(),
            Some(original.clone())
        );

        let (a, b) = tokio::join!(
            call(app.clone(), "receiver-left".into(), body.clone()),
            call(app.clone(), "receiver-right".into(), body.clone()),
        );
        let (winner, loser, receipt) = match (a, b) {
            ((StatusCode::OK, value), (StatusCode::CONFLICT, _)) => (left, right, value),
            ((StatusCode::CONFLICT, _), (StatusCode::OK, value)) => (right, left, value),
            other => panic!("expected one committed custody transfer, got {other:?}"),
        };
        assert_eq!(receipt["status"], "adopted");
        let committed = serde_json::from_value(receipt["custody"].clone()).unwrap();
        let id = {
            let winner = winner.lock().await;
            assert_eq!(winner.project_goal_custody.as_ref(), Some(&committed));
            assert_eq!(winner.messages.len(), 1);
            assert_eq!(
                winner.messages[0].content.content_text_only(),
                winner.chat_id
            );
            assert!(winner.goal.is_none());
            assert!(winner.turn_finished());
            assert!(!winner.queue_processor_running.load(Ordering::Acquire));
            winner.chat_id.clone()
        };
        assert!(loser.lock().await.project_goal_custody.is_none());
        assert_eq!(
            call(app.clone(), id.clone(), body.clone()).await,
            (StatusCode::OK, receipt)
        );
        let record = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert_eq!(record.controller_chat_id.as_deref(), Some(id.as_str()));
        assert_eq!(record.revision.custody, original.revision.custody + 1);
        assert_eq!(record.state["goal"]["status"], "paused");
        store.close().await.unwrap();

        let (restarted, _config) = test_app_with_workspace_auth(&root, Some(TOKEN)).await;
        let caps = app.gcx.caps_state.read().await.caps.clone().unwrap();
        crate::global_context::tests::install_stamped_caps(
            &restarted.gcx,
            caps,
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let recovered =
            get_or_create_session_with_trajectory(restarted.clone(), &restarted.chat.sessions, &id)
                .await
                .unwrap();
        let read = serde_json::json!({"type": "read_goal_work", "client_request_id": "read-back"});
        for token in [None, Some("incorrect-token")] {
            let (status, refused) =
                request(restarted.clone(), id.clone(), read.clone(), token).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{refused}");
            assert_eq!(refused["code"], "unauthorized");
            assert!(refused.get("goal").is_none());
            assert!(refused.get("custody").is_none());
        }
        let (status, projection) = call(restarted.clone(), id.clone(), read.clone()).await;
        assert_eq!(status, StatusCode::OK, "{projection}");
        assert_eq!(
            projection,
            serde_json::json!({
                "status": "read_only", "client_request_id": "read-back", "custody": committed,
                "goal": record.state["goal"],
            })
        );
        assert!(!projection
            .to_string()
            .contains("private predecessor prompt"));

        restarted.gcx.client_state_refresh.caps_changed();
        let (status, refused) = call(restarted.clone(), id.clone(), read.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "goal_readback_refused");
        assert!(refused["error"].as_str().unwrap().contains("model catalog"));
        assert!(refused.get("goal").is_none());
        assert!(refused.get("custody").is_none());
        let caps = restarted.gcx.caps_state.read().await.caps.clone().unwrap();
        crate::global_context::tests::install_stamped_caps(
            &restarted.gcx,
            caps,
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        assert_eq!(
            call(restarted.clone(), id.clone(), read.clone()).await,
            (StatusCode::OK, projection),
        );
        {
            let recovered = recovered.lock().await;
            assert_eq!(recovered.project_goal_custody.as_ref(), Some(&committed));
            assert_eq!(recovered.messages.len(), 1);
            assert_eq!(recovered.messages[0].content.content_text_only(), id);
            assert!(recovered.goal.is_none());
            assert!(recovered.goal_ledger.is_empty());
            assert!(recovered.turn_finished());
            assert!(recovered.command_queue.is_empty());
        }
        let stop = serde_json::json!({
            "type": "goal_control", "action": "stop", "client_request_id": "stop-adopted",
            "work": {"work_id": key.to_string(), "custody_revision": record.revision.custody,
                "state_revision": record.revision.state},
        });
        let (status, payload) = request(restarted.clone(), id.clone(), stop.clone(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{payload}");
        let mut resume = stop.clone();
        resume["action"] = serde_json::json!("resume");
        resume["work"]["state_revision"] = serde_json::json!(record.revision.state + 1);
        let (status, payload) = call(restarted.clone(), id.clone(), resume).await;
        assert_eq!(status, StatusCode::CONFLICT, "{payload}");
        assert_eq!(payload["code"], "goal_resume_refused");
        let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap().unwrap(),
            record
        );

        use refact_work_core::{IntentState, LeaseAcquisition};
        let attempt = key.run(1);
        let LeaseAcquisition::Acquired(lease) = store
            .try_acquire_lease(
                &access,
                &attempt.lease_key(),
                "fixture-engine",
                "fixture-owner",
                0,
                i64::MAX,
            )
            .await
            .unwrap()
        else {
            panic!("the fixture must own its goal run lease")
        };
        let authority = lease.authority();
        let intent = store
            .insert_run_intent_fenced(&access, &authority, 0, &attempt, 0)
            .await
            .unwrap();
        let permit = store
            .claim_goal_run(&access, &attempt, record.revision, &id, &authority)
            .await
            .unwrap();
        let dispatched = store
            .compare_and_set_run_intent_fenced(
                &access,
                &authority,
                0,
                &attempt,
                intent.generation,
                IntentState::Dispatched,
                0,
            )
            .await
            .unwrap();
        let acknowledged = store
            .compare_and_set_run_intent_fenced(
                &access,
                &authority,
                0,
                &attempt,
                dispatched.generation,
                IntentState::Acknowledged,
                0,
            )
            .await
            .unwrap();

        let (run_id, abort, execution, history) = {
            let mut session = recovered.lock().await;
            let (run_id, abort) = session.start_stream().unwrap();
            (
                run_id,
                abort,
                session.execution_cancellation.clone(),
                serde_json::to_value(&session.messages).unwrap(),
            )
        };
        let (status, payload) = call(restarted.clone(), id.clone(), stop.clone()).await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        assert_eq!(payload["status"], "stopped");
        {
            let mut session = recovered.lock().await;
            assert_eq!(session.runtime.state, SessionState::Generating);
            assert_eq!(session.draft_message.as_ref().unwrap().message_id, run_id);
            assert!(Arc::ptr_eq(&session.abort_flag, &abort));
            assert!(!abort.load(Ordering::Acquire));
            assert!(!session.user_interrupt_flag.load(Ordering::Acquire));
            assert!(!execution.is_cancelled());
            assert!(!session.execution_cancellation.is_cancelled());
            assert!(session.command_queue.is_empty());
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), history);
            session.finish_stream(Some("stop".into()));
        }
        let stopped = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert_eq!(stopped.revision.custody, record.revision.custody);
        assert_eq!(stopped.revision.state, record.revision.state + 1);
        let mut expected = record.state.clone();
        expected["goal"]["status"] = serde_json::json!("stopped");
        expected["goal"]["stop_reason"] = serde_json::json!("goal_control");
        let saved_ledger = stopped.state["ledger"].as_array().unwrap();
        let prior_ledger = expected["ledger"].as_array_mut().unwrap();
        assert_eq!(saved_ledger.len(), prior_ledger.len() + 1);
        let entry: refact_chat_api::GoalLedgerEntry =
            serde_json::from_value(saved_ledger.last().unwrap().clone()).unwrap();
        assert!(
            matches!(entry.op, refact_chat_api::GoalLedgerOp::StatusChanged {
            from: GoalStatus::Paused, to: GoalStatus::Stopped, ref reason,
        } if reason == "goal_control")
        );
        prior_ledger.push(saved_ledger.last().unwrap().clone());
        assert_eq!(stopped.state, expected);
        assert_eq!(
            store.get_run_intent(&access, &attempt).await.unwrap(),
            Some(acknowledged.clone())
        );
        let late = store
            .update_goal_work_for_run(
                &access,
                &permit,
                stopped.revision.state,
                record.state.clone(),
                (),
            )
            .await;
        assert!(
            matches!(
                late,
                Err(refact_work_core::store::goals::GoalWorkError::RunRevoked)
            ),
            "Stop must revoke the old attempt even with the latest revision: {late:?}"
        );
        let settled = store
            .compare_and_set_run_intent_fenced(
                &access,
                &authority,
                0,
                &attempt,
                acknowledged.generation,
                IntentState::Terminal,
                0,
            )
            .await
            .unwrap();
        assert_eq!(settled.state, IntentState::Terminal);
        let (status, payload) = call(app.clone(), id.clone(), stop).await;
        assert_eq!(status, StatusCode::CONFLICT, "{payload}");
        assert!(payload.get("custody").is_none());
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap().unwrap(),
            stopped
        );
        store.close().await.unwrap();
        let (later, _config) = test_app_with_workspace_auth(&root, Some(TOKEN)).await;
        let caps = restarted.gcx.caps_state.read().await.caps.clone().unwrap();
        crate::global_context::tests::install_stamped_caps(
            &later.gcx,
            caps,
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let later_receiver =
            get_or_create_session_with_trajectory(later.clone(), &later.chat.sessions, &id)
                .await
                .unwrap();
        let (status, payload) = call(later, id.clone(), read.clone()).await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        assert_eq!(payload["goal"], stopped.state["goal"]);
        let later_receiver = later_receiver.lock().await;
        assert!(later_receiver.goal.is_none());
        assert!(later_receiver.command_queue.is_empty());
        assert!(later_receiver.turn_finished());
        drop(later_receiver);

        restarted.gcx.privacy_policy_load.write().unwrap().policy =
            Arc::new(refact_privacy::PrivacyPolicy {
                zones: vec![refact_privacy::Zone {
                    name: "restricted".into(),
                    patterns: vec!["**/predecessor.json".into()],
                    send_to: vec!["different-provider".into()],
                }],
                ..Default::default()
            });
        crate::privacy::publish_test_filename_inputs(&restarted.gcx);
        let (status, withheld) = call(restarted.clone(), id, read).await;
        assert_eq!(status, StatusCode::CONFLICT, "{withheld}");
        assert!(withheld.get("goal").is_none());
        assert!(withheld.get("custody").is_none());
        assert!(!withheld.to_string().contains("Finish the migration"));
    }

    #[tokio::test]
    async fn retained_predecessor_already_open_in_another_engine_cannot_nudge() {
        use crate::chat::goal_monitor::{
            dispatch_goal_nudge, handle_goal_turn_end, GoalNudgeOutcome, GoalNudgeSkip,
            GoalNudgeTrigger,
        };
        use super::super::{goal_retention, trajectories};

        for replace_goal in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let root =
                crate::files_correction::canonicalize_normalized_path(workspace.path().to_owned());
            let (first, _config) = test_app_with_workspace(&root).await;
            let (second, _config) = test_app_with_workspace(&root).await;
            let id = "live-retained-predecessor";
            let mut saved = ChatSession::new(id.into());
            saved.install_goal("agent", "Recover this work", true, GoalBudget::default());
            store_and_forget(&first, saved).await;
            let predecessor =
                get_or_create_session_with_trajectory(first.clone(), &first.chat.sessions, id)
                    .await
                    .unwrap();
            trajectories::wait_live_writer_for_test(&first, &predecessor).await;
            let (before, path) = {
                let session = predecessor.lock().await;
                // Leave the selected nudge observable without launching a model in this fixture.
                session
                    .queue_processor_running
                    .store(true, Ordering::Release);
                (
                    session.trajectory_version,
                    session.persistence_binding.as_ref().unwrap().0.clone(),
                )
            };
            {
                let held = super::super::goal_retention::lock_custody_lifecycle(&path)
                    .await
                    .unwrap();
                let busy = dispatch_goal_nudge(
                    first.clone(),
                    predecessor.clone(),
                    GoalNudgeTrigger::InlineTurnEnd,
                )
                .await;
                assert_eq!(busy, GoalNudgeOutcome::Skipped(GoalNudgeSkip::CustodyBusy));
                assert!(
                    !handle_goal_turn_end(first.clone(), predecessor.clone()).await,
                    "temporary custody contention must not suppress ordinary completion"
                );
                drop(held);
                let session = predecessor.lock().await;
                assert_eq!(session.trajectory_version, before);
                assert!(session.delivery_wake_sources.is_empty());
            }
            if replace_goal {
                let (editor, _config) = test_app_with_workspace(&root).await;
                let replacement = get_or_create_session_with_trajectory(
                    editor.clone(),
                    &editor.chat.sessions,
                    id,
                )
                .await
                .unwrap();
                trajectories::wait_live_writer_for_test(&editor, &replacement).await;
                replacement.lock().await.install_goal(
                    "agent",
                    "A different saved goal",
                    true,
                    GoalBudget::default(),
                );
                trajectories::wait_live_writer_for_test(&editor, &replacement).await;
            }
            let saved = trajectories::load_trajectory_for_chat(second.gcx.clone(), id)
                .await
                .unwrap();
            let (root, key, state) = goal_retention::prepare(&second, saved)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                state.goal.content,
                if replace_goal {
                    "A different saved goal"
                } else {
                    "Recover this work"
                }
            );
            let guard = Arc::new(goal_retention::lock_custody_lifecycle(&path).await.unwrap());
            goal_retention::retain(&root, &key, id, state, guard)
                .await
                .unwrap();
            assert!(
                path.exists(),
                "simulate a removal interrupted before unlink"
            );
            let retained = dispatch_goal_nudge(
                first.clone(),
                predecessor.clone(),
                GoalNudgeTrigger::InlineTurnEnd,
            )
            .await;
            assert_eq!(
                retained,
                GoalNudgeOutcome::Skipped(GoalNudgeSkip::ReadOnlyHistory),
                "replace_goal={replace_goal}"
            );

            let removal = serde_json::from_value::<trajectories::TrajectoryRemovalQuery>(
                serde_json::json!({"mode": "keep_work"}),
            )
            .unwrap();
            let removed = trajectories::handle_v1_trajectories_remove(
                axum::extract::State(second),
                axum::extract::Path(id.into()),
                axum::extract::Query(removal),
            )
            .await
            .unwrap();
            assert_eq!(removed.status(), axum::http::StatusCode::OK);
            assert!(!path.exists());

            let outcome =
                dispatch_goal_nudge(first, predecessor.clone(), GoalNudgeTrigger::InlineTurnEnd)
                    .await;
            assert_eq!(
                outcome,
                GoalNudgeOutcome::Skipped(GoalNudgeSkip::ReadOnlyHistory),
                "replace_goal={replace_goal}"
            );
            let session = predecessor.lock().await;
            assert!(!session.closed);
            assert_eq!(session.trajectory_version, before);
            assert!(session.pending_deliveries.is_empty());
            assert!(session.delivery_wake_sources.is_empty());
            assert!(session.command_queue.is_empty());
            assert_eq!(session.goal.as_ref().unwrap().status, GoalStatus::Active);
        }
    }

    #[tokio::test]
    async fn selected_goal_wake_cannot_enter_a_turn_after_retention() {
        use super::super::{goal_monitor as monitor, goal_retention, queue, trajectories};
        use std::time::Duration;

        let workspace = tempfile::tempdir().unwrap();
        let root =
            crate::files_correction::canonicalize_normalized_path(workspace.path().to_owned());
        let (app, _config) = test_app_with_workspace(&root).await;
        let (other, _other_config) = test_app_with_workspace(&root).await;
        let id = "retained-selected-goal-wake";
        let mut saved = ChatSession::new(id.into());
        saved.install_goal(
            "agent",
            "Retain before dispatch",
            true,
            GoalBudget::default(),
        );
        store_and_forget(&app, saved).await;
        let session = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
            .await
            .unwrap();
        trajectories::wait_live_writer_for_test(&app, &session).await;
        let path = session
            .lock()
            .await
            .persistence_binding
            .as_ref()
            .unwrap()
            .0
            .clone();
        let saved = trajectories::load_trajectory_for_chat(other.gcx.clone(), id)
            .await
            .unwrap();
        let (root, key, state) = goal_retention::prepare(&other, saved)
            .await
            .unwrap()
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let running = session.lock().await.queue_processor_running.clone();
        running.store(true, Ordering::Release);
        assert_eq!(
            monitor::dispatch_goal_nudge(
                app.clone(),
                session.clone(),
                monitor::GoalNudgeTrigger::InlineTurnEnd
            )
            .await,
            monitor::GoalNudgeOutcome::Nudged(monitor::GoalNudgeReason::TurnEnd)
        );
        let processor = tokio::spawn(queue::SCOPED_COMMAND_TAKEN_GATE.scope(
            (entered.clone(), release.clone()),
            queue::process_command_queue(app, session.clone(), running),
        ));
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .unwrap();
        let changed = {
            let live = session.lock().await;
            assert_eq!(live.commands_taken, 1);
            assert!(live.turn_progress().is_none());
            live.queue_notify.clone()
        };
        let custody = Arc::new(goal_retention::lock_custody_lifecycle(&path).await.unwrap());
        goal_retention::retain(&root, &key, id, state, custody)
            .await
            .unwrap();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notified = changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let live = session.lock().await;
                assert!(
                    live.turn_progress().is_none(),
                    "a retained wake entered turn preparation"
                );
                if live.commands_taken == 0 {
                    assert!(live.delivery_wake_sources.is_empty());
                    break;
                }
                drop(live);
                notified.await;
            }
        })
        .await
        .unwrap();
        session.lock().await.close_event_channel();
        changed.notify_one();
        processor.await.unwrap();
    }

    #[tokio::test]
    async fn selected_goal_wake_recovers_from_registry_contention() {
        use super::super::queue::GoalWakeWait;

        let (app, session, _workspace, _config) = selected_goal_wake_fixture().await;
        let mut events = session.lock().await.subscribe();
        let (_entered, release, mut waits, processor) =
            start_selected_goal_wake(&app, &session).await;
        let registry = app.chat.sessions.write().await;
        release.notify_one();
        assert_eq!(
            next_goal_wake_wait(&mut waits).await,
            GoalWakeWait::Registry
        );
        {
            let live = session.lock().await;
            assert_eq!(live.commands_taken, 1);
            assert!(live.turn_progress().is_none());
        }
        drop(registry);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event: refact_chat_api::EventEnvelope =
                    serde_json::from_str(&events.recv().await.unwrap()).unwrap();
                if matches!(event.event, ChatEvent::TurnProgressUpdated { turn_progress }
                    if turn_progress.stage == refact_chat_api::TurnProgressStage::Preparing)
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        finish_selected_goal_wake(&session, processor).await;
    }

    #[tokio::test]
    async fn selected_goal_wake_yields_to_late_external_delivery_while_custody_is_busy() {
        use super::super::{goal_retention, queue::GoalWakeWait};

        let (app, session, _workspace, _config) = selected_goal_wake_fixture().await;
        let path = session
            .lock()
            .await
            .persistence_binding
            .as_ref()
            .unwrap()
            .0
            .clone();
        let (entered, release, mut waits, processor) =
            start_selected_goal_wake(&app, &session).await;
        let held = goal_retention::lock_custody_lifecycle(&path).await.unwrap();
        release.notify_one();
        assert_eq!(next_goal_wake_wait(&mut waits).await, GoalWakeWait::Custody);
        {
            let mut live = session.lock().await;
            let result = live
                .enqueue_delivery(PendingDelivery::new(
                    vec![ChatMessage::new(
                        "event".into(),
                        "Independent delivery".into(),
                    )],
                    PushMode::Append,
                    "independent-test",
                    true,
                ))
                .unwrap();
            assert_eq!(result, super::super::types::DeliveryOutcome::Delivered);
            live.queue_notify.notify_one();
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .unwrap();
        {
            let live = session.lock().await;
            assert_eq!(live.commands_taken, 1);
            assert!(live.delivery_wake_sources.is_empty());
            assert!(
                live.turn_progress().is_none(),
                "the original goal wake must not prepare a turn"
            );
            assert!(live
                .messages
                .iter()
                .any(|message| message.content.content_text_only() == "Independent delivery"));
        }
        assert!(goal_retention::lock_custody_lifecycle(&path).await.is_err());
        session.lock().await.close_event_channel();
        release.notify_one();
        finish_selected_goal_wake(&session, processor).await;
        drop(held);
    }

    #[tokio::test]
    async fn selected_goal_wake_yields_to_guarded_retry_while_custody_is_busy() {
        use super::super::{goal_retention, queue::GoalWakeWait};
        use axum::{
            extract::{Path, State},
            http::StatusCode,
        };
        use std::time::Duration;

        let (app, session, _workspace, _config) = selected_goal_wake_fixture().await;
        let (id, path, retry) = {
            let mut live = session.lock().await;
            let index = live.messages.len();
            live.add_message(ChatMessage::new("user".into(), "Original request".into()));
            let revision = String::from(live.settings_revision());
            (
                live.chat_id.clone(),
                live.persistence_binding.as_ref().unwrap().0.clone(),
                serde_json::json!({
                    "type": "retry_from_index", "client_request_id": "guarded-retry", "index": index,
                    "content": "Edited request", "expected_message_id": live.messages[index].message_id,
                    "expected_settings_revision": revision,
                }),
            )
        };
        super::super::trajectories::wait_live_writer_for_test(&app, &session).await;
        let (entered, release, mut waits, processor) =
            start_selected_goal_wake(&app, &session).await;
        let held = goal_retention::lock_custody_lifecycle(&path).await.unwrap();
        release.notify_one();
        assert_eq!(next_goal_wake_wait(&mut waits).await, GoalWakeWait::Custody);
        let send = |request: &serde_json::Value| {
            super::super::handlers::handle_v1_chat_command(
                State(app.clone()),
                Path(id.clone()),
                serde_json::to_vec(request).unwrap().into(),
            )
        };
        let mut stale = retry.clone();
        stale["expected_message_id"] = serde_json::json!("not-the-original");
        let response = send(&stale).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
            "stale_retry"
        );
        assert_eq!(send(&retry).await.unwrap().status(), StatusCode::ACCEPTED);
        tokio::time::timeout(Duration::from_secs(10), entered.notified())
            .await
            .unwrap();
        let mut later = retry;
        later["client_request_id"] = serde_json::json!("second-guarded-retry");
        let response = send(&later).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
            "busy"
        );
        {
            let live = session.lock().await;
            assert_eq!(live.commands_taken, 1);
            assert!(
                live.command_queue.is_empty(),
                "the guarded retry was selected"
            );
            assert!(
                live.turn_progress().is_none(),
                "the old goal wake never prepared a turn"
            );
            assert_eq!(
                live.messages
                    .iter()
                    .find(|m| m.role == "user")
                    .unwrap()
                    .content
                    .content_text_only(),
                "Original request"
            );
        }
        assert!(goal_retention::lock_custody_lifecycle(&path).await.is_err());
        session.lock().await.close_event_channel();
        release.notify_one();
        finish_selected_goal_wake(&session, processor).await;
        drop(held);
    }

    #[tokio::test]
    async fn selected_goal_wake_waits_for_a_reserved_http_transition() {
        use super::super::queue::GoalWakeWait;
        use refact_chat_api::TurnProgressStage;
        use std::time::Duration;

        async fn preparing(rx: &mut tokio::sync::broadcast::Receiver<Arc<String>>) {
            loop {
                let event: refact_chat_api::EventEnvelope =
                    serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
                if matches!(event.event, ChatEvent::TurnProgressUpdated { turn_progress }
                    if turn_progress.stage == TurnProgressStage::Preparing)
                {
                    return;
                }
            }
        }

        let (app, session, _workspace, _config) = selected_goal_wake_fixture().await;
        let mut events = session.lock().await.subscribe();
        let (_, release, mut waits, processor) = start_selected_goal_wake(&app, &session).await;
        let reservation =
            crate::chat::transition_reservation::reserve_transition_for_test(session.clone()).await;
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = preparing(&mut events) => panic!("goal wake prepared during the HTTP transition"),
                wait = waits.recv() => assert_eq!(wait, Some(GoalWakeWait::Transition)),
            }
        }).await.unwrap();
        assert!(session.lock().await.turn_progress().is_none());
        drop(reservation);
        tokio::time::timeout(Duration::from_secs(10), preparing(&mut events))
            .await
            .unwrap();
        finish_selected_goal_wake(&session, processor).await;
    }

    async fn selected_goal_wake_fixture() -> (
        AppState,
        Arc<AMutex<ChatSession>>,
        tempfile::TempDir,
        tempfile::TempDir,
    ) {
        let workspace = tempfile::tempdir().unwrap();
        let root =
            crate::files_correction::canonicalize_normalized_path(workspace.path().to_owned());
        let (app, config) = test_app_with_workspace(&root).await;
        let id = uuid::Uuid::new_v4().to_string();
        let mut saved = ChatSession::new(id.clone());
        saved.install_goal("agent", "Continue work", true, GoalBudget::default());
        store_and_forget(&app, saved).await;
        let session = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, &id)
            .await
            .unwrap();
        super::super::trajectories::wait_live_writer_for_test(&app, &session).await;
        (app, session, workspace, config)
    }

    async fn start_selected_goal_wake(
        app: &AppState,
        session: &Arc<AMutex<ChatSession>>,
    ) -> (
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
        tokio::sync::mpsc::UnboundedReceiver<super::super::queue::GoalWakeWait>,
        tokio::task::JoinHandle<()>,
    ) {
        use super::super::{goal_monitor as monitor, queue};

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let running = session.lock().await.queue_processor_running.clone();
        running.store(true, Ordering::Release);
        assert_eq!(
            monitor::dispatch_goal_nudge(
                app.clone(),
                session.clone(),
                monitor::GoalNudgeTrigger::InlineTurnEnd
            )
            .await,
            monitor::GoalNudgeOutcome::Nudged(monitor::GoalNudgeReason::TurnEnd)
        );
        let (tx, waits) = tokio::sync::mpsc::unbounded_channel();
        let processor = tokio::spawn(queue::SELECTED_GOAL_WAKE_WAITS.scope(
            tx,
            queue::SCOPED_COMMAND_TAKEN_GATE.scope(
                (entered.clone(), release.clone()),
                queue::process_command_queue(app.clone(), session.clone(), running),
            ),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .unwrap();
        (entered, release, waits, processor)
    }

    async fn next_goal_wake_wait(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::super::queue::GoalWakeWait>,
    ) -> super::super::queue::GoalWakeWait {
        tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn finish_selected_goal_wake(
        session: &Arc<AMutex<ChatSession>>,
        processor: tokio::task::JoinHandle<()>,
    ) {
        {
            let mut live = session.lock().await;
            if !live.closed {
                live.close_event_channel();
            }
            live.queue_notify.notify_one();
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), processor)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn goal_monitor_retries_only_saved_replacement_after_retention() {
        use super::super::{goal_monitor as monitor, goal_retention, trajectories};
        use monitor::{GoalNudgeOutcome, GoalNudgeReason, GoalNudgeSkip};
        use std::time::Duration;

        let workspace = tempfile::tempdir().unwrap();
        let root =
            crate::files_correction::canonicalize_normalized_path(workspace.path().to_owned());
        let (app, _config) = test_app_with_workspace(&root).await;
        let (other, _other_config) = test_app_with_workspace(&root).await;
        let id = "goal-monitor-saved-replacement";
        let mut saved = ChatSession::new(id.into());
        saved.install_goal("agent", "Retained work", true, GoalBudget::default());
        store_and_forget(&app, saved).await;
        let session = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
            .await
            .unwrap();
        trajectories::wait_live_writer_for_test(&app, &session).await;
        let path = session
            .lock()
            .await
            .persistence_binding
            .as_ref()
            .unwrap()
            .0
            .clone();
        let saved = trajectories::load_trajectory_for_chat(other.gcx.clone(), id)
            .await
            .unwrap();
        let (root, key, state) = goal_retention::prepare(&other, saved)
            .await
            .unwrap()
            .unwrap();
        let custody = Arc::new(goal_retention::lock_custody_lifecycle(&path).await.unwrap());
        goal_retention::retain(&root, &key, id, state, custody.clone())
            .await
            .unwrap();
        let writers = app.chat.sessions.3.block_writers().await;
        let backing = trajectories::lock_trajectory_backing(&path).await.unwrap();
        let activity = &app.chat.sessions.1.activity;
        {
            let mut live = session.lock().await;
            live.queue_processor_running.store(true, Ordering::Release);
            live.install_goal("agent", "New work", true, GoalBudget::default());
            live.last_activity = Instant::now() - Duration::from_secs(120);
            activity.publish(&live);
        }
        let before = activity.goal_deadlines()[id];
        let (tx, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(
            monitor::MONITOR_ATTEMPTS.scope(tx, monitor::start_goal_monitor(app.clone())),
        );
        async fn next(
            observed: &mut tokio::sync::mpsc::UnboundedReceiver<GoalNudgeOutcome>,
        ) -> GoalNudgeOutcome {
            tokio::time::timeout(Duration::from_secs(10), observed.recv())
                .await
                .unwrap()
                .unwrap()
        }
        assert_eq!(
            next(&mut observed).await,
            GoalNudgeOutcome::Skipped(GoalNudgeSkip::CustodyBusy)
        );
        drop(custody);
        assert_eq!(
            next(&mut observed).await,
            GoalNudgeOutcome::Skipped(GoalNudgeSkip::CustodyBusy)
        );
        drop(backing);
        assert_eq!(
            next(&mut observed).await,
            GoalNudgeOutcome::Skipped(GoalNudgeSkip::ReadOnlyHistory)
        );
        {
            let live = session.lock().await;
            assert!(live.trajectory_dirty);
            assert!(live.delivery_wake_sources.is_empty());
        }
        // No chat activity or new goal deadline: only the writer can make the replacement eligible.
        assert!(before == activity.goal_deadlines()[id]);
        drop(writers);
        assert_eq!(
            next(&mut observed).await,
            GoalNudgeOutcome::Nudged(GoalNudgeReason::Idle)
        );
        app.gcx.shutdown.cancel();
        worker.await.unwrap();
        let live = session.lock().await;
        assert_eq!(live.goal.as_ref().unwrap().content, "New work");
        assert_eq!(live.delivery_wake_sources.len(), 1);
        assert!(live.messages.iter().any(|message| {
            message
                .extra
                .get("event")
                .and_then(|event| event["payload"]["kind"].as_str())
                == Some("nudge")
                && message.content.content_text_only().contains("New work")
        }));
    }

    #[tokio::test]
    async fn checked_removal_blocks_adoption_from_another_engine_until_unlink() {
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
        use super::super::{goal_retention, trajectories};

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (adopter, _adopter_config) = test_app_with_workspace(&root).await;
        let (remover, _remover_config) = test_app_with_workspace(&root).await;
        let id = "adopt-during-checked-removal";
        let model = "trusted/model";
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &adopter.gcx,
            Arc::new(caps),
            chrono::Utc::now().timestamp() as u64,
        )
        .await;
        let (store_root, key) = retain_predecessor_goal(&adopter).await;
        let (store, access) = goal_retention::open_store(&store_root).await.unwrap();
        let before = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        let mut receiver = ChatSession::new(id.into());
        receiver.thread.model = model.into();
        receiver.add_message(ChatMessage::new(
            "user".into(),
            "receiver transcript".into(),
        ));
        store_and_forget(&adopter, receiver).await;
        let receiver =
            get_or_create_session_with_trajectory(adopter.clone(), &adopter.chat.sessions, id)
                .await
                .unwrap();
        trajectories::wait_live_writer_for_test(&adopter, &receiver).await;
        let path = trajectories::find_trajectory_path(adopter.gcx.clone(), id)
            .await
            .unwrap();
        let pin = trajectories::trajectory_disk_pin_at(Some(path.clone())).await;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        trajectories::test_workspace_deleted_hooks()
            .lock()
            .unwrap()
            .insert(id.into(), (entered.clone(), release.clone()));
        let remove =
            trajectories::delete_trajectory_at(&remover, id, &pin, ChatSession::is_idle_to_close);
        tokio::pin!(remove);
        tokio::select! {
            _ = entered.notified() => {},
            result = &mut remove => panic!("Removal finished before the unlink barrier: {result:?}"),
        }
        let attempt = goal_retention::adopt_for_saved_receiver(
            &adopter,
            &receiver,
            &root,
            None,
            &key,
            before.revision,
        )
        .await;
        release.notify_one();
        assert!(
            !remove.await.unwrap(),
            "there must be no replacement backing"
        );
        let error = attempt.unwrap_err();
        assert!(error.contains("SourceBusy"), "{error}");
        assert!(!path.exists());
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap(),
            Some(before)
        );
        assert!(receiver.lock().await.project_goal_custody.is_none());
    }

    #[tokio::test]
    async fn deleting_a_goal_receiver_preserves_its_backing_and_artifacts() {
        use axum::{
            extract::{Path, Query, State},
            http::StatusCode,
        };
        use super::super::{goal_retention, trajectories};

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let id = "adopted-delete-receiver";
        let mut receiver = ChatSession::new(id.into());
        receiver.add_message(ChatMessage::new(
            "user".into(),
            "receiver transcript".into(),
        ));
        store_and_forget(&app, receiver).await;
        let path = trajectories::find_trajectory_path(app.gcx.clone(), id)
            .await
            .unwrap();
        let original = tokio::fs::read(&path).await.unwrap();
        let artifact = path
            .parent()
            .unwrap()
            .join("python")
            .join(id)
            .join("artifacts/retained.txt");
        tokio::fs::create_dir_all(artifact.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&artifact, "retained output")
            .await
            .unwrap();
        let key = commit_receiver_custody(&app, id).await;
        let before = goal_retention::controller_custody(&root, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.key, key);

        let error =
            trajectories::handle_v1_trajectories_delete(State(app.clone()), Path(id.into()))
                .await
                .unwrap_err();
        assert_eq!(error.status_code, StatusCode::CONFLICT);
        assert!(error.message.contains("controls durable goal work"));
        assert!(!app.chat.sessions.read().await.contains_key(id));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), original);
        assert_eq!(
            tokio::fs::read_to_string(&artifact).await.unwrap(),
            "retained output"
        );

        let live = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
            .await
            .unwrap();
        trajectories::wait_live_writer_for_test(&app, &live).await;
        let original = tokio::fs::read(&path).await.unwrap();
        let error = trajectories::handle_v1_trajectories_remove(
            State(app.clone()),
            Path(id.into()),
            Query(serde_json::from_value(serde_json::json!({"mode": "keep_work"})).unwrap()),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status_code, StatusCode::CONFLICT);
        assert!(error.message.contains("controls durable goal work"));
        assert!(!live.lock().await.closed);
        assert!(app
            .chat
            .sessions
            .read()
            .await
            .get(id)
            .is_some_and(|entry| Arc::ptr_eq(entry, &live)));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), original);
        assert_eq!(
            tokio::fs::read_to_string(&artifact).await.unwrap(),
            "retained output"
        );
        assert_eq!(
            goal_retention::controller_custody(&root, id).await.unwrap(),
            Some(before)
        );
    }

    #[tokio::test]
    async fn cold_open_recovers_receiver_custody_without_importing_history_or_starting() {
        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let id = "replacement";
        let mut receiver = ChatSession::new(id.into());
        receiver.thread.model = "trusted/model".into();
        receiver.add_message(ChatMessage::new(
            "user".into(),
            "receiver's conversation".into(),
        ));
        let messages = serde_json::to_value(&receiver.messages).unwrap();
        store_and_forget(&app, receiver).await;
        let key = commit_receiver_custody(&app, id).await;
        assert!(app.chat.sessions.read().await.is_empty());

        let (restored_app, _restored_config) = test_app_with_workspace(&root).await;
        let session = get_or_create_session_with_trajectory(
            restored_app.clone(),
            &restored_app.chat.sessions,
            id,
        )
        .await
        .unwrap();
        let session = session.lock().await;
        let custody = session
            .project_goal_custody
            .as_ref()
            .expect("committed receiver custody");
        assert_eq!(custody.key, key);
        assert_eq!(custody.origin_chat_id, "predecessor");
        assert_eq!(custody.controller_chat_id.as_deref(), Some(id));
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), messages);
        assert!(session.goal.is_none());
        assert!(session.goal_ledger.is_empty());
        assert!(session.turn_finished());
        assert!(session.command_queue.is_empty());
        assert!(session.delivery_wake_sources.is_empty());
        assert!(!session.queue_processor_running.load(Ordering::SeqCst));
        let error = super::super::queue::ensure_set_goal_allowed(&session).unwrap_err();
        assert!(error.contains("already controls a durable goal"), "{error}");
        assert!(!error.contains(&key.to_string()), "{error}");
    }

    #[tokio::test]
    async fn cold_open_refuses_local_goal_conflict_but_does_not_reserve_unrelated_chat() {
        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let id = "conflicting-replacement";
        let mut receiver = ChatSession::new(id.into());
        receiver.install_goal("agent", "Existing goal", true, GoalBudget::default());
        store_and_forget(&app, receiver).await;
        let other = "unrelated-chat";
        let mut unrelated = ChatSession::new(other.into());
        unrelated.install_goal("agent", "Unrelated goal", true, GoalBudget::default());
        store_and_forget(&app, unrelated).await;
        let key = commit_receiver_custody(&app, id).await;
        let path = super::super::trajectories::find_trajectory_path(app.gcx.clone(), id)
            .await
            .unwrap();
        let bytes = tokio::fs::read(&path).await.unwrap();
        let before = super::super::goal_retention::controller_custody(&root, id)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            restore_session_if_trajectory_exists(app.clone(), &app.chat.sessions, id).await,
            SessionRestore::Refused(SessionOpenError::GoalCustodyConflict)
        );
        assert!(!app.chat.sessions.read().await.contains_key(id));
        let saved = super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), id)
            .await
            .unwrap();
        assert_eq!(saved.goal.unwrap().content, "Existing goal");
        let custody = super::super::goal_retention::controller_custody(&root, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(custody.key, key);
        assert_eq!(custody, before);
        assert_eq!(tokio::fs::read(path).await.unwrap(), bytes);

        let session = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, other)
            .await
            .unwrap();
        let session = session.lock().await;
        assert!(session.project_goal_custody.is_none());
        assert_eq!(session.goal.as_ref().unwrap().content, "Unrelated goal");
    }

    #[tokio::test]
    async fn cold_open_detects_legacy_goal_without_a_snapshot() {
        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let id = "legacy-replacement";
        let mut receiver = ChatSession::new(id.into());
        receiver.add_message(ChatMessage::new(
            "user".into(),
            "receiver conversation".into(),
        ));
        store_and_forget(&app, receiver).await;
        let path = super::super::trajectories::find_trajectory_path(app.gcx.clone(), id)
            .await
            .unwrap();
        let mut saved: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
        let goal = super::super::internal_roles::goal(
            "agent",
            1,
            "legacy local goal",
            None,
            true,
            GoalBudget::default(),
        );
        let mut summary = ChatMessage::new("assistant".into(), "legacy summary".into());
        summary.summarized_range = Some((0, 0));
        saved["messages"].as_array_mut().unwrap().extend([
            serde_json::to_value(summary).unwrap(),
            serde_json::to_value(goal).unwrap(),
        ]);
        tokio::fs::write(path, serde_json::to_vec(&saved).unwrap())
            .await
            .unwrap();
        let loaded = super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), id)
            .await
            .unwrap();
        assert!(
            loaded.goal.is_none(),
            "fixture must hide the goal from the legacy projection"
        );
        assert!(loaded.messages.iter().any(|message| message.role == "goal"));
        commit_receiver_custody(&app, id).await;

        assert_eq!(
            restore_session_if_trajectory_exists(app.clone(), &app.chat.sessions, id).await,
            SessionRestore::Refused(SessionOpenError::GoalCustodyConflict)
        );
        assert!(!app.chat.sessions.read().await.contains_key(id));
    }

    #[tokio::test]
    async fn cold_open_reports_unavailable_goal_store_without_opening_session() {
        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let id = "unavailable-store-receiver";
        store_and_forget(&app, ChatSession::new(id.into())).await;
        let path = super::super::goal_retention::store_path(&root).unwrap();
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&path, b"not a SQLite database")
            .await
            .unwrap();

        let result =
            restore_session_if_trajectory_exists(app.clone(), &app.chat.sessions, id).await;
        assert_eq!(
            result,
            SessionRestore::Refused(SessionOpenError::GoalCustodyUnavailable)
        );
        assert_eq!(
            tokio::fs::read(path).await.unwrap(),
            b"not a SQLite database"
        );
        assert!(!app.chat.sessions.read().await.contains_key(id));
    }

    #[tokio::test]
    async fn cold_open_receiver_refresh_refuses_goal_but_allows_transcript_edit() {
        use super::super::trajectories;

        let workspace = tempfile::tempdir().unwrap();
        let root = crate::files_correction::canonicalize_normalized_path(workspace.path().into());
        let (app, _config) = test_app_with_workspace(&root).await;
        let id = "refresh-replacement";
        let mut receiver = ChatSession::new(id.into());
        receiver.add_message(ChatMessage::new(
            "user".into(),
            "original conversation".into(),
        ));
        store_and_forget(&app, receiver).await;
        let key = commit_receiver_custody(&app, id).await;
        let session = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
            .await
            .unwrap();
        trajectories::wait_live_writer_for_test(&app, &session).await;
        let path = session
            .lock()
            .await
            .persistence_binding
            .as_ref()
            .unwrap()
            .0
            .clone();
        let mut edited: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
        edited["messages"][0]["content"] = serde_json::json!("edited conversation");
        let goal = super::super::internal_roles::goal(
            "agent",
            1,
            "competing goal",
            None,
            true,
            GoalBudget::default(),
        );
        edited["messages"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::to_value(goal).unwrap());
        tokio::fs::write(&path, serde_json::to_vec(&edited).unwrap())
            .await
            .unwrap();

        assert!(
            !trajectories::refresh_session_from_trajectory_if_stale(app.clone(), id, true).await
        );
        {
            let session = session.lock().await;
            assert!(session.goal.is_none());
            assert_eq!(
                session.messages[0].content.content_text_only(),
                "original conversation"
            );
            assert_eq!(session.project_goal_custody.as_ref().unwrap().key, key);
        }
        edited["messages"].as_array_mut().unwrap().pop();
        tokio::fs::write(&path, serde_json::to_vec(&edited).unwrap())
            .await
            .unwrap();

        assert!(trajectories::refresh_session_from_trajectory_if_stale(app, id, true).await);
        let session = session.lock().await;
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "edited conversation"
        );
        assert_eq!(session.project_goal_custody.as_ref().unwrap().key, key);
        assert!(session.goal.is_none());
    }

    fn orphan_notices(session: &ChatSession) -> Vec<ChatMessage> {
        session
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == "tool_job.orphaned")
            })
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn opening_chat_reports_orphaned_receipts_once_and_never_known_jobs() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "orphaned-receipts";
        let known = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat_id.into(),
                    tool_call_id: "known-call".into(),
                    tool_name: "shell".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async {
                    (
                        crate::tool_jobs::JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        app.runtime
            .tool_jobs
            .wait_terminal(chat_id, &known.job_id)
            .await
            .unwrap();
        let receipt = |job_id: &str, call: &str, tool: &str| {
            super::super::tool_job_delivery::receipt_message(&crate::tool_jobs::JobReceipt {
                job_id: job_id.into(),
                binding: crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat_id.into(),
                    tool_call_id: call.into(),
                    tool_name: tool.into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                status: crate::tool_jobs::JobStatus::Accepted,
                result_url: String::new(),
                cancel_url: String::new(),
            })
        };
        let mut session = ChatSession::new(chat_id.into());
        session.add_message(ChatMessage::new("user".into(), "run".into()));
        session.add_message(assistant_calls(&[
            ("lost-call", "shell"),
            ("answered-call", "cat"),
            ("known-call", "shell"),
        ]));
        session.add_message(receipt("tooljob_lost", "lost-call", "shell"));
        session.add_message(receipt("tooljob_answered", "answered-call", "cat"));
        session.add_message(receipt(&known.job_id, "known-call", "shell"));
        let mut landed = ChatMessage::new("event".into(), "answered result".into());
        landed.extra.insert(
            "tool_job_result".into(),
            serde_json::json!({"job_id": "tooljob_answered", "tool_call_id": "answered-call"}),
        );
        session.add_message(landed);
        store_and_forget(&app, session).await;

        let opened =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        let notices = orphan_notices(&*opened.lock().await);
        assert_eq!(
            notices.len(),
            1,
            "exactly one notice for the orphaned calls"
        );
        let text = notices[0].content.content_text_only();
        assert!(text.contains("`shell` (call `lost-call`)"), "{text}");
        assert!(text.contains("engine restarted") && text.contains("not retried"));
        assert!(!text.contains("answered-call") && !text.contains("known-call"));
        assert_eq!(
            notices[0].extra["event"]["payload"]["job_ids"],
            serde_json::json!(["tooljob_lost"])
        );
        assert!(opened.lock().await.delivery_wake_sources.is_empty());
        assert!(!opened
            .lock()
            .await
            .queue_processor_running
            .load(Ordering::SeqCst));
        crate::chat::trajectories::wait_live_writer_for_test(&app, &opened).await;
        let persisted =
            super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat_id)
                .await
                .unwrap();
        assert_eq!(
            persisted
                .messages
                .iter()
                .filter(|message| message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == "tool_job.orphaned"))
                .count(),
            1
        );

        opened.lock().await.closed = true;
        app.chat.sessions.write().await.remove(chat_id);
        drop(opened);
        let reopened =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        assert_eq!(orphan_notices(&*reopened.lock().await).len(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn dropped_open_after_insert_still_finishes_restore_and_reopens_scope() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "dropped-after-insert";
        let mut session = ChatSession::new(chat_id.into());
        session.add_message(ChatMessage::new("user".into(), "run".into()));
        session.add_message(assistant_calls(&[("lost-call", "shell")]));
        session.add_message(super::super::tool_job_delivery::receipt_message(
            &crate::tool_jobs::JobReceipt {
                job_id: "tooljob_lost_after_drop".into(),
                binding: crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat_id.into(),
                    tool_call_id: "lost-call".into(),
                    tool_name: "shell".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                status: crate::tool_jobs::JobStatus::Accepted,
                result_url: String::new(),
                cancel_url: String::new(),
            },
        ));
        store_and_forget(&app, session).await;

        let hook = restore_init_hook::install(chat_id);
        let mut open = Box::pin(get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        ));
        tokio::select! {
            _ = &mut open => panic!("open must still be initialising"),
            _ = hook.inserted.notified() => {}
        }
        drop(open);
        assert_eq!(app.chat.sessions.2.tracked(), 1);
        let inserted = app
            .chat
            .sessions
            .read()
            .await
            .get(chat_id)
            .cloned()
            .expect("session inserted before the caller went away");
        assert!(orphan_notices(&*inserted.lock().await).is_empty());
        let key = app.runtime.tool_jobs.chat_scope_key(chat_id);
        assert!(
            app.runtime
                .tool_jobs
                .scopes
                .acquire(
                    &[key.clone()],
                    Arc::new(std::sync::atomic::AtomicBool::new(false))
                )
                .is_err(),
            "the transition holds the scope until initialisation completes"
        );
        let second = tokio::spawn({
            let app = app.clone();
            async move {
                get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                    .await
            }
        });
        // With the clock paused, a sleep completes only once every task is
        // parked; the second opener is then blocked on the held scope.
        tokio::time::pause();
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        tokio::time::resume();
        assert!(
            !second.is_finished(),
            "a concurrent open waits for the initialisation"
        );
        hook.release.notify_one();
        let reopened = tokio::time::timeout(std::time::Duration::from_secs(10), second)
            .await
            .expect("second open is bounded")
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&reopened, &inserted));
        assert_eq!(orphan_notices(&*reopened.lock().await).len(), 1);
        // The task drops its transition just before it completes.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while app.chat.sessions.2.tracked() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("finished restores are pruned");
        app.runtime
            .tool_jobs
            .scopes
            .acquire(&[key], Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .expect("scope open again after initialisation")
            .settle();
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_joins_pending_detached_restores_within_bound() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let mut inserted = Vec::new();
        let mut hooks = Vec::new();
        for index in 0..3 {
            let chat_id = format!("shutdown-during-restore-{index}");
            let mut session = ChatSession::new(chat_id.clone());
            session.add_message(ChatMessage::new("user".into(), "run".into()));
            store_and_forget(&app, session).await;
            let hook = restore_init_hook::install(&chat_id);
            let mut open = Box::pin(get_or_create_session_with_trajectory(
                app.clone(),
                &app.chat.sessions,
                &chat_id,
            ));
            tokio::select! {
                _ = &mut open => panic!("open must still be initialising"),
                _ = hook.inserted.notified() => {}
            }
            drop(open);
            let session = app
                .chat
                .sessions
                .read()
                .await
                .get(&chat_id)
                .cloned()
                .unwrap();
            assert!(session_restoring(&app.chat.sessions, &session));
            inserted.push(session);
            hooks.push(hook);
        }
        assert_eq!(app.chat.sessions.2.tracked(), 3);

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let bound = RESTORE_SHUTDOWN_BOUND + RESTORE_ABORT_GRACE;
        tokio::time::timeout(bound, close_all_chat_sessions(app.clone()))
            .await
            .expect("shutdown returns within the restore bound")
            .unwrap();
        assert!(started.elapsed() <= bound);
        assert_eq!(
            app.chat.sessions.2.tracked(),
            0,
            "no restore task left running"
        );
        for session in &inserted {
            assert!(
                !session_restoring(&app.chat.sessions, session),
                "aborting an initialisation drops its mark and its scope transition"
            );
            assert!(session.lock().await.closed);
        }
    }

    fn cut_off_results(session: &ChatSession, tool_call_id: &str) -> Vec<ChatMessage> {
        session
            .messages
            .iter()
            .filter(|message| message.role == "tool" && message.tool_call_id == tool_call_id)
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn opening_stored_chat_with_unanswered_tool_calls_closes_them_and_executes_nothing() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        super::super::tool_job_delivery::ensure_bridge(&app);
        let chat_id = "unanswered-calls";
        let mut session = ChatSession::new(chat_id.into());
        session.thread.mode = "agent".into();
        session.add_message(ChatMessage::new("user".into(), "run".into()));
        session.add_message(assistant_calls(&[
            ("pending-shell", "shell"),
            ("pending-cat", "cat"),
        ]));
        store_and_forget(&app, session).await;
        let opened =
            restore_session_if_trajectory_exists(app.clone(), &app.chat.sessions, chat_id).await;
        assert_eq!(opened, SessionRestore::Open);
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get(chat_id)
            .cloned()
            .unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        {
            let locked = session.lock().await;
            assert!(!locked.has_pending_tool_result_window());
            let results: Vec<_> = locked
                .messages
                .iter()
                .filter(|message| message.role == "tool")
                .map(|message| {
                    (
                        message.tool_call_id.clone(),
                        message.tool_failed,
                        message.content.content_text_only(),
                    )
                })
                .collect();
            let notice = super::super::session::TOOL_CALL_CUT_OFF_BY_RESTART.to_string();
            assert_eq!(
                results,
                [
                    ("pending-shell".to_string(), Some(true), notice.clone()),
                    ("pending-cat".to_string(), Some(true), notice),
                ]
            );
            assert!(locked.command_queue.is_empty());
            assert!(!locked.queue_processor_running.load(Ordering::SeqCst));
            assert!(matches!(
                locked.runtime.state,
                SessionState::Idle | SessionState::Completed | SessionState::WaitingUserInput
            ));
        }
        assert_eq!(app.runtime.tool_jobs.jobs_for_chat(chat_id), 0);
        assert!(!workspace.path().join("must-not-exist").exists());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn chat_stopped_mid_tool_call_reopens_able_to_continue() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "stopped-mid-call";
        let mut session = ChatSession::new(chat_id.into());
        session.add_message(ChatMessage::new("user".into(), "compile, then wait".into()));
        session.add_message(assistant_calls(&[("compile-call", "python")]));
        session.add_message(super::super::tool_job_delivery::receipt_message(
            &crate::tool_jobs::JobReceipt {
                job_id: "tooljob_lost".into(),
                binding: crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat_id.into(),
                    tool_call_id: "compile-call".into(),
                    tool_name: "python".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                status: crate::tool_jobs::JobStatus::Accepted,
                result_url: String::new(),
                cancel_url: String::new(),
            },
        ));
        session.add_message(assistant_calls(&[("job-wait", "tool_job")]));
        session.append_error_message_deduped("an earlier send failed");
        assert!(session.has_pending_tool_result_window());
        store_and_forget(&app, session).await;

        let opened =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        {
            let locked = opened.lock().await;
            let closed = cut_off_results(&locked, "job-wait");
            assert_eq!(closed.len(), 1);
            assert_eq!(closed[0].tool_failed, Some(true));
            assert_eq!(
                closed[0].content.content_text_only(),
                super::super::session::TOOL_CALL_CUT_OFF_BY_RESTART
            );
            assert!(!locked.has_pending_tool_result_window());
            assert!(locked.delivery_boundary_open(PushMode::Append));
            assert_eq!(orphan_notices(&locked).len(), 1);
            assert!(locked.pending_deliveries.is_empty());
            crate::chat::history_limit::validate_chat_history(&locked.messages).unwrap();
        }
        assert_eq!(app.runtime.tool_jobs.jobs_for_chat(chat_id), 0);

        crate::chat::trajectories::wait_live_writer_for_test(&app, &opened).await;
        let persisted =
            super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat_id)
                .await
                .unwrap();
        assert_eq!(
            persisted
                .messages
                .iter()
                .filter(|message| message.role == "tool" && message.tool_call_id == "job-wait")
                .count(),
            1
        );

        opened.lock().await.closed = true;
        app.chat.sessions.write().await.remove(chat_id);
        drop(opened);
        let reopened =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        assert_eq!(
            cut_off_results(&*reopened.lock().await, "job-wait").len(),
            1
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn finishing_a_restore_closes_cut_off_calls_only_in_interactive_chats() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let task = |role: &str| TaskMeta {
            task_id: "task-1".into(),
            role: role.into(),
            agent_id: None,
            card_id: None,
            planner_chat_id: None,
        };
        let registered = "restored-registered-child";
        let (record, _, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: Some("parent".into()),
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "child".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "model".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        app.agents
            .mark_running(&record.agent_id, registered.into())
            .await
            .unwrap();
        let cases: [(&str, Option<TaskMeta>, Option<&str>, bool); 9] = [
            ("restored-ordinary", None, None, true),
            ("restored-branch", None, Some("branch"), true),
            ("restored-handoff", None, Some("handoff"), true),
            (
                "restored-mode-transition",
                None,
                Some("mode_transition"),
                true,
            ),
            ("restored-subagent", None, Some("subagent"), false),
            ("restored-planner", Some(task("planner")), None, false),
            ("restored-agent", Some(task("agent")), None, false),
            ("restored-agents", Some(task("agents")), None, false),
            (registered, None, None, false),
        ];
        for (chat_id, task_meta, link_type, closes) in cases {
            let mut session = ChatSession::new(chat_id.into());
            session.thread.task_meta = task_meta;
            session.thread.link_type = link_type.map(Into::into);
            session.add_message(ChatMessage::new("user".into(), "run".into()));
            session.add_message(assistant_calls(&[("pending-shell", "shell")]));
            let session_arc = Arc::new(AMutex::new(session));
            finish_restored_open(app.clone(), session_arc.clone(), chat_id, None).await;
            let locked = session_arc.lock().await;
            assert_eq!(
                cut_off_results(&locked, "pending-shell").len(),
                usize::from(closes),
                "{chat_id}"
            );
            assert_eq!(
                locked.has_pending_tool_result_window(),
                !closes,
                "{chat_id}"
            );
        }
        let mut answered = ChatSession::new("restored-answered".into());
        answered.add_message(ChatMessage::new("user".into(), "run".into()));
        answered.add_message(assistant_calls(&[("done-shell", "shell")]));
        let mut result = ChatMessage::new("tool".into(), "ok".into());
        result.tool_call_id = "done-shell".into();
        answered.add_message(result);
        let before = answered.messages.clone();
        let answered = Arc::new(AMutex::new(answered));
        finish_restored_open(app.clone(), answered.clone(), "restored-answered", None).await;
        assert_eq!(
            serde_json::to_value(&answered.lock().await.messages).unwrap(),
            serde_json::to_value(&before).unwrap()
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn saved_pending_delivery_is_inert_on_cold_reopen() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "cleanup-pending-deliveries";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
        let delivery = PendingDelivery::with_id(
            "cleanup-id",
            vec![ChatMessage::new("user".into(), "queued".into())],
            PushMode::WhenIdle,
            "test",
            false,
        );
        {
            let mut session = session_arc.lock().await;
            session.last_activity =
                Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
            session.pending_deliveries.push_back(delivery.clone());
            session.increment_version();
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session_arc.clone());
        assert!(
            !cleanup_idle_session(
                app.clone(),
                &app.chat.sessions,
                chat_id,
                session_arc.clone()
            )
            .await
        );
        super::super::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        assert!(cleanup_idle_session(app.clone(), &app.chat.sessions, chat_id, session_arc).await);
        let loaded = super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat_id)
            .await
            .unwrap();
        assert_eq!(loaded.pending_deliveries, vec![delivery.clone()]);
        let restored =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        let restored = restored.lock().await;
        assert!(restored.pending_deliveries_for_snapshot().is_empty());
        assert!(restored.command_queue.is_empty());
        assert!(restored
            .dropped_deliveries_for_snapshot()
            .iter()
            .any(|row| {
                row.id == delivery.id
                    && row.status == refact_core::chat_types::DeliveryStatus::Unknown
            }));
    }

    #[tokio::test]
    async fn an_idle_chat_with_an_open_prompt_is_unloaded_once_its_last_viewer_leaves() {
        let workspace = tempfile::tempdir().unwrap();
        let (app, _config_dir) = test_app_with_workspace(workspace.path()).await;
        let chat_id = "idle-viewer";
        let session = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
        let (viewer, mut events) = {
            let mut live = session.lock().await;
            live.claim_prompt("waits-for-an-answer");
            live.last_activity =
                Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
            (live.subscribe_ui_thread(), live.subscribe())
        };
        let sessions = &app.chat.sessions;
        sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        schedule_idle_session(&app, chat_id.into(), &session).await;
        drop(session);
        // On this single thread the watcher runs now, up to its wait.
        tokio::task::yield_now().await;
        assert!(sessions.read().await.contains_key(chat_id));

        drop(viewer);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !matches!(
                events.recv().await,
                Err(tokio::sync::broadcast::error::RecvError::Closed)
            ) {}
        })
        .await
        .expect("the chat is closed");
        assert!(!sessions.read().await.contains_key(chat_id));
    }

    /// Takes the lock of a chat, or its place in the queue for it, as soon as it is woken.
    struct WantsTheChat {
        chat: std::sync::Weak<AMutex<ChatSession>>,
        lock: std::sync::Mutex<
            Option<futures::future::BoxFuture<'static, tokio::sync::OwnedMutexGuard<ChatSession>>>,
        >,
    }

    impl std::task::Wake for WantsTheChat {
        fn wake(self: Arc<Self>) {
            let mut lock = Box::pin(self.chat.upgrade().unwrap().lock_owned());
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(std::future::Future::poll(lock.as_mut(), &mut context).is_pending());
            *self.lock.lock().unwrap() = Some(lock);
        }
    }

    #[tokio::test]
    async fn an_idle_chat_is_removed_although_closing_it_wakes_its_queue() {
        let sessions = create_sessions_map();
        let chat_id = "wakes-its-queue";
        let session = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
        sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let queue = session.lock().await.queue_notify.clone();
        let mut woken = std::pin::pin!(queue.notified());
        let waiter = Arc::new(WantsTheChat {
            chat: Arc::downgrade(&session),
            lock: Default::default(),
        });
        let waker = std::task::Waker::from(waiter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        assert!(std::future::Future::poll(woken.as_mut(), &mut context).is_pending());

        let idle = ChatSession::is_idle_to_close;
        assert!(remove_session_if_safe(&sessions, chat_id, session, idle, None).await);

        assert!(!sessions.read().await.contains_key(chat_id));
        let lock = waiter.lock.lock().unwrap().take().expect("it was woken");
        assert!(lock.await.closed);
    }

    #[tokio::test]
    async fn a_chat_that_is_not_removed_stays_open() {
        let sessions = create_sessions_map();
        let chat_id = "unsaved";
        let session = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
        sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        session.lock().await.increment_version();

        let idle = ChatSession::is_idle_to_close;
        assert!(!remove_session_if_safe(&sessions, chat_id, session.clone(), idle, None).await);

        assert!(sessions.read().await.contains_key(chat_id));
        assert!(!session.lock().await.closed);
    }

    #[test]
    fn cleanup_close_helper_rechecks_idle_state() {
        let mut session = make_session();
        session.last_activity =
            Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
        assert!(close_idle_session_for_cleanup(&mut session));
        assert!(session.closed);

        let mut already_closed = make_session();
        already_closed.close_event_channel();
        already_closed.last_activity =
            Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
        assert!(close_idle_session_for_cleanup(&mut already_closed));
        assert!(already_closed.closed);

        let mut touched = make_session();
        touched.last_activity = Instant::now();
        assert!(!close_idle_session_for_cleanup(&mut touched));
        assert!(!touched.closed);
    }

    #[tokio::test]
    async fn cleanup_final_removal_recheck_keeps_queued_command() {
        let sessions = create_sessions_map();
        let chat_id = "cleanup-final-recheck-queued";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
            session.last_activity =
                Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
        }
        sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        {
            let mut session = session_arc.lock().await;
            session.enqueue_priority_command(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "queued-before-removal".to_string(),
                priority: false,
                command: ChatCommand::Regenerate {},
            });
        }

        assert!(!remove_idle_session_if_safe(&sessions, chat_id, session_arc.clone(),).await);
        assert!(sessions.read().await.get(chat_id).is_some());
        let session = session_arc.lock().await;
        assert!(session
            .command_queue
            .iter()
            .any(|request| request.client_request_id == "queued-before-removal"));
    }

    #[tokio::test]
    async fn cleanup_final_removal_recheck_keeps_outstanding_session_ref() {
        let sessions = create_sessions_map();
        let chat_id = "cleanup-final-recheck-ref";
        let session_arc = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        {
            let mut session = session_arc.lock().await;
            session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
            session.last_activity =
                Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
        }
        sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());
        let delayed_enqueue_ref = session_arc.clone();

        assert!(!remove_idle_session_if_safe(&sessions, chat_id, session_arc.clone(),).await);

        {
            let mut session = delayed_enqueue_ref.lock().await;
            session.enqueue_priority_command(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "queued-from-outstanding-ref".to_string(),
                priority: false,
                command: ChatCommand::Regenerate {},
            });
        }

        let session = sessions.read().await.get(chat_id).cloned().unwrap();
        let session = session.lock().await;
        assert!(session
            .command_queue
            .iter()
            .any(|request| request.client_request_id == "queued-from-outstanding-ref"));
    }
}
