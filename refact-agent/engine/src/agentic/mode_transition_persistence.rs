use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;
use uuid::Uuid;

use crate::agentic::mode_transition::transfer_goal_ownership;
use crate::call_validation::ChatMessage;
use refact_chat_history::trajectory_ops::sanitize_messages_for_new_thread;
use refact_chat_history::trajectory_snapshot::TrajectorySnapshot;

fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// The destination always starts with the same authoritative report artifact.
pub fn transition_report(
    messages: &[ChatMessage],
    source_version: u64,
    model: String,
    from_mode: String,
    to_mode: String,
) -> Result<Vec<ChatMessage>, String> {
    let mut payload = sanitize_messages_for_new_thread(messages);
    for message in &mut payload {
        if message.message_id.is_empty() {
            message.message_id = Uuid::new_v4().to_string();
        }
    }
    Ok(vec![
        refact_core::active_context::make_reconstruction_report(
            payload,
            refact_core::active_context::ReconstructionMetadata {
                source_version: Some(source_version),
                model: Some(model),
                trigger: Some("mode_transition".into()),
                from_mode: Some(from_mode),
                to_mode: Some(to_mode),
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?,
    ])
}

pub fn transition_fingerprint(session: &crate::chat::types::ChatSession) -> Value {
    json!({"thread": session.thread, "goal": session.goal, "ledger": session.goal_ledger,
        "project": session.work_project_root, "paused": session.runtime.paused,
        "deliveries": session.pending_deliveries_for_snapshot(), "live": crate::chat::context_rebuild::live_state_fingerprint(session)})
}

pub fn transition_source_goal(
    session: &crate::chat::types::ChatSession,
) -> Option<refact_chat_api::GoalSnapshot> {
    let mut goal = session.goal.clone();
    if let Some(state) = refact_chat_api::reduce_goal_ledger(&session.goal_ledger) {
        let goal = goal.get_or_insert_with(Default::default);
        state.apply_to_snapshot(goal);
    }
    goal
}

/// Transfer only the active view, writing it back without touching archive bytes.
/// Legacy input is explicitly rebuilt but its source history is never migrated.
pub fn transition_goal(
    raw: &[ChatMessage],
    goal: Option<&refact_chat_api::GoalSnapshot>,
    source_id: &str,
    target_id: &str,
    mode: &str,
) -> Result<crate::agentic::mode_transition::GoalTransferResult, String> {
    if goal.is_some_and(|goal| matches!(goal.owner, Some(refact_chat_api::GoalOwner::Task { .. })))
    {
        return Ok(crate::agentic::mode_transition::GoalTransferResult {
            source_messages: raw.to_vec(),
            source_goal: None,
            target_messages: Vec::new(),
            target_goal: None,
        });
    }
    let input =
        refact_core::active_context::legacy_rebuild_input(raw).map_err(|e| e.to_string())?;
    let mut transfer = transfer_goal_ownership(
        &input,
        goal,
        &[],
        source_id,
        target_id,
        mode,
        epoch_ms_now(),
    );
    if transfer.transferred() {
        // Control messages inside the report are immutable reconstruction input.
        // Ledger/snapshot ownership wins over their historical active metadata.
        if refact_core::active_context::active_context(raw)
            .map(|active| active.report_index.is_some())
            .unwrap_or(true)
        {
            transfer.source_messages = raw.to_vec();
        }
    }
    Ok(transfer)
}

#[derive(Debug)]
pub enum TransitionCommitError {
    PlannerOwnershipMoved(String),
    Failed(String),
}

impl From<String> for TransitionCommitError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<TransitionCommitError> for String {
    fn from(error: TransitionCommitError) -> Self {
        match error {
            TransitionCommitError::PlannerOwnershipMoved(error)
            | TransitionCommitError::Failed(error) => error,
        }
    }
}

fn classify_planner_custody_refusal(task_id: &str, error: String) -> TransitionCommitError {
    let foreign_owner = error
        .strip_prefix(&format!(
            "This chat no longer owns task board {task_id}; the current planner chat is "
        ))
        .and_then(|owner| owner.strip_suffix(". Continue there or transfer ownership."))
        .is_some_and(|owner| !owner.is_empty());
    if foreign_owner
        || error == "task board mutation requires the owning planner chat"
        || error == "Task planner owner changed during transfer"
    {
        TransitionCommitError::PlannerOwnershipMoved(error)
    } else {
        TransitionCommitError::Failed(error)
    }
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub static AFTER_PLANNER_STAGED:
        std::cell::RefCell<Option<futures::future::BoxFuture<'static, ()>>>;
}

pub struct TransitionPin {
    version: u64,
    fingerprint: Value,
    marker: Option<Value>,
    abort: Arc<std::sync::atomic::AtomicBool>,
    aborted: bool,
    continuation: bool,
    first_reply: bool,
}

impl TransitionPin {
    pub fn capture(source: &crate::chat::types::ChatSession) -> Self {
        Self {
            version: source.trajectory_version,
            fingerprint: transition_fingerprint(source),
            marker: source.pending_mode_handoff.clone(),
            abort: source.abort_flag.clone(),
            aborted: source.abort_flag.load(std::sync::atomic::Ordering::Acquire),
            continuation: false,
            first_reply: false,
        }
    }

    pub fn for_continuation(mut self, first_reply: bool) -> Self {
        self.continuation = true;
        self.first_reply = first_reply;
        self
    }

    fn check(&self, source: &crate::chat::types::ChatSession) -> Result<(), TransitionCommitError> {
        if source.closed
            || self.version != source.trajectory_version
            || self.marker != source.pending_mode_handoff
            || self.fingerprint != transition_fingerprint(source)
            || !Arc::ptr_eq(&self.abort, &source.abort_flag)
        {
            return Err(TransitionCommitError::Failed(
                "Source trajectory changed during transition publication".into(),
            ));
        }
        Ok(())
    }
}

pub async fn persist_transition(
    gcx: Arc<crate::global_context::GlobalContext>,
    source: Arc<AMutex<crate::chat::types::ChatSession>>,
    pin: TransitionPin,
    snapshot: &TrajectorySnapshot,
    transfer: &crate::agentic::mode_transition::GoalTransferResult,
) -> Result<(), TransitionCommitError> {
    use crate::chat::trajectories::{
        activate_transition, publish_transition_source, save_trajectory_snapshot, stage_transition,
    };
    let (source_id, source_mode, source_goal, project) = {
        let source = source.lock().await;
        pin.check(&source)?;
        (
            source.chat_id.clone(),
            source.thread.mode.clone(),
            source.goal.clone(),
            crate::coordination::scope::session_source_root(&source),
        )
    };
    let planner = snapshot
        .task_meta
        .as_ref()
        .filter(|meta| snapshot.mode == "task_planner" && meta.role == "planner");
    let destination_dir = if pin.continuation && snapshot.task_meta.is_none() {
        let project = if pin.first_reply && project.is_none() {
            match snapshot.admission_scope.as_ref() {
                Some(refact_chat_api::AdmissionScope::Project {
                    root,
                }) => Some(root.clone()),
                Some(refact_chat_api::AdmissionScope::Global) => {
                    // An explicitly global child must not be adopted by the first open workspace.
                    return crate::chat::trajectories::save_new_continuation_snapshot(
                        gcx.clone(),
                        snapshot.clone(),
                        Some(&crate::chat::trajectories::get_global_trajectories_dir(gcx).await),
                    )
                    .await
                    .map_err(Into::into);
                }
                None => None,
            }
        } else {
            project
        };
        crate::chat::trajectories::continuation_destination_dir(
            gcx.clone(),
            project.as_deref(),
            &source_id,
        )
        .await?
    } else {
        None
    };
    if planner.is_none() && !transfer.transferred() {
        if pin.first_reply || destination_dir.is_some() {
            return crate::chat::trajectories::save_new_continuation_snapshot(
                gcx,
                snapshot.clone(),
                destination_dir.as_deref(),
            )
            .await
            .map_err(Into::into);
        }
        return save_trajectory_snapshot(gcx, snapshot.clone())
            .await
            .map_err(Into::into);
    }
    let canonical = match planner {
        Some(meta) => crate::tasks::goal::preflight_planner_transition(
            gcx.clone(),
            &meta.task_id,
            &source_id,
            &snapshot.chat_id,
            source_goal.as_ref(),
        )
        .await
        .map_err(|error| classify_planner_custody_refusal(&meta.task_id, error))?,
        None => None,
    };
    let mut staged = snapshot.clone();
    staged.goal = None;
    staged.goal_ledger.clear();
    let mut messages = refact_core::active_context::legacy_rebuild_input(&staged.messages)
        .map_err(|e| e.to_string())?;
    messages.retain(|message| {
        !matches!(message.role.as_str(), "goal" | "plan")
            && !matches!(
                message
                    .extra
                    .get("event")
                    .and_then(|event| event.get("subkind"))
                    .and_then(Value::as_str),
                Some("goal_delta" | "plan_delta" | "goal_pursuit")
            )
    });
    staged.messages = transition_report(
        &messages,
        pin.version,
        snapshot.model.clone(),
        source_mode.clone(),
        snapshot.mode.clone(),
    )?;
    let destination_pin = stage_transition(gcx.clone(), staged, destination_dir.as_deref()).await?;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(race) = AFTER_PLANNER_STAGED
        .try_with(|race| race.borrow_mut().take())
        .ok()
        .flatten()
    {
        race.await;
    }
    {
        let live = source.lock().await;
        pin.check(&live)?;
    }
    let mut destination = snapshot.clone();
    if let Some(meta) = planner {
        let abort = pin.abort.clone();
        let aborted = pin.aborted;
        crate::tasks::goal::move_planner_controller_when(
            gcx.clone(),
            &meta.task_id,
            &source_id,
            &snapshot.chat_id,
            pin.continuation,
            move || abort.load(std::sync::atomic::Ordering::Acquire) == aborted,
        )
        .await
        .map_err(|error| classify_planner_custody_refusal(&meta.task_id, error))?;
        if let Some(record) = canonical {
            destination.goal = record.snapshot(&meta.task_id);
            destination.goal_ledger = record.ledger;
            messages.extend(record.messages);
            destination.messages = transition_report(
                &messages,
                pin.version,
                snapshot.model.clone(),
                source_mode,
                snapshot.mode.clone(),
            )?;
        } else if destination.goal.is_some() {
            crate::tasks::goal::initialize_transition_goal(
                gcx.clone(),
                &meta.task_id,
                &snapshot.chat_id,
                refact_core::active_context::legacy_rebuild_input(&snapshot.messages)
                    .map_err(|e| e.to_string())?,
                snapshot.goal_ledger.clone(),
            )
            .await?;
        }
    }
    let version = {
        let mut live = source.lock().await;
        if transfer.transferred() {
            pin.check(&live)?;
            crate::chat::trajectories::validate_trajectory_id(&live.chat_id).map_err(|e| {
                TransitionCommitError::Failed(format!(
                    "Source unavailable; inactive destination {} retained: {}",
                    snapshot.chat_id, e.message
                ))
            })?;
            live.goal_ledger_append(refact_chat_api::GoalLedgerOp::TransferredOut {
                target_chat_id: snapshot.chat_id.clone(),
            });
            live.set_goal_projection(transfer.source_goal.clone());
            live.reset_cache_guard_snapshot();
            live.thread.previous_response_id = None;
            live.thread.frozen_request_prefix = None;
            live.provider_usage_stale = true;
            live.replace_messages(transfer.source_messages.clone());
            live.emit_goal_status();
            let event = live.snapshot();
            live.emit(event);
        } else if let Some(meta) = planner {
            if let Some(goal) = live.goal.as_mut().filter(|goal| {
                goal.owner
                    == Some(refact_chat_api::GoalOwner::Task {
                        id: meta.task_id.clone(),
                    })
            }) {
                goal.active = false;
                goal.status = refact_chat_api::GoalStatus::Paused;
                live.mark_persisted_runtime_changed();
                live.emit_goal_status();
            }
        }
        live.trajectory_version
    };
    if transfer.transferred() {
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        publish_transition_source(&app, &source, version)
            .await
            .map_err(|error| {
                TransitionCommitError::Failed(format!(
                    "Source publication failed; inactive destination {} retained: {error}",
                    snapshot.chat_id
                ))
            })?;
    }
    destination.version += 1;
    activate_transition(
        gcx,
        destination,
        &destination_pin,
        destination_dir.as_deref(),
    )
    .await
    .map_err(|error| {
        TransitionCommitError::Failed(format!(
            "Destination {} activation requires recovery: {error}",
            snapshot.chat_id
        ))
    })
}

#[cfg(test)]
mod deferred_tests {
    use super::*;

    #[test]
    fn report_transfer_preserves_archive_and_ledger_stop_wins() {
        let mut session = crate::chat::types::ChatSession::new("source".into());
        session.install_goal("agent", "Ship safely", true, Default::default());
        let active = session.messages.clone();
        let mut raw = vec![ChatMessage::new("user".into(), "immutable archive".into())];
        raw.extend(
            transition_report(&active, 1, "model".into(), "agent".into(), "agent".into()).unwrap(),
        );
        let archive = serde_json::to_vec(&raw).unwrap();
        let transfer =
            transition_goal(&raw, session.goal.as_ref(), "source", "target", "agent").unwrap();
        assert!(transfer.transferred());
        assert_eq!(
            serde_json::to_vec(&transfer.source_messages).unwrap(),
            archive
        );
        let report = transition_report(
            &transfer.target_messages,
            1,
            "model".into(),
            "agent".into(),
            "agent".into(),
        )
        .unwrap();
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].role, "compression_report");
        assert!(refact_core::active_context::active_context(&report)
            .unwrap()
            .messages
            .iter()
            .any(|m| m.role == "goal"));
        session.goal_ledger_append(refact_chat_api::GoalLedgerOp::StatusChanged {
            from: refact_chat_api::GoalStatus::Active,
            to: refact_chat_api::GoalStatus::Stopped,
            reason: "user stop".into(),
        });
        let goal = transition_source_goal(&session);
        assert!(
            !transition_goal(&raw, goal.as_ref(), "source", "target", "agent")
                .unwrap()
                .transferred()
        );
    }
}

#[cfg(test)]
mod custody_tests {
    use super::*;

    #[test]
    fn planner_custody_refusals_are_classified_only_when_exact() {
        for refusal in [
            "task board mutation requires the owning planner chat",
            "Task planner owner changed during transfer",
            "This chat no longer owns task board task-1; the current planner chat is planner-task-1-2. Continue there or transfer ownership.",
        ] {
            assert!(matches!(
                classify_planner_custody_refusal("task-1", refusal.to_string()),
                TransitionCommitError::PlannerOwnershipMoved(error) if error == refusal
            ));
        }
        for unrelated in [
            "task board has no owner; claim ownership first",
            "Task planner owner changed during transfer; refresh before continuing",
            "Cannot replace an existing task goal with an independent source goal",
            "Invalid task goal: expected value at line 1 column 1",
            "owner epoch exhausted",
            "This chat no longer owns task board task-2; the current planner chat is planner-task-2-2. Continue there or transfer ownership.",
            "This chat no longer owns task board task-1; the current planner chat is . Continue there or transfer ownership.",
            "Planner destination planner-task-1-3 retained; activation requires recovery: task board mutation requires the owning planner chat",
        ] {
            assert!(matches!(
                classify_planner_custody_refusal("task-1", unrelated.to_string()),
                TransitionCommitError::Failed(error) if error == unrelated
            ));
        }
    }
}
