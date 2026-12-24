use std::path::{Path, PathBuf};
use std::sync::Arc;

use refact_chat_api::{GoalLedgerEntry, GoalLedgerOp, GoalOwner, GoalSnapshot, GoalStatus};
use refact_work_core::store::goals::{GoalWork, GoalWorkCustody, GoalWorkError, GoalWorkRevision};
use refact_work_core::{CoordinationStore, ProjectAccess, ProjectKey, WorkKey};
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::global_context::SharedGlobalContext;

use super::trajectories::{self, LoadedTrajectory};
use super::types::ChatSession;

#[derive(Serialize, Deserialize)]
pub(super) struct RetainedGoal {
    pub goal: GoalSnapshot,
    pub ledger: Vec<GoalLedgerEntry>,
    pub controls: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_paths: Option<Vec<PathBuf>>,
}

pub(crate) fn recorded_source_paths(mut state: serde_json::Value) -> Vec<PathBuf> {
    state
        .as_object_mut()
        .and_then(|fields| fields.remove("source_paths"))
        .and_then(|paths| serde_json::from_value(paths).ok())
        .unwrap_or_default()
}

pub(super) struct AdoptedGoal {
    pub key: WorkKey,
    pub revision: GoalWorkRevision,
    pub state: RetainedGoal,
    last_attempt: u64,
    custody: GoalWorkCustody,
}

impl AdoptedGoal {
    fn decode(record: GoalWork, controller: &str) -> Result<Self, String> {
        if record.controller_chat_id.as_deref() != Some(controller) {
            return Err("The chat no longer controls this goal; reload its custody".into());
        }
        let state: RetainedGoal = serde_json::from_value(record.state)
            .map_err(|_| "The durable goal state is unreadable")?;
        if !matches!(&state.goal.owner, Some(GoalOwner::Chat { id }) if id == controller)
            || state.goal.budget.supervised
        {
            return Err("The durable goal does not match its controller".into());
        }
        state.validate_controls()?;
        Ok(Self {
            key: record.key.clone(),
            revision: record.revision,
            state,
            last_attempt: record.last_attempt,
            custody: GoalWorkCustody {
                key: record.key,
                origin_chat_id: record.origin_chat_id,
                controller_chat_id: record.controller_chat_id,
                revision: record.revision,
            },
        })
    }
}

pub(super) struct GoalDestination<'a> {
    gcx: &'a SharedGlobalContext,
    model: String,
    catalog: Option<(u64, Arc<crate::caps::CodeAssistantCaps>)>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AdoptionReceipt {
    Adopted { custody: GoalWorkCustody },
    CommittedReadbackBlocked { detail: &'static str },
}

impl<'a> GoalDestination<'a> {
    fn resolved(gcx: &'a SharedGlobalContext, model: &str) -> Self {
        Self {
            gcx,
            model: model.into(),
            catalog: None,
        }
    }

    async fn receiver(gcx: &'a SharedGlobalContext, requested_model: &str) -> Result<Self, String> {
        let generation = gcx.client_state_refresh.caps_generation();
        let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0)
            .await
            .map_err(|_| "The receiver model catalog is unavailable")?;
        let model = crate::caps::resolve_chat_model(caps.clone(), requested_model)
            .ok()
            .filter(|model| model.base.enabled)
            .ok_or("Select an available model in the receiver before recovering work")?;
        Ok(Self {
            gcx,
            model: model.base.id.clone(),
            catalog: Some((generation, caps)),
        })
    }

    #[cfg(test)]
    pub(super) fn test(gcx: &'a SharedGlobalContext, model: &str) -> Self {
        Self::resolved(gcx, model)
    }

    fn check(&self, store_path: &Path, state: Option<&RetainedGoal>) -> Result<(), String> {
        use crate::privacy::filename_filter;

        if let Some((generation, caps)) = &self.catalog {
            if !crate::global_context::caps_snapshot_is_current(self.gcx, *generation, caps) {
                return Err("The receiver model catalog changed or is unavailable; retry with current settings".into());
            }
        }
        let paths = state.and_then(|state| state.source_paths.as_deref());
        if self.model.trim().is_empty() {
            return Err("Select a model before recovering retained work".into());
        }
        let destination = crate::privacy::records::provider_destination(&self.model);
        let known_provenance = state.is_none() || paths.is_some_and(|paths| !paths.is_empty());
        filename_filter::check_paths_with_provenance(
            self.gcx,
            &destination,
            std::iter::once(store_path).chain(paths.into_iter().flatten().map(PathBuf::as_path)),
            known_provenance,
        )
        .map_err(|error| match error {
            filename_filter::PathCheckError::Denied(_) => {
                "The destination privacy policy does not allow this retained goal".into()
            }
            filename_filter::PathCheckError::Unavailable(_) => {
                "Destination privacy policy unavailable; retry with the current settings".into()
            }
            filename_filter::PathCheckError::Refused(message) => message,
        })
    }
}

// The caller supplies a project-scoped store, an authorized receiver, and its resolved model.
#[cfg(test)]
pub(super) async fn adopt(
    store: &CoordinationStore,
    access: &ProjectAccess,
    key: &WorkKey,
    revision: GoalWorkRevision,
    controller: &str,
    at_ms: u64,
    destination: &GoalDestination<'_>,
    receiver_guard: impl Send + 'static,
) -> Result<AdoptedGoal, String> {
    let adopted = commit_adoption(
        store,
        access,
        key,
        revision,
        controller,
        None,
        at_ms,
        destination,
        None,
        receiver_guard,
    )
    .await?;
    check_adoption_readback(destination, store.path(), &adopted)?;
    Ok(adopted)
}

/// Gives `controller` custody of the work. `from` is the chat that directs it now: `None`
/// adopts unassigned work, `Some` transfers work from the chat directing it.
async fn commit_adoption(
    store: &CoordinationStore,
    access: &ProjectAccess,
    key: &WorkKey,
    revision: GoalWorkRevision,
    controller: &str,
    from: Option<&str>,
    at_ms: u64,
    destination: &GoalDestination<'_>,
    caller: Option<&GoalDestination<'_>>,
    receiver_guard: impl Send + 'static,
) -> Result<AdoptedGoal, String> {
    destination.check(store.path(), None)?;
    if let Some(caller) = caller {
        caller.check(store.path(), None)?;
    }
    let record = store
        .get_goal_work(access, key)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| GoalWorkError::Missing.to_string())?;
    if record.controller_chat_id.as_deref() == Some(controller)
        && revision.custody.checked_add(1) == Some(record.revision.custody)
        && revision.state.checked_add(1) == Some(record.revision.state)
    {
        return AdoptedGoal::decode(record, controller);
    }
    let mut state: RetainedGoal = serde_json::from_value(record.state)
        .map_err(|_| "The retained goal state is unreadable")?;
    destination.check(store.path(), Some(&state))?;
    if let Some(caller) = caller {
        caller.check(store.path(), Some(&state))?;
    }
    if record.revision != revision || record.controller_chat_id.as_deref() != from {
        return Err("Goal custody changed; reload the goal by exact work key and retry with its current revisions".into());
    }
    if from.is_none() && record.origin_chat_id == controller {
        return Err(
            "Recover this work in a replacement chat, not the predecessor trajectory".into(),
        );
    }
    if from == Some(controller) {
        return Err("The work is already directed by that chat".into());
    }
    state.prepare_adoption(from.unwrap_or(&record.origin_chat_id), controller, at_ms)?;
    let state = serde_json::to_value(state).map_err(|error| error.to_string())?;
    let committed = match from {
        None => {
            store
                .adopt_goal_work_guarded(access, key, revision, controller, state, receiver_guard)
                .await
        }
        Some(from) => {
            store
                .transfer_goal_work_guarded(access, key, revision, from, controller, state, receiver_guard)
                .await
        }
    }
    .map_err(|error| match error {
        GoalWorkError::Stale { .. } => "Goal custody changed; reload the goal by exact work key and retry with its current revisions".into(),
        other => other.to_string(),
    })?;
    AdoptedGoal::decode(committed, controller)
}

#[cfg(test)]
fn check_adoption_readback(
    destination: &GoalDestination<'_>,
    path: &Path,
    adopted: &AdoptedGoal,
) -> Result<(), String> {
    destination.check(path, Some(&adopted.state)).map_err(|error| {
        format!("Custody committed, but the goal is not attached: {error}. Recheck the destination policy and recover by controller.")
    })
}

pub fn adoption_target(
    request: &refact_chat_api::send::AdoptGoalWorkRequest,
) -> Result<(WorkKey, GoalWorkRevision), String> {
    goal_work_target(
        &request.work_id,
        request.custody_revision,
        request.state_revision,
    )
}

pub(crate) fn goal_work_target(
    work_id: &str,
    custody_revision: i64,
    state_revision: i64,
) -> Result<(WorkKey, GoalWorkRevision), String> {
    let id = work_id
        .strip_prefix("goal:")
        .filter(|id| !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
        .ok_or("Provide the exact goal work ID from work inspection")?;
    if custody_revision < 1 || state_revision < 1 {
        return Err("Provide positive custody and state revisions from work inspection".into());
    }
    Ok((
        WorkKey::goal(id),
        GoalWorkRevision {
            custody: custody_revision,
            state: state_revision,
        },
    ))
}

pub async fn adopt_for_saved_receiver(
    app: &AppState,
    receiver: &Arc<tokio::sync::Mutex<ChatSession>>,
    authorized_root: &Path,
    caller_model: Option<&str>,
    key: &WorkKey,
    revision: GoalWorkRevision,
) -> Result<AdoptionReceipt, String> {
    custody_to_saved_receiver(
        app,
        receiver,
        authorized_root,
        caller_model,
        key,
        revision,
        None,
    )
    .await
}

/// Hands goal work from `from`, the chat directing it, to a saved receiver in one durable step.
/// The receiver holds a paused working copy until it is resumed; `from` no longer directs it.
pub async fn transfer_to_saved_receiver(
    app: &AppState,
    receiver: &Arc<tokio::sync::Mutex<ChatSession>>,
    authorized_root: &Path,
    caller_model: Option<&str>,
    key: &WorkKey,
    revision: GoalWorkRevision,
    from: &str,
) -> Result<AdoptionReceipt, String> {
    custody_to_saved_receiver(
        app,
        receiver,
        authorized_root,
        caller_model,
        key,
        revision,
        Some(from.to_owned()),
    )
    .await
}

async fn custody_to_saved_receiver(
    app: &AppState,
    receiver: &Arc<tokio::sync::Mutex<ChatSession>>,
    authorized_root: &Path,
    caller_model: Option<&str>,
    key: &WorkKey,
    revision: GoalWorkRevision,
    from: Option<String>,
) -> Result<AdoptionReceipt, String> {
    let app = app.clone();
    let receiver = receiver.clone();
    let authorized_root = authorized_root.to_owned();
    let key = key.clone();
    let caller_model = caller_model.map(str::to_owned);
    super::session_runtime::finish_lifecycle_on_drop(app.chat.sessions.clone(), async move {
        let receipt = adopt_for_saved_receiver_inner(
            &app,
            &receiver,
            &authorized_root,
            caller_model.as_deref(),
            &key,
            revision,
            from.as_deref(),
        )
        .await?;
        // The former controller lets go in the same uncancellable step, so it never keeps
        // directing work the store already handed on.
        if let Some(from) = from {
            let to = receiver.lock().await.chat_id.clone();
            let former = app.chat.sessions.read().await.get(&from).cloned();
            if let Some(former) = former.filter(|_| from != to) {
                former.lock().await.release_transferred_work(&key, &to);
            }
        }
        Ok(receipt)
    })
    .await?
}

async fn try_lock_goal_source(
    lock_path: PathBuf,
) -> Result<Option<super::persistence::SourceLock>, String> {
    use refact_runtime_api::event_bus::payload::ChatPersistenceFailure;
    match tokio::task::spawn_blocking(move || super::persistence::source_lock(&lock_path))
        .await
        .map_err(|_| "The goal custody guard is unavailable")?
    {
        Ok(guard) => Ok(Some(guard)),
        Err(ChatPersistenceFailure::SourceBusy) => Ok(None),
        Err(reason) => Err(format!("The goal custody guard is unavailable: {reason:?}")),
    }
}

async fn try_lock_custody_lifecycle(
    path: &Path,
) -> Result<Option<super::persistence::SourceLock>, String> {
    try_lock_goal_source(path.with_extension("trajectory-custody.lock")).await
}

pub(super) async fn lock_custody_lifecycle(
    path: &Path,
) -> Result<super::persistence::SourceLock, String> {
    try_lock_custody_lifecycle(path)
        .await?
        .ok_or_else(|| "The goal custody guard is unavailable: SourceBusy".into())
}

/// Like `lock_custody_lifecycle`, but rides out a save or wake briefly holding the guard.
pub(super) async fn wait_custody_lifecycle(
    path: &Path,
) -> Result<super::persistence::SourceLock, String> {
    for delay_ms in [10, 20, 40, 80, 160, 320, 640] {
        if let Some(guard) = try_lock_custody_lifecycle(path).await? {
            return Ok(guard);
        }
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
    lock_custody_lifecycle(path).await
}

/// Match the saved receiver's verified workspace against the prior authority. Only normalize
/// equivalent Windows spellings; resolving the authorized path could follow a retargeted root.
async fn authorized_saved_receiver_root(
    app: &AppState,
    path: &Path,
    authorized_root: &Path,
) -> Result<PathBuf, String> {
    let root = crate::coordination::scope::restored_source_root(app, path)
        .await
        .filter(|root| root == dunce::simplified(authorized_root))
        .ok_or("The saved receiver is outside the authorized project")?;
    let canonical = tokio::fs::canonicalize(&root)
        .await
        .map_err(|_| "The authorized project is unavailable")?;
    if dunce::simplified(&canonical) != root {
        return Err("The authorized project changed".into());
    }
    Ok(canonical)
}

async fn adopt_for_saved_receiver_inner(
    app: &AppState,
    receiver: &Arc<tokio::sync::Mutex<ChatSession>>,
    authorized_root: &Path,
    caller_model: Option<&str>,
    key: &WorkKey,
    revision: GoalWorkRevision,
    from: Option<&str>,
) -> Result<AdoptionReceipt, String> {
    let caller = caller_model.map(|model| GoalDestination::resolved(&app.gcx, model));
    let (chat_id, path, requested_model) = {
        let session = receiver.lock().await;
        check_receiver(&session, key)?;
        let (path, _) = session
            .persistence_binding
            .as_ref()
            .ok_or("Save the receiver first")?;
        (
            session.chat_id.clone(),
            path.clone(),
            session.thread.model.clone(),
        )
    };
    let root = authorized_saved_receiver_root(app, &path, authorized_root).await?;
    if crate::supervision::authority::chat_is_supervised(&chat_id)?
        || app
            .agents
            .find_agent_id_by_child_chat_id(&chat_id)
            .await
            .is_some()
    {
        return Err(
            "Adoption requires an ordinary receiver without a separate execution owner".into(),
        );
    }
    let destination = GoalDestination::receiver(&app.gcx, &requested_model).await?;
    let (store, access) = open_store(&root).await?;
    let _attachment = super::worktree_lifecycle::try_transition_lock(receiver)?;
    let custody_guard = Arc::new(wait_custody_lifecycle(&path).await?);
    let backing = Arc::new(trajectories::wait_trajectory_backing(&path).await?);
    let observed_path = path.clone();
    let pin = tokio::task::spawn_blocking(move || super::persistence::file_pin(&observed_path))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .ok_or("The saved receiver backing is unavailable")?;

    let mut session = receiver.lock().await;
    check_receiver(&session, key)?;
    if session.thread.model != requested_model
        || !session
            .persistence_binding
            .as_ref()
            .is_some_and(|(bound, _)| *bound == path)
        || !session
            .persistence_source
            .as_ref()
            .is_some_and(|source| source.matches_backing(Some(pin)))
        || !app.chat.sessions.try_read().is_ok_and(|sessions| {
            sessions
                .get(&chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, receiver))
        })
        || super::session_runtime::session_restoring(&app.chat.sessions, receiver)
        || super::session_runtime::reserved_for_delete(&app.chat.sessions, &chat_id)
        || app.gcx.shutdown.is_cancelled()
    {
        return Err(
            "The receiver's settings, backing, or lifecycle changed; reload it before adoption"
                .into(),
        );
    }
    let reservation = Arc::new(
        super::session_runtime::reserve_for_delete(&app.chat.sessions, &chat_id)
            .ok_or("A receiver lifecycle operation is in progress; retry adoption")?,
    );

    let adopted = commit_adoption(
        &store,
        &access,
        key,
        revision,
        &chat_id,
        from,
        crate::agents::approval::now_ms(),
        &destination,
        caller.as_ref(),
        (backing.clone(), reservation.clone(), custody_guard.clone()),
    )
    .await?;
    session.project_goal_custody = Some(adopted.custody.clone());
    if destination
        .check(store.path(), Some(&adopted.state))
        .is_err()
        || caller
            .as_ref()
            .is_some_and(|caller| caller.check(store.path(), Some(&adopted.state)).is_err())
    {
        return Ok(AdoptionReceipt::CommittedReadbackBlocked {
            detail: "Custody is saved. No goal content was attached. Recheck privacy and retry the same adoption to read the receipt.",
        });
    }
    Ok(AdoptionReceipt::Adopted {
        custody: adopted.custody,
    })
}

fn check_receiver(session: &ChatSession, key: &WorkKey) -> Result<(), String> {
    if !super::draft_settings::ordinary_thread(&session.thread)
        || matches!(
            session.thread.mode.as_str(),
            "task_agent" | "task_planner" | "buddy"
        )
    {
        return Err("Adoption requires an ordinary receiver".into());
    }
    let working_copy = session
        .project_goal_custody
        .as_ref()
        .is_some_and(|custody| &custody.key == key)
        && local_goal_links_custody(key, &session.messages, session.goal.as_ref());
    if session
        .project_goal_custody
        .as_ref()
        .is_some_and(|custody| &custody.key != key)
        || (!working_copy
            && (session.goal.is_some() || ChatSession::has_local_goal_controls(&session.messages)))
    {
        return Err("Choose a receiver without a local or durable goal".into());
    }
    super::worktree_lifecycle::check_idle_attachment(session)
        .map_err(|_| "Adoption waits for an idle receiver; retry at the next safe boundary")?;
    if working_copy {
        return Ok(());
    }
    if session.trajectory_dirty
        || session
            .native_commands_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
        || !session.command_queue.is_empty()
        || session.commands_taken != 0
        || !trajectories::live_trajectory_is_saved(session)
        || session.external_reload_pending.is_some()
        || !session.post_tool_side_effects.is_empty()
        || !session.pending_deliveries.is_empty()
        || !session.delivery_wake_sources.is_empty()
    {
        return Err(
            "Wait for the receiver's save and reconcile pending activity before adopting work"
                .into(),
        );
    }
    Ok(())
}

/// The goal event that durably records an attempt whose external effects are uncertain.
pub(crate) const ATTEMPT_INTERRUPTED: &str = "attempt_interrupted";
/// The transcript event that installs a working copy of durable work; it names the work.
pub(crate) const ADOPTED_RESUME_SOURCE: &str = "chat.goal.adopted_resume";
/// The goal event a controller's `reconciled` fact leaves; it closes one interrupted attempt.
pub(crate) const ATTEMPT_RECONCILED: &str = "work_reconciled";

fn event_attempt(event: &refact_chat_api::GoalEvent) -> Option<u64> {
    serde_json::from_str::<serde_json::Value>(&event.text)
        .ok()?
        .get("attempt")?
        .as_u64()
}

/// Attempts recorded as interrupted whose effects no controller has reconciled yet, oldest first.
/// They are reported on every resume until a `reconciled` fact closes them.
pub fn unreconciled_attempts(ledger: &[GoalLedgerEntry]) -> Vec<u64> {
    let mut open = Vec::new();
    for entry in ledger {
        let GoalLedgerOp::EventPushed {
            event,
        } = &entry.op
        else {
            continue;
        };
        match (event.kind.as_str(), event_attempt(event)) {
            (ATTEMPT_INTERRUPTED, Some(attempt)) if !open.contains(&attempt) => open.push(attempt),
            (ATTEMPT_RECONCILED, Some(attempt)) => open.retain(|open| *open != attempt),
            _ => {}
        }
    }
    open
}

impl RetainedGoal {
    fn push_event(&mut self, event: refact_chat_api::GoalEvent, at_ms: u64) -> Result<(), String> {
        use super::types::GoalSnapshotBudgetExt;
        let seq = self
            .ledger
            .last()
            .map_or(Some(1), |entry| entry.seq.checked_add(1))
            .ok_or("The retained goal ledger sequence is exhausted")?;
        self.goal.goal_push_event(event.clone());
        self.ledger.push(GoalLedgerEntry {
            seq,
            at_ms,
            op: GoalLedgerOp::EventPushed {
                event,
            },
        });
        Ok(())
    }

    fn stop(&mut self, at_ms: u64) -> Result<(), String> {
        self.set_status(GoalStatus::Stopped, "goal_control", at_ms)
    }

    fn set_status(&mut self, to: GoalStatus, reason: &str, at_ms: u64) -> Result<(), String> {
        let from = self.goal.status;
        if from == to {
            return Ok(());
        }
        if matches!(from, GoalStatus::Completed | GoalStatus::Transferred) {
            return Err("Completed or transferred goal work cannot change status".into());
        }
        let seq = self
            .ledger
            .last()
            .map_or(Some(1), |entry| entry.seq.checked_add(1))
            .ok_or("The retained goal ledger sequence is exhausted")?;
        self.goal.status = to;
        self.goal.stop_reason = (to == GoalStatus::Stopped).then(|| reason.to_owned());
        self.ledger.push(GoalLedgerEntry {
            seq,
            at_ms,
            op: GoalLedgerOp::StatusChanged {
                from,
                to,
                reason: reason.to_owned(),
            },
        });
        Ok(())
    }

    fn validate_controls(&self) -> Result<(), String> {
        let Some((0, base_id)) = goal_base(&self.controls, &self.goal) else {
            return Err("The retained goal has no recoverable base control".into());
        };
        if self.controls[1..]
            .iter()
            .any(|message| !goal_delta_for(message, base_id))
        {
            return Err("The retained goal contains unrelated controls".into());
        }
        Ok(())
    }

    /// Makes the goal `controller`'s, held paused. `owner` is the chat that owns it now: its
    /// origin for unassigned work, the chat directing it for a transfer.
    fn prepare_adoption(
        &mut self,
        owner: &str,
        controller: &str,
        at_ms: u64,
    ) -> Result<(), String> {
        if !matches!(&self.goal.owner, Some(GoalOwner::Chat { id }) if id == owner)
            || self.goal.budget.supervised
            || self.goal.transferred_to.is_some()
            || self.goal.status == GoalStatus::Transferred
        {
            return Err(
                "This goal work is not ordinary chat-owned work that can change hands".into(),
            );
        }
        self.validate_controls()?;
        let from = self.goal.status;
        let to = match from {
            GoalStatus::Active | GoalStatus::Verifying => GoalStatus::Paused,
            _ => from,
        };
        // Do not restart a verifier, clear a user stop, or reset the accounting and waits.
        if from != to && !self.ledger.is_empty() {
            let seq = self
                .ledger
                .last()
                .and_then(|entry| entry.seq.checked_add(1))
                .ok_or("The retained goal ledger sequence is exhausted")?;
            self.ledger.push(GoalLedgerEntry {
                seq,
                at_ms,
                op: GoalLedgerOp::StatusChanged {
                    from,
                    to,
                    reason: "adopted".into(),
                },
            });
        }
        self.goal.owner = Some(GoalOwner::Chat {
            id: controller.into(),
        });
        self.goal.status = to;
        Ok(())
    }
}

pub(super) async fn recover_controller(
    root: &Path,
    controller: &str,
    destination: &GoalDestination<'_>,
) -> Result<Option<AdoptedGoal>, String> {
    let Some((path, project, timeout)) = existing_store(root).await? else {
        return Ok(None);
    };
    destination.check(&path, None)?;
    let record = CoordinationStore::read_goal_for_controller(&path, &project, controller, timeout)
        .await
        .map_err(|error| error.to_string())?;
    let Some(record) = record else {
        return Ok(None);
    };
    let adopted = AdoptedGoal::decode(record, controller)?;
    destination.check(&path, Some(&adopted.state))?;
    Ok(Some(adopted))
}

pub(super) async fn read_saved_receiver_goal(
    app: &AppState,
    chat_id: &str,
    authorized_root: &Path,
) -> Result<Option<(GoalWorkCustody, GoalSnapshot)>, String> {
    match access_saved_receiver_goal(app, chat_id, authorized_root, None).await? {
        ReceiverGoalResult::Missing => Ok(None),
        ReceiverGoalResult::Read {
            custody,
            goal,
        } => Ok(Some((custody, *goal))),
        ReceiverGoalResult::Stopped(_) => unreachable!("readback cannot stop a goal"),
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DurableStopReceipt {
    Stopped { custody: GoalWorkCustody },
    CommittedReadbackBlocked { detail: &'static str },
}

pub async fn stop_saved_receiver_goal(
    app: &AppState,
    chat_id: &str,
    authorized_root: &Path,
    caller_model: Option<&str>,
    key: WorkKey,
    revision: GoalWorkRevision,
) -> Result<DurableStopReceipt, String> {
    let app = app.clone();
    let chat_id = chat_id.to_owned();
    let root = authorized_root.to_owned();
    let caller_model = caller_model.map(str::to_owned);
    super::session_runtime::finish_lifecycle_on_drop(app.chat.sessions.clone(), async move {
        match access_saved_receiver_goal(&app, &chat_id, &root, Some((key, revision, caller_model)))
            .await?
        {
            ReceiverGoalResult::Stopped(receipt) => Ok(receipt),
            _ => Err("The saved receiver does not control this work; reload its custody".into()),
        }
    })
    .await?
}

/// Claim and attach the next durable attempt without dispatching a model turn.
/// Cancellation after the store claim may leave an unsettled intent for reconciliation.
pub(crate) async fn prepare_saved_receiver_run(
    app: &AppState,
    chat_id: &str,
    authorized_root: &Path,
) -> Result<(u64, Arc<crate::coordination::reconcile::GoalRunAuthority>), String> {
    let sessions = &app.chat.sessions;
    let receiver = sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or("Open the saved receiver before preparing adopted work")?;
    let (path, model, custody) = {
        let session = receiver.lock().await;
        let custody = session
            .project_goal_custody
            .clone()
            .ok_or("The receiver has no adopted work")?;
        if session.project_goal_run.is_some() {
            return Err("The receiver already owns a durable goal attempt".into());
        }
        check_receiver(&session, &custody.key)?;
        if super::session_runtime::session_restoring(sessions, &receiver)
            || super::session_runtime::reserved_for_delete(sessions, chat_id)
            || app.gcx.shutdown.is_cancelled()
            || app
                .runtime
                .shutdown_flag
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(
                "The receiver lifecycle is changing; no durable attempt was claimed".into(),
            );
        }
        let path = session
            .persistence_binding
            .as_ref()
            .ok_or("The saved receiver is unavailable")?
            .0
            .clone();
        (path, session.thread.model.clone(), custody)
    };
    let root = authorized_saved_receiver_root(app, &path, authorized_root).await?;
    let destination = GoalDestination::receiver(&app.gcx, &model).await?;
    let _custody_guard = wait_custody_lifecycle(&path).await?;
    let adopted = recover_controller(&root, chat_id, &destination)
        .await?
        .filter(|adopted| adopted.custody == custody)
        .ok_or("The saved receiver's custody changed; reopen it before preparing work")?;
    if adopted.state.goal.status != GoalStatus::Paused {
        return Err("Only explicitly paused adopted work can prepare a new attempt".into());
    }
    let attempt = adopted
        .last_attempt
        .checked_add(1)
        .ok_or("The durable goal attempt counter is exhausted")?;
    let leases = receiver_leases(&root).await?;

    let mut session = receiver.lock().await;
    if session.closed
        || session.project_goal_custody.as_ref() != Some(&custody)
        || session.project_goal_run.is_some()
        || session.thread.model != model
        || !session
            .persistence_binding
            .as_ref()
            .is_some_and(|(current, _)| current == &path)
        || !sessions.try_read().is_ok_and(|map| {
            map.get(chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, &receiver))
        })
        || super::session_runtime::session_restoring(sessions, &receiver)
        || super::session_runtime::reserved_for_delete(sessions, chat_id)
        || app.gcx.shutdown.is_cancelled()
        || app
            .runtime
            .shutdown_flag
            .load(std::sync::atomic::Ordering::Acquire)
        || check_receiver(&session, &custody.key).is_err()
    {
        return Err("The receiver changed; no durable attempt was claimed".into());
    }
    let owner = crate::coordination::launch_intents::GoalRunOwner::claim(
        leases,
        custody.key.run(attempt),
        adopted.revision,
        chat_id,
    )
    .await
    .map_err(|error| error.to_string())?;
    let authority = owner.authority();
    session.project_goal_custody = Some(custody);
    session.project_goal_run = Some(owner);
    Ok((attempt, authority))
}

pub(crate) async fn activate_prepared_receiver_run(
    app: &AppState,
    receiver: &Arc<tokio::sync::Mutex<ChatSession>>,
) -> Result<Arc<super::goal_execution::GoalExecution>, String> {
    let app = app.clone();
    let receiver = receiver.clone();
    super::session_runtime::finish_lifecycle_on_drop(app.chat.sessions.clone(), async move {
        let mut session = receiver.lock().await;
        if app.gcx.shutdown.is_cancelled()
            || app
                .runtime
                .shutdown_flag
                .load(std::sync::atomic::Ordering::Acquire)
            || session.closed
            || !session
                .project_goal_custody
                .as_ref()
                .is_some_and(|custody| {
                    local_goal_links_custody(&custody.key, &session.messages, session.goal.as_ref())
                })
            || !session.turn_finished()
            || session.project_goal_run.is_none()
            || super::session_runtime::session_restoring(&app.chat.sessions, &receiver)
            || super::session_runtime::reserved_for_delete(&app.chat.sessions, &session.chat_id)
            || !app.chat.sessions.try_read().is_ok_and(|sessions| {
                sessions
                    .get(&session.chat_id)
                    .is_some_and(|current| Arc::ptr_eq(current, &receiver))
            })
        {
            return Err("The prepared durable run is not at an activation boundary".into());
        }
        let _reservation =
            super::session_runtime::reserve_for_delete(&app.chat.sessions, &session.chat_id)
                .ok_or("The receiver lifecycle changed before activation")?;
        session.cancel_execution();
        let mut owner = session.project_goal_run.take().unwrap();
        owner
            .acknowledge_for_execution()
            .await
            .map_err(|error| error.to_string())?;
        let authority = owner.authority();
        if authority.validate().await.is_err() {
            return Err("The durable run was acknowledged but lost authority; reconcile it".into());
        }
        if app.gcx.shutdown.is_cancelled()
            || app
                .runtime
                .shutdown_flag
                .load(std::sync::atomic::Ordering::Acquire)
            || session.closed
            || super::session_runtime::session_restoring(&app.chat.sessions, &receiver)
            || !app.chat.sessions.try_read().is_ok_and(|sessions| {
                sessions
                    .get(&session.chat_id)
                    .is_some_and(|current| Arc::ptr_eq(current, &receiver))
            })
        {
            return Err("The durable run was acknowledged during shutdown; reconcile it".into());
        }
        session.begin_execution_origin();
        session.project_goal_run = Some(owner);
        let Some(pin) =
            super::goal_execution::GoalExecution::capture(authority, &receiver, &session)
        else {
            session.project_goal_run.take();
            return Err("The durable run could not bind its execution origin".into());
        };
        Ok(Arc::new(pin))
    })
    .await?
}

pub(crate) const ADOPTED_GOAL_NOT_RUNNING: &str =
    "This chat controls adopted goal work; resume it before changing the goal";

fn linked_base_id(key: &WorkKey) -> Option<&str> {
    key.id
        .rsplit_once(':')
        .map(|(_, base)| base)
        .filter(|base| !base.is_empty())
}

/// A receiver may hold the working copy of the goal it controls, never a competing goal.
pub(super) fn local_goal_links_custody(
    key: &WorkKey,
    messages: &[ChatMessage],
    goal: Option<&GoalSnapshot>,
) -> bool {
    let Some(goal) = goal else {
        return !ChatSession::has_local_goal_controls(messages);
    };
    let Some(base) = linked_base_id(key) else {
        return false;
    };
    landed_goal_base(messages, goal, |message| message.message_id == base).unwrap_or(false)
}

async fn receiver_leases(
    root: &Path,
) -> Result<Arc<crate::coordination::leases::LeaseManager>, String> {
    let settings = crate::runtime_settings::coordination_for_project(root).await?;
    let (store, access) = open_store(root).await?;
    crate::coordination::leases::LeaseManager::new(
        Arc::new(store),
        access,
        crate::coordination::engine_instance_id(),
        &settings,
    )
    .map(Arc::new)
    .map_err(|error| error.to_string())
}

fn working_copy_state(
    session: &ChatSession,
    source_paths: &[PathBuf],
) -> Result<RetainedGoal, String> {
    let goal = session
        .goal
        .clone()
        .ok_or("The adopted goal has no working copy")?;
    let projection = session.try_accepted_control_projection()?;
    let controls = refact_chat_api::goal_role::import_legacy_plan(&projection.messages);
    let (start, base_id) =
        goal_base(&controls, &goal).ok_or("The adopted goal has no recoverable base control")?;
    let controls = std::iter::once(&controls[start])
        .chain(
            controls[start + 1..]
                .iter()
                .filter(|message| goal_delta_for(message, base_id)),
        )
        .cloned()
        .collect();
    let state = RetainedGoal {
        goal,
        ledger: session.goal_ledger.clone(),
        controls,
        source_paths: (!source_paths.is_empty()).then(|| source_paths.to_vec()),
    };
    state.validate_controls()?;
    Ok(state)
}

fn install_working_copy(
    session: &mut ChatSession,
    key: &WorkKey,
    state: &RetainedGoal,
    attempt: u64,
) {
    let unreconciled = unreconciled_attempts(&state.ledger);
    let mut goal = state.goal.clone();
    goal.owner = Some(GoalOwner::Chat {
        id: session.chat_id.clone(),
    });
    session.goal = Some(goal);
    session.goal_ledger = state.ledger.clone();
    let known = session
        .messages
        .iter()
        .map(|message| message.message_id.clone())
        .collect::<std::collections::HashSet<_>>();
    for control in state
        .controls
        .iter()
        .filter(|control| !known.contains(&control.message_id))
    {
        session.add_message(control.clone());
    }
    let text = match unreconciled.as_slice() {
        [] => format!("Resumed adopted goal as attempt {attempt}."),
        attempts => format!(
            "Resumed adopted goal as attempt {attempt}. Attempt(s) {} were interrupted and left external effects in an unknown state; check them before repeating anything, then record a reconciled fact for each.",
            attempts
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    session.add_message(super::internal_roles::event(
        super::internal_roles::EventSubkind::GoalPursuit,
        ADOPTED_RESUME_SOURCE,
        serde_json::json!({
            "kind": "resumed",
            "work": format!("goal:{}", key.id),
            "attempt": attempt,
            "interrupted_attempt": unreconciled.last(),
            "unreconciled_attempts": unreconciled,
            "at_ms": crate::agents::approval::now_ms(),
        }),
        text,
    ));
    session.goal_set_status_reason(GoalStatus::Active, "resume_adopted");
}

/// Resume adopted work in its saved receiver: settle an abandoned earlier attempt, claim
/// the next one, install the durable goal as the receiver's working copy and pursue it.
/// `expected` is the exact work key and revisions the caller read; the durable store, not the
/// receiver's in-memory copy, decides whether they are still current. Once started, the resume
/// runs to completion even if the caller goes away, so it never strands a live attempt without
/// its working copy.
pub async fn resume_saved_receiver_goal(
    app: &AppState,
    receiver: &Arc<tokio::sync::Mutex<ChatSession>>,
    authorized_root: &Path,
    expected: Option<(WorkKey, GoalWorkRevision)>,
) -> Result<serde_json::Value, String> {
    let app = app.clone();
    let receiver = receiver.clone();
    let authorized_root = authorized_root.to_owned();
    super::session_runtime::finish_lifecycle_on_drop(app.chat.sessions.clone(), async move {
        resume_saved_receiver_goal_to_end(&app, &receiver, &authorized_root, expected).await
    })
    .await?
}

async fn resume_saved_receiver_goal_to_end(
    app: &AppState,
    receiver: &Arc<tokio::sync::Mutex<ChatSession>>,
    authorized_root: &Path,
    expected: Option<(WorkKey, GoalWorkRevision)>,
) -> Result<serde_json::Value, String> {
    let (chat_id, path, model) = {
        let session = receiver.lock().await;
        if session.project_goal_run.is_some() {
            return Err("The adopted goal is already running in this chat".into());
        }
        if session.project_goal_custody.is_none() {
            return Err("This chat does not control adopted goal work".into());
        }
        let path = session
            .persistence_binding
            .as_ref()
            .ok_or("The saved receiver is unavailable")?
            .0
            .clone();
        (session.chat_id.clone(), path, session.thread.model.clone())
    };
    let root = authorized_saved_receiver_root(app, &path, authorized_root).await?;
    let destination = GoalDestination::receiver(&app.gcx, &model).await?;
    let adopted = recover_controller(&root, &chat_id, &destination)
        .await?
        .ok_or("The chat no longer controls this goal; reload its custody")?;
    if let Some((key, revision)) = &expected {
        if adopted.key != *key || adopted.revision != *revision {
            return Err(format!(
                "The durable goal changed; it is now at custody revision {} and state revision {}. Reload it by exact work key and retry with its current revisions",
                adopted.revision.custody, adopted.revision.state
            ));
        }
    }
    {
        let mut session = receiver.lock().await;
        if session.project_goal_run.is_some() {
            return Err("The adopted goal is already running in this chat".into());
        }
        match session.project_goal_custody.as_mut() {
            Some(live)
                if live.key == adopted.custody.key
                    && live.revision.custody == adopted.custody.revision.custody =>
            {
                // Only ever move the live copy forward: a concurrent resume may already have
                // written a newer revision than the one read here.
                if live.revision.state < adopted.custody.revision.state {
                    *live = adopted.custody.clone();
                }
            }
            _ => return Err("The chat no longer controls this goal; reload its custody".into()),
        }
    }
    if matches!(
        adopted.state.goal.status,
        GoalStatus::Completed | GoalStatus::Transferred
    ) {
        return Err("Completed or transferred goal work cannot be resumed".into());
    }
    if matches!(
        adopted.state.goal.status,
        GoalStatus::BudgetExhausted | GoalStatus::NoProgress
    ) {
        return Err("The adopted goal is held because its budget ran out or it stopped making progress, as an ordinary goal would be; raise its budget or reset its progress before resuming".into());
    }
    let leases = receiver_leases(&root).await?;
    let mut adopted = adopted;
    if adopted.last_attempt > 0 {
        let previous_attempt = adopted.last_attempt;
        let previous = adopted.key.run(previous_attempt);
        let held = crate::coordination::launch_intents::hold_interrupted_goal_attempt(
            &leases, &previous,
        )
        .await
        .map_err(|error| {
            format!(
                "Attempt {previous_attempt} still has a live owner; stop it before resuming: {error}"
            )
        })?;
        if let Some(held) = held {
            // Record the uncertainty before the attempt becomes terminal, so a crash or a
            // cancelled resume between the two can never erase it.
            if !unreconciled_attempts(&adopted.state.ledger).contains(&previous_attempt) {
                let at_ms = crate::agents::approval::now_ms();
                adopted.state.push_event(
                    refact_chat_api::GoalEvent {
                        at_ms,
                        kind: ATTEMPT_INTERRUPTED.to_string(),
                        text: serde_json::json!({
                            "attempt": previous_attempt,
                            "effects": "uncertain",
                            "next": "check the state of its external effects, then record a reconciled fact",
                        })
                        .to_string(),
                    },
                    at_ms,
                )?;
                write_adopted_state(&root, receiver, &chat_id, &mut adopted).await?;
            }
            held.settle().await.map_err(|error| {
                format!("Could not settle interrupted attempt {previous_attempt}: {error}")
            })?;
        }
    }
    if adopted.state.goal.status != GoalStatus::Paused {
        adopted.state.set_status(
            GoalStatus::Paused,
            "resume_adopted",
            crate::agents::approval::now_ms(),
        )?;
        write_adopted_state(&root, receiver, &chat_id, &mut adopted).await?;
    }
    let (attempt, _) = prepare_saved_receiver_run(app, &chat_id, authorized_root).await?;
    if let Err(error) = activate_prepared_receiver_run(app, receiver).await {
        abandon_prepared_run(receiver).await;
        return Err(error);
    }
    let adopted = match recover_controller(&root, &chat_id, &destination).await {
        Ok(Some(adopted)) => adopted,
        Ok(None) => {
            abandon_prepared_run(receiver).await;
            return Err("The chat no longer controls this goal; reload its custody".into());
        }
        Err(error) => {
            abandon_prepared_run(receiver).await;
            return Err(error);
        }
    };
    {
        let mut session = receiver.lock().await;
        if session.project_goal_custody.as_ref() != Some(&adopted.custody)
            || session.project_goal_run.is_none()
        {
            drop(session);
            abandon_prepared_run(receiver).await;
            return Err("The receiver changed while resuming; reload it and retry".into());
        }
        install_working_copy(&mut session, &adopted.custody.key, &adopted.state, attempt);
    }
    if let Some(Err(error)) = commit_adopted_goal(receiver).await {
        abandon_prepared_run(receiver).await;
        return Err(error);
    }
    let unreconciled = unreconciled_attempts(&adopted.state.ledger);
    Ok(serde_json::json!({
        "status": "resumed",
        "attempt": attempt,
        "interrupted_attempt": unreconciled.last(),
        "unreconciled_attempts": unreconciled,
        "work_key": adopted.key.id,
    }))
}

/// Write the adopted goal's durable state at its current revision and carry the new revision
/// into both the in-hand record and the receiver's live custody copy.
async fn write_adopted_state(
    root: &Path,
    receiver: &Arc<tokio::sync::Mutex<ChatSession>>,
    chat_id: &str,
    adopted: &mut AdoptedGoal,
) -> Result<(), String> {
    let state = serde_json::to_value(&adopted.state).map_err(|error| error.to_string())?;
    let (store, access) = open_store(root).await?;
    let updated = store
        .update_goal_work(&access, &adopted.key, adopted.revision, chat_id, state)
        .await
        .map_err(|error| error.to_string());
    let _ = store.close().await;
    let updated = updated?;
    adopted.revision = updated.revision;
    adopted.custody.revision = updated.revision;
    if let Some(custody) = receiver
        .lock()
        .await
        .project_goal_custody
        .as_mut()
        .filter(|custody| custody.key == updated.key)
    {
        custody.revision = updated.revision;
    }
    Ok(())
}

async fn abandon_prepared_run(receiver: &Arc<tokio::sync::Mutex<ChatSession>>) {
    let owner = {
        let mut session = receiver.lock().await;
        session.project_goal_execution = None;
        session.project_goal_run.take()
    };
    if let Some(mut owner) = owner {
        if let Err(error) = owner.settle().await {
            tracing::warn!(%error, "could not settle an abandoned adopted goal attempt");
        }
    }
}

/// Mutations of adopted work need its live attempt; reads and ordinary chat do not.
pub(crate) async fn adopted_goal_gate(
    session_arc: &Arc<tokio::sync::Mutex<ChatSession>>,
    strict: bool,
) -> Option<Result<bool, String>> {
    let session = session_arc.lock().await;
    session.project_goal_custody.as_ref()?;
    Some(match (session.project_goal_run.is_some(), strict) {
        (true, _) => Ok(true),
        (false, false) => Ok(false),
        (false, true) => Err(ADOPTED_GOAL_NOT_RUNNING.into()),
    })
}

/// Write the receiver's working copy through its live attempt. `None` means the chat
/// controls no durable work, so the ordinary or task path applies instead.
pub(crate) async fn commit_adopted_goal(
    session_arc: &Arc<tokio::sync::Mutex<ChatSession>>,
) -> Option<Result<(), String>> {
    let commits = {
        let session = session_arc.lock().await;
        session.project_goal_custody.as_ref()?;
        match session.project_goal_run.as_ref() {
            Some(owner) => owner.commits(),
            None => return Some(Err(ADOPTED_GOAL_NOT_RUNNING.into())),
        }
    };
    let _serialized = commits.lock().await;
    let (authority, revision, state) = {
        let session = session_arc.lock().await;
        let Some(custody) = session.project_goal_custody.as_ref() else {
            return Some(Err(ADOPTED_GOAL_NOT_RUNNING.into()));
        };
        let Some(owner) = session.project_goal_run.as_ref() else {
            return Some(Err(ADOPTED_GOAL_NOT_RUNNING.into()));
        };
        let authority = owner.authority();
        let state = match working_copy_state(&session, authority.source_paths())
            .and_then(|state| serde_json::to_value(state).map_err(|error| error.to_string()))
        {
            Ok(state) => state,
            Err(error) => return Some(Err(error)),
        };
        (authority, custody.revision.state, state)
    };
    let written = authority.update_state(revision, state).await;
    let mut session = session_arc.lock().await;
    Some(match written {
        Ok(record) => {
            if let Some(custody) = session
                .project_goal_custody
                .as_mut()
                .filter(|custody| custody.key == record.key)
            {
                custody.revision = record.revision;
            }
            Ok(())
        }
        Err(error) => {
            if session.goal.as_ref().is_some_and(|goal| {
                matches!(goal.status, GoalStatus::Active | GoalStatus::Verifying)
            }) {
                session.goal_set_status_reason(GoalStatus::Stopped, "adopted_goal_revoked");
            }
            Err(format!(
                "The adopted goal attempt can no longer write: {error}"
            ))
        }
    })
}

/// Settle the live attempt once its turn has ended and the goal is no longer pursued.
pub async fn settle_finished_adopted_run(session_arc: &Arc<tokio::sync::Mutex<ChatSession>>) {
    let owner = {
        let mut session = session_arc.lock().await;
        let pursuing = !session.closed
            && session.goal.as_ref().is_some_and(|goal| {
                goal.active && matches!(goal.status, GoalStatus::Active | GoalStatus::Verifying)
            });
        if session.project_goal_run.is_none() || session.turn_depth > 0 || pursuing {
            return;
        }
        session.project_goal_execution = None;
        session.project_goal_run.take()
    };
    if let Some(mut owner) = owner {
        if let Err(error) = owner.settle().await {
            tracing::warn!(%error, "could not settle a finished adopted goal attempt");
        }
    }
}

/// At a turn boundary, record the working copy and settle a finished attempt.
pub(crate) async fn finish_adopted_turn(session_arc: &Arc<tokio::sync::Mutex<ChatSession>>) {
    let running = {
        let session = session_arc.lock().await;
        session.project_goal_custody.is_some()
            && session.project_goal_run.is_some()
            && session.turn_depth == 0
    };
    if !running {
        return;
    }
    if let Some(Err(error)) = commit_adopted_goal(session_arc).await {
        tracing::debug!(%error, "adopted goal working copy was not recorded at turn end");
    }
    settle_finished_adopted_run(session_arc).await;
}

enum ReceiverGoalResult {
    Missing,
    Read {
        custody: GoalWorkCustody,
        goal: Box<GoalSnapshot>,
    },
    Stopped(DurableStopReceipt),
}

async fn access_saved_receiver_goal(
    app: &AppState,
    chat_id: &str,
    authorized_root: &Path,
    stop: Option<(WorkKey, GoalWorkRevision, Option<String>)>,
) -> Result<ReceiverGoalResult, String> {
    let sessions = &app.chat.sessions;
    let receiver = sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or("Open the saved receiver before accessing adopted work")?;
    let (path, requested_model, custody) = {
        let session = receiver.lock().await;
        if session.closed || super::session_runtime::session_restoring(sessions, &receiver) {
            return Err("The receiver is closing or opening; try again".into());
        }
        let Some(custody) = session.project_goal_custody.clone() else {
            return Ok(ReceiverGoalResult::Missing);
        };
        let path = session
            .persistence_binding
            .as_ref()
            .ok_or("The saved receiver is unavailable")?
            .0
            .clone();
        (path, session.thread.model.clone(), custody)
    };
    let root = authorized_saved_receiver_root(app, &path, authorized_root).await?;
    let store_path = store_path(&root)?;
    let destination = GoalDestination::receiver(&app.gcx, &requested_model).await?;
    let guard = Arc::new(lock_custody_lifecycle(&path).await?);
    let store = if stop.is_some() {
        Some(open_store(&root).await?)
    } else {
        None
    };
    let mut adopted = recover_controller(&root, chat_id, &destination)
        .await?
        .filter(|adopted| {
            adopted.custody.key == custody.key
                && adopted.custody.revision.custody == custody.revision.custody
        })
        .ok_or("The saved receiver's custody changed; reopen it before reading adopted work")?;
    let mut session = receiver.lock().await;
    if session.closed
        || session.thread.model != requested_model
        || !super::draft_settings::ordinary_thread(&session.thread)
        || session.goal.is_some()
        || session.project_goal_custody.as_ref() != Some(&custody)
        || !session
            .persistence_binding
            .as_ref()
            .is_some_and(|(current, _)| *current == path)
        || !sessions.try_read().is_ok_and(|map| {
            map.get(chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, &receiver))
        })
        || super::session_runtime::reserved_for_delete(sessions, chat_id)
    {
        return Err("The receiver changed; reopen it before reading adopted work".into());
    }
    let Some((key, revision, caller_model)) = stop else {
        destination.check(&store_path, Some(&adopted.state))?;
        return Ok(ReceiverGoalResult::Read {
            custody: adopted.custody,
            goal: Box::new(adopted.state.goal),
        });
    };
    let stale = "The durable goal changed; reload its custody and state revisions";
    if adopted.key != key || adopted.revision != revision {
        return Err(stale.into());
    }
    if app.gcx.shutdown.is_cancelled()
        || session.has_runner_lease()
        || matches!(
            session.thread.mode.as_str(),
            "task_agent" | "task_planner" | "buddy"
        )
        || ChatSession::has_local_goal_controls(&session.messages)
        || crate::supervision::authority::chat_is_supervised(chat_id)?
    {
        return Err("The receiver is not available for durable goal control".into());
    }
    let caller = caller_model
        .as_deref()
        .map(|model| GoalDestination::resolved(&app.gcx, model));
    let (store, access) = store.ok_or("The project goal store is unavailable")?;
    let check_destination = |state: &RetainedGoal| -> Result<(), String> {
        destination.check(store.path(), Some(state))?;
        if let Some(caller) = &caller {
            caller.check(store.path(), Some(state))?;
        }
        Ok(())
    };
    check_destination(&adopted.state)?;
    adopted.state.stop(crate::agents::approval::now_ms())?;
    let state =
        serde_json::to_value(&adopted.state).map_err(|_| "Could not encode the durable goal")?;
    let committed = store
        .stop_goal_work_guarded(&access, &key, revision, chat_id, state, guard.clone())
        .await
        .map_err(|error| match error {
            GoalWorkError::Stale {
                ..
            }
            | GoalWorkError::Missing => stale.to_owned(),
            _ => "Could not save the durable goal stop; read its current state before retrying"
                .to_owned(),
        })?;
    session.project_goal_run.take();
    let mut custody = adopted.custody;
    custody.revision = committed.revision;
    session.project_goal_custody = Some(custody.clone());
    let receipt = if check_destination(&adopted.state).is_ok() {
        DurableStopReceipt::Stopped {
            custody,
        }
    } else {
        DurableStopReceipt::CommittedReadbackBlocked {
            detail: "The goal stop was saved. Recheck the destination policy and read the goal's current state.",
        }
    };
    Ok(ReceiverGoalResult::Stopped(receipt))
}

#[cfg(test)]
mod reconciliation_tests {
    use super::*;

    fn event(seq: u64, kind: &str, attempt: u64) -> GoalLedgerEntry {
        GoalLedgerEntry {
            seq,
            at_ms: seq,
            op: GoalLedgerOp::EventPushed {
                event: refact_chat_api::GoalEvent {
                    at_ms: seq,
                    kind: kind.into(),
                    text: serde_json::json!({"attempt": attempt}).to_string(),
                },
            },
        }
    }

    #[test]
    fn a_reconciled_fact_closes_only_its_own_interrupted_attempt() {
        let ledger = vec![
            event(1, ATTEMPT_INTERRUPTED, 2),
            event(2, ATTEMPT_INTERRUPTED, 3),
            event(3, ATTEMPT_RECONCILED, 2),
            event(4, ATTEMPT_INTERRUPTED, 3),
            event(5, "work_landed", 3),
        ];
        assert_eq!(unreconciled_attempts(&ledger), vec![3]);
        assert!(unreconciled_attempts(&[]).is_empty());
    }
}

#[cfg(test)]
mod adoption_tests {
    use super::*;
    use crate::chat::types::ChatSession;
    use refact_chat_api::{GoalCriterion, GoalWait, GoalWaitSubject};

    async fn privacy_context(root: &Path) -> SharedGlobalContext {
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            root.join("cache"),
            root.join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_path_buf()];
        gcx
    }

    #[tokio::test]
    async fn saved_receiver_matches_both_canonical_spellings_but_not_a_different_root() {
        let workspace = tempfile::tempdir().unwrap();
        let canonical = tokio::fs::canonicalize(workspace.path()).await.unwrap();
        let simplified = dunce::simplified(&canonical);
        let app = AppState::from_gcx(privacy_context(simplified).await).await;
        let directory = simplified.join(".refact/trajectories");
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let receiver = directory.join("receiver.json");
        tokio::fs::write(&receiver, b"{}").await.unwrap();

        for authority in [canonical.as_path(), simplified] {
            assert_eq!(
                authorized_saved_receiver_root(&app, &receiver, authority)
                    .await
                    .unwrap(),
                canonical,
            );
        }
        // A different or unresolved spelling is not prior authority even if resolving it
        // against today's filesystem would lead to the receiver's current project.
        let unresolved = simplified.join(".refact").join("..");
        for authority in [directory.as_path(), unresolved.as_path()] {
            assert_eq!(
                authorized_saved_receiver_root(&app, &receiver, authority)
                    .await
                    .unwrap_err(),
                "The saved receiver is outside the authorized project",
            );
        }
    }

    #[tokio::test]
    async fn a_simplified_root_opens_the_existing_canonical_project_key() {
        let workspace = tempfile::tempdir().unwrap();
        let canonical = tokio::fs::canonicalize(workspace.path()).await.unwrap();
        let simplified = dunce::simplified(&canonical);
        let path = store_path(&canonical).unwrap();
        let project = ProjectKey::new(crate::coordination::roots::project_identity(&canonical));
        let store = CoordinationStore::open(&path, &Default::default())
            .await
            .unwrap();
        let access = store.authorize(project.clone());
        let key = WorkKey::goal("existing:base");
        let original = store
            .retain_unassigned_goal_work(&access, &key, "existing", serde_json::json!({}))
            .await
            .unwrap();
        store.close().await.unwrap();

        let (store, access) = open_store(simplified).await.unwrap();
        assert_eq!(access.project(), &project);
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap(),
            Some(original)
        );
        store.close().await.unwrap();
    }

    fn retained_goal(status: GoalStatus) -> RetainedGoal {
        let mut session = ChatSession::new("origin".into());
        session.install_goal_with_criteria(
            "agent",
            "Finish the migration",
            true,
            Default::default(),
            vec![GoalCriterion {
                id: "compat".into(),
                text: "Compatibility check passes".into(),
                ..Default::default()
            }],
        );
        let delta = crate::chat::goal_role::prepare_goal_update(
            &session,
            Some("Keep legacy callers working"),
            None,
            "adoption_test",
        )
        .unwrap();
        for message in delta {
            session.add_message(message);
        }
        let update = serde_json::from_value(serde_json::json!({
            "position": {"stage": {"label": "Migrating callers"}},
            "result": "Migrated the first caller"
        }))
        .unwrap();
        assert!(session.publish_work_progress(update, Some("progress-call".into()), 1));
        assert!(session.goal_record_progress(19, true));
        let wait = GoalWait::new(
            GoalWaitSubject::Event {
                name: "compatibility".into(),
            },
            None,
        );
        assert!(session.goal_begin_wait(wait, 63));
        assert!(session.goal_set_status_reason(status, "manual_abort"));
        RetainedGoal {
            controls: session.accepted_control_messages().collect(),
            goal: session.goal.unwrap(),
            ledger: session.goal_ledger,
            source_paths: Some(vec![PathBuf::from(
                ".refact/trajectories/origin/origin.json",
            )]),
        }
    }

    #[tokio::test]
    async fn a_source_less_goal_is_judged_by_its_owning_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        let gcx = privacy_context(&root).await;
        crate::privacy::save_privacy_policy(
            gcx.clone(),
            refact_privacy::PrivacyPolicy {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let (healthy, broken) = (root.join("healthy"), root.join("broken"));
        std::fs::create_dir_all(&healthy).unwrap();
        std::fs::create_dir_all(broken.join(".refact")).unwrap();
        std::fs::write(broken.join(".refact/privacy.yaml"), "privacy_rules: [").unwrap();
        assert!(crate::privacy::change_workspace_roots(&gcx, |roots| {
            roots.extend([healthy.clone(), broken.clone()]);
            true
        })
        .await
        .unwrap());
        let mut state = retained_goal(GoalStatus::Active);
        state.source_paths = None;
        let destination = GoalDestination::test(&gcx, "other/model");
        let (healthy_store, broken_store) =
            (store_path(&healthy).unwrap(), store_path(&broken).unwrap());
        destination
            .check(&healthy_store, Some(&state))
            .expect("a healthy project's goal");
        assert!(destination.check(&broken_store, Some(&state)).is_err());
        // The dispatch fence judges a source-less goal run the same way.
        let provider = crate::privacy::records::provider_destination("other/model");
        let dispatch = |store: &Path| {
            crate::privacy::filename_filter::check_paths_with_provenance(
                &gcx,
                &provider,
                [store],
                false,
            )
        };
        dispatch(&healthy_store).expect("a healthy goal run dispatches");
        assert!(dispatch(&broken_store).is_err());
    }

    #[tokio::test]
    async fn one_adopter_can_recover_the_paused_work_after_store_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        let gcx = privacy_context(&root).await;
        let destination = GoalDestination::resolved(&gcx, "trusted/model");
        let key = WorkKey::goal("origin:retained");
        let state = retained_goal(GoalStatus::Verifying);
        let mut expected = state.goal.clone();
        let original_entries = state.ledger.clone();
        let original_replay = refact_chat_api::reduce_goal_ledger(&original_entries).unwrap();
        let original_controls = serde_json::to_value(&state.controls).unwrap();
        assert_eq!(state.goal.criteria[0].id, "compat");
        assert_eq!(state.controls.len(), 2);
        retain(&root, &key, "origin", state, ()).await.unwrap();
        let (left, left_access) = open_store(&root).await.unwrap();
        let (right, right_access) = open_store(&root).await.unwrap();
        let revision = left
            .get_goal_work(&left_access, &key)
            .await
            .unwrap()
            .unwrap()
            .revision;
        assert!(adopt(
            &left,
            &left_access,
            &key,
            revision,
            "origin",
            100,
            &destination,
            ()
        )
        .await
        .is_err());
        let foreign = left.authorize(ProjectKey::new("another-project"));
        assert!(adopt(
            &left,
            &foreign,
            &key,
            revision,
            "foreign",
            100,
            &destination,
            ()
        )
        .await
        .is_err());
        let (a, b) = tokio::join!(
            adopt(
                &left,
                &left_access,
                &key,
                revision,
                "left",
                101,
                &destination,
                ()
            ),
            adopt(
                &right,
                &right_access,
                &key,
                revision,
                "right",
                102,
                &destination,
                ()
            ),
        );
        let (winner, loser, adopted, refusal) = match (a, b) {
            (Ok(adopted), Err(refusal)) => ("left", "right", adopted, refusal),
            (Err(refusal), Ok(adopted)) => ("right", "left", adopted, refusal),
            _ => panic!("expected exactly one adopter"),
        };
        assert!(refusal.contains("reload the goal"), "{refusal}");
        assert_eq!(adopted.revision.custody, revision.custody + 1);
        assert_eq!(adopted.revision.state, revision.state + 1);
        expected.owner = Some(GoalOwner::Chat {
            id: winner.into(),
        });
        expected.status = GoalStatus::Paused;
        assert_eq!(adopted.state.goal, expected);
        assert!(adopted.state.ledger.starts_with(&original_entries));
        let reduced = refact_chat_api::reduce_goal_ledger(&adopted.state.ledger).unwrap();
        assert_eq!(reduced.status, GoalStatus::Paused);
        assert_eq!(reduced.wait, expected.wait);
        assert_eq!(reduced.progress, original_replay.progress);
        assert_eq!(reduced.work_progress, expected.work_progress);
        left.close().await.unwrap();
        right.close().await.unwrap();

        let recovered = recover_controller(&root, winner, &destination)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.key, key);
        assert_eq!(recovered.revision, adopted.revision);
        assert_eq!(recovered.state.goal, expected);
        assert_eq!(recovered.state.ledger, adopted.state.ledger);
        assert_eq!(
            serde_json::to_value(&recovered.state.controls).unwrap(),
            original_controls
        );
        for controller in ["origin", loser, "foreign"] {
            assert!(recover_controller(&root, controller, &destination)
                .await
                .unwrap()
                .is_none());
        }
    }

    #[tokio::test]
    async fn restricted_source_blocks_adoption_and_is_rechecked_on_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        let gcx = privacy_context(&root).await;
        let trusted = GoalDestination::resolved(&gcx, "trusted/model");
        let other = GoalDestination::resolved(&gcx, "other/model");
        let mut state = retained_goal(GoalStatus::Active);
        state.source_paths = Some(vec![root.join("private-notes.txt")]);
        let (store, access) = open_store(&root).await.unwrap();
        let key = WorkKey::goal("origin:restricted");
        let retained = store
            .retain_unassigned_goal_work(
                &access,
                &key,
                "origin",
                serde_json::to_value(&state).unwrap(),
            )
            .await
            .unwrap();
        gcx.privacy_policy_load.write().unwrap().policy =
            std::sync::Arc::new(refact_privacy::PrivacyPolicy {
                zones: vec![refact_privacy::Zone {
                    name: "restricted".into(),
                    patterns: vec!["**/private-notes.txt".into()],
                    send_to: vec!["trusted".into()],
                }],
                ..Default::default()
            });
        crate::privacy::publish_test_filename_inputs(&gcx);
        let refusal = adopt(
            &store,
            &access,
            &key,
            retained.revision,
            "replacement",
            100,
            &other,
            (),
        )
        .await
        .err()
        .expect("restricted source must prevent adoption");
        assert!(
            refusal.contains("privacy policy does not allow"),
            "{refusal}"
        );
        assert!(!refusal.contains("private-notes.txt"));
        assert_eq!(
            store.get_goal_work(&access, &key).await.unwrap(),
            Some(retained.clone())
        );
        let adopted = adopt(
            &store,
            &access,
            &key,
            retained.revision,
            "replacement",
            101,
            &trusted,
            (),
        )
        .await
        .unwrap();
        store.close().await.unwrap();
        let refusal = recover_controller(&root, "replacement", &other)
            .await
            .err()
            .expect("source restrictions must survive reopening");
        assert!(
            refusal.contains("privacy policy does not allow"),
            "{refusal}"
        );
        assert_eq!(
            recover_controller(&root, "replacement", &trusted)
                .await
                .unwrap()
                .unwrap()
                .revision,
            adopted.revision
        );
    }

    #[tokio::test]
    async fn privacy_change_during_adoption_keeps_custody_without_disclosing_goal() {
        struct RestrictOnRelease(SharedGlobalContext);

        impl Drop for RestrictOnRelease {
            fn drop(&mut self) {
                self.0.privacy_policy_load.write().unwrap().policy =
                    std::sync::Arc::new(refact_privacy::PrivacyPolicy {
                        zones: vec![refact_privacy::Zone {
                            name: "restricted".into(),
                            patterns: vec!["**/private-notes.txt".into()],
                            send_to: vec!["trusted".into()],
                        }],
                        ..Default::default()
                    });
                crate::privacy::publish_test_filename_inputs(&self.0);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        let gcx = privacy_context(&root).await;
        let destination = GoalDestination::resolved(&gcx, "other/model");
        let mut state = retained_goal(GoalStatus::Active);
        state.source_paths = Some(vec![root.join("private-notes.txt")]);
        let (store, access) = open_store(&root).await.unwrap();
        let key = WorkKey::goal("origin:restricted-on-commit");
        let before = store
            .retain_unassigned_goal_work(
                &access,
                &key,
                "origin",
                serde_json::to_value(state).unwrap(),
            )
            .await
            .unwrap();

        let error = adopt(
            &store,
            &access,
            &key,
            before.revision,
            "replacement",
            100,
            &destination,
            RestrictOnRelease(gcx.clone()),
        )
        .await
        .err()
        .expect("new destination policy must block readback");
        assert!(
            error.contains("Custody committed, but the goal is not attached"),
            "{error}"
        );
        assert!(!error.contains("private-notes.txt"));
        assert!(!error.contains("Finish the migration"));
        store.close().await.unwrap();

        let custody = controller_custody(&root, "replacement")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(custody.key, key);
        assert_eq!(custody.revision.custody, before.revision.custody + 1);
        assert!(recover_controller(&root, "replacement", &destination)
            .await
            .is_err());
        let trusted = GoalDestination::resolved(&gcx, "trusted/model");
        let recovered = recover_controller(&root, "replacement", &trusted)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.revision, custody.revision);
        assert_eq!(recovered.state.goal.status, GoalStatus::Paused);
    }

    #[tokio::test]
    async fn adoption_preserves_an_explicit_stop_and_refuses_invalid_controls() {
        let dir = tempfile::tempdir().unwrap();
        let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
        let gcx = privacy_context(&root).await;
        let destination = GoalDestination::resolved(&gcx, "trusted/model");
        let (store, access) = open_store(&root).await.unwrap();
        let mut state = retained_goal(GoalStatus::Stopped);
        let mut expected = state.goal.clone();
        let key = WorkKey::goal("stopped-goal");
        let original_entries = state.ledger.clone();
        let before = store
            .retain_unassigned_goal_work(
                &access,
                &key,
                "origin",
                serde_json::to_value(&state).unwrap(),
            )
            .await
            .unwrap();
        let adopted = adopt(
            &store,
            &access,
            &key,
            before.revision,
            "replacement",
            101,
            &destination,
            (),
        )
        .await
        .unwrap();
        expected.owner = Some(GoalOwner::Chat {
            id: "replacement".into(),
        });
        assert_eq!(adopted.state.goal, expected);
        assert_eq!(
            adopted.state.goal.stop_reason.as_deref(),
            Some("manual_abort")
        );
        assert_eq!(adopted.state.ledger, original_entries);

        let another = WorkKey::goal("another-goal");
        let unassigned = store
            .retain_unassigned_goal_work(
                &access,
                &another,
                "origin",
                serde_json::to_value(&state).unwrap(),
            )
            .await
            .unwrap();
        let conflict = adopt(
            &store,
            &access,
            &another,
            unassigned.revision,
            "replacement",
            102,
            &destination,
            (),
        )
        .await
        .err()
        .expect("adopting into an occupied controller must fail");
        assert_eq!(conflict, GoalWorkError::ControllerOccupied.to_string());
        assert_eq!(
            store.get_goal_work(&access, &another).await.unwrap(),
            Some(unassigned)
        );

        state.controls.push(ChatMessage::new(
            "user".into(),
            "unrelated transcript".into(),
        ));
        let invalid = WorkKey::goal("invalid-goal");
        let before = store
            .retain_unassigned_goal_work(
                &access,
                &invalid,
                "origin",
                serde_json::to_value(&state).unwrap(),
            )
            .await
            .unwrap();
        assert!(adopt(
            &store,
            &access,
            &invalid,
            before.revision,
            "free-chat",
            102,
            &destination,
            ()
        )
        .await
        .is_err());
        assert_eq!(
            store.get_goal_work(&access, &invalid).await.unwrap(),
            Some(before)
        );
    }
}

pub(crate) fn store_path(root: &Path) -> Result<PathBuf, String> {
    let relative = Path::new(".refact/coordination/work.sqlite");
    let path = super::trajectory_archive::checked_path(root, relative)?;
    for name in ["work.sqlite-wal", "work.sqlite-shm", "work.sqlite-journal"] {
        super::trajectory_archive::checked_path(root, &relative.with_file_name(name))?;
    }
    Ok(path)
}

pub async fn open_store(root: &Path) -> Result<(CoordinationStore, ProjectAccess), String> {
    let settings = crate::runtime_settings::coordination_for_project(root).await?;
    let path = store_path(root)?;
    // Retention and read-only discovery have always hashed the canonical root (the
    // verbatim spelling on Windows). Preserve that key even for a simplified caller.
    let canonical = tokio::fs::canonicalize(root)
        .await
        .map_err(|error| error.to_string())?;
    if dunce::simplified(&canonical) != dunce::simplified(root) {
        return Err("The goal project root changed".into());
    }
    let store = CoordinationStore::open(&path, &settings)
        .await
        .map_err(|error| error.to_string())?;
    let access = store.authorize(ProjectKey::new(
        crate::coordination::roots::project_identity(&canonical),
    ));
    Ok((store, access))
}

pub(super) async fn retain(
    root: &Path,
    key: &WorkKey,
    origin: &str,
    goal: RetainedGoal,
    guard: impl Clone + Send + 'static,
) -> Result<(), String> {
    let state = serde_json::to_value(goal).map_err(|error| error.to_string())?;
    let (store, access) = open_store(root).await?;
    let existing = store
        .retain_unassigned_goal_work_guarded(&access, key, origin, state.clone(), guard.clone())
        .await
        .map_err(|error| error.to_string())?;
    let conflict = "The goal has a different retained state or controller; inspect the project goal before removing the chat";
    if existing.controller_chat_id.is_some() {
        return Err(conflict.into());
    }
    if existing.state != state {
        let mut legacy = state.clone();
        let has_provenance = legacy
            .as_object_mut()
            .and_then(|fields| fields.remove("source_paths"))
            .is_some();
        if !has_provenance || legacy != existing.state {
            return Err(conflict.into());
        }
        store
            .upgrade_unassigned_goal_work(&access, key, existing.revision, state, guard)
            .await
            .map_err(|error| match error {
                GoalWorkError::Stale {
                    ..
                } => conflict.into(),
                other => other.to_string(),
            })?;
    }
    store.close().await.map_err(|error| error.to_string())
}

fn goal_base<'a>(controls: &'a [ChatMessage], goal: &GoalSnapshot) -> Option<(usize, &'a str)> {
    let index = controls.iter().rposition(|message| {
        refact_chat_api::goal_role::goal_version(message) == Some(goal.version)
    })?;
    let id = controls[index].message_id.as_str();
    (!id.is_empty()).then_some((index, id))
}

fn goal_delta_for(message: &ChatMessage, base_id: &str) -> bool {
    message.role == "event"
        && message.extra.get("event").is_some_and(|event| {
            event["subkind"] == "goal_delta"
                && match &event["payload"]["goal_id"] {
                    serde_json::Value::Null => true,
                    serde_json::Value::String(id) => id == base_id,
                    _ => false,
                }
        })
}

/// Installs the working copy of the stored work `key` into `session`, as resuming it does.
#[cfg(test)]
pub(crate) async fn install_working_copy_for_test(
    session: &mut ChatSession,
    root: &Path,
    key: &WorkKey,
    attempt: u64,
) {
    let (store, access) = open_store(root).await.unwrap();
    let record = store
        .get_goal_work(&access, key)
        .await
        .unwrap()
        .expect("the work is stored");
    store.close().await.unwrap();
    let state: RetainedGoal = serde_json::from_value(record.state).unwrap();
    install_working_copy(session, key, &state, attempt);
}

/// Retains the goal of the saved chat `chat_id` as unassigned project work, as removing that chat
/// while keeping its work does.
#[cfg(any(test, feature = "test-support"))]
pub async fn retain_saved_goal_for_test(app: &AppState, chat_id: &str) -> (PathBuf, WorkKey) {
    let saved = trajectories::load_trajectory_for_chat(app.gcx.clone(), chat_id)
        .await
        .expect("the chat is saved");
    let (root, key, state) = prepare(app, saved)
        .await
        .unwrap()
        .expect("the chat has a goal");
    retain(&root, &key, chat_id, state, ()).await.unwrap();
    (root, key)
}

pub(super) async fn retained_legacy_custody(
    root: &Path,
    chat_id: &str,
    saved: &LoadedTrajectory,
) -> Result<Option<GoalWorkCustody>, String> {
    let Some(goal) = saved.goal.as_ref() else {
        return Ok(None);
    };
    let Some(key) = legacy_goal_key(chat_id, &saved.thread, &saved.messages, goal) else {
        return Ok(None);
    };
    read_legacy_goal_custody(root, &key).await
}

fn legacy_goal_key(
    chat_id: &str,
    thread: &super::types::ThreadParams,
    messages: &[ChatMessage],
    goal: &GoalSnapshot,
) -> Option<WorkKey> {
    if thread.task_meta.is_some()
        || thread.buddy_meta.is_some()
        || matches!(goal.owner, Some(GoalOwner::Task { .. }))
        || goal.budget.supervised
    {
        return None;
    }
    landed_goal_base(messages, goal, |base| {
        WorkKey::goal(format!("{chat_id}:{}", base.message_id))
    })
}

pub(super) fn landed_goal_base<T>(
    messages: &[ChatMessage],
    goal: &GoalSnapshot,
    project: impl FnOnce(&ChatMessage) -> T,
) -> Option<T> {
    use refact_core::active_context::{active_context, active_context_mutable_start};

    if active_context_mutable_start(messages).ok()? == 0 {
        if let Some((index, _)) = goal_base(messages, goal) {
            return Some(project(&messages[index]));
        }
    }
    let active = active_context(messages).ok()?;
    let controls = refact_chat_api::goal_role::import_legacy_plan(&active.messages);
    let (index, _) = goal_base(&controls, goal)?;
    Some(project(&controls[index]))
}

async fn read_legacy_goal_custody(
    root: &Path,
    key: &WorkKey,
) -> Result<Option<GoalWorkCustody>, String> {
    let Some((path, project, timeout)) = existing_store(root).await? else {
        return Ok(None);
    };
    CoordinationStore::read_goal_custody(&path, &project, key, timeout)
        .await
        .map_err(|error| error.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LegacyGoalSource {
    root: PathBuf,
    path: PathBuf,
    key: WorkKey,
    incarnation: refact_chat_api::versioned_settings::SettingsIncarnation,
}

pub(super) enum LegacyGoalAdmission {
    Current {
        guard: (
            super::persistence::SourceLock,
            Option<super::persistence::SourceLock>,
        ),
        missing: bool,
    },
    Retained,
    Busy,
}

impl LegacyGoalSource {
    pub(super) fn capture(session: &ChatSession) -> Option<Self> {
        let root = session.work_project_root.as_ref()?;
        let (path, _) = session.persistence_binding.as_ref()?;
        if !path.starts_with(root.join(".refact")) {
            return None;
        }
        let key = legacy_goal_key(
            &session.chat_id,
            &session.thread,
            &session.messages,
            session.goal.as_ref()?,
        )?;
        Some(Self {
            root: root.clone(),
            path: path.clone(),
            key,
            incarnation: session.settings_revision().incarnation(),
        })
    }

    pub(super) async fn lock(
        &self,
        app: &AppState,
        chat_id: &str,
    ) -> Result<LegacyGoalAdmission, String> {
        let relative = self
            .path
            .strip_prefix(&self.root)
            .map_err(|_| "The trajectory is outside the goal project")?
            .to_owned();
        let root = self.root.clone();
        let relative_for_lock = relative.clone();
        let (root, path) = tokio::task::spawn_blocking(move || {
            let canonical = std::fs::canonicalize(&root).map_err(|error| error.to_string())?;
            if dunce::simplified(&canonical) != dunce::simplified(&root) {
                return Err("The goal project root changed".into());
            }
            let path = super::trajectory_archive::checked_path(&canonical, &relative_for_lock)?;
            Ok::<_, String>((canonical, path))
        })
        .await
        .map_err(|_| "The goal custody guard is unavailable")??;
        let Some(guard) = try_lock_custody_lifecycle(&path).await? else {
            return Ok(LegacyGoalAdmission::Busy);
        };
        let custody = read_legacy_goal_custody(&self.root, &self.key).await?;
        if custody.is_some_and(|record| {
            record.origin_chat_id == chat_id
                && record.controller_chat_id.as_deref() != Some(chat_id)
        }) {
            return Ok(LegacyGoalAdmission::Retained);
        }
        let missing = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_file() => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            _ => return Err("The goal trajectory backing is unavailable".into()),
        };
        let mut backing = None;
        if let Some((store, project, timeout)) = existing_store(&self.root).await? {
            let retained =
                CoordinationStore::has_retained_legacy_goal(&store, &project, chat_id, timeout)
                    .await
                    .map_err(|error| error.to_string())?;
            if retained {
                if missing {
                    return Ok(LegacyGoalAdmission::Retained);
                }
                // Lock order matches retention: custody first, then the ordinary writer's backing.
                let Some(locked) =
                    try_lock_goal_source(path.with_extension("trajectory.lock")).await?
                else {
                    return Ok(LegacyGoalAdmission::Busy);
                };
                let saved =
                    trajectories::load_goal_source_at(app.gcx.clone(), chat_id, root, relative)
                        .await?;
                let saved_key = saved.goal.as_ref().and_then(|goal| {
                    legacy_goal_key(chat_id, &saved.thread, &saved.messages, goal)
                });
                if saved_key.as_ref() != Some(&self.key) {
                    return Ok(LegacyGoalAdmission::Retained);
                }
                backing = Some(locked);
            }
        }
        Ok(LegacyGoalAdmission::Current {
            guard: (guard, backing),
            missing,
        })
    }
}

pub(super) async fn controller_custody(
    root: &Path,
    chat_id: &str,
) -> Result<Option<GoalWorkCustody>, String> {
    let Some((path, project, timeout)) = existing_store(root).await? else {
        return Ok(None);
    };
    CoordinationStore::read_goal_custody_for_controller(&path, &project, chat_id, timeout)
        .await
        .map_err(|error| error.to_string())
}

/// The goal work `session` directs, as a work ID: its adopted work, or the key its own goal is
/// retained under when the chat goes away. `None` when it directs no goal work.
pub fn session_work_id(session: &ChatSession) -> Option<String> {
    if let Some(custody) = &session.project_goal_custody {
        return Some(format!("goal:{}", custody.key.id));
    }
    let goal = session
        .goal
        .as_ref()
        .filter(|goal| goal.status != GoalStatus::Transferred && goal.transferred_to.is_none())?;
    legacy_goal_key(&session.chat_id, &session.thread, &session.messages, goal)
        .map(|key| format!("goal:{}", key.id))
}

/// The goal work `chat_id` directs now, re-checked against the project's store: a chat that lost
/// custody no longer directs the work, even if it still holds a copy of the goal.
pub async fn directed_work(
    app: &AppState,
    root: &Path,
    chat_id: &str,
) -> Result<Option<String>, String> {
    let live = app.chat.sessions.read().await.get(chat_id).cloned();
    let Some(live) = live else {
        return Ok(None);
    };
    let work = session_work_id(&*live.lock().await);
    let Some(work) = work else {
        return Ok(None);
    };
    let controller = work_controller(root, &work).await?;
    Ok((controller.as_deref() == Some(chat_id)).then_some(work))
}

/// The goal work a chat's own goal is retained under, from its thread, transcript and goal, as
/// for a saved chat that is not loaded.
pub fn own_goal_work_id(
    chat_id: &str,
    thread: &super::types::ThreadParams,
    messages: &[ChatMessage],
    goal: Option<&GoalSnapshot>,
) -> Option<String> {
    legacy_goal_key(chat_id, thread, messages, goal?).map(|key| format!("goal:{}", key.id))
}

/// Whether `chat_id` directs the goal work `work_id` now. Once the work is in the project's store
/// the store decides; before that, only the chat whose own work it is (`own_work`) does, so a work
/// ID that merely names a chat proves nothing.
pub async fn directs_work(
    root: &Path,
    work_id: &str,
    chat_id: &str,
    own_work: Option<&str>,
) -> Result<bool, String> {
    let id = work_id
        .strip_prefix("goal:")
        .filter(|id| !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
        .ok_or("work must be a goal work ID such as goal:<id>")?;
    match read_legacy_goal_custody(root, &WorkKey::goal(id)).await? {
        Some(custody) => Ok(custody.controller_chat_id.as_deref() == Some(chat_id)),
        None => Ok(own_work == Some(work_id)),
    }
}

/// The goal ledger kept in a durable work record. A record without one has an empty ledger; one
/// that cannot be read is an error, never an empty ledger.
pub fn durable_ledger(work: &GoalWork) -> Result<Vec<GoalLedgerEntry>, String> {
    match work.state.get("ledger") {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(ledger) => serde_json::from_value(ledger.clone())
            .map_err(|error| format!("the durable goal ledger is unreadable: {error}")),
    }
}

/// The durable record of the goal work `work_id` (`goal:<id>`), read without opening the store.
/// `None` when the work is not in the project's store.
pub async fn read_work(root: &Path, work_id: &str) -> Result<Option<GoalWork>, String> {
    let id = work_id
        .strip_prefix("goal:")
        .filter(|id| !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
        .ok_or("work must be a goal work ID such as goal:<id>")?;
    let Some((path, project, timeout)) = existing_store(root).await? else {
        return Ok(None);
    };
    CoordinationStore::read_goal_work(&path, &project, &WorkKey::goal(id), timeout)
        .await
        .map_err(|error| error.to_string())
}

/// The durable work the latest adopted resume in `messages` installed a working copy of.
fn adopted_work_of(messages: &[ChatMessage]) -> Option<String> {
    let event = messages.iter().rev().find_map(|message| {
        let event = message.extra.get("event")?;
        (message.role == super::internal_roles::EVENT_ROLE
            && event["source"].as_str() == Some(ADOPTED_RESUME_SOURCE))
        .then_some(event)
    })?;
    event["payload"]["work"].as_str().map(str::to_owned)
}

/// For a chat that does not direct any durable work, whether its goal is still the working copy
/// of work the store now gives to another chat (`Some(Some(controller))`) or to none
/// (`Some(None)`). A transfer that committed before the former controller saved its release
/// leaves this behind; reopening such a copy as an active goal would pursue the work twice.
pub(crate) async fn handed_off_working_copy(
    root: &Path,
    chat_id: &str,
    messages: &[ChatMessage],
    goal: Option<&GoalSnapshot>,
) -> Result<Option<Option<String>>, String> {
    let Some(goal) = goal.filter(|goal| goal.status != GoalStatus::Transferred) else {
        return Ok(None);
    };
    let Some(work) = adopted_work_of(messages) else {
        return Ok(None);
    };
    let Some(key) = work.strip_prefix("goal:").map(WorkKey::goal) else {
        return Ok(None);
    };
    let Some(base) = linked_base_id(&key) else {
        return Ok(None);
    };
    // A goal set since the resume is the chat's own. When the transcript cannot tell, the goal is
    // treated as the copy, so a stale copy of work another chat directs is never pursued again.
    if landed_goal_base(messages, goal, |message| message.message_id == base) == Some(false) {
        return Ok(None);
    }
    let Some(stored) = read_work(root, &work).await? else {
        return Ok(None);
    };
    Ok(
        (stored.controller_chat_id.as_deref() != Some(chat_id))
            .then_some(stored.controller_chat_id),
    )
}

/// Who directs the goal work `work_id` now. Once the work is in the project's store, the store
/// decides (`None` when it is unassigned); before that, the chat that owns the goal does.
pub async fn work_controller(root: &Path, work_id: &str) -> Result<Option<String>, String> {
    let id = work_id
        .strip_prefix("goal:")
        .filter(|id| !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
        .ok_or("work must be a goal work ID such as goal:<id>")?;
    if let Some(custody) = read_legacy_goal_custody(root, &WorkKey::goal(id)).await? {
        return Ok(custody.controller_chat_id);
    }
    Ok(id.rsplit_once(':').map(|(origin, _)| origin.to_owned()))
}

async fn existing_store(root: &Path) -> Result<Option<(PathBuf, ProjectKey, u64)>, String> {
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|error| error.to_string())?;
    let path = store_path(&root)?;
    match tokio::fs::symlink_metadata(&path).await {
        Ok(meta) if meta.is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => return Err("the project goal store is not accessible".into()),
    }
    let project = ProjectKey::new(crate::coordination::roots::project_identity(&root));
    let timeout = refact_work_core::CoordinationSettings::default().store_busy_timeout_ms;
    Ok(Some((path, project, timeout)))
}

/// Whether a child agent waits for the answer. What the chat itself asks goes with the chat.
pub(super) fn is_asked_by_child(app: &AppState, set: &refact_chat_api::PendingQuestionSet) -> bool {
    use crate::agents::approval::{is_user_approval, may_be_answered};
    let question = &set.tool_call_id;
    set.is_open() && is_user_approval(question) && may_be_answered(app, question)
}

pub(super) async fn prepare(
    app: &AppState,
    saved: LoadedTrajectory,
) -> Result<Option<(PathBuf, WorkKey, RetainedGoal)>, String> {
    let mut questions = saved.pending_questions.iter();
    if questions.any(|set| is_asked_by_child(app, set))
        || saved.pending_browser_decision.is_some()
        || !saved.pending_deliveries.is_empty()
        || saved.wake_up_at.is_some()
    {
        return Err("Resolve pending chat questions, deliveries, or scheduled wakes before removing the chat".into());
    }
    let Some(mut goal) = saved.goal else {
        return Ok(None);
    };
    let chat_id = &saved.thread.id;
    if matches!(&goal.owner, Some(GoalOwner::Task { .. })) || saved.thread.task_meta.is_some() {
        return Err("Use the task board's existing custody workflow to remove a chat with a task-bound goal".into());
    }
    if saved.thread.buddy_meta.is_some() || goal.budget.supervised {
        return Err(
            "Move supervised work through its existing owner workflow before removing the chat"
                .into(),
        );
    }
    if goal.transferred_to.is_some()
        || matches!(&goal.owner, Some(GoalOwner::Chat { id }) if id != chat_id)
    {
        return Ok(None);
    }
    let root = crate::coordination::scope::restored_source_root(app, &saved.source_path)
        .await.ok_or("The goal has no trusted project store; keep the chat until it can be saved in a project")?;
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|error| error.to_string())?;
    let active = refact_core::active_context::active_context(&saved.messages)
        .map_err(|error| error.to_string())?;
    let source_paths = std::iter::once(saved.source_path.clone())
        .chain(
            crate::agents::launch_spec::context_source_paths(&saved.messages)
                .map(Path::to_path_buf),
        )
        .chain(
            crate::agents::launch_spec::context_source_paths(&active.messages)
                .map(Path::to_path_buf),
        )
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let controls = refact_chat_api::goal_role::import_legacy_plan(&active.messages);
    let (start, base_id) = goal_base(&controls, &goal)
        .ok_or("The saved goal has no recoverable base message with a stable identity")?;
    let key = WorkKey::goal(format!("{chat_id}:{base_id}"));
    let controls = std::iter::once(&controls[start])
        .chain(
            controls[start + 1..]
                .iter()
                .filter(|message| goal_delta_for(message, base_id)),
        )
        .cloned()
        .collect();
    goal.owner = Some(GoalOwner::Chat {
        id: chat_id.clone(),
    });
    Ok(Some((
        root,
        key,
        RetainedGoal {
            goal,
            ledger: saved.goal_ledger,
            controls,
            source_paths: Some(source_paths),
        },
    )))
}
