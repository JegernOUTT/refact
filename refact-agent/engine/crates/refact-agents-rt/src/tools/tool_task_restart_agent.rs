use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;
use uuid::Uuid;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum, ContextFile};
use crate::chat::internal_roles::{event, EventSubkind};
use crate::chat::types::GoalSnapshotBudgetExt;
use crate::global_context::GlobalContext;
use crate::tasks::storage;
use crate::tasks::types::{BoardCard, StatusUpdate};
use crate::tools::task_tool_helpers::AGENT_ABORT_TIMEOUT;
use crate::tasks::assignment::{self, Assignment, AssignmentScope};
use crate::tools::tool_task_spawn_agent::{
    build_agent_thread_params, mark_card_agent_started, prepare_agent_worktree,
    resolve_agent_model, AcceptedAgentSource,
};
#[cfg(test)]
use crate::tools::tool_task_spawn_agent::restore_original_card_if_current_agent;
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::WorktreeMeta;
use refact_chat_api::ChatCommand;
use refact_runtime_api::CreateSessionRequest;

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UnknownToolAcknowledgement {
    previous_chat_id: String,
    pending_tool_call_ids: Vec<String>,
}

const UNKNOWN_TOOL_WARNING: &str = "Inspect the previous attempt's tool effects and the retained checkout before continuing. Do not assume these tools failed or had no effects, and do not blindly rerun them.";

struct RestartRecovery {
    old_chat: Option<String>,
    session: Option<Arc<AMutex<crate::chat::types::ChatSession>>>,
    attempt: Option<crate::tasks::admission::Attempt>,
    revision: Option<u64>,
    accepted_state: Option<Value>,
    previous_code_mode_enabled: Option<Option<bool>>,
    goal: Option<refact_chat_api::GoalSnapshot>,
    controls: Vec<ChatMessage>,
    stopped_state: Option<Value>,
    persisted: Option<(PathBuf, String)>,
    pre_session: Option<(crate::tasks::types::PreSessionFailure, PathBuf)>,
    unknown_tools: Option<UnknownToolAcknowledgement>,
}

async fn require_absent_worker_file(path: &Path) -> Result<(), String> {
    for dir in path
        .ancestors()
        .skip(1)
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        match tokio::fs::symlink_metadata(dir).await {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            _ => return Err("Previous worker trajectory directory cannot be verified".into()),
        }
    }
    match tokio::fs::symlink_metadata(path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(
            "Previous worker trajectory exists or is unavailable; inspect before restart".into(),
        ),
    }
}

impl RestartRecovery {
    async fn capture(
        app: &crate::app_state::AppState,
        source: &AcceptedAgentSource,
        task_id: &str,
        planner: &str,
        card: &BoardCard,
        force: bool,
        acknowledgement: Option<&UnknownToolAcknowledgement>,
    ) -> Result<Self, String> {
        let old_chat = card.agent_chat_id.clone();
        let session = match old_chat.as_deref() {
            Some(chat) => app.chat.sessions.read().await.get(chat).cloned(),
            None => None,
        };
        let attempt = match old_chat.as_deref() {
            Some(chat) => crate::tasks::admission::Attempt::capture_for_app(app, chat)?,
            None => None,
        };
        if attempt
            .as_ref()
            .is_some_and(|attempt| !attempt.belongs_to(app))
        {
            return Err(
                "Previous admission belongs to another runtime; force cannot replace it".into(),
            );
        }
        if old_chat
            .as_deref()
            .is_some_and(|chat| app.agent_executions.get(chat).is_some())
            && attempt.is_none()
        {
            return Err(
                "Previous execution has no matching board admission; force cannot acquire it"
                    .into(),
            );
        }
        if let Some(chat) = old_chat.as_deref() {
            crate::tasks::admission::Attempt::verify_restart_admission(
                app,
                chat,
                attempt.as_ref(),
                &crate::tasks::admission::board_scope(source.project(), planner),
            )?;
        }
        let mut persisted = None;
        let mut pre_session = None;
        let mut accepted_state = None;
        let (thread, messages, goal, revision, held, restored_pending, busy) = if let Some(
            session,
        ) = &session
        {
            let session = session.lock().await;
            if session.thread.task_meta.is_none() {
                return Err("Previous worker ID is occupied by an unbound live chat. Restart cannot stop or replace it, even with force; no changes were made.".into());
            }
            accepted_state = Some(Self::session_state(&session)?);
            let messages = session.try_active_history_with_accepted_controls()?;
            let interruption = session
                .runtime
                .interruption
                .as_ref()
                .map(|interruption| interruption.condition.as_str());
            let needs_tool_reconciliation =
                interruption == Some("needs_explicit_tool_reconciliation");
            (
                Some(session.thread.clone()),
                messages,
                session.goal.clone(),
                Some(session.trajectory_version),
                session.planner_paused()
                    || session.planner_pause_pending_tools
                    || !session.runtime.pause_reasons.is_empty()
                    || session.confirmation_paused_at.is_some()
                    || !session.pending_questions.is_empty()
                    || !session.approval_wrapper_calls.is_empty()
                    || session.pending_browser_message.is_some()
                    || matches!(
                        session.runtime.state,
                        refact_runtime_api::SessionState::WaitingIde
                    )
                    || (matches!(
                        session.runtime.state,
                        refact_runtime_api::SessionState::Paused
                            | refact_runtime_api::SessionState::WaitingUserInput
                            | refact_runtime_api::SessionState::Interrupted
                    ) && interruption != Some("needs_fresh_admission")
                        && !needs_tool_reconciliation)
                    || (acknowledgement.is_some() && Self::reconciliation_held(&session)),
                session.board_restored_pending_tools || needs_tool_reconciliation,
                Self::session_busy(&session)
                    || (acknowledgement.is_some()
                        && (session.draft_message.is_some()
                            || session.is_compressing
                            || !session.runtime.python_runs.is_empty())),
            )
        } else if let Some(chat) = old_chat.as_deref() {
            crate::chat::trajectories::validate_trajectory_id(chat)
                .map_err(|error| error.message)?;
            let task_dir = storage::find_task_dir(app.gcx.clone(), task_id).await?;
            let agent = card
                .assignee
                .as_deref()
                .ok_or("Previous agent identity missing")?;
            storage::validate_task_id(agent)?;
            let path = task_dir
                .join("trajectories/agents")
                .join(agent)
                .join(format!("{chat}.json"));
            let board = storage::load_board(app.gcx.clone(), task_id).await?;
            if let Some(failure) = board
                .pre_session_failures
                .get(&card.id)
                .filter(|failure| failure.chat_id == chat && failure.agent_id == agent)
            {
                if attempt.is_some()
                    || app.work_scheduler.snapshot().tickets.iter().any(|ticket| {
                        ticket.run.work == refact_work_core::WorkKey::trajectory(chat.to_owned())
                    })
                    || failure.planner_chat_id != planner
                    || failure.owner_epoch != board.owner_epoch
                    || board.owner_chat_id.as_deref() != Some(planner)
                    || board.card_claim(&card.id).is_some()
                    || board.card_attempt_generations.get(&card.id) != Some(&failure.generation)
                    || card.column != "failed"
                    || card.started_at.is_some()
                    || failure.branch != card.agent_branch
                    || failure.worktree_path != card.agent_worktree
                    || failure.worktree_name != card.agent_worktree_name
                {
                    return Err(
                        "Pre-session failure receipt does not match current planner/card/checkout"
                            .into(),
                    );
                }
                if card.agent_worktree.is_some()
                    || card.agent_worktree_name.is_some()
                    || card.agent_branch.is_some()
                {
                    let checkout =
                        get_worktree_meta_for_resume(app.gcx.clone(), source, task_id, card)
                            .await?;
                    if checkout.agent_id != card.assignee {
                        return Err(
                            "Failed setup's checkout does not belong to its original agent".into(),
                        );
                    }
                }
                require_absent_worker_file(&path).await?;
                pre_session = Some((failure.clone(), path));
                (None, Vec::new(), None, None, false, false, false)
            } else {
                for parent in path.ancestors().skip(1).take(3) {
                    let meta = tokio::fs::symlink_metadata(parent)
                        .await
                        .map_err(|error| format!("Previous trajectory unavailable; inspect the retained checkout: {error}"))?;
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        return Err("Previous trajectory directory is not canonical".into());
                    }
                }
                storage::require_regular_task_file(&path)
                    .await
                    .map_err(|error| format!("Previous trajectory unavailable; inspect the retained checkout: {error}"))?;
                let body = crate::coordination::board_bootstrap::read_bounded(
                    &path,
                    source.root(),
                    crate::file_activity::settings().max_work_history_bytes,
                )
                .await
                .map_err(|_| "Previous trajectory is unavailable or outside the accepted source")?;
                persisted = Some((path, crate::file_activity::digest_of(&body)));
                let value: Value =
                    serde_json::from_str(&body).map_err(|error| error.to_string())?;
                let thread: crate::chat::types::ThreadParams =
                    serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
                let messages: Vec<ChatMessage> = serde_json::from_value(value["messages"].clone())
                    .map_err(|error| error.to_string())?;
                let mut goal: Option<refact_chat_api::GoalSnapshot> = value
                    .get("goal")
                    .filter(|value| !value.is_null())
                    .map(|value| serde_json::from_value(value.clone()))
                    .transpose()
                    .map_err(|error| error.to_string())?;
                if let Some(ledger) = value.get("goal_ledger") {
                    let ledger: Vec<refact_chat_api::GoalLedgerEntry> =
                        serde_json::from_value(ledger.clone())
                            .map_err(|error| error.to_string())?;
                    if let Some(state) = refact_chat_api::reduce_goal_ledger(&ledger) {
                        let target = goal
                            .as_mut()
                            .ok_or("Previous goal ledger has no saved goal")?;
                        state.apply_to_snapshot(target);
                    }
                }
                let held = value
                    .get("pending_browser_decision")
                    .is_some_and(|value| !value.is_null())
                    || value.get("pending_questions").is_some_and(|value| {
                        !value.as_array().is_some_and(|items| items.is_empty())
                    })
                    || (acknowledgement.is_some() && Self::saved_reconciliation_held(&value));
                (Some(thread), messages, goal, None, held, false, false)
            }
        } else {
            return Err(
                "Previous card attempt identity is missing; inspect before restarting".into(),
            );
        };
        if let Some(thread) = &thread {
            let meta = thread
                .task_meta
                .as_ref()
                .ok_or("Previous task binding is missing")?;
            if thread.id != old_chat.as_deref().unwrap_or_default()
                || !matches!(meta.role.as_str(), "agent" | "agents")
                || meta.task_id != task_id
                || meta.card_id.as_deref() != Some(card.id.as_str())
                || meta.agent_id != card.assignee
                || meta.planner_chat_id.as_deref() != Some(planner)
                || thread.parent_id.as_deref() != Some(planner)
            {
                return Err("Previous runtime does not belong to this planner/card attempt".into());
            }
            let worktree = thread
                .worktree
                .as_ref()
                .ok_or("Previous checkout evidence is missing")?;
            if worktree.source_workspace_root != source.root()
                || card.agent_worktree_name.as_deref() != Some(worktree.id.as_str())
                || card
                    .agent_worktree
                    .as_deref()
                    .and_then(|path| dunce::canonicalize(path).ok())
                    .as_ref()
                    != Some(&worktree.root)
                || card.agent_branch != worktree.branch
            {
                return Err("Previous runtime checkout does not match the retained card".into());
            }
        }
        let active = refact_core::active_context::active_context(&messages)
            .map_err(|error| error.to_string())?;
        let mut pending = BTreeSet::new();
        let mut denied = false;
        for message in &active.messages {
            for call in message.tool_calls.iter().flatten() {
                pending.insert(call.id.as_str());
            }
            if matches!(message.role.as_str(), "tool" | "diff") {
                pending.remove(message.tool_call_id.as_str());
            }
            denied |= message.extra.get("event").is_some_and(|event| {
                event["subkind"] == "tool_decision"
                    && matches!(
                        event["payload"]["decision"].as_str(),
                        Some("reject" | "rejected")
                    )
            });
        }
        let old_approvals = old_chat.as_ref().is_some_and(|chat| {
            app.agent_approvals
                .list_for_parent(planner, crate::agents::approval::now_ms())
                .iter()
                .any(|approval| approval.child_work_id == format!("board:{chat}"))
        });
        let details = if pending.is_empty() {
            String::new()
        } else {
            format!(
                " Previous chat has unknown tool outcomes: {}.",
                json!({
                    "previous_chat_id": old_chat,
                    "pending_tool_call_ids": pending,
                })
            )
        };
        if held || denied || old_approvals {
            return Err(format!("Previous attempt has an independent pause, denial or approval; authorized reconciliation is required before restart. Acknowledging unknown tool outcomes does not clear those holds (pause={held}, denial={denied}, approval={old_approvals}).{details}"));
        }
        if acknowledgement.is_some() && (force || busy || attempt.is_some()) {
            return Err(format!("Cannot acknowledge unknown tool outcomes while previous work is live or the session is busy; no work will be stopped by acknowledgement.{details}"));
        }
        let unknown_tools = if pending.is_empty() {
            if acknowledgement.is_some() {
                return Err("No pending tool-call IDs to acknowledge for the previous attempt; inspect its current history before retrying".into());
            }
            if restored_pending {
                return Err("Previous worker has a restored pending-tool latch but no verifiable pending IDs; inspect before restarting".into());
            }
            None
        } else {
            let matches_pending = acknowledgement.is_some_and(|ack| {
                Some(ack.previous_chat_id.as_str()) == old_chat.as_deref()
                    && ack.pending_tool_call_ids.len() == pending.len()
                    && ack
                        .pending_tool_call_ids
                        .iter()
                        .map(String::as_str)
                        .collect::<BTreeSet<_>>()
                        == pending
                    && !pending.contains("")
            });
            if !matches_pending {
                return Err(format!("Cannot restart with an unknown tool outcome.{details} Inspect that chat and the retained checkout, then, if appropriate, use mode=resume without force and pass the exact JSON object above as acknowledge_unknown_tools. No old request will be replayed or rebound."));
            }
            Some(UnknownToolAcknowledgement {
                previous_chat_id: old_chat.clone().ok_or("Previous worker chat missing")?,
                pending_tool_call_ids: pending.into_iter().map(str::to_owned).collect(),
            })
        };
        if goal.is_none() && active.messages.iter().any(|message| message.role == "goal") {
            return Err("Previous goal has no authoritative usage snapshot; restart cannot reset its budget".into());
        }
        if let Some(base) = active
            .messages
            .iter()
            .rev()
            .find(|message| message.role == "goal")
        {
            let _: refact_chat_api::GoalBudget = serde_json::from_value(
                base.extra
                    .get("goal")
                    .and_then(|meta| meta.get("budget"))
                    .cloned()
                    .ok_or("Previous goal budget evidence is missing")?,
            )
            .map_err(|_| "Previous goal budget evidence is invalid")?;
        }
        let goal =
            crate::chat::goal_snapshot_from_messages(&active.messages, goal.as_ref()).or(goal);
        if active.messages.iter().any(|message| message.role == "goal") && goal.is_none() {
            return Err("Previous goal state cannot be established; inspect before restart".into());
        }
        if goal.as_ref().is_some_and(|goal| {
            !goal.active
                || goal.status != refact_chat_api::GoalStatus::Active
                || goal.snoozed_until_ms.is_some()
                || goal.wait.is_some()
                || goal
                    .goal_budget_exhaustion_status_at(crate::agents::approval::now_ms())
                    .is_some()
        }) {
            return Err("Previous goal is held or exhausted; restart cannot clear its pause or finite budget".into());
        }
        if (busy || attempt.is_some()) && !force {
            return Err(
                "Previous attempt has live owned work; use force=true to stop it before restart"
                    .into(),
            );
        }
        if busy && attempt.is_none() {
            return Err(
                "Previous busy session has no owned board admission; force cannot stop it".into(),
            );
        }
        let controls = active
            .messages
            .into_iter()
            .filter(|message| {
                message.role == "goal"
                    || (message.role == "event"
                        && message
                            .extra
                            .get("event")
                            .is_some_and(|event| event["subkind"] == "goal_delta"))
            })
            .collect();
        Ok(Self {
            old_chat,
            session,
            attempt,
            revision,
            accepted_state,
            previous_code_mode_enabled: thread.map(|thread| thread.code_mode_enabled),
            goal,
            controls,
            stopped_state: None,
            persisted,
            pre_session,
            unknown_tools,
        })
    }

    async fn stop(
        &mut self,
        app: &crate::app_state::AppState,
        source: &AcceptedAgentSource,
        task_id: &str,
        planner: &str,
        original: &BoardCard,
    ) -> Result<(), String> {
        let current_attempt = match self.old_chat.as_deref() {
            Some(chat) => crate::tasks::admission::Attempt::capture_for_app(app, chat)?,
            None => None,
        };
        if match (&self.attempt, &current_attempt) {
            (Some(expected), Some(current)) => !expected.same_attempt(current),
            (None, None) => false,
            _ => true,
        } {
            return Err("Previous admission changed before stop; checkout retained".into());
        }
        if let Some(chat) = self.old_chat.as_deref() {
            crate::tasks::admission::Attempt::verify_restart_admission(
                app,
                chat,
                self.attempt.as_ref(),
                &crate::tasks::admission::board_scope(source.project(), planner),
            )?;
        }
        if let Some(attempt) = &self.attempt {
            if !attempt.belongs_to(app) {
                return Err("Previous admission changed before stop; checkout retained".into());
            }
            attempt.cancel_setup_and_wait(AGENT_ABORT_TIMEOUT).await?;
        }
        let Some(chat) = self.old_chat.as_deref() else {
            return Ok(());
        };
        let _transition = self
            .session
            .as_ref()
            .map(crate::chat::worktree_lifecycle::try_transition_lock)
            .transpose()?;
        let sessions = app.chat.sessions.read().await;
        match (&self.session, sessions.get(chat)) {
            (Some(expected), Some(current)) if Arc::ptr_eq(expected, current) => {
                let mut session = expected.lock().await;
                if Some(session.trajectory_version) != self.revision
                    || Some(Self::session_state(&session)?) != self.accepted_state
                {
                    return Err("Previous trajectory changed before stop; inspect again".into());
                }
                if self.unknown_tools.is_some() {
                    // No turn is live. Seal the retired session without aborting
                    // a turn or synthesizing tool results in the predecessor.
                    let interruption = session.runtime.interruption.clone();
                    session.close_event_channel();
                    session.runtime.interruption = interruption;
                    self.stopped_state = Some(Self::session_state(&session)?);
                } else {
                    session.abort_stream();
                    session.close_event_channel();
                }
                session.queue_notify.notify_waiters();
            }
            (None, None) => {}
            _ => return Err("Previous live session changed; checkout retained".into()),
        }
        drop(sessions);
        let stopped = async {
            let changes = match &self.session {
                Some(session) => session.lock().await.state_changed.clone(),
                None => std::sync::Arc::new(tokio::sync::Notify::new()),
            };
            loop {
                let changed = changes.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let session_busy = if let Some(session) = &self.session {
                    let session = session.lock().await;
                    Self::session_busy(&session)
                        || session
                            .queue_processor_running
                            .load(std::sync::atomic::Ordering::SeqCst)
                } else {
                    false
                };
                let busy_execution = app
                    .agent_executions
                    .get(chat)
                    .filter(|execution| execution.active_operations() > 0);
                if !session_busy && busy_execution.is_none() {
                    return Ok(());
                }
                let drained = async {
                    if let Some(execution) = busy_execution {
                        execution.operations_drained().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                };
                tokio::select! {
                    _ = app.gcx.shutdown.cancelled() => return Err("Previous operation drain interrupted by engine shutdown".to_owned()),
                    _ = changed => {},
                    _ = drained => {},
                }
            }
        };
        tokio::time::timeout(AGENT_ABORT_TIMEOUT, stopped)
            .await
            .map_err(|_| {
                "Previous operation did not stop; checkout and ownership retained".to_string()
            })??;
        if let Some(attempt) = &self.attempt {
            attempt.end();
        }
        crate::tasks::admission::Attempt::verify_restart_admission(
            app,
            chat,
            None,
            &crate::tasks::admission::board_scope(source.project(), planner),
        )?;
        if let Some(expected) = &self.session {
            let final_recovery = Self::capture(
                app,
                source,
                task_id,
                planner,
                original,
                self.unknown_tools.is_none(),
                self.unknown_tools.as_ref(),
            )
            .await?;
            if final_recovery.attempt.is_some()
                || !final_recovery
                    .session
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(expected, current))
            {
                return Err("Previous session replaced during stop; checkout retained".into());
            }
            if self.unknown_tools.is_some() && final_recovery.accepted_state != self.stopped_state {
                return Err(
                    "Previous attempt changed during reconciliation; inspect before retrying"
                        .into(),
                );
            }
            self.goal = final_recovery.goal;
            self.controls = final_recovery.controls;
            self.stopped_state = final_recovery.accepted_state;
        }
        Ok(())
    }

    fn saved_reconciliation_held(trajectory: &Value) -> bool {
        ["waiting_for_card_ids", "pending_deliveries"]
            .iter()
            .any(|key| {
                trajectory
                    .get(*key)
                    .is_some_and(|value| !value.as_array().is_some_and(|items| items.is_empty()))
            })
            || trajectory
                .get("wake_up_at")
                .is_some_and(|value| !value.is_null())
            || trajectory
                .get("goal_verification_blocked_until_ms")
                .is_some_and(|value| {
                    !value.is_null()
                        && value
                            .as_u64()
                            .is_none_or(|until| until > crate::agents::approval::now_ms())
                })
            || trajectory.get("recovery").is_some_and(|value| {
                !value.is_null()
                    && !matches!(value["state"].as_str(), Some("succeeded" | "cancelled"))
            })
    }

    fn reconciliation_held(session: &crate::chat::types::ChatSession) -> bool {
        use refact_core::recovery::RecoveryState;
        session.runtime.paused
            || session.wake_up_at.is_some()
            || !session.waiting_for_card_ids.is_empty()
            || !session.pending_deliveries.is_empty()
            || !session.runtime.python_approvals.is_empty()
            || !session.runtime.accepted_tool_ids.is_empty()
            || !session.runtime.auto_approved_tool_ids.is_empty()
            || session.paused_tool_binding.is_some()
            || session
                .goal_verification_blocked_until_ms
                .is_some_and(|until| until > crate::agents::approval::now_ms())
            || session.runtime.recovery.as_ref().is_some_and(|recovery| {
                !matches!(
                    recovery.state,
                    RecoveryState::Succeeded | RecoveryState::Cancelled
                )
            })
    }

    fn unknown_tool_handoff(&self) -> Option<Value> {
        self.unknown_tools.as_ref().map(|ack| {
            json!({
                "previous_chat_id": ack.previous_chat_id,
                "pending_tool_call_ids": ack.pending_tool_call_ids,
                "outcome": "unknown",
                "replayed": false,
                "warning": UNKNOWN_TOOL_WARNING,
            })
        })
    }

    // The queue processor also waits on an empty queue between turns. Its
    // presence is not active work; stop() still joins it after sealing the chat.
    fn session_busy(session: &crate::chat::types::ChatSession) -> bool {
        session.turn_depth > 0
            || session.commands_taken > 0
            || !session.command_queue.is_empty()
            || session
                .native_commands_in_flight
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
            || session.has_runner_lease()
            || session.is_pending_wake_up()
            || matches!(
                session.runtime.state,
                refact_runtime_api::SessionState::Generating
                    | refact_runtime_api::SessionState::ExecutingTools
            )
    }

    fn session_state(session: &crate::chat::types::ChatSession) -> Result<Value, String> {
        serde_json::to_value((
            &session.thread,
            &session.messages,
            &session.goal,
            session.planner_pause_revision,
            session.board_restored_pending_tools,
            session.trajectory_version,
            session.closed,
            &session.runtime.pause_reasons,
            &session.pending_questions,
            session.confirmation_paused_at.as_ref().map(|(_, ids)| ids),
            &session.draft_message,
            session.runtime.state,
            &session.approval_wrapper_calls,
            session.pending_browser_message.is_some(),
            Self::session_busy(session),
            (
                &session.runtime.interruption,
                session.planner_pause_pending_tools,
                session.planner_paused(),
                Self::reconciliation_held(session),
                session.is_compressing,
                &session.runtime.python_runs,
            ),
        ))
        .map_err(|error| error.to_string())
    }

    async fn validate_stopped(
        &self,
        app: &crate::app_state::AppState,
        planner: &str,
    ) -> Result<(), String> {
        let Some(chat) = self.old_chat.as_deref() else {
            return Ok(());
        };
        let _transition = self
            .session
            .as_ref()
            .map(crate::chat::worktree_lifecycle::try_transition_lock)
            .transpose()?;
        let current = app.chat.sessions.read().await.get(chat).cloned();
        match (&self.session, current) {
            (Some(expected), Some(current)) if Arc::ptr_eq(expected, &current) => {
                if Some(Self::session_state(&*current.lock().await)?) != self.stopped_state {
                    return Err(
                        "Previous attempt changed while queued; inspect before retry".into(),
                    );
                }
            }
            (None, None) => {}
            _ => return Err("Previous session replaced while queued".into()),
        }
        if let Some((path, digest)) = &self.persisted {
            storage::require_regular_task_file(path).await?;
            let body = crate::coordination::board_bootstrap::read_bounded(
                path,
                path.parent().ok_or("Previous trajectory parent missing")?,
                crate::file_activity::settings().max_work_history_bytes,
            )
            .await
            .map_err(|_| "Previous trajectory changed while queued")?;
            if crate::file_activity::digest_of(&body) != *digest {
                return Err("Previous saved trajectory changed while queued".into());
            }
        }
        if let Some((_, path)) = &self.pre_session {
            require_absent_worker_file(path).await?;
        }
        if crate::tasks::admission::Attempt::capture_for_app(app, chat)?.is_some()
            || app.agent_executions.get(chat).is_some()
            || app.work_scheduler.snapshot().tickets.iter().any(|ticket| {
                ticket.run.work == refact_work_core::WorkKey::trajectory(chat.to_owned())
            })
        {
            return Err("Previous attempt reacquired ownership while queued".into());
        }
        if app
            .agent_approvals
            .list_for_parent(planner, crate::agents::approval::now_ms())
            .iter()
            .any(|approval| approval.child_work_id == format!("board:{chat}"))
        {
            return Err("Previous approval appeared while queued; inspect before retry".into());
        }
        Ok(())
    }

    fn seed_controls(&self, chat: &str) -> Result<Vec<ChatMessage>, String> {
        let mut controls = self.controls.clone();
        let mut ids = std::collections::HashSet::new();
        controls.retain(|message| ids.insert(message.message_id.clone()));
        if let Some(goal) = &self.goal {
            if goal
                .goal_budget_exhaustion_status_at(crate::agents::approval::now_ms())
                .is_some()
            {
                return Err(
                    "Previous finite goal budget is exhausted; restart cannot reset it".into(),
                );
            }
            let base = controls
                .iter_mut()
                .rev()
                .find(|message| message.role == "goal")
                .ok_or("Previous goal control history is unavailable")?;
            let meta = base
                .extra
                .get_mut("goal")
                .ok_or("Previous goal metadata is unavailable")?;
            let snapshot = serde_json::to_value(goal).map_err(|error| error.to_string())?;
            for field in [
                "active", "status", "budget", "progress", "attempts", "events", "criteria",
            ] {
                meta[field] = snapshot[field].clone();
            }
            meta["owner"] = json!({"kind": "chat", "id": chat});
        }
        Ok(controls)
    }
}

async fn validate_restart_planner(
    app: &crate::app_state::AppState,
    task_id: &str,
    planner: &str,
    source: &AcceptedAgentSource,
) -> Result<(), String> {
    source.validate_task(app.gcx.clone(), task_id).await?;
    let board = storage::load_board(app.gcx.clone(), task_id).await?;
    board.require_owner(planner)?;
    let meta = storage::load_task_meta(app.gcx.clone(), task_id).await?;
    if !matches!(
        meta.status,
        crate::tasks::types::TaskStatus::Active | crate::tasks::types::TaskStatus::Planning
    ) {
        return Err("Task is paused or terminal; restart is not a resume control".into());
    }
    let task_dir = storage::find_task_dir(app.gcx.clone(), task_id).await?;
    let goal_path = task_dir.join("goal.json");
    if goal_path.exists() {
        storage::require_regular_task_file(&goal_path).await?;
        let body = crate::coordination::board_bootstrap::read_bounded(
            &goal_path,
            &task_dir,
            crate::file_activity::settings().max_work_history_bytes,
        )
        .await
        .map_err(|_| "Canonical task goal unavailable")?;
        let record: crate::tasks::goal::TaskGoalRecord =
            serde_json::from_str(&body).map_err(|error| error.to_string())?;
        if record.snapshot(task_id).is_some_and(|goal| {
            !goal.active
                || goal.status != refact_chat_api::GoalStatus::Active
                || goal.snoozed_until_ms.is_some()
                || goal.wait.is_some()
                || goal
                    .goal_budget_exhaustion_status_at(crate::agents::approval::now_ms())
                    .is_some()
        }) {
            return Err("Canonical task goal is held; restart cannot resume it".into());
        }
    }
    let planner = app
        .chat
        .sessions
        .read()
        .await
        .get(planner)
        .cloned()
        .ok_or("Current planner session is unavailable")?;
    let planner = planner.lock().await;
    if planner.closed
        || planner.planner_paused()
        || planner.runtime.paused
        || !planner.runtime.pause_reasons.is_empty()
        || !planner
            .thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| meta.role == "planner" && meta.task_id == task_id)
        || crate::coordination::scope::session_source_root(&planner).as_deref()
            != Some(source.root())
        || planner.goal.as_ref().is_some_and(|goal| {
            !goal.active
                || goal.status != refact_chat_api::GoalStatus::Active
                || goal.snoozed_until_ms.is_some()
                || goal.wait.is_some()
                || goal
                    .goal_budget_exhaustion_status_at(crate::agents::approval::now_ms())
                    .is_some()
        })
    {
        return Err("Current owning planner is held or its project binding changed".into());
    }
    Ok(())
}

fn context_file_message(context_files: Vec<ContextFile>) -> ChatMessage {
    ChatMessage {
        role: "context_file".to_string(),
        content: ChatContent::ContextFiles(context_files),
        tool_call_id: "initial_files".to_string(),
        ..Default::default()
    }
}

async fn cleanup_old_worktree(
    gcx: Arc<GlobalContext>,
    scopes: Arc<crate::tool_jobs::scope::ScopeCoordinator>,
    source: &AcceptedAgentSource,
    agent_worktree_name: Option<&str>,
    agent_worktree: Option<&str>,
    agent_branch: Option<&str>,
) {
    let cleanup = async {
        source.validate(gcx.clone()).await?;
        let name = agent_worktree_name.ok_or("Previous worktree registration is missing")?;
        let service =
            WorktreeService::new_async(gcx.cache_dir.clone(), source.root().to_path_buf()).await?;
        let service = crate::worktrees::service::fenced_service(service, scopes);
        let registered = service.get_worktree(name).await?;
        if registered.meta.branch.as_deref() != agent_branch
            || agent_worktree
                .and_then(|path| dunce::canonicalize(path).ok())
                .as_ref()
                != Some(&registered.meta.root)
        {
            return Err("Previous worktree identity changed".to_string());
        }
        service.delete_worktree(name, true, true).await.map(|_| ())
    }
    .await;
    if let Err(error) = cleanup {
        tracing::warn!(%error, "Previous task-agent worktree retained; reconciliation required");
    }
}

async fn fresh_restart_diff_report(
    card: &BoardCard,
    force: bool,
) -> Result<Option<String>, String> {
    if card.agent_worktree.is_none()
        && card.agent_worktree_name.is_none()
        && card.agent_branch.is_none()
    {
        return Ok(None);
    }
    let capture = match card.agent_worktree.as_deref() {
        Some(worktree) => {
            crate::chat::task_agent_monitor::capture_failed_agent_diff(
                worktree,
                card.base_commit.as_deref(),
                card.base_branch.as_deref(),
            )
            .await
        }
        None => Err("Previous worktree path is missing".to_string()),
    };
    match capture {
        Ok(diff) => Ok(Some(format!("Fresh restart: previous worktree diff captured.{diff}"))),
        Err(error) if force => Ok(Some(format!(
            "Fresh restart forced; no diff captured: {error}"
        ))),
        Err(error) => Err(format!(
            "Fresh restart refused: {error}. Previous worktree retained; use force=true to restart without capturing its diff."
        )),
    }
}

async fn restore_card_after_restart_failure(
    gcx: Arc<GlobalContext>,
    source: &AcceptedAgentSource,
    task_id: &str,
    original_card: BoardCard,
    guard_chat_id: String,
    status_update: Option<String>,
) {
    if let Err(error) = source.task_binding(task_id) {
        tracing::warn!(%error, "Restart rollback binding refused");
        return;
    }
    if let Err(error) = source
        .reconcile(
            gcx,
            true,
            status_update.as_deref().unwrap_or("Restart setup failed"),
        )
        .await
    {
        tracing::warn!(%error, card_id = %original_card.id, %guard_chat_id,
            "Restart claim retained for owning-planner attention");
    }
}

fn mark_card_restarted_fresh(
    card: &mut BoardCard,
    new_agent_id: &str,
    new_agent_chat_id: &str,
    worktree_branch: Option<String>,
    worktree_path: Option<String>,
    worktree_name: Option<String>,
) {
    if let Some(prev_report) = card.final_report.take() {
        let preview: String = prev_report.chars().take(300).collect();
        card.status_updates.push(StatusUpdate {
            timestamp: Utc::now().to_rfc3339(),
            message: format!("Previous failure: {}", preview),
        });
    }
    card.final_report_structured = None;
    card.column = "doing".to_string();
    card.completed_at = None;
    mark_card_agent_started(
        card,
        new_agent_id,
        new_agent_chat_id,
        worktree_branch,
        worktree_path,
        worktree_name,
    );
    card.status_updates.last_mut().map(|u| {
        u.message = "Fresh restart: checkout linked; preparing worker session".to_string();
    });
}

fn mark_card_restarted_resume(card: &mut BoardCard, new_agent_id: &str, new_agent_chat_id: &str) {
    if let Some(prev_report) = card.final_report.take() {
        let preview: String = prev_report.chars().take(300).collect();
        card.status_updates.push(StatusUpdate {
            timestamp: Utc::now().to_rfc3339(),
            message: format!("Previous failure: {}", preview),
        });
    }
    card.final_report_structured = None;
    card.column = "doing".to_string();
    card.completed_at = None;
    card.assignee = Some(new_agent_id.to_string());
    card.agent_chat_id = Some(new_agent_chat_id.to_string());
    card.started_at = None;
    card.status_updates.push(StatusUpdate {
        timestamp: Utc::now().to_rfc3339(),
        message: "Resume restart: new agent attached to existing worktree".to_string(),
    });
}

fn ensure_restart_source_current(card: &BoardCard, original: &BoardCard) -> Result<(), String> {
    if card.column == original.column
        && card.assignee == original.assignee
        && card.agent_chat_id == original.agent_chat_id
        && card.agent_branch == original.agent_branch
        && card.agent_worktree == original.agent_worktree
        && card.agent_worktree_name == original.agent_worktree_name
        && card.paused_at == original.paused_at
        && card.paused_by == original.paused_by
        && card.instructions == original.instructions
        && card.depends_on == original.depends_on
        && card.base_branch == original.base_branch
        && card.base_commit == original.base_commit
        && card.target_files == original.target_files
        && card.scope_guard_mode == original.scope_guard_mode
        && card.started_at == original.started_at
        && card.title == original.title
    {
        return Ok(());
    }
    Err(format!(
        "Card {} changed while restart was preparing; expected column={}, assignee={}, agent_chat_id={}, found column={}, assignee={}, agent_chat_id={}. Run check_agents and retry.",
        original.id,
        original.column,
        original.assignee.as_deref().unwrap_or("none"),
        original.agent_chat_id.as_deref().unwrap_or("none"),
        card.column,
        card.assignee.as_deref().unwrap_or("none"),
        card.agent_chat_id.as_deref().unwrap_or("none")
    ))
}

async fn claim_restart(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    original: &BoardCard,
    agent_id: &str,
    agent_chat_id: &str,
    mode: &str,
    expected_failure: Option<&crate::tasks::types::PreSessionFailure>,
    source: Option<&AcceptedAgentSource>,
) -> Result<BoardCard, String> {
    let original = original.clone();
    let agent_id = agent_id.to_string();
    let agent_chat_id = agent_chat_id.to_string();
    let mode = mode.to_string();
    let (board, queued) = storage::update_board_atomic(gcx, task_id, move |board| {
        if let Some(expected) = expected_failure {
            if board.pre_session_failures.get(&original.id) != Some(expected)
                || board.card_attempt_generations.get(&original.id) != Some(&expected.generation)
                || board.owner_epoch != expected.owner_epoch
                || board.owner_chat_id.as_ref() != Some(&expected.planner_chat_id)
            {
                return Err("Pre-session setup claim changed before restart".into());
            }
        }
        if board.card_claim(&original.id).is_some() {
            return Err(
                "Card claim changed before restart; inspect and release only the owned claim"
                    .into(),
            );
        }
        board
            .dependency_gate(&original.id)
            .map_err(storage::violation_error)?;
        let card = board
            .get_card_mut(&original.id)
            .ok_or("restart card removed")?;
        ensure_restart_source_current(card, &original)?;
        if card.paused_at.is_some() || card.paused_by.is_some() {
            return Err("Card is paused; restart cannot clear the pause".into());
        }
        card.column = "doing".into();
        card.assignee = Some(agent_id);
        card.agent_chat_id = Some(agent_chat_id);
        card.started_at = None;
        card.status_updates.push(StatusUpdate {
            timestamp: Utc::now().to_rfc3339(),
            message: if card.agent_worktree.is_some() {
                format!("Agent restart queued (mode={mode}); previous checkout retained")
            } else {
                format!("Agent restart queued (mode={mode}); no previous linked checkout")
            },
        });
        Ok(Some(card.clone()))
    })
    .await?;
    if let Some(source) = source {
        source.record_pre_session(&board);
    }
    queued.ok_or_else(|| "restart claim returned no card".into())
}

async fn get_worktree_meta_for_resume(
    gcx: Arc<GlobalContext>,
    source: &AcceptedAgentSource,
    task_id: &str,
    card: &BoardCard,
) -> Result<WorktreeMeta, String> {
    let wt_name = card.agent_worktree_name.as_deref().ok_or_else(|| {
        format!(
            "Card {} has no retained worktree (agent_worktree_name is missing). Use mode=fresh to create a new worktree.",
            card.id
        )
    })?;
    let wt_path = card
        .agent_worktree
        .as_deref()
        .ok_or("Retained worktree path is missing")?;
    if !Path::new(wt_path).exists() {
        return Err(format!(
            "Retained worktree path '{}' for card {} no longer exists. Use mode=fresh to create a new worktree.",
            wt_path, card.id
        ));
    }
    let cache_dir = gcx.cache_dir.clone();
    source.validate(gcx.clone()).await?;
    let service = WorktreeService::new_async(cache_dir, source.root().to_path_buf()).await?;
    let view = service.get_worktree(wt_name).await.map_err(|e| {
        format!(
            "Retained worktree '{}' is no longer registered: {}. Use mode=fresh.",
            wt_name, e
        )
    })?;
    if !view.meta.root.exists() {
        return Err(format!(
            "Retained worktree root '{}' no longer exists on disk. Use mode=fresh.",
            view.meta.root.display()
        ));
    }
    if view.meta.task_id.as_deref() != Some(task_id)
        || view.meta.card_id.as_deref() != Some(card.id.as_str())
        || card.agent_branch != view.meta.branch
        || dunce::canonicalize(wt_path).ok().as_ref() != Some(&view.meta.root)
        || view.meta.kind != "task_agent"
        || view.meta.source_workspace_root != source.root()
        || card.assignee.is_none()
        || view.meta.agent_id != card.assignee
        || !view.references.iter().any(|reference| {
            reference.kind == "task_agent"
                && reference.agent_id == card.assignee
                && reference.chat_id.is_some()
                && reference.chat_id == card.agent_chat_id
                && reference.task_id == view.meta.task_id
                && reference.card_id == view.meta.card_id
        })
    {
        return Err("Retained worktree identity does not match the restarted card".into());
    }
    service.validate_worktree_meta_strict(&view.meta).await
}

async fn rollback_resumed_checkout(
    gcx: Arc<GlobalContext>,
    source: &AcceptedAgentSource,
    task_id: &str,
    planner: &str,
    original: &BoardCard,
    service: &WorktreeService,
    rebound: &WorktreeMeta,
    new_chat: &str,
    old_agent: &str,
    old_chat: &str,
    error: String,
) -> Result<String, String> {
    source
        .reconcile(gcx.clone(), true, &error)
        .await
        .map_err(|reason| {
            format!("{error}; replacement claim changed before rollback: {reason}")
        })?;
    let board = storage::load_board(gcx, task_id).await?;
    board.require_owner(planner)?;
    ensure_restart_source_current(
        board.get_card(&original.id).ok_or("Restart card removed")?,
        original,
    )?;
    service
        .rebind_task_agent_attempt(rebound, new_chat, old_agent, old_chat)
        .await
        .map_err(|reason| format!("{error}; checkout ownership rollback failed: {reason}"))?;
    Err(error)
}

pub struct ToolTaskRestartAgent;

impl ToolTaskRestartAgent {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for ToolTaskRestartAgent {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "restart_agent".to_string(),
            display_name: "Task Restart Agent".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: String::new(),
            },
            experimental: false,
            allow_parallel: false,
            description: "Explicit owning-planner restart of a failed or interrupted task-card attempt through scheduler admission. mode=resume creates a NEW agent/chat on the SAME card and retained dirty worktree; it does not continue the old chat or replay its tools/approvals. mode=fresh (default) replaces the checkout after successful setup. Paused goals/cards and old approvals require their own authorized resolution. An owning planner may explicitly acknowledge unknown tool outcomes only for an idle predecessor with mode=resume and without force. Force only permits stopping actually live owned work.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "card_id": {
                        "type": "string",
                        "description": "Card ID to restart"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["fresh", "resume"],
                        "description": "Restart mode: 'fresh' (default) deletes the old worktree and creates a new one; 'resume' reuses the retained worktree from the previous run."
                    },
                    "force": {
                        "type": "boolean",
                        "description": "If true, allow restarting an active agent (aborts it first) and allow a fresh restart when the previous worktree diff cannot be captured, recording the capture failure."
                    },
                    "expected_previous_chat_id": {
                        "type": "string", "minLength": 1,
                        "description": "Only resume this specific interrupted Doing worker, without force or unconfirmed tools."
                    },
                    "acknowledge_unknown_tools": {
                        "type": "object",
                        "description": "Only for mode=resume without force. After inspecting the previous chat and retained checkout, acknowledge the exact pending call ID set reported by restart_agent. Outcomes remain unknown and old tools are never replayed.",
                        "properties": {
                            "previous_chat_id": { "type": "string", "minLength": 1 },
                            "pending_tool_call_ids": {
                                "type": "array", "minItems": 1, "uniqueItems": true,
                                "items": { "type": "string", "minLength": 1 }
                            }
                        },
                        "required": ["previous_chat_id", "pending_tool_call_ids"],
                        "additionalProperties": false
                    },
                    "suggested_steps": {
                        "type": "integer",
                        "description": "Suggested step budget for the agent (default: 30)."
                    },
                    "files_to_open": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of file paths to open immediately when the agent starts."
                    }
                },
                "required": ["card_id"]
            }),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let ccx_lock = ccx.lock().await;
        let is_planner = ccx_lock
            .task_meta
            .as_ref()
            .map(|m| m.role == "planner")
            .unwrap_or(false);
        if !is_planner {
            return Err("restart_agent can only be called by the task planner.".to_string());
        }
        let task_id = ccx_lock
            .task_meta
            .as_ref()
            .map(|m| m.task_id.clone())
            .unwrap_or_default();
        let planner_chat_id = ccx_lock
            .task_meta
            .as_ref()
            .and_then(|m| m.planner_chat_id.clone())
            .unwrap_or_else(|| ccx_lock.chat_id.clone());
        let current_chat_id = ccx_lock.chat_id.clone();
        if planner_chat_id != current_chat_id {
            return Err("restart_agent requires the current bound planner, not a delegated planner identity".into());
        }
        let root_chat_id = ccx_lock.root_chat_id.clone();
        let depth = ccx_lock.subchat_depth;
        let planner_worktree = ccx_lock.execution_scope_worktree();
        let app = ccx_lock.app.clone();
        let current_model = ccx_lock.current_model.clone();
        let gcx = ccx_lock.app.gcx.clone();
        drop(ccx_lock);

        let card_id = args
            .get("card_id")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'card_id'")?;
        let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("fresh");
        if mode != "fresh" && mode != "resume" {
            return Err(format!(
                "Invalid mode '{}', must be 'fresh' or 'resume'",
                mode
            ));
        }
        let force = args
            .get("force")
            .and_then(refact_tool_api::coerce_bool)
            .unwrap_or(false);
        let acknowledgement: Option<UnknownToolAcknowledgement> = args
            .get("acknowledge_unknown_tools")
            .map(|value| {
                serde_json::from_value(value.clone())
                    .map_err(|error| format!("Invalid acknowledge_unknown_tools: {error}"))
            })
            .transpose()?;
        if acknowledgement.is_some() && (mode != "resume" || force) {
            return Err("acknowledge_unknown_tools requires mode=resume and no force; it cannot stop live work or replace the retained checkout".into());
        }
        let suggested_steps: usize = match args
            .get("suggested_steps")
            .or_else(|| args.get("max_steps"))
        {
            Some(Value::String(s)) => s.parse().unwrap_or(30),
            Some(Value::Number(n)) => n.as_u64().unwrap_or(30) as usize,
            _ => 30,
        };
        let suggested_steps = suggested_steps.min(50).max(1);
        let files_to_open: Vec<String> = args
            .get("files_to_open")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let source_root = planner_worktree
            .as_ref()
            .map(|w| w.source_workspace_root.clone())
            .or(crate::files_correction::get_active_project_path(gcx.clone()).await)
            .ok_or("No active project for restarted agent")?;
        let source =
            AcceptedAgentSource::capture(gcx.clone(), &source_root, planner_worktree.as_ref())
                .await?
                .bind_task(gcx.clone(), &task_id)
                .await?;
        let binding = source.task_binding(&task_id)?.clone();
        binding
            .scope(async {
                validate_restart_planner(&app, &task_id, &current_chat_id, &source).await?;
                let task_meta = storage::load_task_meta(gcx.clone(), &task_id).await?;
                let model = resolve_agent_model(gcx.clone(), &current_model).await?;
                crate::tools::task_tool_helpers::preflight_agent_model(gcx.clone(), &model).await?;

                let board = storage::load_board(gcx.clone(), &task_id).await?;
                let card = board
                    .get_card(card_id)
                    .ok_or_else(|| format!("Card {} not found", card_id))?;
                if let Some(expected) = args.get("expected_previous_chat_id") {
                    if mode != "resume" || force || acknowledgement.is_some()
                        || expected.as_str().is_none_or(|id| id.is_empty() || card.agent_chat_id.as_deref() != Some(id))
                        || card.column != "doing" || card.started_at.is_none() || card.completed_at.is_some()
                        || card.ab_variants.is_some() || !card.team_members.is_empty()
                    {
                        return Err("Interrupted worker changed; inspect the current card before resuming".into());
                    }
                }
                if board.card_claim(card_id).is_some() {
                    return Err("Card has an existing claimant; its owning claimant must explicitly release it before restart".into());
                }
                if card
                    .ab_variants
                    .as_ref()
                    .is_some_and(|variants| variants.winner.is_none())
                {
                    return Err(
                        "Pick or cancel the A/B variants before restarting this card".into(),
                    );
                }
                match card.column.as_str() {
                    "done" => {
                        return Err(format!(
                            "Card {} is already done and cannot be restarted.",
                            card_id
                        ))
                    }
                    "planned" => {
                        return Err(format!(
                "Card {} is in 'planned' column. Use spawn_agent to start it for the first time.",
                card_id
            ))
                    }
                    "failed" => {}
                    "doing" => {}
                    other => {
                        return Err(format!(
                            "Card {} is in unexpected column '{}'",
                            card_id, other
                        ))
                    }
                }
                board
                    .dependency_gate(card_id)
                    .map_err(storage::violation_error)?;
                if card.paused_at.is_some() || card.paused_by.is_some() {
                    return Err(
                        "Card is paused; use its authorized resume control before restarting"
                            .into(),
                    );
                }
                let mut recovery = RestartRecovery::capture(
                    &app,
                    &source,
                    &task_id,
                    &planner_chat_id,
                    card,
                    force,
                    acknowledgement.as_ref(),
                )
                .await?;
                if args.contains_key("expected_previous_chat_id") {
                    let previous = recovery.session.as_ref().ok_or("Interrupted worker is not loaded")?;
                    let worker = previous.lock().await;
                    if worker.runtime.state != refact_runtime_api::SessionState::Interrupted
                        || !worker.runtime.interruption.as_ref().is_some_and(|interruption| {
                            interruption.condition == "needs_fresh_admission"
                                && interruption.owner_chat_id.as_deref() == Some(&planner_chat_id)
                        })
                        || worker.closed || worker.draft_message.is_some() || worker.is_compressing
                        || !worker.runtime.python_runs.is_empty() || RestartRecovery::reconciliation_held(&worker)
                        || Some(RestartRecovery::session_state(&worker)?) != recovery.accepted_state
                    {
                        return Err("Interrupted worker is not ready for automatic recovery".into());
                    }
                }
                let retained = if mode == "resume" {
                    Some(get_worktree_meta_for_resume(gcx.clone(), &source, &task_id, card).await?)
                } else {
                    None
                };
                if mode == "fresh" {
                    fresh_restart_diff_report(card, force).await?;
                }
                let card_title = card.title.clone();
                let card_instructions = card.instructions.clone();
                let dependency_context = board
                    .get_dependency_reports(card_id)
                    .into_iter()
                    .map(|(title, report)| format!("### {}\n{}", title, report))
                    .collect::<Vec<_>>()
                    .join("\n\n");

                let root = if root_chat_id.is_empty() {
                    &planner_chat_id
                } else {
                    &root_chat_id
                };
                let original = card.clone();
                let agent_id = Uuid::new_v4().to_string();
                let agent_chat_id = format!("agent-{card_id}-{}", &agent_id[..8]);
                recovery.seed_controls(&agent_chat_id)?;
                crate::tasks::admission::reserve(
                    &app,
                    &agent_chat_id,
                    source.project(),
                    root,
                    depth,
                )
                .await
                .map_err(|e| e.to_string())?;
                let attempt = crate::tasks::admission::current_attempt(&agent_chat_id)
                    .ok_or("Restart admission attempt unavailable")?;
                let mut source =
                    match source.with_attempt(&task_id, &original, &agent_id, &agent_chat_id, None)
                    {
                        Ok(source) => source,
                        Err(error) => {
                            attempt.end();
                            return Err(error);
                        }
                    };
                if let Some((failure, _)) = &recovery.pre_session {
                    if let Err(error) = source.bind_restart_origin(failure.clone()) {
                        attempt.end();
                        return Err(error);
                    }
                }
                let setup_attempt = attempt.clone();
                let mut result_message = json!({
                    "summary": format!("Agent restart queued: {card_title}"),
                    "card_id": card_id, "agent_id": agent_id, "agent_chat_id": agent_chat_id,
                    "mode": mode, "execution_state": "queued", "model": model,
                    "worktree": null,
                    "previous_worker_custody": original.agent_chat_id.as_ref().map(|chat| json!({
                        "chat_id": chat,
                        "execution_allowed": false,
                        "recovery_command": "recover_worker_custody",
                        "note": "The previous attempt has no task or checkout authority while the replacement owns the card. Open its history or detach for ordinary conversation."
                    })),
                });
                if let Some(handoff) = recovery.unknown_tool_handoff() {
                    result_message["unknown_tool_outcomes"] = handoff;
                }
                let result_message = result_message.to_string();
                let card_id = card_id.to_string();
                let mode = mode.to_string();
                let tracked_chat_id = agent_chat_id.clone();
                let (accepted, acceptance) = tokio::sync::oneshot::channel();
                let queued_binding = source.task_binding(&task_id)?.clone();
                let registered =
                    crate::tasks::admission::spawn_tracked(&tracked_chat_id, async move {
                        queued_binding
                            .scope(async move {
                                use futures::FutureExt;
                                let mut accepted = Some(accepted);
                                let setup = async {
                                    if accepted.as_ref().is_none_or(|tx| tx.is_closed()) {
                                        return Err(
                                            "restart caller cancelled before claim".to_string()
                                        );
                                    }
                                    source.validate(gcx.clone()).await?;
                                    source.validate_task(gcx.clone(), &task_id).await?;
                                    validate_restart_planner(
                                        &app,
                                        &task_id,
                                        &planner_chat_id,
                                        &source,
                                    )
                                    .await?;
                                    let current_recovery = RestartRecovery::capture(
                                        &app,
                                        &source,
                                        &task_id,
                                        &planner_chat_id,
                                        &original,
                                        force,
                                        acknowledgement.as_ref(),
                                    )
                                    .await?;
                                    if current_recovery.accepted_state != recovery.accepted_state
                                        || current_recovery.persisted != recovery.persisted
                                        || current_recovery.pre_session != recovery.pre_session
                                        || match (&current_recovery.attempt, &recovery.attempt) {
                                            (Some(current), Some(expected)) => {
                                                !current.same_attempt(expected)
                                            }
                                            (None, None) => false,
                                            _ => true,
                                        }
                                        || current_recovery.revision != recovery.revision
                                        || match (&current_recovery.session, &recovery.session) {
                                            (Some(current), Some(expected)) => !Arc::ptr_eq(current, expected),
                                            (None, None) => false,
                                            _ => true,
                                        }
                                        || serde_json::to_value(&current_recovery.goal)
                                            .map_err(|error| error.to_string())?
                                            != serde_json::to_value(&recovery.goal)
                                                .map_err(|error| error.to_string())?
                                    {
                                        return Err(
                                            "Previous attempt changed before acceptance".into()
                                        );
                                    }
                                    let queued = claim_restart(
                                        gcx.clone(),
                                        &task_id,
                                        &original,
                                        &agent_id,
                                        &agent_chat_id,
                                        &mode,
                                        recovery.pre_session.as_ref().map(|(receipt, _)| receipt),
                                        Some(&source),
                                    )
                                    .await?;
                                    if accepted
                                        .take()
                                        .ok_or("restart acceptance lost")?
                                        .send(Ok(()))
                                        .is_err()
                                    {
                                        restore_card_after_restart_failure(
                                            gcx.clone(),
                                            &source,
                                            &task_id,
                                            original.clone(),
                                            agent_chat_id.clone(),
                                            None,
                                        )
                                        .await;
                                        return Err("restart caller cancelled during claim".into());
                                    }
                                    recovery
                                        .stop(&app, &source, &task_id, &planner_chat_id, &original)
                                        .await?;
                                    crate::tasks::admission::wait_for_permit(&agent_chat_id)
                                        .await
                                        .map_err(|e| e.to_string())?;
                                    if !setup_attempt.is_current() {
                                        return Err("Restart attempt replaced".into());
                                    }
                                    let execution = crate::tasks::admission::current_execution(
                                        &app,
                                        &agent_chat_id,
                                    )
                                    .map_err(|error| error.recovery_message())?;
                                    let _operation = execution
                                        .begin_operation()
                                        .await
                                        .map_err(|e| e.to_string())?;
                                    source.validate(gcx.clone()).await?;
                                    source.validate_task(gcx.clone(), &task_id).await?;
                                    validate_restart_planner(
                                        &app,
                                        &task_id,
                                        &planner_chat_id,
                                        &source,
                                    )
                                    .await?;
                                    let board = storage::load_board(gcx.clone(), &task_id).await?;
                                    board
                                        .dependency_gate(&card_id)
                                        .map_err(storage::violation_error)?;
                                    ensure_restart_source_current(
                                        board.get_card(&card_id).ok_or("restart card removed")?,
                                        &queued,
                                    )?;
                                    if execution.is_cancelled() {
                                        return Err("restart setup cancelled".into());
                                    }
                                    if let Some(retained) = &retained {
                                        if get_worktree_meta_for_resume(
                                            gcx.clone(),
                                            &source,
                                            &task_id,
                                            &original,
                                        )
                                        .await?
                                            != *retained
                                        {
                                            return Err(
                                                "Retained checkout changed while queued".into()
                                            );
                                        }
                                    }
                                    recovery.validate_stopped(&app, &planner_chat_id).await?;
                                    let tool = ToolTaskRestartAgent::new();
                                    if mode == "resume" {
                                        tool.execute_resume(
                                            app.clone(),
                                            &source,
                                            &task_id,
                                            &planner_chat_id,
                                            &current_chat_id,
                                            &card_id,
                                            &card_title,
                                            &card_instructions,
                                            &dependency_context,
                                            &model,
                                            suggested_steps,
                                            files_to_open,
                                            &original,
                                            &queued,
                                            &agent_id,
                                            &agent_chat_id,
                                            &recovery,
                                        )
                                        .await
                                    } else {
                                        tool.execute_fresh(
                                            app.clone(),
                                            &source,
                                            &task_id,
                                            &planner_chat_id,
                                            &task_meta,
                                            &card_id,
                                            &card_title,
                                            &card_instructions,
                                            &dependency_context,
                                            &model,
                                            suggested_steps,
                                            files_to_open,
                                            &original,
                                            &queued,
                                            &agent_id,
                                            &agent_chat_id,
                                            force,
                                            &recovery,
                                        )
                                        .await
                                    }
                                };
                                let result = std::panic::AssertUnwindSafe(setup)
                                    .catch_unwind()
                                    .await
                                    .unwrap_or_else(|_| Err("agent restart setup panicked".into()));
                                if let Err(error) = result {
                                    if let Some(accepted) = accepted.take() {
                                        let _ = accepted.send(Err(error.clone()));
                                    }
                                    if let Err(reconcile) = source.reconcile(gcx.clone(), true, &error).await {
                                        tracing::warn!(%reconcile, %task_id, %agent_chat_id,
                                            "Restart claim retained for owning-planner attention");
                                    }
                                    setup_attempt.end();
                                }
                                if source.validate_task(gcx.clone(), &task_id).await.is_ok() {
                                    let _ = storage::update_task_stats(gcx, &task_id).await;
                                }
                            })
                            .await
                    })
                    .await;
                if let Err(error) = registered {
                    attempt.end();
                    return Err(error.to_string());
                }
                acceptance
                    .await
                    .map_err(|_| "restart setup ended before acceptance".to_string())??;

                Ok((
                    false,
                    vec![ContextEnum::ChatMessage(ChatMessage {
                        role: "tool".to_string(),
                        content: ChatContent::SimpleText(result_message),
                        tool_calls: None,
                        tool_call_id: tool_call_id.clone(),
                        ..Default::default()
                    })],
                ))
            })
            .await
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

impl ToolTaskRestartAgent {
    async fn execute_fresh(
        &self,
        app: crate::app_state::AppState,
        source: &AcceptedAgentSource,
        task_id: &str,
        planner_chat_id: &str,
        task_meta: &crate::tasks::types::TaskMeta,
        card_id: &str,
        card_title: &str,
        card_instructions: &str,
        dependency_context: &str,
        model: &str,
        suggested_steps: usize,
        files_to_open: Vec<String>,
        card: &BoardCard,
        queued_card: &BoardCard,
        agent_id: &str,
        agent_chat_id: &str,
        force: bool,
        recovery: &RestartRecovery,
    ) -> Result<String, String> {
        let gcx = app.gcx.clone();
        let original_card = card.clone();
        let diff_report = match fresh_restart_diff_report(&original_card, force).await {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!(card_id, reason = %error, "Fresh restart refused after it was queued");
                restore_card_after_restart_failure(
                    gcx.clone(),
                    source,
                    task_id,
                    original_card,
                    agent_chat_id.to_string(),
                    Some(format!(
                        "Fresh restart refused after it was queued; retry with force=true to restart without the capture: {error}"
                    )),
                )
                .await;
                return Err(error);
            }
        };

        let mut restart_task_meta = task_meta.clone();
        if original_card.base_branch.is_some() || original_card.base_commit.is_some() {
            restart_task_meta.base_branch = original_card.base_branch.clone();
            restart_task_meta.base_commit = original_card.base_commit.clone();
        }
        let prepared_worktree = prepare_agent_worktree(
            gcx.clone(),
            source,
            &restart_task_meta,
            task_id,
            &agent_id,
            card_id,
            &agent_chat_id,
        )
        .await?;

        let worktree_branch = prepared_worktree.branch_name();
        let worktree_path_str = Some(
            prepared_worktree
                .worktree_path()
                .to_string_lossy()
                .to_string(),
        );
        let worktree_name = Some(prepared_worktree.worktree_name());
        let worktree_meta = prepared_worktree.worktree_meta();
        let prepared_base_branch = worktree_meta.base_branch.clone();
        let prepared_base_commit = worktree_meta.base_commit.clone();
        let card_id_owned = card_id.to_string();
        let agent_id_clone = agent_id.to_string();
        let agent_chat_id_clone = agent_chat_id.to_string();
        let source_card = queued_card.clone();

        let link_execution = app
            .agent_executions
            .get(agent_chat_id)
            .ok_or("restart execution lost")?;
        if let Err(error) = source.validate_task(gcx.clone(), task_id).await {
            prepared_worktree.cleanup_unlinked(gcx.clone()).await;
            return Err(error);
        }
        let board_update_result =
            storage::update_board_atomic(gcx.clone(), task_id, move |board| {
                if link_execution.is_cancelled() {
                    return Err("restart setup cancelled".into());
                }
                let card = board
                    .get_card_mut(&card_id_owned)
                    .ok_or(format!("Card {} not found", card_id_owned))?;
                ensure_restart_source_current(card, &source_card)?;
                if let Some(message) = diff_report {
                    card.status_updates.push(StatusUpdate {
                        timestamp: Utc::now().to_rfc3339(),
                        message,
                    });
                }
                mark_card_restarted_fresh(
                    card,
                    &agent_id_clone,
                    &agent_chat_id_clone,
                    worktree_branch.clone(),
                    worktree_path_str.clone(),
                    worktree_name.clone(),
                );
                card.base_branch = prepared_base_branch.clone();
                card.base_commit = prepared_base_commit.clone();
                Ok(())
            })
            .await;

        match board_update_result {
            Ok((board, _)) => source.record_pre_session(&board),
            Err(error) => {
                prepared_worktree.cleanup_unlinked(gcx.clone()).await;
                return Err(error);
            }
        }

        let _ = storage::update_task_stats(gcx.clone(), task_id).await;

        if let Err(e) = self
            .create_and_dispatch_session(
                app.clone(),
                source,
                task_id,
                planner_chat_id,
                card_id,
                card_title,
                card_instructions,
                dependency_context,
                model,
                &agent_id,
                &agent_chat_id,
                worktree_meta.clone(),
                suggested_steps,
                files_to_open,
                recovery,
            )
            .await
        {
            prepared_worktree.retain(gcx.clone()).await;
            restore_card_after_restart_failure(
                gcx.clone(),
                source,
                task_id,
                original_card,
                agent_chat_id.to_string(),
                None,
            )
            .await;
            return Err(e);
        }

        cleanup_old_worktree(
            gcx.clone(),
            app.runtime.tool_jobs.scopes.clone(),
            source,
            original_card.agent_worktree_name.as_deref(),
            original_card.agent_worktree.as_deref(),
            original_card.agent_branch.as_deref(),
        )
        .await;

        Ok(format!(
            "# Agent Restarted (Fresh): {}\n\n**Card:** {}\n**Agent ID:** {}\n**Model:** {}\n**Mode:** fresh\n**Status:** Running in background\n\nNew agent started from scratch. Previous checkout cleanup requires matching source and registration; otherwise it is retained for reconciliation.",
            card_title, card_id, agent_id, model
        ))
    }

    async fn execute_resume(
        &self,
        app: crate::app_state::AppState,
        source: &AcceptedAgentSource,
        task_id: &str,
        planner_chat_id: &str,
        resume_chat_id: &str,
        card_id: &str,
        card_title: &str,
        card_instructions: &str,
        dependency_context: &str,
        model: &str,
        suggested_steps: usize,
        files_to_open: Vec<String>,
        card: &BoardCard,
        queued_card: &BoardCard,
        agent_id: &str,
        agent_chat_id: &str,
        recovery: &RestartRecovery,
    ) -> Result<String, String> {
        let gcx = app.gcx.clone();
        let old_chat = card
            .agent_chat_id
            .as_deref()
            .ok_or("Previous worker chat missing")?;
        let old_agent = card
            .assignee
            .as_deref()
            .ok_or("Previous agent identity missing")?;
        let worktree_meta =
            get_worktree_meta_for_resume(gcx.clone(), source, task_id, card).await?;
        let card_id_owned = card_id.to_string();
        let agent_id_clone = agent_id.to_string();
        let agent_chat_id_clone = agent_chat_id.to_string();
        let _ = resume_chat_id;
        let source_card = queued_card.clone();

        let link_execution = app
            .agent_executions
            .get(agent_chat_id)
            .ok_or("restart execution lost")?;
        source.validate_task(gcx.clone(), task_id).await?;
        let (linked, _) = storage::update_board_atomic(gcx.clone(), task_id, move |board| {
            if link_execution.is_cancelled() {
                return Err("restart setup cancelled".into());
            }
            let card = board
                .get_card_mut(&card_id_owned)
                .ok_or(format!("Card {} not found", card_id_owned))?;
            ensure_restart_source_current(card, &source_card)?;
            mark_card_restarted_resume(card, &agent_id_clone, &agent_chat_id_clone);
            Ok(())
        })
        .await?;
        source.record_pre_session(&linked);

        let _ = storage::update_task_stats(gcx.clone(), task_id).await;
        let service =
            WorktreeService::new_async(gcx.cache_dir.clone(), source.root().to_path_buf()).await?;
        // The checkout's metadata and reference must identify the same attempt
        // as the board and new thread, including for the finish-time verifier.
        let rebound = service
            .rebind_task_agent_attempt(&worktree_meta, old_chat, agent_id, agent_chat_id)
            .await;
        let rebound = match rebound {
            Ok(meta) => meta,
            Err(error) => {
                // A durability error can follow the atomic registry rename. Never
                // dispatch on an errored write, or restore the old board blindly.
                let mut replacement = worktree_meta.clone();
                replacement.agent_id = Some(agent_id.into());
                match service.get_worktree(&worktree_meta.id).await {
                    Ok(view) if view.meta == worktree_meta => return Err(error),
                    Ok(view) if view.meta == replacement => {
                        return rollback_resumed_checkout(
                            gcx,
                            source,
                            task_id,
                            planner_chat_id,
                            card,
                            &service,
                            &replacement,
                            agent_chat_id,
                            old_agent,
                            old_chat,
                            error,
                        )
                        .await;
                    }
                    _ => {
                        let error = format!(
                            "{error}; checkout ownership is uncertain; inspect retained checkout"
                        );
                        source.reconcile(gcx, false, &error).await?;
                        return Err(error);
                    }
                }
            }
        };

        if let Err(e) = self
            .create_and_dispatch_session(
                app,
                source,
                task_id,
                planner_chat_id,
                card_id,
                card_title,
                card_instructions,
                dependency_context,
                model,
                &agent_id,
                &agent_chat_id,
                rebound.clone(),
                suggested_steps,
                files_to_open,
                recovery,
            )
            .await
        {
            return rollback_resumed_checkout(
                gcx,
                source,
                task_id,
                planner_chat_id,
                card,
                &service,
                &rebound,
                agent_chat_id,
                old_agent,
                old_chat,
                e,
            )
            .await;
        }

        Ok(format!(
            "# Agent Restarted (Resume): {}\n\n**Card:** {}\n**Agent ID:** {}\n**Model:** {}\n**Mode:** resume\n**Status:** Running in background\n\nAgent attached to retained worktree and continuing.",
            card_title, card_id, agent_id, model
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_and_dispatch_session(
        &self,
        app: crate::app_state::AppState,
        source: &AcceptedAgentSource,
        task_id: &str,
        planner_chat_id: &str,
        card_id: &str,
        card_title: &str,
        card_instructions: &str,
        dependency_context: &str,
        model: &str,
        agent_id: &str,
        agent_chat_id: &str,
        worktree_meta: WorktreeMeta,
        suggested_steps: usize,
        files_to_open: Vec<String>,
        recovery: &RestartRecovery,
    ) -> Result<(), String> {
        let gcx = app.gcx.clone();
        source.validate(gcx.clone()).await?;
        validate_restart_planner(&app, task_id, planner_chat_id, source).await?;
        let execution = crate::tasks::admission::current_execution(&app, agent_chat_id)
            .map_err(|error| error.recovery_message())?;
        if execution.is_cancelled() {
            return Err("restart setup cancelled".into());
        }

        let mut thread = build_agent_thread_params(
            agent_chat_id,
            card_title,
            model,
            task_id,
            agent_id,
            card_id,
            planner_chat_id,
            worktree_meta.clone(),
        );
        thread.auto_approve_dangerous_commands =
            crate::agents::approval::dangerous_confirmation_enabled(&app, planner_chat_id).await;
        // Install the predecessor's committed code mode before the replacement can dispatch.
        // Reapplying that setting while its first request prepares is then a no-op.
        if let Some(code_mode_enabled) = recovery.previous_code_mode_enabled {
            thread.code_mode_enabled = code_mode_enabled;
        }

        let board = storage::load_board(gcx.clone(), task_id).await?;
        if board
            .card_claim(card_id)
            .is_some_and(|claim| claim.claimant_chat_id != agent_chat_id)
        {
            return Err("Card claim belongs to a previous or foreign attempt; owning claimant must release it before restart".into());
        }
        board
            .dependency_gate(card_id)
            .map_err(storage::violation_error)?;
        let card = board.get_card(card_id).ok_or("Restart card removed")?;
        if card.column != "doing"
            || card.agent_chat_id.as_deref() != Some(agent_chat_id)
            || card.assignee.as_deref() != Some(agent_id)
            || card.paused_at.is_some()
        {
            return Err("Restart claim changed before dispatch".into());
        }
        let scope = AssignmentScope {
            target_files: card.target_files.clone(),
            guard: card.scope_guard_mode,
        };
        let assignment = Assignment::new(card_id, card_title, card_instructions)
            .with_dependency_context(dependency_context)
            .with_suggested_steps(suggested_steps)
            .with_scope(scope);
        source.validate_task(gcx.clone(), task_id).await?;
        assignment::record_assignment(gcx.clone(), task_id, &assignment).await;
        let mut user_prompt = assignment.render_prompt();
        let mut payload = json!({
            "task_id": task_id,
            "planner_chat_id": planner_chat_id,
            "card_id": card_id,
            "card_title": card_title,
            "agent_id": agent_id,
            "agent_chat_id": agent_chat_id,
            "model": model,
            "suggested_steps": suggested_steps,
            "files_to_open": &files_to_open,
            "worktree": worktree_meta.root.to_string_lossy().to_string(),
            "worktree_name": &worktree_meta.id,
            "branch": worktree_meta.branch.as_deref(),
        });
        if let Some(handoff) = recovery.unknown_tool_handoff() {
            user_prompt.push_str(&format!(
                "\n\n## Previous attempt has unknown tool outcomes\nThe owning planner acknowledged missing results from the predecessor. These tools were not replayed. {UNKNOWN_TOOL_WARNING}\nRecorded handoff: {handoff}",
            ));
            payload["unknown_tool_outcomes"] = handoff;
        }
        let user_msg = event(
            EventSubkind::SystemNotice,
            "tool.task_restart_agent",
            payload,
            user_prompt,
        );
        let mut messages = recovery.seed_controls(agent_chat_id)?;
        messages.push(user_msg);

        if !files_to_open.is_empty() {
            let mut context_files: Vec<ContextFile> = Vec::new();
            let wt_root = &worktree_meta.root;
            let worktree_canonical =
                dunce::canonicalize(wt_root).unwrap_or_else(|_| wt_root.clone());
            for path_str in &files_to_open {
                let orig = std::path::Path::new(path_str);
                let source_root = &worktree_meta.source_workspace_root;
                let resolved = match orig.strip_prefix(source_root) {
                    Ok(rel) => wt_root.join(rel),
                    Err(_) => wt_root.join(path_str.trim_start_matches('/')),
                };
                let canonical_resolved = match dunce::canonicalize(&resolved) {
                    Ok(p) => p,
                    Err(_) => {
                        tracing::warn!(
                            "restart_agent: files_to_open '{}' does not exist, skipping",
                            path_str
                        );
                        continue;
                    }
                };
                if !canonical_resolved.starts_with(&worktree_canonical) {
                    tracing::warn!(
                        "restart_agent: files_to_open '{}' escapes worktree, rejecting",
                        path_str
                    );
                    continue;
                }
                if crate::files_in_workspace::check_file_privacy_for_model_context(
                    gcx.clone(),
                    &canonical_resolved,
                )
                .await
                .is_err()
                {
                    tracing::warn!(
                        "restart_agent: files_to_open '{}' blocked by privacy settings, skipping",
                        path_str
                    );
                    continue;
                }
                match tokio::fs::read_to_string(&canonical_resolved).await {
                    Ok(content) => {
                        let line_count = content.lines().count().max(1);
                        context_files.push(ContextFile {
                            file_name: canonical_resolved.to_string_lossy().to_string(),
                            file_content: content,
                            line1: 1,
                            line2: line_count,
                            ..Default::default()
                        });
                    }
                    Err(e) => {
                        tracing::warn!(
                            "restart_agent: could not read file {:?}: {}",
                            canonical_resolved,
                            e
                        );
                    }
                }
            }
            if !context_files.is_empty() {
                messages.push(context_file_message(context_files));
            }
        }

        source.validate(gcx.clone()).await?;
        validate_restart_planner(&app, task_id, planner_chat_id, source).await?;
        recovery.validate_stopped(&app, planner_chat_id).await?;
        recovery.seed_controls(agent_chat_id)?;
        let service =
            WorktreeService::new_async(gcx.cache_dir.clone(), source.root().to_path_buf()).await?;
        if service
            .validate_worktree_meta_strict(&worktree_meta)
            .await?
            != worktree_meta
        {
            return Err("Retained checkout changed before session creation".into());
        }
        if execution.is_cancelled() {
            return Err("Restart setup cancelled".into());
        }
        source.before_session_creation(gcx.clone(), task_id).await?;
        if execution.is_cancelled() {
            return Err("Restart setup cancelled".into());
        }
        app.chat
            .facade
            .create_session(CreateSessionRequest {
                chat_id: agent_chat_id.to_string(),
                thread,
                messages,
            })
            .await?;
        if let Some(session) = app.chat.sessions.read().await.get(agent_chat_id).cloned() {
            let mut session = session.lock().await;
            if let Some(goal) = session.goal.clone() {
                session.set_goal_ledger(refact_chat_api::seed_transferred_goal_ledger(
                    &goal,
                    recovery
                        .old_chat
                        .as_deref()
                        .ok_or("Previous chat identity unavailable")?,
                    crate::agents::approval::now_ms(),
                ));
            }
        } else {
            return Err("Restart session was not installed by the runtime".into());
        }
        app.chat.facade.maybe_save_session(agent_chat_id).await?;
        crate::tools::tool_task_spawn_agent::mark_worker_dispatch_ready(
            gcx.clone(),
            task_id,
            card_id,
            agent_id,
            agent_chat_id,
            &worktree_meta,
            &execution,
        )
        .await?;
        validate_restart_planner(&app, task_id, planner_chat_id, source).await?;
        recovery.validate_stopped(&app, planner_chat_id).await?;
        recovery.seed_controls(agent_chat_id)?;
        let board = storage::load_board(gcx.clone(), task_id).await?;
        board
            .dependency_gate(card_id)
            .map_err(storage::violation_error)?;
        let card = board
            .get_card(card_id)
            .ok_or("Restart card removed before dispatch")?;
        if card.column != "doing"
            || card.agent_chat_id.as_deref() != Some(agent_chat_id)
            || card.assignee.as_deref() != Some(agent_id)
            || card.paused_at.is_some()
            || card.paused_by.is_some()
            || execution.is_cancelled()
        {
            return Err("Restart claim cancelled or replaced before dispatch".into());
        }
        app.chat
            .facade
            .push_priority_command(agent_chat_id, ChatCommand::Regenerate {})
            .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::types::{BoardCard, TaskBoard};
    use refact_runtime_api::ChatSessionFacade;

    struct RecoveryFacade {
        app: crate::app_state::AppState,
        inner: Arc<crate::tools::tool_spawn_ab::tests::RecordingFacade>,
        seeds: std::sync::Mutex<Vec<Vec<ChatMessage>>>,
        generations: std::sync::Mutex<Vec<u64>>,
        saved: tokio::sync::Notify,
        continue_after_save: tokio::sync::Notify,
    }

    #[async_trait]
    impl ChatSessionFacade for RecoveryFacade {
        async fn session_snapshot(
            &self,
            id: &str,
        ) -> Result<refact_runtime_api::ChatSessionSnapshot, String> {
            self.inner.session_snapshot(id).await
        }
        async fn update_session(
            &self,
            id: &str,
            update: refact_runtime_api::ChatSessionUpdate,
        ) -> Result<(), String> {
            self.inner.update_session(id, update).await
        }
        async fn create_session(&self, request: CreateSessionRequest) -> Result<(), String> {
            let execution = crate::tasks::admission::current_execution(&self.app, &request.chat_id)
                .map_err(|error| error.recovery_message())?;
            assert!(execution.active_operations() > 0);
            self.seeds.lock().unwrap().push(request.messages.clone());
            let mut session = crate::chat::types::ChatSession::new(request.chat_id.clone());
            session.thread = request.thread.clone();
            session.replace_messages(request.messages.clone());
            self.app
                .chat
                .sessions
                .write()
                .await
                .insert(request.chat_id.clone(), Arc::new(AMutex::new(session)));
            self.inner.create_session(request).await
        }
        async fn push_command(&self, id: &str, command: ChatCommand) -> Result<(), String> {
            let target = crate::agents::approval_target::ApprovalTarget::resolve(
                &self.app,
                &format!("board:{id}"),
            )
            .await?;
            self.generations.lock().unwrap().push(target.generation);
            self.inner.push_command(id, command).await
        }
        async fn session_state(
            &self,
            id: &str,
        ) -> Result<Option<refact_runtime_api::SessionState>, String> {
            self.inner.session_state(id).await
        }
        async fn maybe_save_session(&self, id: &str) -> Result<(), String> {
            let session = self.app.chat.sessions.committed_session(id).unwrap();
            let snapshot =
                crate::chat::trajectories::trajectory_snapshot_from_session(&*session.lock().await);
            crate::chat::trajectories::save_trajectory_snapshot(self.app.gcx.clone(), snapshot)
                .await?;
            self.saved.notify_one();
            self.continue_after_save.notified().await;
            Ok(())
        }
        async fn save_trajectory_snapshot(
            &self,
            _: refact_runtime_api::RuntimeTrajectorySnapshot,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn idle_queue_listener_is_not_execution_but_taken_or_native_commands_are() {
        let mut worker = crate::chat::types::ChatSession::new("worker".into());
        worker
            .queue_processor_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!RestartRecovery::session_busy(&worker));
        worker.commands_taken = 1;
        assert!(RestartRecovery::session_busy(&worker));
        worker.commands_taken = 0;
        worker
            .native_commands_in_flight
            .store(1, std::sync::atomic::Ordering::SeqCst);
        assert!(RestartRecovery::session_busy(&worker));
    }

    async fn restart_response(ccx: Arc<AMutex<AtCommandsContext>>) -> Value {
        restart_response_with_force(ccx, false).await
    }

    async fn restart_response_with_force(
        ccx: Arc<AMutex<AtCommandsContext>>,
        force: bool,
    ) -> Value {
        restart_response_with_args(ccx, restart_args("resume", force, None)).await
    }

    fn restart_args(
        mode: &str,
        force: bool,
        acknowledgement: Option<Value>,
    ) -> HashMap<String, Value> {
        let mut args = HashMap::from([
            ("card_id".into(), json!("T-1")),
            ("mode".into(), json!(mode)),
            ("force".into(), json!(force)),
        ]);
        if let Some(acknowledgement) = acknowledgement {
            args.insert("acknowledge_unknown_tools".into(), acknowledgement);
        }
        args
    }

    async fn restart_response_with_args(
        ccx: Arc<AMutex<AtCommandsContext>>,
        args: HashMap<String, Value>,
    ) -> Value {
        let (_, result) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            ToolTaskRestartAgent::new().tool_execute(ccx, &"restart-call".into(), &args),
        )
        .await
        .expect("restart returns without waiting for capacity")
        .unwrap();
        let ContextEnum::ChatMessage(message) = &result[0] else {
            panic!("tool result");
        };
        serde_json::from_str(&message.content.content_text_only()).unwrap()
    }

    async fn restart_refused(ccx: Arc<AMutex<AtCommandsContext>>, reason: &str) {
        restart_refused_with_args(ccx, restart_args("resume", true, None), reason).await;
    }

    async fn restart_refused_with_args(
        ccx: Arc<AMutex<AtCommandsContext>>,
        args: HashMap<String, Value>,
        reason: &str,
    ) -> String {
        let result = ToolTaskRestartAgent::new()
            .tool_execute(ccx, &"refused-restart".into(), &args)
            .await;
        let error = result.err().expect("restart must refuse");
        assert!(error.contains(reason), "expected {reason:?}, got {error}");
        error
    }

    async fn assert_worker_history_open(response: axum::http::Response<axum::body::Body>) {
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["worker_custody"]["code"], "worker_custody_transfer");
        assert_eq!(body["worker_custody"]["execution_allowed"], false);
    }

    async fn resume_owner_with_cold_worker(
        app: &crate::app_state::AppState,
        planner: &Arc<AMutex<crate::chat::types::ChatSession>>,
        old_chat: &str,
    ) -> String {
        use crate::chat::queue::command_handlers::{handle_queue_command, QueueCommandOutcome};
        {
            let mut session = planner.lock().await;
            session.thread.mode = "task_planner".into();
            session.install_goal("task_planner", "Finish the board", true, Default::default());
            session.goal_set_status_reason(refact_chat_api::GoalStatus::Paused, "goal_control");
            session.set_runtime_state(
                refact_runtime_api::SessionState::Error,
                Some("Context rebuild failed".into()),
            );
        }
        crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), planner)
            .await
            .unwrap();
        assert!(app.chat.sessions.committed_session(old_chat).is_none());
        let request = crate::chat::test_command_request(
            "resume-board",
            json!({"type": "goal_control", "action": "resume"}),
        );
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            handle_queue_command(app.clone(), planner.clone(), request),
        )
        .await
        .expect("Resume must not wait for a worker permit");
        assert!(matches!(outcome, QueueCommandOutcome::Finished));
        let board = storage::load_board(app.gcx.clone(), "task-1")
            .await
            .unwrap();
        let card = board.get_card("T-1").unwrap();
        let replacement = card.agent_chat_id.clone().unwrap();
        let session = planner.lock().await;
        let notice = session.messages.last().unwrap().content.content_text_only();
        assert_ne!(replacement, old_chat, "{notice}");
        assert!(notice.contains("replacement worker queued"), "{notice}");
        assert!(card.started_at.is_none());
        replacement
    }

    enum RestartCase {
        Direct,
        ForceParked,
        GoalWake(bool),
        UnknownTools,
        OwnerResume,
    }

    #[tokio::test]
    async fn owner_resume_queues_a_cold_worker_at_capacity_without_losing_retained_edits() {
        exercise_retained_restart(RestartCase::OwnerResume).await;
    }

    #[tokio::test]
    async fn restart_tool_queues_at_capacity_then_admits_without_losing_retained_edits() {
        exercise_retained_restart(RestartCase::Direct).await;
    }

    #[tokio::test]
    async fn force_restart_of_parked_worker_retires_its_old_ticket_and_preserves_checkout() {
        exercise_retained_restart(RestartCase::ForceParked).await;
    }

    #[tokio::test]
    async fn restart_queue_owned_goal_wake_refuses_stale_settings_without_dispatching() {
        exercise_retained_restart(RestartCase::GoalWake(true)).await;
    }

    #[tokio::test]
    async fn restart_queue_owned_goal_wake_dispatches_with_unchanged_settings() {
        exercise_retained_restart(RestartCase::GoalWake(false)).await;
    }

    #[tokio::test]
    async fn restart_only_acknowledges_exact_unknown_calls_from_a_cold_restored_worker() {
        exercise_retained_restart(RestartCase::UnknownTools).await;
    }

    async fn exercise_retained_restart(case: RestartCase) {
        let force_parked = matches!(case, RestartCase::ForceParked);
        let reconcile_unknown = matches!(case, RestartCase::UnknownTools);
        let goal_wake_change_mode = match case {
            RestartCase::GoalWake(change_mode) => Some(change_mode),
            _ => None,
        };
        use crate::tools::tool_spawn_ab::tests::{setup_repo_task, RecordingFacade, await_started};
        use crate::app_state::AppState;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (gcx, _temp, source) = setup_repo_task().await;
        crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &source)
            .await;
        let old_chat = if matches!(case, RestartCase::OwnerResume) {
            "old-owner-resume-chat"
        } else if force_parked {
            "old-parked-chat"
        } else if reconcile_unknown {
            "old-reconciliation-chat"
        } else {
            "old-chat"
        };
        *gcx.privacy_policy_load.write().unwrap() = Default::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let provider_hits = hits.clone();
        let refused_input_hits = Arc::new(AtomicUsize::new(0));
        let provider_refused_input_hits = refused_input_hits.clone();
        const NEXT_TURN: &str = "Next worker turn";
        let provider = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let hits = provider_hits.clone();
                let refused_input_hits = provider_refused_input_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if body["messages"].as_array().unwrap().iter().any(|message| {
                        message["role"] == "user"
                            && message["content"].to_string().contains(NEXT_TURN)
                    }) {
                        refused_input_hits.fetch_add(1, Ordering::SeqCst);
                    }
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        concat!(
                            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Replacement reply\"},",
                            "\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                        ),
                    )
                }
            }),
        );
        let provider = axum::Server::from_tcp(listener)
            .unwrap()
            .serve(provider.into_make_service());
        let _stop_provider = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(provider));
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "test/model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "test/model".into(),
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                    tokenizer: "fake".into(),
                    n_ctx: 262_144,
                    ..Default::default()
                },
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
        let meta = storage::load_task_meta(gcx.clone(), "task-1")
            .await
            .unwrap();
        let accepted_source = AcceptedAgentSource::capture(gcx.clone(), &source, None)
            .await
            .unwrap();
        let old = prepare_agent_worktree(
            gcx.clone(),
            &accepted_source,
            &meta,
            "task-1",
            "old-agent",
            "T-1",
            old_chat,
        )
        .await
        .unwrap();
        let old_root = old.worktree_path();
        std::fs::write(old_root.join("retained.txt"), "preserve me").unwrap();
        let mut failed = failed_card(
            "T-1",
            Some(old_root.to_string_lossy().into_owned()),
            old.branch_name(),
        );
        failed.agent_worktree_name = Some(old.worktree_name());
        failed.agent_chat_id = Some(old_chat.into());
        failed.column = "doing".into();
        failed.completed_at = None;
        failed.final_report = None;
        let original = failed.clone();
        storage::update_board_atomic(gcx.clone(), "task-1", move |board| {
            board.owner_chat_id = Some("planner".into());
            *board.get_card_mut("T-1").unwrap() = failed;
            Ok(())
        })
        .await
        .unwrap();
        let mut app = AppState::from_gcx(gcx.clone()).await;
        app.work_scheduler
            .configure(refact_work_core::CoordinationSettings {
                max_active_engine: 1,
                max_active_project: 1,
                max_active_root: 1,
                ..Default::default()
            })
            .unwrap();
        let facade = Arc::new(RecordingFacade::default());
        let recorder = Arc::new(RecoveryFacade {
            app: app.clone(),
            inner: facade.clone(),
            seeds: Default::default(),
            generations: Default::default(),
            saved: Default::default(),
            continue_after_save: Default::default(),
        });
        app.chat.facade = recorder.clone();
        let mut previous = crate::chat::types::ChatSession::new(old_chat.into());
        previous.thread = build_agent_thread_params(
            old_chat,
            "Previous",
            "test/model",
            "task-1",
            "old-agent",
            "T-1",
            "planner",
            old.worktree_meta(),
        );
        previous.thread.code_mode_enabled = Some(false);
        previous.install_goal(
            "agent",
            "Keep working within this finite lifetime",
            true,
            refact_chat_api::GoalBudget {
                max_turns: Some(10),
                max_tokens: Some(200_000),
                max_minutes: Some(15),
                no_progress_turns: Some(2),
                explicit: true,
                ..Default::default()
            },
        );
        assert!(previous.goal_record_progress(137, true));
        previous.add_message(event(
            EventSubkind::GoalPursuit,
            "chat.goal_verifier",
            json!({"kind": "verification_gaps", "at_ms": 1, "gaps": ["missing test"]}),
            "Goal verification found gaps:\nmissing test",
        ));
        if matches!(case, RestartCase::OwnerResume | RestartCase::Direct) {
            let wait = serde_json::from_value(json!({
                "id": "old-wait", "type": "function",
                "function": {"name": "wait", "arguments": json!({
                    "target": {"kind": "process", "process_id": "exec_previous"}
                }).to_string()}
            }))
            .unwrap();
            previous.add_message(ChatMessage {
                role: "assistant".into(),
                tool_calls: Some(vec![wait]),
                ..Default::default()
            });
            previous.add_message(ChatMessage {
                role: "tool".into(),
                tool_call_id: "old-wait".into(),
                tool_failed: Some(true),
                content: ChatContent::SimpleText("Wait interrupted".into()),
                ..Default::default()
            });
        }
        previous.runtime.interruption = Some(refact_chat_api::BoardInterruption {
            condition: "needs_fresh_admission".into(),
            expected: None,
            actual: None,
            owner_chat_id: Some("planner".into()),
            at: chrono::Utc::now().to_rfc3339(),
        });
        previous.set_runtime_state(
            refact_runtime_api::SessionState::Interrupted,
            Some("Interrupted: needs_fresh_admission.".into()),
        );
        let finite_goal = previous.goal.clone().unwrap();
        assert_eq!(finite_goal.progress.turns_used, 1);
        let mut previous = Arc::new(AMutex::new(previous));
        app.chat
            .sessions
            .write()
            .await
            .insert(old_chat.into(), previous.clone());
        assert!(app.agent_executions.get(old_chat).is_none());
        assert!(
            crate::tasks::admission::Attempt::capture_for_app(&app, old_chat)
                .unwrap()
                .is_none()
        );
        let parent = Arc::new(AMutex::new(crate::chat::types::ChatSession::new(
            "planner".into(),
        )));
        {
            let mut session = parent.lock().await;
            session.work_project_root = Some(source.clone());
            session.thread.model = "test/model".into();
            session.thread.task_meta = Some(refact_chat_api::TaskMeta {
                task_id: "task-1".into(),
                role: "planner".into(),
                planner_chat_id: Some("planner".into()),
                agent_id: None,
                card_id: None,
            });
            session.thread.auto_approve_dangerous_commands = true;
        }
        app.chat
            .sessions
            .write()
            .await
            .insert("planner".into(), parent.clone());
        let project = crate::coordination::roots::project_identity(&source);
        let holder = app
            .work_scheduler
            .reserve(refact_work_core::AdmissionRequest::new(
                refact_work_core::WorkKey::background_agent("holder").run(1),
                crate::tasks::admission::board_scope(&project, "planner"),
            ))
            .unwrap()
            .acquire()
            .await
            .unwrap();
        if matches!(case, RestartCase::OwnerResume) {
            let snapshot = crate::chat::trajectories::trajectory_snapshot_from_session(
                &*previous.lock().await,
            );
            crate::chat::trajectories::save_trajectory_snapshot(gcx.clone(), snapshot)
                .await
                .unwrap();
            let path = crate::chat::trajectories::find_trajectory_path(gcx.clone(), old_chat)
                .await
                .unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let saved: Value = serde_json::from_slice(&bytes).unwrap();
            let last = saved["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(last["tool_call_id"], "old-wait");
            assert_eq!(last["tool_failed"], true);
            assert!(app
                .chat
                .sessions
                .write()
                .await
                .remove_if_owner(old_chat, &previous)
                .is_some());
            let replacement = resume_owner_with_cold_worker(&app, &parent, old_chat).await;
            let attempt = crate::tasks::admission::current_attempt(&replacement).unwrap();
            assert_eq!(app.work_scheduler.snapshot().outstanding, 2);
            assert_eq!(app.work_scheduler.snapshot().active, 1);
            assert!(app.chat.sessions.committed_session(&replacement).is_none());
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            attempt
                .cancel_setup_and_wait(std::time::Duration::from_secs(5))
                .await
                .unwrap();
            attempt.end();
            holder.release();
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            let restored = storage::load_board(gcx.clone(), "task-1").await.unwrap();
            let card = restored.get_card("T-1").unwrap();
            assert_eq!(card.agent_chat_id, original.agent_chat_id);
            assert_eq!(card.agent_worktree, original.agent_worktree);
            assert_eq!(
                std::fs::read_to_string(old_root.join("retained.txt")).unwrap(),
                "preserve me"
            );
            app.chat.sessions.write().await.clear();
            old.cleanup_unlinked(gcx).await;
            assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
            return;
        }
        let ccx = Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                20,
                false,
                vec![],
                "planner".into(),
                Some("planner".into()),
                "test/model".into(),
                Some(refact_chat_api::TaskMeta {
                    task_id: "task-1".into(),
                    role: "planner".into(),
                    planner_chat_id: Some("planner".into()),
                    agent_id: None,
                    card_id: None,
                }),
                None,
            )
            .await,
        ));
        let board_path = source.join(".refact/tasks/task-1/board.yaml");
        let before = std::fs::read(&board_path).unwrap();
        let mut held = original.clone();
        held.paused_at = Some("manual-hold".into());
        storage::update_board_atomic(gcx.clone(), "task-1", move |board| {
            *board.get_card_mut("T-1").unwrap() = held;
            Ok(())
        })
        .await
        .unwrap();
        let paused_board = std::fs::read(&board_path).unwrap();
        restart_refused(ccx.clone(), "Card is paused").await;
        assert_eq!(std::fs::read(&board_path).unwrap(), paused_board);
        storage::update_board_atomic(gcx.clone(), "task-1", {
            let original = original.clone();
            move |board| {
                *board.get_card_mut("T-1").unwrap() = original;
                Ok(())
            }
        })
        .await
        .unwrap();
        previous
            .lock()
            .await
            .goal_set_status(refact_chat_api::GoalStatus::Paused);
        restart_refused(ccx.clone(), "Previous goal is held").await;
        previous
            .lock()
            .await
            .goal_set_status(refact_chat_api::GoalStatus::Active);
        let pending = refact_work_core::PendingApproval {
            id: "old-consent".into(),
            child_work_id: format!("board:{old_chat}"),
            parent_chat_id: "planner".into(),
            run_generation: 777,
            tool_call_id: "dangerous-old-call".into(),
            tool_name: "shell".into(),
            args: json!({"command":"delete-sentinel"}),
            requires_human: false,
            digest: None,
            created_at: 1,
            expires_at: u64::MAX,
            execution: None,
        };
        app.agent_approvals.register(pending.clone(), 1).unwrap();
        app.agent_approvals
            .decide("planner", 777, &pending.id, false, 1)
            .unwrap();
        restart_refused(ccx.clone(), "authorized reconciliation").await;
        assert_eq!(
            app.agent_approvals.get("planner", &pending.id, 1).unwrap(),
            pending
        );
        app.agent_approvals = refact_work_core::ApprovalRegistry::new(8);
        ccx.lock().await.app.agent_approvals = app.agent_approvals.clone();
        let old_messages = previous.lock().await.messages.clone();
        previous.lock().await.add_message(ChatMessage {
            role: "assistant".into(),
            tool_calls: Some(vec![crate::call_validation::ChatToolCall {
                id: "unknown-side-effect".into(),
                index: None,
                function: crate::call_validation::ChatToolFunction {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
                tool_type: "function".into(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        });
        restart_refused(ccx.clone(), "unknown tool outcome").await;
        previous.lock().await.replace_messages(old_messages);
        previous
            .lock()
            .await
            .set_goal_projection(Some(finite_goal.clone()));
        parent.lock().await.work_project_root = Some(old_root.clone());
        restart_refused(ccx.clone(), "project binding changed").await;
        parent.lock().await.work_project_root = Some(source.clone());
        assert_eq!(app.work_scheduler.snapshot().outstanding, 1);
        assert!(facade.created.lock().unwrap().is_empty());
        assert!(!before.is_empty());
        let mut old_backing = None;
        let mut expected_handoff = None;
        let (response, holder) = if reconcile_unknown {
            let calls = [
                ("wait-missing", "wait"),
                ("python-missing", "python"),
                ("finished-call", "python"),
            ]
            .into_iter()
            .map(|(id, name)| crate::call_validation::ChatToolCall {
                id: id.into(),
                index: None,
                function: crate::call_validation::ChatToolFunction {
                    name: name.into(),
                    arguments: "{}".into(),
                },
                tool_type: "function".into(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            })
            .collect();
            previous.lock().await.add_message(ChatMessage {
                role: "assistant".into(),
                tool_calls: Some(calls),
                ..Default::default()
            });
            previous.lock().await.add_message(ChatMessage {
                role: "tool".into(),
                tool_call_id: "finished-call".into(),
                content: ChatContent::SimpleText("Completed".into()),
                ..Default::default()
            });
            let ack = |chat: &str, ids: &[&str]| {
                json!({
                    "previous_chat_id": chat, "pending_tool_call_ids": ids,
                })
            };
            let exact = || {
                restart_args(
                    "resume",
                    false,
                    Some(ack(old_chat, &["wait-missing", "python-missing"])),
                )
            };
            let denial = event(
                EventSubkind::ToolDecision,
                "test",
                json!({"decision": "reject", "tool_call_ids": ["python-missing"]}),
                "Rejected",
            );
            let clean_history = previous.lock().await.messages.clone();
            {
                let mut worker = previous.lock().await;
                let mut denied_history = worker.messages.clone();
                denied_history.push(denial);
                // An ordinary add_message(event) queues delivery behind the open
                // tool window. Inject an already-recorded decision instead.
                worker.replace_messages(denied_history);
            }
            restart_refused_with_args(ccx.clone(), exact(), "denial=true").await;
            previous.lock().await.replace_messages(clean_history);
            previous
                .lock()
                .await
                .set_goal_projection(Some(finite_goal.clone()));
            let snapshot = crate::chat::trajectories::trajectory_snapshot_from_session(
                &*previous.lock().await,
            );
            crate::chat::trajectories::save_trajectory_snapshot(gcx.clone(), snapshot)
                .await
                .unwrap();
            let path = crate::chat::trajectories::find_trajectory_path(gcx.clone(), old_chat)
                .await
                .unwrap();
            let bytes = std::fs::read(&path).unwrap();
            assert!(app
                .chat
                .sessions
                .write()
                .await
                .remove_if_owner(old_chat, &previous)
                .is_some());

            let explanation = restart_refused_with_args(
                ccx.clone(),
                restart_args("resume", false, None),
                "as acknowledge_unknown_tools",
            )
            .await;
            assert!(explanation
                .contains(&ack(old_chat, &["python-missing", "wait-missing"]).to_string()));
            assert!(!explanation.contains("finished-call"));
            let accepted_source = AcceptedAgentSource::capture(gcx.clone(), &source, None)
                .await
                .unwrap()
                .bind_task(gcx.clone(), "task-1")
                .await
                .unwrap();
            let recovery = accepted_source
                .task_binding("task-1")
                .unwrap()
                .scope(async {
                    let acknowledgement =
                        serde_json::from_value(exact()["acknowledge_unknown_tools"].clone())
                            .unwrap();
                    RestartRecovery::capture(
                        &app,
                        &accepted_source,
                        "task-1",
                        "planner",
                        &original,
                        false,
                        Some(&acknowledgement),
                    )
                    .await
                })
                .await
                .unwrap();
            assert!(recovery.session.is_none());
            assert!(recovery.persisted.is_some());
            expected_handoff = recovery.unknown_tool_handoff();
            assert_eq!(expected_handoff.as_ref().unwrap()["outcome"], "unknown");
            assert_eq!(expected_handoff.as_ref().unwrap()["replayed"], false);

            previous = crate::chat::session_runtime::get_or_create_session_with_trajectory(
                app.clone(),
                &app.chat.sessions,
                old_chat,
            )
            .await
            .unwrap();
            assert!(previous.lock().await.board_restored_pending_tools);
            assert_eq!(
                previous.lock().await.runtime.state,
                refact_runtime_api::SessionState::Interrupted
            );
            assert_eq!(
                previous
                    .lock()
                    .await
                    .runtime
                    .interruption
                    .as_ref()
                    .unwrap()
                    .condition,
                "needs_explicit_tool_reconciliation"
            );
            let before_refusals = std::fs::read(&board_path).unwrap();
            for wrong in [
                ack("different-chat", &["wait-missing", "python-missing"]),
                ack(old_chat, &["wait-missing"]),
                ack(old_chat, &["wait-missing", "wait-missing"]),
                ack(
                    old_chat,
                    &["wait-missing", "python-missing", "finished-call"],
                ),
                ack(old_chat, &[]),
            ] {
                restart_refused_with_args(
                    ccx.clone(),
                    restart_args("resume", false, Some(wrong)),
                    "as acknowledge_unknown_tools",
                )
                .await;
            }
            for (mode, force) in [("fresh", false), ("resume", true)] {
                restart_refused_with_args(
                    ccx.clone(),
                    restart_args(
                        mode,
                        force,
                        Some(ack(old_chat, &["wait-missing", "python-missing"])),
                    ),
                    "requires mode=resume and no force",
                )
                .await;
            }
            previous.lock().await.planner_pause_pending_tools = true;
            restart_refused_with_args(ccx.clone(), exact(), "independent pause").await;
            previous.lock().await.planner_pause_pending_tools = false;
            previous.lock().await.commands_taken = 1;
            restart_refused_with_args(ccx.clone(), exact(), "session is busy").await;
            previous.lock().await.commands_taken = 0;
            crate::tasks::admission::reserve(&app, old_chat, &project, "planner", 0)
                .await
                .unwrap();
            restart_refused_with_args(ccx.clone(), exact(), "previous work is live").await;
            crate::tasks::admission::current_attempt(old_chat)
                .unwrap()
                .end();
            assert_eq!(std::fs::read(&board_path).unwrap(), before_refusals);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert!(facade.created.lock().unwrap().is_empty());
            old_backing = Some((path, bytes));
            (
                restart_response_with_args(ccx.clone(), exact()).await,
                holder,
            )
        } else if force_parked {
            holder.release();
            crate::tasks::admission::reserve(&app, old_chat, &project, "planner", 0)
                .await
                .unwrap();
            crate::tasks::admission::wait_for_permit(old_chat)
                .await
                .unwrap();
            app.agent_executions
                .get(old_chat)
                .unwrap()
                .park_now()
                .unwrap();
            assert_eq!(app.work_scheduler.snapshot().parked, 1);
            let unforced = ToolTaskRestartAgent::new()
                .tool_execute(
                    ccx.clone(),
                    &"unforced-parked".into(),
                    &HashMap::from([
                        ("card_id".into(), json!("T-1")),
                        ("mode".into(), json!("resume")),
                    ]),
                )
                .await;
            assert!(unforced.err().unwrap().contains("live owned work"));
            assert_eq!(app.work_scheduler.snapshot().parked, 1);
            let holder = app
                .work_scheduler
                .reserve(refact_work_core::AdmissionRequest::new(
                    refact_work_core::WorkKey::background_agent("holder").run(2),
                    crate::tasks::admission::board_scope(&project, "planner"),
                ))
                .unwrap()
                .acquire()
                .await
                .unwrap();
            let response = restart_response_with_force(ccx.clone(), true).await;
            (response, holder)
        } else {
            let mut args = restart_args("resume", false, None);
            args.insert("expected_previous_chat_id".into(), json!("stale-worker"));
            restart_refused_with_args(ccx.clone(), args.clone(), "Interrupted worker changed")
                .await;
            args.insert("expected_previous_chat_id".into(), json!(old_chat));
            (restart_response_with_args(ccx.clone(), args).await, holder)
        };
        assert_eq!(response["execution_state"], "queued");
        assert_eq!(
            response.get("unknown_tool_outcomes"),
            expected_handoff.as_ref()
        );
        assert!(response["worktree"].is_null());
        assert!(facade.created.lock().unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(old_root.join("retained.txt")).unwrap(),
            "preserve me"
        );
        let queued = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        assert!(queued.get_card("T-1").unwrap().started_at.is_none());
        let response = if force_parked || reconcile_unknown {
            response
        } else {
            let cancelled_chat = response["agent_chat_id"].as_str().unwrap().to_string();
            let cancelled_attempt =
                crate::tasks::admission::current_attempt(&cancelled_chat).unwrap();
            cancelled_attempt
                .cancel_setup_and_wait(std::time::Duration::from_secs(5))
                .await
                .unwrap();
            cancelled_attempt.end();
            let restored = storage::load_board(gcx.clone(), "task-1").await.unwrap();
            assert_eq!(
                restored.get_card("T-1").unwrap().agent_chat_id,
                original.agent_chat_id
            );
            assert_eq!(
                restored.get_card("T-1").unwrap().agent_worktree,
                original.agent_worktree
            );
            assert_eq!(app.work_scheduler.snapshot().outstanding, 1);
            assert!(facade.created.lock().unwrap().is_empty());
            let snapshot = crate::chat::trajectories::trajectory_snapshot_from_session(
                &*previous.lock().await,
            );
            crate::chat::trajectories::save_trajectory_snapshot(gcx.clone(), snapshot)
                .await
                .unwrap();
            let previous_path =
                crate::chat::trajectories::find_trajectory_path(gcx.clone(), old_chat)
                    .await
                    .expect("old worker exists on disk");
            let previous_bytes = std::fs::read(&previous_path).unwrap();
            old_backing = Some((previous_path, previous_bytes));
            let response = restart_response(ccx.clone()).await;
            assert_ne!(response["agent_chat_id"], cancelled_chat);
            cancelled_attempt.end();
            assert_eq!(app.work_scheduler.snapshot().outstanding, 2);
            response
        };
        holder.release();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            recorder.saved.notified(),
        )
        .await
        .expect("replacement saved its trajectory before dispatch");
        if let Some(expected) = &expected_handoff {
            let new_chat = response["agent_chat_id"].as_str().unwrap();
            let path = crate::chat::trajectories::find_trajectory_path(gcx.clone(), new_chat)
                .await
                .unwrap();
            let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let messages = saved["messages"].as_array().unwrap();
            let notice = messages
                .iter()
                .find(|message| message["event"]["source"] == "tool.task_restart_agent")
                .unwrap();
            assert_eq!(
                &notice["event"]["payload"]["unknown_tool_outcomes"],
                expected
            );
            assert!(notice.to_string().contains(UNKNOWN_TOOL_WARNING));
            assert!(messages
                .iter()
                .all(|message| message["tool_calls"].is_null() && message["role"] != "tool"));
        }
        let custody_probe = if let Some((previous_path, previous_bytes)) = old_backing {
            let queued_bytes = std::fs::read(&board_path).unwrap();
            assert!(facade.started.lock().unwrap().is_empty());
            assert!(previous.lock().await.closed);
            let open_old = || {
                crate::chat::handle_v1_chat_command_http(
                    axum::extract::State(app.clone()),
                    axum::extract::Path(old_chat.into()),
                    axum::http::HeaderMap::new(),
                    axum::body::Bytes::from_static(
                        br#"{"type":"open_chat","client_request_id":"old-open"}"#,
                    ),
                )
            };
            let probe = open_old().await;
            let owner_unchanged = app.chat.sessions.is_committed_owner(old_chat, &previous);
            let previous_unchanged = std::fs::read(&previous_path).unwrap() == previous_bytes;
            let board_unchanged = std::fs::read(&board_path).unwrap() == queued_bytes;
            recorder.continue_after_save.notify_one();
            assert!(
                owner_unchanged,
                "stale HTTP open replaced the stopped worker session"
            );
            assert!(
                previous_unchanged,
                "stale HTTP open rewrote the old trajectory"
            );
            assert!(board_unchanged, "stale HTTP open rewrote the queued board");
            assert_worker_history_open(probe.unwrap()).await;
            Some((open_old, previous_path, previous_bytes))
        } else {
            recorder.continue_after_save.notify_one();
            None
        };
        await_started(&facade, 1).await;
        if let Some((open_old, previous_path, previous_bytes)) = custody_probe {
            // Simulate losing the in-memory worker after dispatch.
            assert!(app
                .chat
                .sessions
                .write()
                .await
                .remove_if_owner(old_chat, &previous)
                .is_some());
            let after_dispatch = std::fs::read(&board_path).unwrap();
            assert_worker_history_open(open_old().await.unwrap()).await;
            let history = app
                .chat
                .sessions
                .committed_session(old_chat)
                .expect("history restored");
            assert_eq!(
                history.lock().await.worker_restore_authority,
                crate::chat::types::WorkerRestoreAuthority::RetiredHistorical
            );
            assert_eq!(std::fs::read(&previous_path).unwrap(), previous_bytes);
            assert_eq!(std::fs::read(&board_path).unwrap(), after_dispatch);
        }
        if force_parked {
            assert!(
                crate::tasks::admission::Attempt::capture_for_app(&app, old_chat)
                    .unwrap()
                    .is_none()
            );
            assert!(app.agent_executions.get(old_chat).is_none());
            assert_eq!(app.work_scheduler.snapshot().parked, 0);
        }
        assert_eq!(*facade.confirmation_flags.lock().unwrap(), vec![true]);
        let chat = response["agent_chat_id"].as_str().unwrap();
        assert_eq!(
            facade.started.lock().unwrap().as_slice(),
            &[chat.to_string()]
        );
        assert_eq!(app.work_scheduler.snapshot().active, 1);
        let thread = facade.threads.lock().unwrap()[0].clone();
        assert_eq!(thread.id, chat);
        let seeded = app.chat.sessions.read().await.get(chat).cloned().unwrap();
        let seeded_goal = seeded.lock().await.goal.clone().unwrap();
        assert_eq!(seeded_goal.budget, finite_goal.budget);
        assert_eq!(seeded_goal.progress, finite_goal.progress);
        assert_eq!(seeded_goal.status, refact_chat_api::GoalStatus::Active);
        let ledger = seeded.lock().await.goal_ledger.clone();
        let reduced = refact_chat_api::reduce_goal_ledger(&ledger).unwrap();
        let mut after_reload = seeded_goal.clone();
        reduced.apply_to_snapshot(&mut after_reload);
        assert_eq!(after_reload.budget, finite_goal.budget);
        assert_eq!(after_reload.progress, finite_goal.progress);
        let seeds = recorder.seeds.lock().unwrap().clone();
        assert!(seeds[0]
            .iter()
            .all(|message| message.tool_calls.is_none() && message.tool_call_id.is_empty()));
        assert_eq!(
            recorder.generations.lock().unwrap().as_slice(),
            &[app
                .agent_executions
                .get(chat)
                .unwrap()
                .admission_generation()]
        );
        let target =
            crate::agents::approval_target::ApprovalTarget::resolve(&app, &format!("board:{chat}"))
                .await
                .unwrap();
        assert!(target.check(&pending).is_err());
        assert_ne!(target.generation, pending.run_generation);
        assert_eq!(thread.worktree.as_ref().unwrap().root, old_root);
        let replacement = thread
            .task_meta
            .as_ref()
            .unwrap()
            .agent_id
            .as_deref()
            .unwrap();
        assert_ne!(replacement, "old-agent");
        assert_eq!(
            thread.worktree.as_ref().unwrap().agent_id.as_deref(),
            Some(replacement)
        );
        let registered = WorktreeService::new_async(gcx.cache_dir.clone(), source.clone())
            .await
            .unwrap()
            .get_worktree(&thread.worktree.as_ref().unwrap().id)
            .await
            .unwrap();
        assert_eq!(&registered.meta, thread.worktree.as_ref().unwrap());
        assert_eq!(registered.references.len(), 1);
        assert_eq!(registered.references[0].chat_id.as_deref(), Some(chat));
        assert_eq!(
            registered.references[0].agent_id.as_deref(),
            Some(replacement)
        );
        assert_eq!(
            crate::chat::worktree_lifecycle::check_managed_attachment(&app, chat, &thread).await,
            Ok(())
        );
        assert_eq!(
            std::fs::read_to_string(old_root.join("retained.txt")).unwrap(),
            "preserve me"
        );
        if force_parked {
            crate::tasks::admission::cancel_setup_and_wait(chat, std::time::Duration::from_secs(5))
                .await
                .unwrap();
            crate::tasks::admission::end(chat).await;
            app.chat.sessions.write().await.clear();
            old.cleanup_unlinked(gcx).await;
            assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
            return;
        }
        use crate::chat::task_agent_monitor_fixture::run_worker_generation_at_stream_claim;
        let mutate_at_claim = async |change_mode| {
            use axum::extract::{Path, State};

            let (revision, before) = {
                let live = seeded.lock().await;
                (live.settings_revision(), live.thread.clone())
            };
            let patch = if change_mode {
                json!({"mode": "ask"})
            } else {
                json!({"code_mode_enabled": false})
            };
            let response = crate::chat::handle_v1_chat_command(
                State(app.clone()),
                Path(chat.into()),
                serde_json::to_vec(&json!({
                    "type": "set_params_versioned",
                    "client_request_id": Uuid::new_v4(),
                    "mutation": {
                        "expected_revision": revision,
                        "mutation_id": Uuid::new_v4(),
                        "patch": patch,
                    },
                }))
                .unwrap()
                .into(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let live = seeded.lock().await;
            assert_eq!(live.thread.code_mode_enabled, before.code_mode_enabled);
            if change_mode {
                assert_ne!(live.settings_revision(), revision);
                assert_eq!(live.thread.mode, "ask");
            } else {
                assert_eq!(live.settings_revision(), revision);
                assert_eq!(live.thread.mode, before.mode);
            }
        };
        let assert_initial_reply = async || {
            let live = seeded.lock().await;
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "replacement sealed before provider admission: {:?}",
                live.task_agent_error,
            );
            assert!(live.messages.iter().any(|message| {
                message.role == "assistant"
                    && message.content.content_text_only() == "Replacement reply"
            }));
        };
        if let Some(change_mode) = goal_wake_change_mode {
            // RecordingFacade captured the restart's Regenerate without executing it.
            // Run that command and its inline goal continuation through the same real queue.
            seeded
                .lock()
                .await
                .command_queue
                .push_back(crate::chat::test_command_request(
                    "restart-fixture-regenerate",
                    json!({"type":"regenerate"}),
                ));
            crate::chat::task_agent_monitor_fixture::run_worker_queue_at_stream_claims(
                app.clone(),
                seeded.clone(),
                mutate_at_claim(false),
                async {
                    assert_initial_reply().await;
                    let mut live = seeded.lock().await;
                    assert!(live.messages.iter().any(|message| {
                        message.extra.get("event").is_some_and(|event| {
                            event["subkind"] == "goal_pursuit"
                                && event["payload"]["trigger"] == "inline_turn_end"
                        })
                    }));
                    if change_mode {
                        live.add_message(ChatMessage::new("user".into(), NEXT_TURN.into()));
                    }
                    drop(live);
                    mutate_at_claim(change_mode).await;
                },
            )
            .await;
        } else {
            // This case exercises the ordinary settings fence without an independent goal
            // continuation. The other case keeps the inherited goal active.
            assert!(seeded
                .lock()
                .await
                .goal_set_status(refact_chat_api::GoalStatus::Stopped));
            run_worker_generation_at_stream_claim(
                app.clone(),
                seeded.clone(),
                mutate_at_claim(false),
            )
            .await;
            assert_initial_reply().await;
            assert!(!crate::agents::seal::is_sealed(&app, chat).await);
            seeded
                .lock()
                .await
                .add_message(ChatMessage::new("user".into(), NEXT_TURN.into()));
            run_worker_generation_at_stream_claim(
                app.clone(),
                seeded.clone(),
                mutate_at_claim(true),
            )
            .await;
        }
        assert_eq!(
            refused_input_hits.load(Ordering::SeqCst),
            0,
            "refused worker input reached the provider",
        );
        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        if goal_wake_change_mode == Some(false) {
            assert_eq!(hits.load(Ordering::SeqCst), 2);
            assert!(seeded.lock().await.task_agent_error.is_none());
            assert_eq!(board.get_card("T-1").unwrap().column, "doing");
            assert!(!crate::agents::seal::is_sealed(&app, chat).await);
        } else {
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            let live = seeded.lock().await;
            let action = live
                .messages
                .iter()
                .rfind(|message| {
                    message.role == "user" && message.content.content_text_only() == NEXT_TURN
                })
                .expect("the undispatched input remains in the worker history");
            let failures = live
                .messages
                .iter()
                .filter_map(|message| {
                    let event = message.extra.get("event")?;
                    let payload = &event["payload"];
                    (event["source"] == "chat.recovery"
                        && payload["code"] == "authority_changed"
                        && payload["delivery_state"] == "known_unsent"
                        && payload["affected_action"]["user_message_id"] == action.message_id)
                        .then_some(payload)
                })
                .count();
            assert_eq!(
                failures, 1,
                "stale worker turn must report one unsent authority refusal"
            );
            assert!(live.task_agent_error.is_none());
            assert_eq!(board.get_card("T-1").unwrap().column, "doing");
            drop(live);
            assert!(!crate::agents::seal::is_sealed(&app, chat).await);
        }
        crate::tasks::admission::end(chat).await;
        app.chat.sessions.write().await.clear();
        old.cleanup_unlinked(gcx).await;
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
    }

    #[tokio::test]
    async fn dropped_restart_caller_during_claim_keeps_previous_worktree_and_binding() {
        use std::future::Future;
        use crate::tools::tool_spawn_ab::tests::setup_repo_task;
        let (gcx, _temp, source) = setup_repo_task().await;
        let original = failed_card("T-1", Some("/retained".into()), None);
        storage::update_board_atomic(gcx.clone(), "task-1", {
            let original = original.clone();
            move |board| {
                *board.get_card_mut("T-1").unwrap() = original;
                Ok(())
            }
        })
        .await
        .unwrap();
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let id = format!("restart-test-{}", Uuid::new_v4());
        crate::tasks::admission::reserve(&app, &id, "proj", "root", 0)
            .await
            .unwrap();
        let (accepted, acceptance) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let (entered, entry) = tokio::sync::oneshot::channel();
        let task_id = id.clone();
        let task_gcx = gcx.clone();
        let old = original.clone();
        let original_board_path = source.join(".refact/tasks/task-1/board.yaml");
        let (foreign_gcx, _foreign_temp, foreign_source) = setup_repo_task().await;
        storage::update_board_atomic(foreign_gcx, "task-1", |board| {
            board.cards[0].instructions = "foreign sentinel remains populated".into();
            Ok(())
        })
        .await
        .unwrap();
        let foreign_path = foreign_source.join(".refact/tasks/task-1/board.yaml");
        let foreign_before = std::fs::read(&foreign_path).unwrap();
        assert!(!foreign_before.is_empty());
        let workspace_gcx = gcx.clone();
        let source = AcceptedAgentSource::capture(gcx.clone(), &source, None)
            .await
            .unwrap()
            .bind_task(gcx.clone(), "task-1")
            .await
            .unwrap();
        let source = source
            .with_attempt("task-1", &original, "new-agent", &id, None)
            .unwrap();
        let binding = source.task_binding("task-1").unwrap().clone();
        let lock =
            crate::tasks::board_lock::acquire_board(&source.root().join(".refact/tasks/task-1"))
                .await
                .unwrap();
        crate::tasks::admission::spawn_tracked(&id, async move {
            binding
                .scope(async move {
                    let mut claim = Box::pin(claim_restart(
                        task_gcx.clone(),
                        "task-1",
                        &old,
                        "new-agent",
                        &task_id,
                        "resume",
                        None,
                        None,
                    ));
                    std::future::poll_fn(|cx| {
                        assert!(claim.as_mut().poll(cx).is_pending());
                        std::task::Poll::Ready(())
                    })
                    .await;
                    entered.send(()).unwrap();
                    match claim.await {
                        Ok(queued) => {
                            assert_eq!(queued.agent_chat_id.as_deref(), Some(task_id.as_str()));
                            assert_eq!(queued.column, "doing");
                            *workspace_gcx
                                .documents_state
                                .workspace_folders
                                .lock()
                                .unwrap() = vec![foreign_source];
                            if accepted.send(Ok(())).is_err() {
                                restore_card_after_restart_failure(
                                    task_gcx,
                                    &source,
                                    "task-1",
                                    old,
                                    task_id.clone(),
                                    None,
                                )
                                .await;
                            }
                        }
                        Err(error) => {
                            let _ = accepted.send(Err(error));
                        }
                    }
                    crate::tasks::admission::end(&task_id).await;
                })
                .await
        })
        .await
        .unwrap();
        entry.await.unwrap();
        drop(acceptance);
        drop(lock);
        crate::tasks::admission::shutdown(&app).await;
        let board: TaskBoard =
            serde_yaml::from_slice(&std::fs::read(&original_board_path).unwrap()).unwrap();
        assert_eq!(std::fs::read(&foreign_path).unwrap(), foreign_before);
        let card = board.get_card("T-1").unwrap();
        assert_eq!(card.agent_chat_id, original.agent_chat_id);
        assert_eq!(card.agent_worktree, original.agent_worktree);
        assert_eq!(card.column, "failed");
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
    }

    #[tokio::test]
    async fn interrupted_resume_without_a_replacement_trajectory_preserves_checkout() {
        use crate::tools::tool_spawn_ab::tests::setup_repo_task;
        let (gcx, _temp, root) = setup_repo_task().await;
        let source = AcceptedAgentSource::capture(gcx.clone(), &root, None)
            .await
            .unwrap();
        let task = "task-1";
        let meta = storage::load_task_meta(gcx.clone(), task).await.unwrap();
        let old = prepare_agent_worktree(
            gcx.clone(),
            &source,
            &meta,
            task,
            "old-worker",
            "T-1",
            "old-chat",
        )
        .await
        .unwrap();
        let checkout = old.worktree_path();
        std::fs::write(checkout.join("retained.txt"), "keep dirty edits").unwrap();
        let mut original = failed_card(
            "T-1",
            Some(checkout.to_string_lossy().into_owned()),
            old.branch_name(),
        );
        original.assignee = Some("old-worker".into());
        original.agent_chat_id = Some("old-chat".into());
        original.agent_worktree_name = Some(old.worktree_name());
        storage::update_board_atomic(gcx.clone(), task, |board| {
            board.owner_chat_id = Some("planner".into());
            *board.get_card_mut("T-1").unwrap() = original.clone();
            Ok(())
        })
        .await
        .unwrap();
        let queued = crate::file_activity::TOOL_ACTOR
            .scope(
                "planner".into(),
                claim_restart(
                    gcx.clone(),
                    task,
                    &original,
                    "replacement-worker",
                    "replacement-chat",
                    "resume",
                    None,
                    None,
                ),
            )
            .await
            .unwrap();
        let task_dir = storage::find_task_dir(gcx.clone(), task).await.unwrap();
        let trajectory_dir = task_dir.join("trajectories/agents/replacement-worker");
        tokio::fs::create_dir_all(&trajectory_dir).await.unwrap();
        let board_path = task_dir.join("board.yaml");
        let claimed_bytes = tokio::fs::read(&board_path).await.unwrap();
        let service = WorktreeService::new_async(gcx.cache_dir.clone(), root)
            .await
            .unwrap();
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        assert!(app
            .chat
            .sessions
            .read()
            .await
            .get("replacement-chat")
            .is_none());

        let mut expected = service
            .get_worktree(&old.worktree_name())
            .await
            .unwrap()
            .meta;
        for expected_chat in ["old-chat", "replacement-chat"] {
            if expected_chat == "replacement-chat" {
                expected = service
                    .rebind_task_agent_attempt(
                        &expected,
                        "old-chat",
                        "replacement-worker",
                        "replacement-chat",
                    )
                    .await
                    .unwrap();
            }
            let result =
                RestartRecovery::capture(&app, &source, task, "planner", &queued, true, None).await;
            assert!(result
                .err()
                .unwrap()
                .contains("Previous trajectory unavailable"));
            assert!(!trajectory_dir.join("replacement-chat.json").exists());
            assert_eq!(tokio::fs::read(&board_path).await.unwrap(), claimed_bytes);
            let current = service.get_worktree(&old.worktree_name()).await.unwrap();
            assert_eq!(current.meta, expected);
            assert_eq!(current.references.len(), 1);
            assert_eq!(
                current.references[0].chat_id.as_deref(),
                Some(expected_chat)
            );
            assert_eq!(
                std::fs::read_to_string(checkout.join("retained.txt")).unwrap(),
                "keep dirty edits"
            );
        }
    }

    #[tokio::test]
    async fn restart_claim_is_conditional_and_preserves_old_checkout_while_queued() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![temp.path().canonicalize().unwrap()];
        let mut planner = crate::chat::types::ChatSession::new("planner".into());
        planner.thread.model = "provider/model".into();
        planner.work_project_root = Some(temp.path().canonicalize().unwrap());
        planner.thread.task_meta = Some(refact_chat_api::TaskMeta {
            task_id: "restart-claim".into(),
            role: "planner".into(),
            agent_id: None,
            card_id: None,
            planner_chat_id: Some("planner".into()),
        });
        gcx.chat_sessions
            .write()
            .await
            .insert("planner".into(), Arc::new(tokio::sync::Mutex::new(planner)));
        let task_dir = temp.path().join(".refact/tasks/restart-claim");
        tokio::fs::create_dir_all(&task_dir).await.unwrap();
        let mut original = failed_card(
            "T-1",
            Some("/retained/worktree".into()),
            Some("retained-branch".into()),
        );
        original.agent_worktree_name = Some("retained-id".into());
        let board = TaskBoard {
            owner_chat_id: Some("planner".into()),
            cards: vec![original.clone()],
            ..Default::default()
        };
        storage::save_board(gcx.clone(), "restart-claim", &board)
            .await
            .unwrap();
        let mut held = original.clone();
        held.paused_at = Some("pause-before-claim".into());
        let mut paused_board = board.clone();
        *paused_board.get_card_mut("T-1").unwrap() = held.clone();
        storage::save_board(gcx.clone(), "restart-claim", &paused_board)
            .await
            .unwrap();
        let paused_bytes = std::fs::read(task_dir.join("board.yaml")).unwrap();
        let error = crate::file_activity::TOOL_ACTOR
            .scope(
                "planner".into(),
                claim_restart(
                    gcx.clone(),
                    "restart-claim",
                    &held,
                    "new-agent",
                    "new-chat",
                    "resume",
                    None,
                    None,
                ),
            )
            .await
            .unwrap_err();
        assert!(error.contains("paused"));
        assert_eq!(
            std::fs::read(task_dir.join("board.yaml")).unwrap(),
            paused_bytes
        );
        storage::update_board_atomic(gcx.clone(), "restart-claim", {
            let original = original.clone();
            move |board| {
                *board.get_card_mut("T-1").unwrap() = original;
                Ok(())
            }
        })
        .await
        .unwrap();
        let queued = crate::file_activity::TOOL_ACTOR
            .scope(
                "planner".into(),
                claim_restart(
                    gcx.clone(),
                    "restart-claim",
                    &original,
                    "new-agent",
                    "new-chat",
                    "fresh",
                    None,
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(queued.column, "doing");
        assert_eq!(queued.agent_chat_id.as_deref(), Some("new-chat"));
        assert!(queued.started_at.is_none());
        assert_eq!(queued.agent_worktree, original.agent_worktree);
        assert_eq!(queued.final_report, original.final_report);
        let error = crate::file_activity::TOOL_ACTOR
            .scope(
                "planner".into(),
                claim_restart(
                    gcx.clone(),
                    "restart-claim",
                    &original,
                    "duplicate",
                    "duplicate-chat",
                    "fresh",
                    None,
                    None,
                ),
            )
            .await
            .unwrap_err();
        assert!(error.contains("changed while restart"));
        let current = storage::load_board(gcx, "restart-claim").await.unwrap();
        assert_eq!(
            current.get_card("T-1").unwrap().agent_chat_id,
            queued.agent_chat_id
        );
    }

    fn failed_card(id: &str, worktree: Option<String>, branch: Option<String>) -> BoardCard {
        BoardCard {
            id: id.to_string(),
            title: format!("Card {}", id),
            column: "failed".to_string(),
            priority: "P1".to_string(),
            depends_on: vec![],
            instructions: "Fix the bug".to_string(),
            assignee: Some("old-agent".to_string()),
            agent_chat_id: Some(format!("agent-{}-old", id)),
            status_updates: vec![StatusUpdate {
                timestamp: "2024-01-01T10:00:00Z".to_string(),
                message: "Agent started".to_string(),
            }],
            comments: vec![],
            final_report: Some("FAILED: network error after 3 retries".to_string()),
            final_report_structured: None,
            verifier_report: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: Some(Utc::now().to_rfc3339()),
            last_heartbeat_at: None,
            paused_at: None,
            paused_by: None,
            completed_at: Some(Utc::now().to_rfc3339()),
            agent_branch: branch,
            agent_worktree: worktree,
            agent_worktree_name: None,
            base_branch: None,
            base_commit: None,
            ab_variants: None,
            team_members: vec![],
            target_files: vec![],
            scope_guard_mode: Default::default(),
            attention: None,
            deliverable: None,
            verification: Vec::new(),
        }
    }

    #[test]
    fn restart_agent_fresh_clears_failure_and_sets_doing() {
        let mut card = failed_card("T-1", None, None);
        let new_id = "new-agent-1";
        let new_chat = "agent-T-1-new";

        mark_card_restarted_fresh(
            &mut card,
            new_id,
            new_chat,
            Some("refact/task/task-1/card/T-1/new".to_string()),
            Some("/tmp/wt".to_string()),
            Some("wt-new".to_string()),
        );

        assert_eq!(card.column, "doing");
        assert_eq!(card.assignee.as_deref(), Some(new_id));
        assert_eq!(card.agent_chat_id.as_deref(), Some(new_chat));
        assert!(card.completed_at.is_none());
        assert!(card.final_report.is_none());
        assert!(card
            .status_updates
            .iter()
            .any(|u| u.message.contains("Previous failure")));
        assert_eq!(card.agent_worktree.as_deref(), Some("/tmp/wt"));
        assert_eq!(card.agent_worktree_name.as_deref(), Some("wt-new"));
    }

    #[test]
    fn restart_agent_resume_keeps_worktree_fields() {
        let mut card = failed_card(
            "T-2",
            Some("/tmp/retained-wt".to_string()),
            Some("refact/task/task-1/card/T-2/old".to_string()),
        );
        let old_worktree = card.agent_worktree.clone();
        let old_branch = card.agent_branch.clone();
        let new_id = "resume-agent-1";
        let new_chat = "agent-T-2-resume";

        mark_card_restarted_resume(&mut card, new_id, new_chat);

        assert_eq!(card.column, "doing");
        assert_eq!(card.assignee.as_deref(), Some(new_id));
        assert_eq!(card.agent_chat_id.as_deref(), Some(new_chat));
        assert!(card.completed_at.is_none());
        assert!(card.final_report.is_none());
        assert!(card
            .status_updates
            .iter()
            .any(|u| u.message.contains("Previous failure")));
        assert!(card
            .status_updates
            .iter()
            .any(|u| u.message.contains("Resume restart")));
        assert_eq!(card.agent_worktree, old_worktree, "worktree path preserved");
        assert_eq!(card.agent_branch, old_branch, "branch preserved");
    }

    #[test]
    fn restart_agent_fresh_rollback_resets_card_to_failed() {
        let original = failed_card(
            "T-7",
            Some("/tmp/old-wt".to_string()),
            Some("old-branch".to_string()),
        );
        let mut board = TaskBoard::default();
        let mut restarted = original.clone();
        mark_card_restarted_fresh(
            &mut restarted,
            "new-agent",
            "agent-T-7-new",
            Some("new-branch".to_string()),
            Some("/tmp/new-wt".to_string()),
            Some("new-wt".to_string()),
        );
        board.cards.push(restarted);

        assert!(restore_original_card_if_current_agent(
            &mut board,
            &original,
            "agent-T-7-new"
        ));

        let card = board.get_card("T-7").unwrap();
        assert_eq!(card.column, original.column);
        assert_eq!(card.agent_chat_id, original.agent_chat_id);
        assert_eq!(card.assignee, original.assignee);
        assert_eq!(card.agent_worktree, original.agent_worktree);
        assert_eq!(card.agent_branch, original.agent_branch);
        assert_eq!(card.final_report, original.final_report);
        assert_eq!(card.completed_at, original.completed_at);
    }

    #[test]
    fn restart_agent_rollback_guard_keeps_newer_agent() {
        let original = failed_card("T-8", None, None);
        let mut board = TaskBoard::default();
        let mut newer = original.clone();
        mark_card_restarted_fresh(
            &mut newer,
            "newer-agent",
            "agent-T-8-newer",
            None,
            None,
            None,
        );
        board.cards.push(newer.clone());

        assert!(!restore_original_card_if_current_agent(
            &mut board,
            &original,
            "agent-T-8-stale"
        ));

        let card = board.get_card("T-8").unwrap();
        assert_eq!(card.agent_chat_id, newer.agent_chat_id);
        assert_eq!(card.assignee, newer.assignee);
        assert_eq!(card.column, "doing");
    }

    #[test]
    fn restart_agent_source_guard_rejects_stale_previous_binding() {
        let original = failed_card("T-10", Some("/tmp/original-wt".to_string()), None);
        let mut changed = original.clone();
        changed.agent_chat_id = Some("agent-T-10-newer".to_string());
        changed.assignee = Some("newer-agent".to_string());

        let err = ensure_restart_source_current(&changed, &original).unwrap_err();

        assert!(err.contains("changed while restart was preparing"), "{err}");
        assert!(err.contains("agent-T-10-newer"), "{err}");
    }
}
