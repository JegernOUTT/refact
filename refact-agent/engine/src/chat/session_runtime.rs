use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use tokio::sync::Mutex as AMutex;
use tracing::{info, warn};

use crate::agents::types::AgentListFilter;
use crate::app_state::AppState;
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
            crate::integrations::browser_runtime::browser_snapshot_for_chat(app.clone(), &chat_id)
                .await;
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
        super::trajectories::maybe_save_trajectory_background(
            app,
            session_arc,
        );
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
                (session.thread.task_meta.clone(), crate::coordination::scope::session_source_root(&session))
            };
            let board = meta.as_ref().and_then(|meta| app.gcx.task_card_states.execution_board(&app.gcx.config_dir, source.as_deref(), &meta.task_id));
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
        return Err(ExecutionUnavailable::StaleBinding(StaleReason::SessionClosed));
    }
    if abort.load(Ordering::SeqCst) || app.runtime.shutdown_flag.load(Ordering::Relaxed) {
        return Err(ExecutionUnavailable::Held);
    }
    let committed_board = || {
        app.gcx
            .task_card_states
            .execution_board(&app.gcx.config_dir, source.as_deref(), &meta.task_id)
            .ok_or(ExecutionUnavailable::StaleBinding(StaleReason::BoardUnreadable))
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
        .ok_or(ExecutionUnavailable::StaleBinding(StaleReason::SessionReplaced))?;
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
            && (abort.load(Ordering::SeqCst)
                || app.runtime.shutdown_flag.load(Ordering::Relaxed))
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
        ExecutionUnavailable::StaleBinding(
            StaleReason::AgentUnbound,
        ),
    )?;
    let bound = if let Some(variants) = &card.ab_variants {
        variants.winner.is_none()
            && [&variants.a, &variants.b].iter().any(|variant| {
                variant.chat_id == chat_id
                    && variant.agent_id == agent
                    && variant.finish.is_none()
            })
    } else if !card.team_members.is_empty() {
        card.team_members
            .iter()
            .any(|member| member.agent_chat_id.as_deref() == Some(chat_id))
    } else {
        card.agent_chat_id.as_deref() == Some(chat_id)
            && card.assignee.as_deref() == Some(agent)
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
    Busy,
    DraftStale,
    DraftModesUnreadable(String),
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
    pub fn status_code(&self) -> axum::http::StatusCode {
        match self {
            Self::Closed | Self::Busy => axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Self::DraftStale | Self::DraftModesUnreadable(_) | Self::SeedConflict {
                ..
            } => axum::http::StatusCode::CONFLICT,
            Self::Failed(_) => {
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            }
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
            Self::Closed => f.write_str("chat is closing or the engine is shutting down; retry"),
            Self::Busy => f.write_str("chat lifecycle change in progress; retry"),
            Self::DraftStale => f.write_str("draft settings are no longer valid"),
            Self::DraftModesUnreadable(reason) => f.write_str(reason),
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
    Box::pin(get_or_create_session(
        app,
        sessions,
        chat_id,
        SessionOpen::Ordinary,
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

pub(super) async fn open_draft_send_session(
    app: AppState,
    chat_id: &str,
    draft: super::draft_settings::DraftAdmission,
) -> Result<OpenedSession, SessionOpenError> {
    let sessions = app.chat.sessions.clone();
    Box::pin(get_or_create_session(app, &sessions, chat_id, SessionOpen::Draft(draft))).await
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
    ModesUnreadable(String),
    StorageUnavailable(String),
    Invalid(super::draft_settings::DraftError),
    Closing,
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static BEFORE_FRESH_CHAT_COMMIT: fn(&crate::global_context::GlobalContext);
    pub(super) static DRAFT_OPEN_SCOPE_HOOK: Box<dyn Fn(bool) + Send>;
    pub(super) static DRAFT_INSERT_PROBE_LOCK_HELD: std::cell::Cell<Option<bool>>;
}

pub(super) async fn create_fresh_ordinary_chat(
    app: &AppState,
    seed: Option<&super::versioned_settings::OrdinaryPatch>,
    title: Option<String>,
) -> Result<(String, refact_chat_api::versioned_settings::SettingsRevision), FreshChatError> {
    use crate::http::routers::v1::client_state::refresh::FreshChatModes;
    use std::collections::hash_map::Entry;

    use crate::http::routers::v1::client_state::refresh::{
        activate_fresh_chat_modes, effective_fresh_chat_root,
    };

    if app.gcx.published_chat_caps.load().is_none() {
        crate::global_context::publish_startup_local_chat_caps(&app.gcx).await;
    }
    let storage_ready = |modes: &FreshChatModes| -> Result<(), FreshChatError> {
        let mut storage = std::path::PathBuf::new();
        if modes.has_workspace {
            storage.push(".refact");
        }
        storage.push("trajectories");
        let storage = super::trajectory_archive::checked_path(&modes.storage_root, &storage)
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
        let folders = app.gcx.documents_state.workspace_folders.lock().unwrap().clone();
        let Some(modes) = activate_fresh_chat_modes(&app.gcx, &folders).await else {
            continue;
        };
        let modes = match modes {
            Ok(modes) => modes,
            Err(error) => {
                let live = app.gcx.documents_state.workspace_folders.lock().unwrap();
                if *live != folders {
                    continue;
                }
                return Err(FreshChatError::ModesUnreadable(error));
            }
        };
        let destination = (modes.storage_root.clone(), modes.has_workspace);
        if checked.as_ref().is_none_or(|(previous, _)| previous != &destination) {
            checked = Some((destination.clone(), storage_ready(&modes)));
        }
        let publication = app.gcx.published_chat_caps.load_full().ok_or(FreshChatError::NotReady)?;
        let defaults = publication
            .project_defaults_for(modes.effective_project_root.as_deref())
            .await;
        #[cfg(test)]
        let _ = BEFORE_FRESH_CHAT_COMMIT.try_with(|hook| hook(&app.gcx));
        let effective_root = effective_fresh_chat_root(&app.gcx, &folders);
        let map = sessions.fresh_entries().await;
        let roots = app.gcx.documents_state.workspace_folders.lock().unwrap();
        if app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Err(FreshChatError::Closing);
        }
        if *roots != folders || effective_root != modes.effective_project_root {
            continue;
        }
        let Some(modes) = app.gcx.client_state_refresh.fresh_chat_modes_for_root(effective_root.as_ref())
        else {
            continue;
        };
        let modes = modes.map_err(FreshChatError::ModesUnreadable)?;
        if modes.storage_root != destination.0 || modes.has_workspace != destination.1 {
            continue;
        }
        checked.take().unwrap().1?;
        let published = app.gcx.published_chat_caps.load_full().ok_or(FreshChatError::NotReady)?;
        let caps = published.for_project(&defaults);
        break (map, roots, modes, published, caps);
    };
    let mut candidate = ChatSession::new(String::new());
    super::draft_settings::seed_fresh_thread(&mut candidate.thread, &caps, &modes.registry, seed)
        .map_err(FreshChatError::Invalid)?;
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
    candidate.work_project_root = modes.has_workspace.then(|| dunce::simplified(&modes.storage_root).to_path_buf());
    candidate.trajectory_events_tx = Some(app.chat.trajectory_events_tx.clone());
    candidate.task_monitor_changed = Some(app.gcx.task_monitor_changed.clone());
    candidate.increment_version();
    let revision = candidate.settings_revision();
    let session = Arc::new(AMutex::new(candidate));
    let mut unpublished = session.try_lock().expect("fresh session is private");
    let result = 'commit: {
        let authority = &app.gcx.provider_dispatch_authority;
        let provider = authority.snapshot();
        let model = &unpublished.thread.model;
        let provider_id = model.split('/').next().unwrap_or_default();
        if authority.is_closed()
            || provider.instance(provider_id).caps_revision != published.provider_revisions.get(provider_id).copied()
        {
            break 'commit Err(FreshChatError::Invalid(super::draft_settings::DraftError::Unavailable(model.clone())));
        }
        let result = super::trajectories::bind_fresh_writer(
            app, &mut unpublished, Arc::downgrade(&session), &modes.storage_root, modes.has_workspace,
        ).map_err(|error| {
            warn!(%chat_id, %error, "Could not queue the initial trajectory snapshot");
            FreshChatError::Closing
        });
        if result.is_ok() {
            app.gcx.draft_settings.retire(&chat_id);
            slot.insert(session.clone());
            sessions.publish_fresh_entry(&mut unpublished);
        }
        result
    };
    drop(roots);
    result?;
    let thread = unpublished.thread.clone();
    drop(unpublished);
    drop(map);

    let hook_app = app.clone();
    let hook_id = chat_id.clone();
    tokio::spawn(async move {
        let project_dir = get_project_dir_string(hook_app.clone()).await;
        let payload = HookPayload::new(&HookEvent::SessionStart, hook_id, project_dir);
        run_observation_hooks(hook_app, HookEvent::SessionStart, payload).await;
    });
    let app = app.clone();
    let setup_id = chat_id.clone();
    tokio::spawn(async move {
        session.lock().await.signal_task_monitor();
        let _ = app.runtime.tool_jobs.delivery_destinations.send(setup_id.clone());
        schedule_idle_session(&app, setup_id, &session).await;
        let status = super::generation::compute_code_mode_status(&app, &thread, Vec::new(), None).await;
        let mut owner = session.lock().await;
        if !owner.closed && owner.messages.is_empty() && owner.settings_revision() == revision {
            owner.set_code_mode_status(status);
        }
    });
    Ok((chat_id, revision))
}

pub(crate) async fn create_fresh_session_with_params(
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

enum SessionOpen<'a> {
    Ordinary,
    Draft(super::draft_settings::DraftAdmission),
    ClientOpen(Option<super::versioned_settings::OrdinaryPatch>),
    Pinned(&'a super::trajectories::TrajectoryDiskPin),
    FreshWithParams(&'a serde_json::Value),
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

pub(crate) const RESTORE_SHUTDOWN_BOUND: std::time::Duration = std::time::Duration::from_secs(5);
const RESTORE_ABORT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Restored-session initialisation owned by one sessions map: the set of sessions
/// still initialising and the tasks that finish initialisations whose opener went away.
#[derive(Default)]
pub struct RestoreTasks {
    restoring: std::sync::Mutex<std::collections::HashSet<usize>>,
    detached: std::sync::Mutex<DetachedRestores>,
    deleting: std::sync::Mutex<std::collections::HashSet<String>>,
}

/// A chat a delete holds from its last check to its unlink: while it is held, opening the chat
/// (a viewer, a command, a restore or a branch from it) is refused.
pub(crate) struct DeleteReservation {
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
    }
}

/// `None` when another delete holds the chat already.
pub(crate) fn reserve_for_delete(
    sessions: &SessionsMap,
    chat_id: &str,
) -> Option<DeleteReservation> {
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

async fn get_or_create_session_under_transition(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    transition: crate::tool_jobs::ScopeChangeGuard,
    request: SessionOpen<'_>,
) -> Result<OpenedSession, SessionOpenError> {
    let gcx = app.gcx.clone();
    let client_open = matches!(request, SessionOpen::ClientOpen(_));
    let (expected, fresh_params, seed, draft) = match request {
        SessionOpen::Ordinary => (None, None, None, None),
        SessionOpen::ClientOpen(seed) => (None, None, seed, None),
        SessionOpen::Pinned(pin) => (Some(pin), None, None, None),
        SessionOpen::FreshWithParams(params) => (None, Some(params), None, None),
        SessionOpen::Draft(draft) => (None, None, None, Some(draft)),
    };
    let maybe_existing = {
        let sessions_read = sessions.read().await;
        sessions_read.get(chat_id).cloned()
    };

    if let Some(session_arc) = maybe_existing {
        if fresh_params.is_some() {
            return Err(fresh_session_id_taken(chat_id));
        }
        let is_closed = {
            let session = session_arc.lock().await;
            session.closed
        };
        if !is_closed {
            return Ok(OpenedSession {
                session: session_arc,
                created: false,
            });
        }
        let mut sessions_write = sessions.write().await;
        if let Some(current) = sessions_write.get(chat_id) {
            if Arc::ptr_eq(current, &session_arc) {
                sessions_write.remove(chat_id);
            }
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
    let loaded = Box::pin(super::trajectories::load_trajectory_for_chat(gcx.clone(), chat_id)).await;
    if (fresh_params.is_some() || draft.is_some())
        && (loaded.is_some()
            || Box::pin(super::trajectories::find_trajectory_or_buddy_path(
                gcx.clone(),
                chat_id,
            ))
            .await
            .is_some())
    {
        return Err(if draft.is_some() { SessionOpenError::DraftStale } else { fresh_session_id_taken(chat_id) });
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
            return Err(SessionOpenError::failed(chat_id, "Transition destination is inactive"));
        }
        info!(
            "Loaded trajectory for chat {} with {} messages",
            chat_id,
            loaded.messages.len()
        );
        super::trajectories::apply_mode_defaults_to_thread(
            gcx.clone(),
            &mut loaded.thread,
            loaded.auto_approve_editing_tools_present,
            loaded.auto_approve_dangerous_commands_present,
        )
        .await;
        let transition_identity_repaired = loaded.transition_identity_repaired;
        let transition_repair_patch = transition_identity_repaired.then(|| loaded.repair_patch());
        let work_project_root =
            crate::coordination::scope::restored_source_root(&app, &loaded.source_path).await;
        let persistence_binding = (loaded.source_path.clone(), loaded.source_pin);
        let persistence = loaded.persistence.take();
        if let Some(draft) = persistence.as_ref().and_then(|metadata| metadata.interrupted_draft.as_ref()).and_then(super::trajectories::interrupted_draft_view) {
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
        }
        session.work_project_root = work_project_root;
        session.restored_planner_path = restored_planner_path;
        session.restore_pending_deliveries(Vec::new());
        session.merge_dropped_deliveries(loaded.dropped_deliveries);
        for delivery in loaded.pending_deliveries {
            if !session.knows_delivery_id(&delivery.id) {
                session.record_dropped_delivery(delivery.id, refact_core::chat_types::DeliveryStatus::Unknown);
            }
        }
        session.runtime.recovery = loaded.recovery;
        session.set_goal_ledger(loaded.goal_ledger);
        session.pending_questions = loaded.pending_questions;
        session.native_decision_receipts =
            crate::buddy::decision_receipts::restored(loaded.native_decision_receipts);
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

    if is_new {
        session.thread.auto_enrichment_enabled = Some(true);
        session.thread.code_mode_enabled = Some(true);
        if let Some(mode_config) = crate::yaml_configs::customization_registry::get_mode_config(
            gcx.clone(),
            &session.thread.mode,
            None,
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
    if let Some(draft) = draft {
        #[cfg(test)]
        let _ = DRAFT_OPEN_SCOPE_HOOK.try_with(|hook| hook(true));
        if !gcx.draft_settings.is_live(chat_id, &draft.receipt)
            || !super::draft_settings::ordinary_thread(&session.thread)
            || crate::agents::seal::seal_reason(&app, chat_id).await.is_some()
        {
            return Err(SessionOpenError::DraftStale);
        }
        let folders = gcx.documents_state.workspace_folders.lock().unwrap().clone();
        let modes = crate::http::routers::v1::client_state::refresh::activate_fresh_chat_modes(
            &gcx, &folders,
        )
        .await
        .ok_or(SessionOpenError::DraftStale)?
        .map_err(SessionOpenError::DraftModesUnreadable)?;
        if modes.effective_project_root != draft.receipt.effective_project_root {
            return Err(SessionOpenError::DraftStale);
        }
        let config = crate::yaml_configs::customization_registry::resolve_mode_for_model(
            &modes.registry, &draft.receipt.thread.mode, Some(&draft.receipt.thread.model),
        ).ok_or(SessionOpenError::DraftStale)?;
        // Ordinary fields come only from the confirmed preview. Permissions still
        // come from trusted mode configuration, never from a client patch.
        session.work_project_root = modes.effective_project_root.clone();
        session.thread = draft.receipt.thread.clone();
        session.thread.auto_approve_editing_tools = config.thread_defaults.auto_approve_editing_tools.unwrap_or(false);
        session.thread.auto_approve_dangerous_commands = config.thread_defaults.auto_approve_dangerous_commands.unwrap_or(false);
        session.settings.get_mut().unwrap().draft_admission = Some(draft);
        session.settings_revision();
    }
    let candidate = Arc::new(AMutex::new(session));
    // Apply to the unpublished candidate under the lifecycle transition. Concurrent opens
    // and commands cannot observe it until the seed and its revision are both installed.
    if let Some(seed) = seed.filter(|_| fresh_for_client) {
        Box::pin(super::handlers::apply_open_seed(&app, &candidate, seed)).await?;
    }
    let thread = candidate.lock().await.thread.clone();
    let code_mode = super::generation::compute_code_mode_status(&app, &thread, Vec::new(), None).await;
    candidate.lock().await.runtime.code_mode = code_mode;
    let draft_settings = &gcx.draft_settings;
    let workspace_folders = &gcx.documents_state.workspace_folders;
    let draft_scope = draft_receipt.as_ref().map(|_| {
        #[cfg(test)]
        let _ = DRAFT_INSERT_PROBE_LOCK_HELD.try_with(|observed| {
            observed.set(Some(super::trajectory_archive::trajectory_mutation_scope_held()));
        });
        let folders = workspace_folders.lock().unwrap().clone();
        let effective = crate::http::routers::v1::client_state::refresh::effective_fresh_chat_root(
            &gcx, &folders,
        );
        (folders, effective)
    });
    let insert = async move {
        let mut sessions_write = sessions.write().await;
        Ok(match sessions_write.entry(chat_id.to_string()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                let roots = draft_receipt.as_ref().map(|_| workspace_folders.lock().unwrap());
                if let (Some(receipt), Some(roots), Some((folders, effective))) =
                    (&draft_receipt, &roots, &draft_scope)
                {
                    if roots.as_slice() != folders
                        || *effective != receipt.effective_project_root
                        || reserved_for_delete(sessions, chat_id)
                        || !draft_settings.is_live(chat_id, receipt)
                    {
                        return Err(SessionOpenError::DraftStale);
                    }
                }
                let arc = candidate;
                let restoring = RestoringMark::new(sessions, &arc);
                draft_settings.retire(chat_id);
                e.insert(arc.clone());
                (arc, true, Some(restoring))
            }
            std::collections::hash_map::Entry::Occupied(_) if fresh_params.is_some() => {
                return Err(fresh_session_id_taken(chat_id));
            }
            std::collections::hash_map::Entry::Occupied(e) => (e.get().clone(), false, None),
        })
    };
    let (session_arc, inserted, restoring) = if let Some(pin) = expected {
        super::trajectory_archive::with_trajectory_mutation_lock(async {
            if pin.path().is_none() || pin.refreshed().await != *pin {
                return Err(changed());
            }
            insert.await
        })
        .await?
    } else if fresh_for_client || draft_open {
        super::trajectory_archive::with_trajectory_mutation_lock(async {
            // Staging can await model discovery. Do not publish a seeded candidate if a
            // trajectory was committed while it was still private; a retry can restore it.
            if super::trajectories::find_trajectory_or_buddy_path(gcx.clone(), chat_id)
                .await
                .is_some()
            {
                return Err(if draft_open { SessionOpenError::DraftStale } else { SessionOpenError::Busy });
            }
            insert.await
        })
        .await?
    } else {
        insert.await?
    };

    if inserted {
        session_arc.lock().await.signal_task_monitor();
        let app = app.clone();
        let target = session_arc.clone();
        tokio::spawn(async move {
            if let Err(error) = super::trajectories::bind_live_writer(&app, &target).await {
                warn!(%error, "Could not bind the live trajectory writer");
            }
        });
    }
    if inserted && is_new {
        let app_hook = AppState::from_gcx(gcx.clone()).await;
        let chat_id_clone = chat_id.to_string();
        tokio::spawn(async move {
            let project_dir = get_project_dir_string(app_hook.clone()).await;
            let payload = HookPayload::new(&HookEvent::SessionStart, chat_id_clone, project_dir);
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
        let _ = app.runtime.tool_jobs.delivery_destinations.send(chat_id.to_owned());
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
            Box::pin(super::trajectories::maybe_save_trajectory_background(
                app.clone(),
                session_arc.clone(),
            ));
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
pub(crate) async fn restore_session_if_unchanged(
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

    if Box::pin(super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat_id)).await.is_none() {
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
    let readiness = app.runtime.review_readiness.shutdown();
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
                session.abort_stream();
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
    close_session_when(
        app,
        sessions,
        chat_id,
        session_arc,
        ChatSession::is_idle_for_cleanup,
    )
    .await
}

/// Closes an idle chat now, as a delete needs: the idle cleanup without its inactivity timeout and
/// with the caller's idle predicate, checked before the chat is closed and again before it is
/// removed.
pub(crate) async fn close_idle_session_now(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
    idle: fn(&ChatSession) -> bool,
) -> bool {
    close_session_when(app, sessions, chat_id, session_arc, idle).await
}

async fn close_session_when(
    app: AppState,
    sessions: &SessionsMap,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
    idle: fn(&ChatSession) -> bool,
) -> bool {
    if session_arc.lock().await.trajectory_dirty {
        return false;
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
    remove_session_if_safe(sessions, chat_id, session_arc, idle).await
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
    )
    .await
}

async fn remove_session_if_safe(
    sessions: &SessionsMap,
    chat_id: &str,
    session_arc: Arc<AMutex<ChatSession>>,
    idle: fn(&ChatSession) -> bool,
) -> bool {
    const MAX_REMOVAL_STRONG_REFS: usize = 3;

    let mut sessions_write = sessions.write().await;
    let current_matches = sessions_write
        .get(chat_id)
        .map_or(false, |current| Arc::ptr_eq(current, &session_arc));
    if !current_matches {
        return false;
    }

    let removal_snapshot = {
        let Ok(mut session) = session_arc.try_lock() else {
            return false;
        };
        let max_refs = MAX_REMOVAL_STRONG_REFS
            + usize::from(session.queue_processor_running.load(Ordering::SeqCst));
        if Arc::strong_count(&session_arc) > max_refs {
            return false;
        }
        if !close_session_if(&mut session, idle) {
            return false;
        }
        CleanupRemovalSnapshot::capture(&session)
    };

    let safe_to_remove = {
        let Ok(mut session) = session_arc.try_lock() else {
            return false;
        };
        let safe = !session.trajectory_dirty && removal_snapshot.still_matches_when(&session, idle);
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

struct CleanupRemovalSnapshot {
    runtime_state: SessionState,
    runtime_paused: bool,
    runtime_error: Option<String>,
    pause_reasons_len: usize,
    messages_len: usize,
    command_queue_len: usize,
    pending_deliveries: Vec<PendingDelivery>,
    event_seq: u64,
    trajectory_version: u64,
    last_activity: Instant,
    draft_message_present: bool,
    pending_browser_message_present: bool,
    post_tool_side_effects_len: usize,
}

impl CleanupRemovalSnapshot {
    fn capture(session: &ChatSession) -> Self {
        Self {
            runtime_state: session.runtime.state,
            runtime_paused: session.runtime.paused,
            runtime_error: session.runtime.error.clone(),
            pause_reasons_len: session.runtime.pause_reasons.len(),
            messages_len: session.messages.len(),
            command_queue_len: session.command_queue.len(),
            pending_deliveries: session.pending_deliveries_for_snapshot(),
            event_seq: session.event_seq,
            trajectory_version: session.trajectory_version,
            last_activity: session.last_activity,
            draft_message_present: session.draft_message.is_some(),
            pending_browser_message_present: session.pending_browser_message.is_some(),
            post_tool_side_effects_len: session.post_tool_side_effects.len(),
        }
    }

    #[cfg(test)]
    fn still_matches(&self, session: &ChatSession) -> bool {
        self.still_matches_when(session, ChatSession::is_idle_for_cleanup)
    }

    fn still_matches_when(&self, session: &ChatSession, idle: fn(&ChatSession) -> bool) -> bool {
        session.closed
            && session.closed_flag.load(Ordering::Relaxed)
            && idle(session)
            && session.runtime.state == self.runtime_state
            && session.runtime.paused == self.runtime_paused
            && session.runtime.error == self.runtime_error
            && session.runtime.pause_reasons.len() == self.pause_reasons_len
            && session.messages.len() == self.messages_len
            && session.command_queue.len() == self.command_queue_len
            && session.pending_deliveries_for_snapshot() == self.pending_deliveries
            && session.event_seq == self.event_seq
            && session.trajectory_version == self.trajectory_version
            && session.last_activity == self.last_activity
            && session.draft_message.is_some() == self.draft_message_present
            && session.pending_browser_message.is_some() == self.pending_browser_message_present
            && session.post_tool_side_effects.len() == self.post_tool_side_effects_len
    }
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
        let sessions: Vec<_> = app.chat.sessions.read().await.iter()
            .map(|(id, session)| (id.clone(), session.clone())).collect();
        for (chat_id, session) in sessions {
            schedule_idle_session(&app, chat_id, &session).await;
        }
    });
}

async fn schedule_idle_session(app: &AppState, chat_id: String, session: &Arc<AMutex<ChatSession>>) {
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
            let Some(live) = session.upgrade() else { return; };
            let deadline = {
                let live = live.lock().await;
                if live.closed { return; }
                if live.is_pending_wake_up() {
                    let until = live.wake_up_at.as_ref().and_then(|at| (*at - chrono::Utc::now()).to_std().ok());
                    until.map(|duration| tokio::time::Instant::now() + duration)
                } else {
                    live.is_idle_to_close().then(|| (live.last_activity + session_idle_timeout()).into())
                }
            };
            drop(live);
            let due = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = app.gcx.shutdown.cancelled() => return,
                _ = &mut changed => continue,
                _ = due => {},
            }
            let Some(live) = session.upgrade() else { return; };
            if !live.lock().await.is_idle_for_cleanup() {
                continue;
            }
            if cleanup_idle_session(app.clone(), &app.chat.sessions, &chat_id, live).await {
                let project_dir = get_project_dir_string(app.clone()).await;
                let payload = HookPayload::new(&HookEvent::SessionEnd, chat_id, project_dir);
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
    use crate::call_validation::{ChatContent, ChatMessage, ChatToolCall, ChatToolFunction};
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
        let task_dir = crate::tasks::storage::find_task_dir(app.gcx.clone(), &task).await.unwrap();
        let held_board = crate::tasks::board_lock::acquire_board(&task_dir).await.unwrap();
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
        app.chat.sessions.write().await.insert(chat.clone(), replacement);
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
        let config_dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            workspace.join("cache"),
            config_dir.path().to_path_buf(),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.to_path_buf()];
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        (app, config_dir)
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

        let (writer, path) = super::super::trajectories::hold_live_writer_for_test(&app, chat_id).await;
        assert!(!cleanup_idle_session(app.clone(), &app.chat.sessions, chat_id, session_arc.clone()).await);
        let reattached = get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id).await.unwrap();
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
        assert!(!cleanup_idle_session(app.clone(), &app.chat.sessions, chat_id, session_arc.clone()).await);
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
        assert!(restored.dropped_deliveries_for_snapshot().iter().any(|row| {
            row.id == delivery.id && row.status == refact_core::chat_types::DeliveryStatus::Unknown
        }));
    }

    #[test]
    fn cleanup_rechecks_pending_deliveries() {
        let mut session = make_session();
        session.last_activity =
            Instant::now() - session_idle_timeout() - std::time::Duration::from_secs(1);
        assert!(close_idle_session_for_cleanup(&mut session));
        let snapshot = CleanupRemovalSnapshot::capture(&session);
        let delivery = PendingDelivery::new(
            vec![ChatMessage::new("user".into(), "queued".into())],
            PushMode::WhenIdle,
            "test",
            false,
        );
        session.pending_deliveries.push_back(delivery.clone());
        assert!(!snapshot.still_matches(&session));
        session.pending_deliveries.clear();
        session.runner_pending_deliveries.push(delivery);
        assert!(!snapshot.still_matches(&session));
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
