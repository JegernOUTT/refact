//! Unified message delivery into a chat.
//!
//! Every producer (planner, cron, hooks, background runner, tools) reaches a
//! chat through [`deliver_to_chat`]. The `push` mode on the delivery decides
//! where it lands relative to an in-flight turn:
//!
//! * `preempt` — abort the draft, record a cancellation note, land now.
//! * `append` (default) — at the next safe message boundary, before the next
//!   generation, never inside an open assistant/tool-result window.
//! * `when_idle` — only after the whole turn (including the multi-step tool
//!   loop) has finished.
//!
//! A delivery is accepted in memory; the outbox records its outcome asynchronously.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::chat::queue::process_command_queue;
use crate::chat::types::{
    ChatSession, DeliveryOutcome, DeliveryStatus, PendingDelivery, PendingQuestionSet,
    PendingQuestionStatus, PushMode, SessionState,
};
use crate::coordination::outbox;

// Queue storage and wakeup differ between chats and agents. The tool tail and
// delivery payload are interpreted identically once the owner reaches a boundary.
pub(crate) fn tool_window_tail(
    messages: &[refact_core::chat_types::ChatMessage],
    assistant_index: usize,
) -> (std::collections::HashSet<&str>, bool) {
    let mut answered = std::collections::HashSet::new();
    for message in refact_chat_history::history_patch::snapshot_tail(messages, assistant_index) {
        match message.role.as_str() {
            "tool" | "diff" => {
                answered.insert(message.tool_call_id.as_str());
            }
            "context_file" | "plain_text" | crate::chat::internal_roles::ERROR_ROLE => {}
            "event"
                if message
                    .extra
                    .get("event")
                    .and_then(|event| event.get("subkind"))
                    .and_then(serde_json::Value::as_str)
                    == Some("tick") => {}
            _ => return (answered, false),
        }
    }
    (answered, true)
}

pub(crate) fn pending_tool_call_ids(
    messages: &[refact_core::chat_types::ChatMessage],
    mutable_start: usize,
) -> Vec<String> {
    let Some((index, ids)) =
        refact_chat_history::history_patch::latest_tool_call_window(messages, mutable_start, None)
    else {
        return Vec::new();
    };
    let (answered, reaches_tail) = tool_window_tail(messages, index);
    if !reaches_tail {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    ids.into_iter()
        .filter(|id| !id.is_empty() && !answered.contains(id.as_str()) && seen.insert(id.clone()))
        .collect()
}

pub fn delivery_tail(delivery: &PendingDelivery) -> Vec<refact_core::chat_types::ChatMessage> {
    let mut messages = delivery.stamp_messages();
    for message in &mut messages {
        super::tools::redact_tool_message_urls(message);
        if message.message_id.is_empty() {
            message.message_id = uuid::Uuid::new_v4().to_string();
        }
    }
    messages
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static BEFORE_REPLY_ACCEPT: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

/// Barriers after a delivery to the named chat is stored and before the lock that accepts it:
/// `(chat id, entered, release)`; each is passed once. Tests add them with [`arm_accept_gate`].
#[cfg(any(test, feature = "test-support"))]
static ACCEPT_GATE: std::sync::Mutex<
    Vec<(String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
> = std::sync::Mutex::new(Vec::new());

/// Set once a test armed [`ACCEPT_GATE`]; until then a delivery never takes its lock, so engines
/// built with `test-support` deliver exactly like release ones.
#[cfg(any(test, feature = "test-support"))]
static ACCEPT_GATE_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Stops the next delivery to `chat_id` after it is stored and before the lock that accepts it:
/// that delivery notifies `entered` and waits for `release`. Returns `(entered, release)`.
#[cfg(any(test, feature = "test-support"))]
pub fn arm_accept_gate(chat_id: &str) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    ACCEPT_GATE
        .lock()
        .unwrap()
        .push((chat_id.to_string(), entered.clone(), release.clone()));
    ACCEPT_GATE_ARMED.store(true, std::sync::atomic::Ordering::Release);
    (entered, release)
}

/// Deliver a batch of messages to `chat_id`.
///
/// Restores the target session from its trajectory when needed and rejects
/// closed or unavailable chats honestly instead of silently dropping messages.
/// A background-agent runner that owns this chat gets the delivery first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrajectoryPersistence {
    Committed,
    Pending,
    Unknown,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DeliveryReceipt {
    pub outcome: DeliveryOutcome,
    pub delivery_id: String,
    pub trajectory_persistence: TrajectoryPersistence,
    pub outbox_durable: bool,
    pub note: Option<String>,
}

pub async fn deliver_to_chat(
    app: AppState,
    chat_id: &str,
    delivery: PendingDelivery,
) -> Result<DeliveryOutcome, String> {
    deliver_to_chat_with_receipt(app, chat_id, delivery)
        .await
        .map(|receipt| receipt.outcome)
}

pub(crate) async fn deliver_to_chat_with_expected_session(
    app: AppState,
    chat_id: &str,
    session: Arc<AMutex<ChatSession>>,
    runner: Option<&refact_agents_core::registry::ParentRun>,
    delivery: PendingDelivery,
) -> Result<DeliveryOutcome, String> {
    deliver_to_chat_internal(
        app,
        chat_id,
        delivery,
        DeliveryTarget::RunnerOrSession(session, runner, None),
        None,
    )
    .await
    .map(|receipt| receipt.outcome)
}

/// What a producer's delivery still needs when it is accepted, checked under the lock that
/// accepts it: the chat's own (with that chat), or the agent registry's for a runner's queue
/// (without one). An error refuses the delivery before anything about it is recorded.
pub(crate) type DeliveryAuthority =
    dyn Fn(Option<&ChatSession>) -> Result<(), String> + Send + Sync;

/// [`deliver_to_chat_with_expected_session`] whose `authority` is checked again under the
/// accepting lock, so an authority revoked while the delivery was on its way refuses it.
pub(crate) async fn deliver_to_chat_with_expected_session_authorized(
    app: AppState,
    chat_id: &str,
    session: Arc<AMutex<ChatSession>>,
    runner: Option<&refact_agents_core::registry::ParentRun>,
    delivery: PendingDelivery,
    authority: &DeliveryAuthority,
) -> Result<DeliveryOutcome, String> {
    deliver_to_chat_internal(
        app,
        chat_id,
        delivery,
        DeliveryTarget::RunnerOrSession(session, runner, Some(authority)),
        None,
    )
    .await
    .map(|receipt| receipt.outcome)
}

pub(crate) async fn deliver_to_open_chat_with_receipt(
    app: AppState,
    chat_id: &str,
    delivery: PendingDelivery,
) -> Result<DeliveryReceipt, String> {
    let session = app
        .chat
        .sessions
        .committed_session(chat_id)
        .ok_or("chat unavailable")?;
    if session.lock().await.closed {
        return Err("chat closed".into());
    }
    deliver_to_chat_internal(app, chat_id, delivery, DeliveryTarget::Open(session), None).await
}

pub(super) const VOICE_TRANSCRIPT: &str = "voice.transcript";

pub fn accepts_voice(
    chat: &ChatSession,
    revision: refact_chat_api::versioned_settings::SettingsRevision,
    account: Option<&refact_auth_core::AccountSummary>,
) -> bool {
    !chat.closed
        && !chat.has_runner_lease()
        && super::draft_settings::ordinary_thread(&chat.thread)
        && chat.settings_revision().incarnation() == revision.incarnation()
        && chat.thread.created_by.as_ref().is_none_or(|owner| {
            account.is_some_and(|account| account.id().as_str() == owner.as_str())
        })
}

/// Request ids of question answers spoken in a voice call.
pub const VOICE_ANSWER_PREFIX: &str = "voice-answer:";

/// The one ordinary question a chat waits on while nothing else needs the user: no approval,
/// tool confirmation, Python approval, browser decision or interruption. Voice may only ask and
/// answer such a question.
pub fn voice_question(chat: &ChatSession) -> Option<&PendingQuestionSet> {
    if chat.runtime.state != SessionState::WaitingUserInput
        || !chat.runtime.pause_reasons.is_empty()
        || !chat.runtime.python_approvals.is_empty()
        || chat.runtime.interruption.is_some()
        || chat.pending_browser_message.is_some()
    {
        return None;
    }
    let mut pending = chat
        .pending_questions
        .iter()
        .filter(|set| set.status == PendingQuestionStatus::Pending);
    let set = pending.next()?;
    (pending.next().is_none() && !crate::agents::approval::is_user_approval(&set.tool_call_id))
        .then_some(set)
}

pub async fn deliver_voice_transcript(
    app: AppState,
    session: Arc<AMutex<ChatSession>>,
    chat_id: &str,
    revision: refact_chat_api::versioned_settings::SettingsRevision,
    account: Option<refact_auth_core::AccountSummary>,
    speaker: &str,
    text: String,
) -> Result<DeliveryOutcome, String> {
    if !matches!(speaker, "user" | "assistant") || text.trim().is_empty() || text.len() > 65536 {
        return Err("Invalid voice transcript".into());
    }
    // History tools and queue previews project content even for UI-only rows.
    let mut message = refact_core::chat_types::ChatMessage::new("plain_text".into(), String::new());
    message.extra.insert("voice_transcript".into(), text.into());
    message.extra.insert("_ui_only".into(), true.into());
    message.extra.insert("voice_speaker".into(), speaker.into());
    if let ("user", Some(account)) = (speaker, &account) {
        super::author::stamp(
            &mut message,
            Some(&refact_chat_api::MessageAuthor {
                id: account.id().as_str().to_owned(),
                name: account.username().as_str().to_owned(),
                at_ms: super::recovery::now_ms(),
            }),
        );
    }
    let delivery = PendingDelivery::new(vec![message], PushMode::Append, VOICE_TRANSCRIPT, false);
    let admit = move |chat: &ChatSession| {
        accepts_voice(chat, revision, account.as_ref())
            .then_some(())
            .ok_or_else(|| "Voice chat changed".into())
    };
    deliver_to_chat_internal(
        app,
        chat_id,
        delivery,
        DeliveryTarget::Open(session),
        Some(&admit),
    )
    .await
    .map(|receipt| receipt.outcome)
}

pub async fn deliver_to_chat_with_receipt(
    app: AppState,
    chat_id: &str,
    delivery: PendingDelivery,
) -> Result<DeliveryReceipt, String> {
    deliver_to_chat_internal(app, chat_id, delivery, DeliveryTarget::ById, None).await
}

/// What a caller checks under the lock that accepts its delivery; an error refuses it.
pub(crate) type DeliveryAdmission = dyn Fn(&ChatSession) -> Result<(), String> + Send + Sync;

/// Like [`deliver_to_chat_with_receipt`], but `admit` decides under the session lock that
/// accepts the delivery; a refused delivery is recorded as failed and never retried.
pub async fn deliver_to_chat_admitted(
    app: AppState,
    chat_id: &str,
    delivery: PendingDelivery,
    admit: &DeliveryAdmission,
) -> Result<DeliveryReceipt, String> {
    deliver_to_chat_internal(app, chat_id, delivery, DeliveryTarget::ById, Some(admit)).await
}

enum DeliveryTarget<'a> {
    ById,
    Open(Arc<AMutex<ChatSession>>),
    RunnerOrSession(
        Arc<AMutex<ChatSession>>,
        Option<&'a refact_agents_core::registry::ParentRun>,
        Option<&'a DeliveryAuthority>,
    ),
}

async fn deliver_to_chat_internal(
    app: AppState,
    chat_id: &str,
    delivery: PendingDelivery,
    target: DeliveryTarget<'_>,
    admit: Option<&DeliveryAdmission>,
) -> Result<DeliveryReceipt, String> {
    use futures::FutureExt;
    deliver_to_chat_internal_body(app, chat_id, delivery, target, admit)
        .boxed()
        .await
}

async fn deliver_to_chat_internal_body(
    app: AppState,
    chat_id: &str,
    delivery: PendingDelivery,
    target: DeliveryTarget<'_>,
    admit: Option<&DeliveryAdmission>,
) -> Result<DeliveryReceipt, String> {
    if delivery.runner_recipient.is_some() {
        return Err("runner recipient is assigned at admission".into());
    }
    if delivery.deferred_job.is_some() && !matches!(&target, DeliveryTarget::Open(_)) {
        return Err("deferred tool job delivery requires an already open chat".into());
    }
    if delivery.messages.is_empty() && delivery.deferred_job.is_none() {
        return Err("delivery must contain at least one message".to_string());
    }

    if let Some(patch) = &delivery.thread_patch {
        let fields = patch
            .as_object()
            .ok_or("delivery thread_patch must be an object")?;
        if fields
            .iter()
            .any(|(key, value)| !matches!(key.as_str(), "mode" | "model") || !value.is_string())
        {
            return Err("delivery thread_patch supports only string mode and model fields".into());
        }
    }

    let planner_reply = crate::tools::tool_agent_planner_qna::is_planner_reply_delivery(&delivery);
    let sessions = &app.chat.sessions;
    let authority = match &target {
        DeliveryTarget::RunnerOrSession(_, _, authority) => *authority,
        _ => None,
    };
    if admit.is_none()
        && !matches!(&target, DeliveryTarget::Open(_))
        && !planner_reply
        && (!delivery.wake || !crate::agents::seal::is_sealed(&app, chat_id).await)
    {
        let routed = match &target {
            DeliveryTarget::RunnerOrSession(session, runner, _) => {
                crate::agents::delivery::route_to_expected_runner(
                    &app,
                    chat_id,
                    session,
                    *runner,
                    delivery.clone(),
                    authority,
                )
                .await
            }
            _ => crate::agents::delivery::route_to_runner(&app, chat_id, delivery.clone()).await,
        };
        if let Some(result) = routed {
            return result.map(|outcome| DeliveryReceipt {
                outcome,
                delivery_id: delivery.id.clone(),
                trajectory_persistence: TrajectoryPersistence::Unknown,
                outbox_durable: false,
                note: None,
            });
        }
    }

    // A delivery that may go to a runner's durable queue. One that missed its
    // route above can find the chat claimed by a runner (a resume accepted
    // meanwhile) by the time it is accepted; it is handed to that runner below.
    let reroutable =
        admit.is_none() && !matches!(&target, DeliveryTarget::Open(_)) && !planner_reply;
    let expected_runner = match &target {
        DeliveryTarget::RunnerOrSession(_, runner, _) => Some(*runner),
        _ => None,
    };
    let pinned_session = !matches!(&target, DeliveryTarget::ById);
    let session_arc = match target {
        DeliveryTarget::Open(session) | DeliveryTarget::RunnerOrSession(session, _, _) => session,
        DeliveryTarget::ById => {
            let existing = { sessions.read().await.get(chat_id).cloned() };
            if let Some(existing) = existing {
                if existing.lock().await.closed {
                    return Err(format!("chat '{chat_id}' is closed"));
                }
            }
            use crate::chat::session_runtime::SessionRestore;
            match crate::chat::session_runtime::restore_session_if_trajectory_exists(
                app.clone(),
                sessions,
                chat_id,
            )
            .await
            {
                SessionRestore::Open => {}
                SessionRestore::NoTrajectory => {
                    return Err(format!("chat '{chat_id}' does not exist"))
                }
                SessionRestore::Refused(error) => {
                    return Err(format!("chat '{chat_id}' cannot be opened now: {error}"));
                }
            }
            sessions
                .read()
                .await
                .get(chat_id)
                .cloned()
                .ok_or_else(|| format!("chat '{chat_id}' is unavailable"))?
        }
    };

    // An admitted delivery is checked once before anything durable exists, so a refusal leaves no
    // outbox entry that could be replayed; the check under the accepting lock below decides.
    if let Some(admit) = admit {
        admit(&*session_arc.lock().await)?;
    }

    let source_root = crate::coordination::scope::session_source_root(&*session_arc.lock().await);
    let delivery_id = delivery.id.clone();
    let causal_event = crate::coordination::causal::delivery_event(chat_id, &delivery);
    let audit_delivery = delivery.clone();
    #[cfg(any(test, feature = "test-support"))]
    if ACCEPT_GATE_ARMED.load(std::sync::atomic::Ordering::Acquire) {
        let gate = {
            let mut gates = ACCEPT_GATE.lock().unwrap();
            gates
                .iter()
                .position(|(id, _, _)| id == chat_id)
                .map(|at| gates.remove(at))
        };
        if let Some((_, entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
    }

    let sealed = delivery.wake && crate::agents::seal::is_sealed(&app, chat_id).await;
    // An agent's chat answers to its agent's registry for what was cancelled.
    let cancel_arbiter = app.agents.find_agent_id_by_child_chat_id(chat_id).await;
    let enqueue = |session: &mut ChatSession, delivery: PendingDelivery, cancelled: bool| {
        let wake = !cancelled
            && delivery.wake
            && !sealed
            && session.runtime.interruption.is_none()
            && session.runtime.state != SessionState::Interrupted;
        let accepted = if session.closed {
            Err(format!("chat '{chat_id}' is closed"))
        } else if let Some(Err(refusal)) = admit.map(|admit| admit(&*session)) {
            Err(refusal)
        } else if let Some(Err(refusal)) = authority.map(|authority| authority(Some(&*session))) {
            // The producer revoked it on the way (a stale feed wake): refused before anything
            // about it is recorded, so it can neither land nor wake.
            Err(refusal)
        } else if cancelled {
            // Cancelled for good: whichever path resends it, it is never admitted.
            session.record_cancelled_delivery(&delivery.id);
            Ok(DeliveryOutcome::Duplicate)
        } else if sealed {
            Ok(session.drop_sealed_delivery(delivery.id))
        } else {
            session.enqueue_delivery(delivery)
        };
        let status = session.delivery_status(&delivery_id);
        // Only a landed delivery can need a restart; queued ones will be drained
        // at their boundary by the turn that is already running.
        let should_start_processor =
            wake && accepted.as_ref().is_ok_and(|outcome| {
                *outcome == DeliveryOutcome::Delivered
                    || (*outcome == DeliveryOutcome::Duplicate
                        && !session.delivery_wake_sources.is_empty())
            }) && matches!(
                session.runtime.state,
                SessionState::Idle | SessionState::Completed | SessionState::WaitingUserInput
            );
        (
            accepted,
            status,
            wake,
            should_start_processor,
            session.queue_processor_running.clone(),
            session.queue_notify.clone(),
        )
    };

    let accept_session_owner = || {
        if !pinned_session {
            return Ok(None);
        }
        sessions
            .owner_guard(chat_id)
            .filter(|owner| owner.is_owner(&session_arc))
            .map(Some)
            .ok_or_else(|| "chat lifecycle changed".to_owned())
    };

    let accepted_reply = if planner_reply {
        #[cfg(test)]
        if let Ok(barrier) = BEFORE_REPLY_ACCEPT.try_with(Clone::clone) {
            barrier.0.notify_one();
            barrier.1.notified().await;
        }
        // Checked before the reply's own lock, once any cancellation of it still
        // deciding ended: a cancellation of a loaded chat also marks the chat
        // itself, which the enqueue below then refuses.
        await_deciding_cancellation(&app, chat_id, cancel_arbiter.as_deref(), &delivery_id).await;
        let cancelled = match cancel_arbiter.as_deref() {
            Some(agent_id) => {
                app.agents
                    .is_delivery_cancelled(agent_id, &delivery_id)
                    .await
            }
            None => false,
        };
        let guarded_delivery = delivery.clone();
        crate::tools::tool_agent_planner_qna::accept_reply_delivery(
            app.gcx.clone(),
            chat_id,
            &guarded_delivery,
            |attempt, planner_chat_id| {
                let mut session = session_arc
                    .try_lock()
                    .map_err(|_| "Reply recipient is busy; retry this known miss")?;
                let _owner = accept_session_owner()?;
                crate::tools::tool_agent_planner_qna::validate_reply_session(
                    &app.gcx,
                    &session,
                    attempt,
                    planner_chat_id,
                    &delivery,
                )?;
                let result = enqueue(&mut session, delivery, cancelled);
                if let Err(error) = &result.0 {
                    return Err(error.clone());
                }
                Ok(result)
            },
        )
        .await
    } else {
        await_deciding_cancellation(&app, chat_id, cancel_arbiter.as_deref(), &delivery_id).await;
        let mut session = session_arc.lock().await;
        let owner = accept_session_owner()?;
        if reroutable && session.has_runner_lease() {
            // The runner that owns the chat owns its inbound mail: the delivery
            // goes to that runner's durable, cancellable queue, not its history.
            drop(owner);
            drop(session);
            let routed = match expected_runner {
                Some(runner) => {
                    crate::agents::delivery::route_to_expected_runner(
                        &app,
                        chat_id,
                        &session_arc,
                        runner,
                        delivery.clone(),
                        authority,
                    )
                    .await
                }
                None => {
                    crate::agents::delivery::route_to_runner(&app, chat_id, delivery.clone()).await
                }
            };
            if let Some(result) = routed {
                return result.map(|outcome| DeliveryReceipt {
                    outcome,
                    delivery_id: delivery_id.clone(),
                    trajectory_persistence: TrajectoryPersistence::Unknown,
                    outbox_durable: false,
                    note: None,
                });
            }
            // A runner without an agent queue (a tool's own subchat) keeps the
            // chat's queue, as before.
            session = session_arc.lock().await;
        } else {
            drop(owner);
        }
        // Checked under the chat's lock, which a cancellation of a loaded chat
        // holds across its registry transaction, once any cancellation still
        // deciding ended (above): one cancelled for good is refused here.
        let cancelled = match cancel_arbiter.as_deref() {
            Some(agent_id) => {
                app.agents
                    .is_delivery_cancelled(agent_id, &delivery_id)
                    .await
            }
            None => false,
        };
        // The committed owner is pinned for the enqueue alone, never across an await.
        let _owner = accept_session_owner()?;
        Ok(enqueue(&mut session, delivery, cancelled))
    };
    let (accepted, status, wake, should_start_processor, processor_running, queue_notify) =
        accepted_reply?;
    let outcome = accepted?;
    let audit_app = app.clone();
    let audit_root = source_root.clone();
    let recipient = chat_id.to_owned();
    outbox::schedule_observation(async move {
        let key = outbox::project_key_for_root(&audit_app, audit_root).await;
        if let Some(outbox) = outbox::outbox_for(&audit_app, key).await {
            if outbox
                .accept_for_dispatch(&recipient, &audit_delivery)
                .await
                .is_some()
            {
                record_outbox_status(Some(&outbox), &audit_delivery.id, status).await;
            }
        }
        crate::coordination::causal::record(&audit_app, causal_event).await;
    });

    persist_delivery_observation(
        app.clone(),
        session_arc.clone(),
        source_root,
        vec![],
        if planner_reply {
            vec![delivery_id.clone()]
        } else {
            vec![]
        },
    );
    if should_start_processor || wake {
        DeliveryWake {
            app,
            session_arc,
            processor_running,
            queue_notify,
        }
        .release(should_start_processor);
    }

    Ok(DeliveryReceipt {
        outcome,
        delivery_id,
        trajectory_persistence: TrajectoryPersistence::Pending,
        outbox_durable: false,
        note: Some("Accepted in memory; do not resend".into()),
    })
}

/// Lets a cancellation of `delivery_id` that is still deciding end before the
/// admission decides on its own (`begin_delivery_cancellation`): a live run's
/// cancellation that found the agent's chat unloaded never sees a session opened
/// after its look, so the admission to that session waits, and then meets the
/// tombstone under the chat's lock. Never awaited under that lock, which a
/// cancellation of a loaded chat takes.
async fn await_deciding_cancellation(
    app: &AppState,
    chat_id: &str,
    agent_id: Option<&str>,
    delivery_id: &str,
) {
    let Some(agent_id) = agent_id else {
        return;
    };
    let Some(decided) = app
        .agents
        .delivery_cancellation_under_way(agent_id, delivery_id)
    else {
        return;
    };
    tracing::debug!(%chat_id, %delivery_id, "admission waits for the delivery's cancellation under way");
    #[cfg(any(test, feature = "test-support"))]
    crate::chat::test_gates::signal("admission_waits_for_cancellation", chat_id);
    decided.await;
}

/// Update a still-pending delivery. Runner-owned deliveries are routed to the
/// runner first; otherwise the session's own pending queue is edited, which
/// works while a generation is in flight.
pub async fn update_pending_delivery_in_chat(
    app: AppState,
    chat_id: &str,
    delivery_id: &str,
    push: Option<PushMode>,
    cancel: bool,
) -> Result<(), String> {
    if cancel {
        if let Some(agent_id) = app.agents.find_agent_id_by_child_chat_id(chat_id).await {
            return cancel_agent_chat_delivery(&app, chat_id, &agent_id, delivery_id).await;
        }
    }
    let session_arc = {
        let sessions = app.chat.sessions.read().await;
        sessions.get(chat_id).cloned()
    };
    // A delivery queued in the chat itself (a runner-owned chat keeps the ones
    // made to it until its runner imports them) is edited there, even when the
    // chat's agent has a runner queue of its own.
    let queued_here = match session_arc.as_ref() {
        Some(session) => session
            .lock()
            .await
            .pending_deliveries
            .iter()
            .any(|pending| pending.id == delivery_id),
        None => false,
    };
    if !queued_here {
        if let Some(result) = crate::agents::delivery::update_runner_delivery(
            &app,
            chat_id,
            delivery_id,
            push,
            cancel,
        )
        .await
        {
            return result;
        }
        // An agent that is not running keeps what was handed back to it as
        // follow-up input; it is edited there.
        if let Some(result) = crate::agents::delivery::update_agent_held_delivery(
            &app,
            chat_id,
            delivery_id,
            push,
            cancel,
        )
        .await
        {
            return result;
        }
    }
    let Some(session_arc) = session_arc else {
        return Err(format!("chat '{chat_id}' is not active"));
    };

    let (ready, deferred) = {
        let mut session = session_arc.lock().await;
        let deferred = cancel && cancels_deferred_job(&session, delivery_id);
        (
            session.update_pending_delivery(delivery_id, push, cancel)?,
            deferred,
        )
    };

    if deferred {
        wake_cancelled_deferred_job(&app, chat_id);
    }
    if ready {
        drain_deliveries_at_boundary(app.clone(), session_arc.clone()).await;
    }
    super::trajectories::maybe_save_trajectory_background(app, session_arc);
    Ok(())
}

/// Cancels a delivery of an agent's chat, arbitrated by the agent's registry:
/// the id is tombstoned there durably first (with any copy of it in the agent's
/// queue), and only then does the chat's own copy, if any, go.
///
/// - The chat's session is loaded: it is locked throughout once it is checked
///   to still be the chat's (one replaced since the look is looked up again), so
///   no move of its queue, native landing or claim of the chat comes between the
///   registry and the chat, and no other session of the chat can be opened
///   meanwhile. A delivery that already landed there is refused, changing nothing.
/// - No session holds the chat, but a run of the agent is live: the registry
///   decides alone, as on main for a live runner. The cancellation is under way
///   (`begin_delivery_cancellation`) before it looks for the chat again, so an
///   admission of the delivery to a session opened after that look waits for it
///   and then meets the tombstone. This is the only cancellation that holds that
///   fence: a loaded chat's lock arbitrates the others.
/// - No session holds the chat and no run of the agent is live: refused as on
///   main, reading nothing and tombstoning nothing. What the agent and the saved
///   chat hold stays as it is. As on main, the run is looked at before the chat,
///   so a chat reopened between the two looks is found and decides instead.
///
/// A move interrupted earlier left either a durable copy, which the tombstone
/// removes, or a chat copy, whose later move the tombstone refuses: a
/// cancellation that reports success leaves the delivery to no run and no
/// session of the chat.
async fn cancel_agent_chat_delivery(
    app: &AppState,
    chat_id: &str,
    agent_id: &str,
    delivery_id: &str,
) -> Result<(), String> {
    let mut under_way = None;
    for _ in 0..8 {
        // As on main: whether a run of the agent is live first, then the chat, so
        // a chat opened between the two looks is still found below.
        let live = app.agents.has_runtime(agent_id).await;
        #[cfg(any(test, feature = "test-support"))]
        crate::chat::test_gates::pass("delivery_cancel_between_looks", chat_id).await;
        let session_arc = app.chat.sessions.read().await.get(chat_id).cloned();
        let Some(session_arc) = session_arc else {
            if !live {
                return Err(format!("chat '{chat_id}' is not active"));
            }
            if under_way.is_none() {
                // Under way first, then looked at again.
                under_way = Some(
                    app.agents
                        .begin_delivery_cancellation(agent_id, delivery_id)
                        .await,
                );
                continue;
            }
            app.agents
                .cancel_delivery(agent_id, delivery_id, false)
                .await?;
            // Decided: admissions waiting for it go on, and meet the tombstone.
            drop(under_way);
            crate::agents::delivery::publish_runner_queue(app, agent_id).await;
            return Ok(());
        };
        // The chat's lock arbitrates from here: no admission waits for this one.
        drop(under_way.take());
        #[cfg(any(test, feature = "test-support"))]
        crate::chat::test_gates::signal("delivery_update_waits", chat_id);
        let deferred = {
            let mut session = session_arc.lock().await;
            if !app.chat.sessions.is_committed_owner(chat_id, &session_arc) {
                // Replaced since the look (a reopen of a session closed
                // meanwhile): the chat's current session decides; look again.
                continue;
            }
            if session.delivered_delivery_ids.contains(delivery_id) {
                return Err(format!("delivery '{delivery_id}' already delivered"));
            }
            let held = session
                .pending_deliveries
                .iter()
                .any(|pending| pending.id == delivery_id);
            if let Some(refusal) = session.delivery_cancel_refusal(delivery_id) {
                return Err(refusal);
            }
            let deferred = held && cancels_deferred_job(&session, delivery_id);
            match app
                .agents
                .cancel_delivery(agent_id, delivery_id, held)
                .await
            {
                Ok(()) => {}
                // Neither the chat nor the agent's queue holds it: the chat says what
                // became of it (delivered here, or never known).
                Err(error) if !held && error == "pending delivery not found" => {
                    return session
                        .update_pending_delivery(delivery_id, None, true)
                        .map(|_| ());
                }
                Err(error) => return Err(error),
            }
            // The chat's own copy, if any, goes, and the chat never admits or lands
            // the delivery again.
            session.record_cancelled_delivery(delivery_id);
            deferred
        };
        if deferred {
            wake_cancelled_deferred_job(app, chat_id);
        }
        crate::agents::delivery::publish_runner_queue(app, agent_id).await;
        super::trajectories::maybe_save_trajectory_background(app.clone(), session_arc);
        return Ok(());
    }
    Err("the agent's chat kept being replaced while the delivery was being cancelled; nothing was cancelled, retry".into())
}

fn cancels_deferred_job(session: &ChatSession, delivery_id: &str) -> bool {
    session
        .pending_deliveries
        .iter()
        .any(|pending| pending.id == delivery_id && pending.deferred_job.is_some())
}

/// A cancelled tool-job result is acknowledged by the completion bridge, which also forgets
/// its retry; an idle chat has no other wake that would tell the bridge.
fn wake_cancelled_deferred_job(app: &AppState, chat_id: &str) {
    let _ = app
        .runtime
        .tool_jobs
        .delivery_destinations
        .send(chat_id.to_owned());
}

/// Cancels a pending delivery of an open chat under its lock once `admit` passed there; unlike
/// `update_pending_delivery_in_chat` it never routes to a background runner.
pub async fn cancel_pending_delivery_admitted(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    delivery_id: &str,
    admit: &(dyn Fn(&ChatSession, &PendingDelivery) -> Result<(), String> + Send + Sync),
) -> Result<(), String> {
    let chat_id = session_arc.lock().await.chat_id.clone();
    let agent_id = app.agents.find_agent_id_by_child_chat_id(&chat_id).await;
    let (ready, deferred) = {
        let mut session = session_arc.lock().await;
        let pending = session
            .pending_deliveries
            .iter()
            .find(|pending| pending.id == delivery_id)
            .cloned()
            .ok_or_else(|| format!("{delivery_id} is no longer pending; nothing was removed"))?;
        admit(&session, &pending)?;
        let ready = match agent_id.as_deref() {
            // An agent's chat: the agent's registry keeps the cancellation for
            // good first, as for any other cancellation there.
            Some(agent_id) => {
                if let Some(refusal) = session.delivery_cancel_refusal(delivery_id) {
                    return Err(refusal);
                }
                app.agents
                    .cancel_delivery(agent_id, delivery_id, true)
                    .await?;
                session.record_cancelled_delivery(delivery_id);
                false
            }
            None => session.update_pending_delivery(delivery_id, None, true)?,
        };
        (
            ready,
            pending
                .deferred_job
                .is_some()
                .then(|| session.chat_id.clone()),
        )
    };
    if let Some(chat_id) = deferred {
        wake_cancelled_deferred_job(&app, &chat_id);
    }
    if ready {
        drain_deliveries_at_boundary(app.clone(), session_arc.clone()).await;
    }
    super::trajectories::maybe_save_trajectory_background(app, session_arc);
    Ok(())
}

pub(crate) fn persist_delivery_observation(
    app: AppState,
    session: Arc<AMutex<ChatSession>>,
    source_root: Option<std::path::PathBuf>,
    statuses: Vec<(String, DeliveryStatus)>,
    replies: Vec<String>,
) {
    super::trajectories::maybe_save_trajectory_background(app.clone(), session.clone());
    if statuses.is_empty() && replies.is_empty() {
        return;
    }
    let permit = crate::tools::tool_agent_planner_qna::reply_dispatch_permit();
    outbox::schedule_observation(async move {
        let chat_id = session.lock().await.chat_id.clone();
        record_drained_statuses(&app, source_root, statuses).await;
        for id in replies {
            if !super::trajectories::observe_landed_reply_snapshot(&app, &session, &id).await {
                continue;
            }
            if let Err(error) = crate::tools::tool_agent_planner_qna::acknowledge_reply_with_permit(
                permit.clone(),
                app.gcx.clone(),
                &chat_id,
                &id,
            )
            .await
            {
                tracing::warn!(delivery_id = %id, %error, "accepted reply acknowledgement persist pending");
            }
        }
    });
}

async fn record_outbox_status(
    outbox: Option<&outbox::DeliveryOutbox>,
    delivery_id: &str,
    status: DeliveryStatus,
) {
    let Some(outbox) = outbox else {
        return;
    };
    if let Err(error) = outbox.record_status(delivery_id, status).await {
        tracing::warn!(%delivery_id, %error, "outbox could not record the delivery outcome");
    }
}

/// Mirror what the recipient now reports into the durable outbox, so recovery
/// after a restart never resurrects a message that already settled.
async fn record_drained_statuses(
    app: &AppState,
    source_root: Option<std::path::PathBuf>,
    statuses: Vec<(String, DeliveryStatus)>,
) {
    if statuses.is_empty() {
        return;
    }
    let project = outbox::project_key_for_root(app, source_root).await;
    let Some(outbox) = outbox::outbox_for(app, project).await else {
        return;
    };
    for (delivery_id, status) in statuses {
        record_outbox_status(Some(&outbox), &delivery_id, status).await;
    }
}

/// Hands a chat back from a runner that let it go. What was queued in the chat
/// while the runner owned it goes where it would have gone had nobody owned the
/// chat: into the agent's durable queue when the chat is a background agent's
/// (as follow-up input for its next run once its delivery turn is sealed or it
/// finished), and otherwise into the chat itself, landing and waking its turn as
/// an idle chat does. Deferred tool-job results get a destination wake, so the
/// completion bridge lands them in the free chat.
///
/// Only the chat the runner of claim `epoch` let go of is handed back, and only
/// until it is claimed again: a later owner keeps its queue. An agent's queue
/// takes a delivery only while its run is still `generation` (a CAS inside the
/// registry's transaction), so a later run of the agent is never handed one.
pub async fn hand_off_released_runner_chat(
    app: &AppState,
    chat_id: &str,
    agent: Option<(&str, u64)>,
    epoch: u64,
) {
    hand_back_chat(app, chat_id, agent, epoch).await;
    #[cfg(any(test, feature = "test-support"))]
    crate::chat::test_gates::signal("hand_back_done", chat_id);
}

async fn hand_back_chat(app: &AppState, chat_id: &str, agent: Option<(&str, u64)>, epoch: u64) {
    #[cfg(any(test, feature = "test-support"))]
    crate::chat::test_gates::pass("hand_back_start", chat_id).await;
    let Some(session_arc) = app.chat.sessions.committed_session(chat_id) else {
        return;
    };
    let free = |session: &ChatSession| {
        !session.closed && !session.has_runner_lease() && session.runner_epoch() == epoch
    };
    let Some((agent_id, generation)) = agent else {
        // Checked and drained under one lock, so a new owner's queue is never landed.
        let batch = {
            let mut session = session_arc.lock().await;
            if !free(&*session) {
                return;
            }
            crate::feeds::delivery::withdraw_stale_wakes(app, &mut session);
            collect_boundary_deliveries(&mut session)
        };
        finalize_boundary_deliveries(app.clone(), session_arc, batch).await;
        return;
    };
    {
        // The chat's lock is held across each move (the agent's durable enqueue
        // and the removal of the chat's copy), so no cancellation, native landing
        // or claim of the chat comes between the two.
        let mut session = session_arc.lock().await;
        if !free(&*session) {
            return;
        }
        let queued = session
            .pending_deliveries
            .iter()
            .filter(|pending| pending.deferred_job.is_none())
            .cloned()
            .collect::<Vec<_>>();
        for mut delivery in queued {
            let id = delivery.id.clone();
            delivery.after_tool_call_id = None;
            match app
                .agents
                .enqueue_handed_back(agent_id, delivery, generation)
                .await
            {
                Ok(receipt) => {
                    #[cfg(any(test, feature = "test-support"))]
                    crate::chat::test_gates::pass("hand_back", chat_id).await;
                    // Queued, or known to the agent's queue already (moved before,
                    // cancelled, delivered): the chat's copy is never input again.
                    session.take_transferred_delivery(&id);
                    if !receipt.dropped_followups.is_empty() {
                        tracing::warn!(
                            %agent_id,
                            dropped = ?receipt.dropped_followups,
                            "Older follow-up input dropped over the follow-up limit"
                        );
                    }
                }
                // A later run owns the agent: its import takes the chat's queue.
                Err(error) if error == refact_agents_core::registry::OWNER_MOVED => break,
                Err(error) => {
                    tracing::warn!(%agent_id, %id, %error, "Released chat's delivery stays in its queue")
                }
            }
        }
    }
    crate::agents::delivery::publish_runner_queue(app, agent_id).await;
    let _ = app
        .runtime
        .tool_jobs
        .delivery_destinations
        .send(chat_id.to_owned());
}

/// Reports, as an open of the chat would, background jobs whose receipts the
/// chat holds but that this engine does not know (a restart orphaned them), for
/// a chat opened other than by its open path.
pub async fn report_orphaned_jobs(app: &AppState, session_arc: &Arc<AMutex<ChatSession>>) -> bool {
    super::tool_job_delivery::report_orphan_receipts(app, session_arc).await
}

/// Land ordinary deliveries at the boundary and signal the background tool-result bridge.
pub async fn drain_deliveries_at_boundary(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> bool {
    let batch = {
        let mut session = session_arc.lock().await;
        // Under the lock that lands them: a feed wake made stale after it was queued (its feed
        // stopped, replaced or switched away from model="wake", or a restart) never lands.
        crate::feeds::delivery::withdraw_stale_wakes(&app, &mut session);
        collect_boundary_deliveries(&mut session)
    };
    finalize_boundary_deliveries(app, session_arc, batch).await
}

pub(crate) struct DeliveryDrainBatch {
    delivered: bool,
    wake: bool,
    processor_running: Arc<std::sync::atomic::AtomicBool>,
    queue_notify: Arc<tokio::sync::Notify>,
    source_root: Option<std::path::PathBuf>,
    statuses: Vec<(String, DeliveryStatus)>,
}

pub(crate) fn collect_boundary_deliveries(session: &mut ChatSession) -> DeliveryDrainBatch {
    session.drain_post_tool_side_effects();
    let tracked: Vec<String> = session
        .pending_deliveries
        .iter()
        .map(|pending| pending.id.clone())
        .collect();
    let (delivered_ids, wake) = session.drain_pending_deliveries();
    let statuses = tracked
        .into_iter()
        .map(|id| {
            let status = session.delivery_status(&id);
            (id, status)
        })
        .collect();
    DeliveryDrainBatch {
        delivered: !delivered_ids.is_empty(),
        wake: wake
            && session.runtime.interruption.is_none()
            && session.runtime.state != SessionState::Interrupted,
        processor_running: session.queue_processor_running.clone(),
        queue_notify: session.queue_notify.clone(),
        source_root: crate::coordination::scope::session_source_root(session),
        statuses,
    }
}

pub(crate) async fn finalize_boundary_deliveries(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    batch: DeliveryDrainBatch,
) -> bool {
    let DeliveryDrainBatch {
        delivered,
        wake,
        processor_running,
        queue_notify,
        source_root,
        statuses,
    } = batch;
    let chat_id = session_arc.lock().await.chat_id.clone();
    let _ = app.runtime.tool_jobs.delivery_destinations.send(chat_id);
    if !delivered {
        return false;
    }

    persist_delivery_observation(
        app.clone(),
        session_arc.clone(),
        source_root,
        statuses,
        vec![],
    );
    if wake {
        let start = matches!(
            session_arc.lock().await.runtime.state,
            SessionState::Idle | SessionState::Completed | SessionState::WaitingUserInput
        );
        DeliveryWake {
            app,
            session_arc,
            processor_running,
            queue_notify,
        }
        .release(start);
    }

    true
}

struct DeliveryWake {
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    processor_running: Arc<std::sync::atomic::AtomicBool>,
    queue_notify: Arc<tokio::sync::Notify>,
}

impl DeliveryWake {
    fn release(self, start_processor: bool) {
        // Coalesce wakes: at most one non-interrupting processor restart.
        if start_processor && !self.processor_running.swap(true, Ordering::SeqCst) {
            tokio::spawn(process_command_queue(
                self.app,
                self.session_arc,
                self.processor_running,
            ));
        } else {
            self.queue_notify.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_runtime_api::ChatSessionFacade;
    use crate::call_validation::ChatMessage;

    struct LegacyFacade(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl ChatSessionFacade for LegacyFacade {
        async fn session_snapshot(
            &self,
            _: &str,
        ) -> Result<refact_runtime_api::ChatSessionSnapshot, String> {
            unimplemented!()
        }
        async fn update_session(
            &self,
            _: &str,
            _: refact_runtime_api::ChatSessionUpdate,
        ) -> Result<(), String> {
            unimplemented!()
        }
        async fn create_session(
            &self,
            _: refact_runtime_api::CreateSessionRequest,
        ) -> Result<(), String> {
            unimplemented!()
        }
        async fn push_command(
            &self,
            _: &str,
            _: crate::chat::types::ChatCommand,
        ) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn session_state(&self, _: &str) -> Result<Option<SessionState>, String> {
            Ok(None)
        }
        async fn maybe_save_session(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        async fn save_trajectory_snapshot(
            &self,
            _: refact_chat_history::trajectory_snapshot::TrajectorySnapshot,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn legacy_runtime_refuses_receipt_without_delivering_then_allows_explicit_fallback() {
        let facade = LegacyFacade(Default::default());
        let delivery = PendingDelivery::with_id(
            "legacy",
            vec![ChatMessage::new("user".into(), "message".into())],
            PushMode::Append,
            "test",
            false,
        );
        let error = facade
            .deliver_messages_with_receipt("legacy", delivery.clone())
            .await
            .unwrap_err();
        assert_eq!(error, "deliver_messages_with_receipt is unsupported by this runtime; use deliver_messages without receipt guarantees");
        assert_eq!(facade.0.load(Ordering::SeqCst), 0);
        assert_eq!(
            facade.deliver_messages("legacy", delivery).await.unwrap(),
            DeliveryOutcome::Queued
        );
        assert_eq!(facade.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn voice_may_only_ask_the_one_question_a_chat_waits_on_without_other_decisions() {
        fn waiting(sets: &[&str]) -> ChatSession {
            let mut chat = ChatSession::new("voice-question".into());
            chat.pending_questions = sets
                .iter()
                .map(|id| {
                    serde_json::from_value(serde_json::json!({
                        "tool_call_id": id, "asked_at_ms": 5, "status": "pending",
                        "questions": [{"id": "q", "type": "free_text", "text": "Which part?"}]
                    }))
                    .unwrap()
                })
                .collect();
            chat.runtime.state = SessionState::WaitingUserInput;
            chat
        }
        assert_eq!(
            voice_question(&waiting(&["ask"])).unwrap().tool_call_id,
            "ask"
        );
        let mut answered = waiting(&["old", "ask"]);
        answered.pending_questions[0].status = PendingQuestionStatus::Answered;
        assert_eq!(voice_question(&answered).unwrap().tool_call_id, "ask");

        let mut paused = waiting(&["ask"]);
        paused.runtime.state = SessionState::Paused;
        let mut confirming = waiting(&["ask"]);
        confirming.runtime.pause_reasons.push(
            serde_json::from_value(serde_json::json!({
                "type": "confirmation", "tool_name": "shell", "command": "shell", "rule": "ask",
                "tool_call_id": "run", "integr_config_path": null
            }))
            .unwrap(),
        );
        let mut browsing = waiting(&["ask"]);
        browsing.pending_browser_message = Some(crate::chat::types::PendingBrowserMessage {
            pending_message_id: "browser".into(),
            content: serde_json::json!("send"),
            attachments: vec![],
            client_message_id: None,
            context_files: vec![],
            suppress_auto_enrichment: false,
            skill_activation: None,
        });
        let mut interrupted = waiting(&["ask"]);
        interrupted.runtime.interruption = Some(refact_chat_api::BoardInterruption {
            condition: "lost".into(),
            expected: None,
            actual: None,
            owner_chat_id: None,
            at: "now".into(),
        });
        for (case, chat) in [
            ("none", waiting(&[])),
            ("two", waiting(&["ask", "other"])),
            ("approval", waiting(&["agent-approval:run"])),
            (
                "approval and question",
                waiting(&["agent-approval:run", "ask"]),
            ),
            ("paused", paused),
            ("confirmation", confirming),
            ("browser", browsing),
            ("interrupted", interrupted),
        ] {
            assert!(voice_question(&chat).is_none(), "{case}");
        }
    }

    #[tokio::test]
    async fn voice_transcript_respects_tool_boundary_without_interrupting_or_generating() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let id = uuid::Uuid::new_v4().to_string();
        let session = Arc::new(AMutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        let revision = session.lock().await.settings_revision();
        let send = |speaker: &'static str| {
            deliver_voice_transcript(
                app.clone(),
                session.clone(),
                &id,
                revision,
                None,
                speaker,
                "check this".to_owned(),
            )
        };
        assert!(send("system").await.is_err());
        assert_eq!(send("user").await.unwrap(), DeliveryOutcome::Delivered);
        {
            let mut chat = session.lock().await;
            assert_eq!(chat.messages.len(), 1);
            let message = &chat.messages[0];
            assert_eq!(message.role, "plain_text");
            assert_eq!(message.extra["voice_speaker"], "user");
            let wire = serde_json::to_value(message).unwrap();
            assert_eq!(wire["voice_speaker"], "user");
            assert_eq!(wire["content"], "");
            assert_eq!(wire["voice_transcript"], "check this");
            let saved: ChatMessage = serde_json::from_value(wire).unwrap();
            assert!(refact_core::chat_types::is_never_model_visible(&saved));
            let mut waiting = ChatMessage::new("assistant".into(), String::new());
            waiting.tool_calls = Some(
                serde_json::from_value(serde_json::json!([{
                    "id":"call", "type":"function", "function":{"name":"wait", "arguments":"{}"}
                }]))
                .unwrap(),
            );
            chat.add_message(waiting);
            chat.begin_interruptible_wait();
            assert!(chat.has_pending_tool_result_window());
        }
        assert_eq!(send("assistant").await.unwrap(), DeliveryOutcome::Queued);
        {
            let mut chat = session.lock().await;
            assert!(!chat.wait_interrupt_token.is_cancelled());
            assert!(chat.pending_deliveries[0].preview_text().is_empty());
            assert!(!serde_json::to_string(&chat.build_queued_items())
                .unwrap()
                .contains("check this"));
            assert_eq!(chat.messages.len(), 2);
            chat.end_interruptible_wait();
            let mut tool = ChatMessage::new("tool".into(), "done".into());
            tool.tool_call_id = "call".into();
            chat.add_message(tool);
            let (landed, wake) = chat.drain_pending_deliveries();
            assert_eq!(landed.len(), 1);
            assert!(!wake);
            assert!(chat.delivery_wake_sources.is_empty());
            assert!(!chat.queue_processor_running.load(Ordering::SeqCst));
            assert_eq!(chat.messages[3].extra["voice_speaker"], "assistant");
            chat.reset_settings_incarnation();
        }
        assert!(send("user").await.is_err());
        assert_eq!(session.lock().await.messages.len(), 4);
    }

    #[tokio::test]
    async fn open_chat_delivery_ignores_unrelated_writer_but_refuses_replacement() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let id = uuid::Uuid::new_v4().to_string();
        let original = Arc::new(AMutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), original.clone());
        let delivery = |text: &str| {
            PendingDelivery::new(
                vec![ChatMessage::new("user".into(), text.into())],
                PushMode::Append,
                "test.open_delivery",
                false,
            )
        };
        {
            let mut writer = app.chat.sessions.write().await;
            writer.insert(
                "unrelated".into(),
                Arc::new(AMutex::new(ChatSession::new("unrelated".into()))),
            );
            let receipt = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                deliver_to_open_chat_with_receipt(app.clone(), &id, delivery("accepted")),
            )
            .await
            .expect("delivery must finish before the unrelated writer is released")
            .unwrap();
            assert_eq!(receipt.outcome, DeliveryOutcome::Delivered);
            assert_eq!(
                original.lock().await.messages[0]
                    .content
                    .content_text_only(),
                "accepted"
            );
        }

        let (entered, release) = arm_accept_gate(&id);
        let mut send = std::pin::pin!(deliver_to_open_chat_with_receipt(
            app.clone(),
            &id,
            delivery("stale"),
        ));
        assert!(futures::poll!(&mut send).is_pending());
        assert!(futures::poll!(std::pin::pin!(entered.notified())).is_ready());
        let replacement = Arc::new(AMutex::new(ChatSession::new(id.clone())));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.clone(), replacement.clone());
        release.notify_one();
        assert_eq!(send.await.unwrap_err(), "chat lifecycle changed");
        assert_eq!(original.lock().await.messages.len(), 1);
        assert!(replacement.lock().await.messages.is_empty());
    }

    #[tokio::test]
    async fn delivery_admission_and_dedupe_do_not_depend_on_storage() {
        for queued in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let config = tempfile::tempdir().unwrap();
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                workspace.path().join("cache"),
                config.path().to_path_buf(),
            )
            .await;
            *gcx.documents_state.workspace_folders.lock().unwrap() =
                vec![workspace.path().to_path_buf()];
            let app = AppState::from_gcx(gcx).await;
            let id = "durable-delivery";
            let session = Arc::new(AMutex::new(ChatSession::new(id.into())));
            session.lock().await.thread.title = "Delivery acceptance".into();
            if queued {
                session.lock().await.start_stream().unwrap();
            }
            app.chat
                .sessions
                .write()
                .await
                .insert(id.into(), session.clone());
            let directory = workspace
                .path()
                .join(".refact")
                .join("trajectories")
                .join(id);
            tokio::fs::create_dir_all(directory.parent().unwrap())
                .await
                .unwrap();
            tokio::fs::write(&directory, "block directory creation")
                .await
                .unwrap();
            let delivery = PendingDelivery::with_id(
                "retry",
                vec![ChatMessage::new("user".into(), "keep".into())],
                PushMode::Append,
                "test",
                false,
            );
            let accepted = deliver_to_chat_with_receipt(app.clone(), id, delivery.clone())
                .await
                .unwrap();
            assert_eq!(
                accepted.outcome,
                if queued {
                    DeliveryOutcome::Queued
                } else {
                    DeliveryOutcome::Delivered
                }
            );
            assert_eq!(
                accepted.trajectory_persistence,
                TrajectoryPersistence::Pending
            );
            assert_eq!(
                accepted.note.as_deref(),
                Some("Accepted in memory; do not resend")
            );
            let duplicate = deliver_to_chat_with_receipt(app.clone(), id, delivery.clone())
                .await
                .unwrap();
            assert_eq!(duplicate.outcome, DeliveryOutcome::Duplicate);
            assert_eq!(
                duplicate.trajectory_persistence,
                TrajectoryPersistence::Pending
            );
            {
                let session = session.lock().await;
                assert_eq!(session.pending_deliveries.len(), usize::from(queued));
                assert_eq!(session.messages.len(), usize::from(!queued));
                assert!(session.trajectory_dirty);
            }
            tokio::fs::remove_file(directory).await.unwrap();
            assert_eq!(
                deliver_to_chat(app.clone(), id, delivery).await.unwrap(),
                DeliveryOutcome::Duplicate
            );
            super::super::trajectories::wait_live_writer_for_test(&app, &session).await;
            let saved = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), id)
                .await
                .unwrap();
            assert_eq!(saved.pending_deliveries.len(), usize::from(queued));
            assert_eq!(saved.messages.len(), usize::from(!queued));
            assert!(!session.lock().await.trajectory_dirty);
        }
    }

    #[tokio::test]
    async fn landed_input_wakes_a_turn_while_the_trajectory_is_unwritten() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let session = ChatSession::new("live-wake".into());
        let processor_running = session.queue_processor_running.clone();
        processor_running.store(true, Ordering::SeqCst);
        let queue_notify = session.queue_notify.clone();
        let source = Arc::new(AMutex::new(session));
        DeliveryWake {
            app,
            session_arc: source,
            processor_running,
            queue_notify: queue_notify.clone(),
        }
        .release(true);
        tokio::time::timeout(std::time::Duration::from_secs(5), queue_notify.notified())
            .await
            .unwrap();
    }
}
