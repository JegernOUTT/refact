//! Tool approvals of thread runs: routed to the thread and the requester's
//! inbox (through the run record), never to a parent chat or model.

use std::sync::Arc;
use std::time::Duration;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ChatToolCall;
use crate::chat::collaboration::types::{Actor, Approval, Run, RUN_WAITING};

use super::registry::{self, ApprovalChange, Backend, Decision, PendingApproval, RunChange};

pub(super) const CANCELLED: &str = "approval cancelled: the thread run stopped";

/// Route a required tool approval raised inside a thread fork.
///
/// Returns `None` when `ccx` does not belong to a fork, so ordinary chats and
/// background agents keep their own approval path. A fork never falls back to
/// parent escalation: a reserved fork id that is not live here fails closed.
pub async fn thread_approval(
    app: &AppState,
    ccx: &Arc<tokio::sync::Mutex<AtCommandsContext>>,
    call: &ChatToolCall,
    reason: &str,
) -> Option<Result<bool, String>> {
    let chat_id = ccx.lock().await.chat_id.clone();
    if !super::is_fork(&chat_id) {
        return None;
    }
    let key = registry::app_key(app);
    let found = registry::with(|r| {
        r.fork(key, &chat_id)
            .map(|(entry, p)| (entry.run_id.clone(), p))
    });
    Some(match found {
        Some((run_id, participant)) => request(app, &run_id, participant, call, reason).await,
        None => Err("this thread run is no longer active; the tool was not approved".into()),
    })
}

/// Longest approval text the store keeps (`Approval.text`).
pub(super) const APPROVAL_TEXT_LIMIT: usize = 4000;

/// The exact request a person approves. Never truncated: a call too large to
/// show in full is refused instead of being approved unseen.
pub(super) fn approval_text(
    actor: &str,
    call: &ChatToolCall,
    args: &serde_json::Value,
    reason: &str,
) -> Result<String, String> {
    let rendered =
        serde_json::to_string_pretty(args).unwrap_or_else(|_| call.function.arguments.clone());
    let text = format!(
        "{actor} wants to run `{}`:\n```json\n{rendered}\n```\nReason: {reason}",
        call.function.name
    );
    let length = text.chars().count();
    if length > APPROVAL_TEXT_LIMIT {
        return Err(format!(
            "Refused without asking: this `{}` call needs approval but is too large to review in full in the thread ({length} characters; the limit is {APPROVAL_TEXT_LIMIT}). Split it into smaller steps that can be reviewed.",
            call.function.name
        ));
    }
    Ok(text)
}

/// Cleans up a pending approval however its request ends, including when the
/// requesting future is dropped by an outer cancellation.
struct PendingGuard {
    app_key: usize,
    run_id: String,
    id: String,
    participant: usize,
    backend: Arc<dyn Backend>,
    persisted: bool,
    settled: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let (key, run_id, id, participant) = (
            self.app_key,
            self.run_id.clone(),
            self.id.clone(),
            self.participant,
        );
        let live = registry::with(|r| match r.entry(key, &run_id) {
            Some(entry) => {
                if entry.pending.as_ref().is_some_and(|p| p.id == id) {
                    entry.pending = None;
                }
                if let Some(slot) = entry.slots.get_mut(participant) {
                    if slot.status == RUN_WAITING {
                        slot.status = "running".into();
                    }
                }
                true
            }
            None => false,
        });
        crate::coordination::catalog_cache::invalidate_sources();
        if !self.persisted || self.settled || !live {
            return;
        }
        // Dropped mid-wait: clear the stored approval (and with it the inbox
        // entry) in a task the run awaits before it ends.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let backend = self.backend.clone();
        let task = handle.spawn(async move {
            let change = RunChange {
                resume: true,
                approval: ApprovalChange::ClearIf(id),
                ..Default::default()
            };
            if let Err(error) = backend.commit(change).await {
                if !registry::is_terminal_conflict(&error) {
                    tracing::warn!("thread approval cleanup failed: {error}");
                }
            }
        });
        let orphan = registry::with(|r| match r.entry(key, &run_id) {
            Some(entry) => {
                entry.cleanups.push(task);
                None
            }
            None => Some(task),
        });
        if let Some(task) = orphan {
            // The run already ended; its terminal commit cleared every approval.
            task.abort();
        }
    }
}

enum Waited {
    Decided(Decision),
    Expired,
    Cancelled,
}

pub(super) async fn request(
    app: &AppState,
    run_id: &str,
    participant: usize,
    call: &ChatToolCall,
    reason: &str,
) -> Result<bool, String> {
    let key = registry::app_key(app);
    let (gate, backend, control, requester, actor, chat_id) = registry::with(|r| {
        let entry = r.entry(key, run_id)?;
        let slot = entry.slots.get(participant)?;
        Some((
            entry.approval_gate.clone(),
            entry.backend.clone(),
            entry.control.clone(),
            entry.requester_id.clone(),
            slot.actor.clone(),
            entry.chat_id.clone(),
        ))
    })
    .ok_or("this thread run is no longer active; the tool was not approved")?;
    // One approval per run at a time: parallel participants queue here.
    let _turn = tokio::select! {
        biased;
        _ = control.token.cancelled() => return Err(CANCELLED.into()),
        _ = app.gcx.shutdown.cancelled() => return Err(CANCELLED.into()),
        turn = gate.lock_owned() => turn,
    };
    if control.aborted() {
        return Err(CANCELLED.into());
    }
    let args: serde_json::Value = serde_json::from_str(&call.function.arguments)
        .unwrap_or_else(|_| serde_json::Value::String(call.function.arguments.clone()));
    let text = approval_text(&actor.name, call, &args, reason)?;
    let id = format!("approval-{}", uuid::Uuid::new_v4().simple());
    let (tx, rx) = tokio::sync::oneshot::channel();
    let registered = registry::with(|r| match r.entry(key, run_id) {
        Some(entry) => {
            entry.pending = Some(PendingApproval {
                id: id.clone(),
                tx: Some(tx),
            });
            if let Some(slot) = entry.slots.get_mut(participant) {
                slot.status = RUN_WAITING.into();
            }
            true
        }
        None => false,
    });
    if !registered {
        return Err(CANCELLED.into());
    }
    let mut guard = PendingGuard {
        app_key: key,
        run_id: run_id.to_string(),
        id: id.clone(),
        participant,
        backend: backend.clone(),
        persisted: false,
        settled: false,
    };
    crate::coordination::catalog_cache::invalidate_sources();
    let approval = Approval {
        id: id.clone(),
        text,
        owner_id: requester,
        can_take_over: false,
    };
    // Mark persisted before the await: a drop during the commit still clears it.
    guard.persisted = true;
    if let Err(error) = backend
        .commit(RunChange {
            status: Some(RUN_WAITING.into()),
            approval: ApprovalChange::Set(approval),
            ..Default::default()
        })
        .await
    {
        guard.settled = true;
        return Err(if registry::is_terminal_conflict(&error) {
            CANCELLED.to_string()
        } else {
            format!("the approval could not be routed to the thread: {error}")
        });
    }
    let timeout = Duration::from_secs(
        refact_work_core::coordination_settings()
            .approval_timeout_secs
            .max(1),
    );
    let waited = tokio::select! {
        biased;
        _ = control.token.cancelled() => Waited::Cancelled,
        _ = app.gcx.shutdown.cancelled() => Waited::Cancelled,
        decision = rx => decision.map_or(Waited::Cancelled, Waited::Decided),
        _ = tokio::time::sleep(timeout) => Waited::Expired,
    };
    let accepted = match waited {
        Waited::Cancelled => return Err(CANCELLED.into()),
        Waited::Expired => None,
        Waited::Decided(decision) => {
            let hooked = crate::ext::hooks_runner::apply_permission_decision(
                app.clone(),
                chat_id.clone(),
                crate::ext::hooks_runner::get_project_dir_string(app.clone()).await,
                crate::ext::hooks_runner::PermissionDecisionRequest {
                    tool_name: call.function.name.clone(),
                    tool_input: args.clone(),
                    accepted: matches!(decision, Decision::Approved),
                    source: "thread_approval".into(),
                    request_id: Some(id.clone()),
                    tool_call_id: call.id.clone(),
                    reason_type: "thread_approval".into(),
                },
            )
            .await;
            Some((matches!(decision, Decision::Approved), hooked))
        }
    };
    guard.settled = true;
    let cleared = backend
        .commit(RunChange {
            resume: true,
            approval: ApprovalChange::ClearIf(id.clone()),
            ..Default::default()
        })
        .await;
    if let Err(error) = &cleared {
        if registry::is_terminal_conflict(error) || control.aborted() {
            return Err(CANCELLED.into());
        }
        tracing::warn!("thread approval {id} settled but its record could not be cleared: {error}");
    }
    drop(guard);
    if control.aborted() {
        return Err(CANCELLED.into());
    }
    match accepted {
        None => Err(format!(
            "Tool approval expired after {}s without a decision",
            timeout.as_secs()
        )),
        Some((true, hooked)) if hooked.accepted => Ok(true),
        Some((true, hooked)) => Err(format!(
            "Approved in the thread but denied by a permission hook: {}",
            hooked
                .denial_reason
                .unwrap_or_else(|| "no reason given".into())
        )),
        Some((false, _)) => Ok(false),
    }
}

fn approval_id(cmd: &serde_json::Value) -> Result<&str, String> {
    cmd.get("approval_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "approval_id is required".to_string())
}

/// `approve`/`deny`: the store already cleared the approval (it passes the run
/// as it was before); deliver the decision to the waiting fork.
pub(super) fn decide(
    app: &AppState,
    chat_id: &str,
    actor: &Actor,
    run: &Run,
    cmd: &serde_json::Value,
    approve: bool,
) -> Result<(), String> {
    let id = approval_id(cmd)?;
    let approval = run
        .approval
        .as_ref()
        .filter(|approval| approval.id == id)
        .ok_or("this approval is not pending on the run")?;
    if !actor.is_user() {
        return Err("only a person can answer a tool approval".into());
    }
    if actor.id != approval.owner_id {
        return Err("only the current owner of this approval can answer it".into());
    }
    let key = registry::app_key(app);
    let sender = registry::with(|r| {
        let entry = r
            .entry(key, &run.id)
            .filter(|entry| entry.chat_id == chat_id)?;
        let pending = entry.pending.as_mut().filter(|pending| pending.id == id)?;
        pending.tx.take()
    })
    .ok_or("this approval is no longer waiting in this engine")?;
    sender
        .send(if approve {
            Decision::Approved
        } else {
            Decision::Denied
        })
        .map_err(|_| "this approval is no longer waiting".to_string())
}

/// `takeover`: the store already moved ownership (it passes the run after);
/// only confirm the approval is still the one waiting here.
pub(super) fn takeover(
    app: &AppState,
    chat_id: &str,
    actor: &Actor,
    run: &Run,
    cmd: &serde_json::Value,
) -> Result<(), String> {
    let id = approval_id(cmd)?;
    let approval = run
        .approval
        .as_ref()
        .filter(|approval| approval.id == id)
        .ok_or("this approval is not pending on the run")?;
    if !actor.is_user() || approval.owner_id != actor.id {
        return Err("takeover must make the requesting person the approval owner".into());
    }
    let key = registry::app_key(app);
    let waiting = registry::with(|r| {
        r.entry(key, &run.id)
            .filter(|entry| entry.chat_id == chat_id)
            .and_then(|entry| entry.pending.as_ref())
            .is_some_and(|pending| pending.id == id && pending.tx.is_some())
    });
    if waiting {
        Ok(())
    } else {
        Err("this approval is no longer waiting".into())
    }
}
