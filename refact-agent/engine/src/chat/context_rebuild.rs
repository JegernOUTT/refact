//! One owner for model-based context reconstruction. Raw history is append-only.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use serde::Serialize;
use tokio::sync::Mutex;
use crate::agentic::mode_transition::ReconstructionFailure;
use crate::call_validation::ChatMessage;
use crate::global_context::GlobalContext;
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{ControlVerdict, HookPayload, get_project_dir_string};
use crate::chat::types::{ChatSession, ThreadParams, SessionState, CompressionPhase, CompressionReason};
use refact_core::active_context::{
    active_context, make_reconstruction_report, rebuild_context, requires_explicit_rebuild,
    ActiveContext, MessageOrigin, ReconstructionMetadata,
};
use refact_core::chat_types::REBUILT_SUMMARY_EXTRA_KEY;
use refact_chat_api::role_projection::{fold_role_messages, ProjectedRole, ProjectionLimits};

#[derive(Clone, Debug)]
pub struct PendingContextRebuild {
    pub model: Option<String>,
    pub trigger: String,
}

const MODEL_CONTRACT_MIGRATION: &str = "model_contract_migration";

pub(crate) fn migrate_model_contract_if_needed(
    gcx: Arc<GlobalContext>,
    session: &Arc<Mutex<ChatSession>>,
) -> futures::future::BoxFuture<'_, Result<(), String>> {
    migrate_model_contract(gcx, session, None)
}

pub(crate) fn migrate_runner_model_contract_if_needed<'a>(
    gcx: Arc<GlobalContext>,
    session: &'a Arc<Mutex<ChatSession>>,
    runner_lease: &'a str,
) -> futures::future::BoxFuture<'a, Result<(), String>> {
    migrate_model_contract(gcx, session, Some(runner_lease))
}

fn migrate_model_contract<'a>(
    gcx: Arc<GlobalContext>,
    session: &'a Arc<Mutex<ChatSession>>,
    runner_lease: Option<&'a str>,
) -> futures::future::BoxFuture<'a, Result<(), String>> {
    // Reconstruction runs a fresh analyzer subchat, not an attached resume.
    // Attached subchats also use this boundary, so erase its future type here.
    Box::pin(async move {
        let version = {
            let session = session.lock().await;
            if session.thread.model_contract_version
                >= refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION
            {
                return Ok(());
            }
            session.trajectory_version
        };
        rebuild_session_checked(
            gcx,
            session,
            PendingContextRebuild {
                model: None,
                trigger: MODEL_CONTRACT_MIGRATION.into(),
            },
            Some(version),
            true,
            None,
            Some(ContractMigration {
                runner_lease,
            }),
        )
        .await
        .map(|_| ())
    })
}

#[derive(Clone, Copy, Debug)]
struct ContractMigration<'a> {
    runner_lease: Option<&'a str>,
}

pub fn request_rebuild(
    session: &mut ChatSession,
    request: PendingContextRebuild,
) -> Result<(), String> {
    if session.closed
        || compression_attempt_active(session)
        || session.pending_context_rebuild.is_some()
        || session.pending_mode_handoff.is_some()
    {
        return Err("A context operation is already pending or the session is closed".into());
    }
    session.pending_context_rebuild = Some(request);
    Ok(())
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ManualCompressionPreview {
    pub eligible: bool,
    pub trajectory_version: Option<u64>,
    pub resolved_model: Option<String>,
    pub context_window: Option<usize>,
    pub source_messages: usize,
    pub approximate_source_tokens: usize,
    pub reason: Option<String>,
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ManualCompressionApplyResult {
    pub applied: bool,
    pub resolved_model: Option<String>,
    pub context_window: Option<usize>,
    pub source_messages: usize,
    pub approximate_source_tokens: usize,
    pub before_message_count: usize,
    pub after_message_count: usize,
    pub before_approx_tokens: usize,
    pub after_approx_tokens: usize,
    pub reason: Option<String>,
}

pub fn compression_attempt_active(session: &ChatSession) -> bool {
    session.active_compression_attempt.is_some()
        || session.is_compressing
        || session.runtime.is_compressing
        || matches!(
            session.compression_phase,
            Some(CompressionPhase::Checking | CompressionPhase::Running)
        )
        || matches!(
            session.runtime.compression_phase,
            Some(CompressionPhase::Checking | CompressionPhase::Running)
        )
}

fn pending_tools(messages: &[ChatMessage]) -> bool {
    let mut pending = std::collections::HashSet::new();
    for message in messages {
        for call in message.tool_calls.iter().flatten() {
            pending.insert(call.id.clone());
        }
        if matches!(message.role.as_str(), "tool" | "diff" | "context_file") {
            pending.remove(&message.tool_call_id);
        }
    }
    !pending.is_empty()
}

pub(crate) const SKIP_SESSION_CHANGED: &str = "Context rebuild canceled: session changed";
pub(crate) const SKIP_CHANGED_DURING_HOOK: &str = "Chat changed while PreCompact hook was running";
pub(crate) const SKIP_NOT_IDLE: &str = "Rebuild requires an idle session with no active stream";
pub(crate) const SKIP_OTHER_PENDING: &str = "Another context operation is pending";
pub(crate) const SKIP_ALREADY_ATTEMPTED: &str = "Rebuild was already attempted for this context";
pub(crate) const SKIP_PENDING_TOOLS: &str =
    "Rebuild requires nonempty context and completed tool results";
const SKIP_CANCELLED: &str = "Context reconstruction cancelled";
const SKIP_LIVE_CONTROL_BASE: &str =
    "Rebuild must wait for the pending turn that contains an accepted goal or plan";

pub(crate) fn is_routine_rebuild_skip(error: &str) -> bool {
    [
        SKIP_SESSION_CHANGED,
        SKIP_CHANGED_DURING_HOOK,
        SKIP_NOT_IDLE,
        SKIP_OTHER_PENDING,
        SKIP_ALREADY_ATTEMPTED,
        SKIP_PENDING_TOOLS,
        SKIP_LIVE_CONTROL_BASE,
        SKIP_CANCELLED,
    ]
    .contains(&error)
}

pub(crate) const ABANDONED_NOTE_SOURCE: &str = "chat.context_rebuild";
pub(crate) const ABANDONED_RESULT_EXTRA: &str = "abandoned_tool_call";
pub(crate) const NORMALIZATION_REPORT_EXTRA: &str = "reconstruction_input_normalization";
const MAX_LISTED_ABANDONED_CALLS: usize = 32;
pub(crate) const ABANDONED_OUTCOME_TEXT: &str = "Outcome unknown: this historical tool call has no recorded result and was superseded by a later turn. Its side effects were neither confirmed nor ruled out; do not assume it succeeded or that it never ran.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AbandonedCall {
    pub tool_call_id: String,
    pub name: String,
    pub assistant_message_id: String,
}

pub fn live_tool_call_ids(session: &ChatSession) -> std::collections::HashSet<String> {
    protected_call_ids(session, false)
}

pub fn rebuild_live_tool_call_ids(session: &ChatSession) -> std::collections::HashSet<String> {
    protected_call_ids(session, true)
}

fn protected_call_ids(
    session: &ChatSession,
    rebuilding: bool,
) -> std::collections::HashSet<String> {
    let mut ids: std::collections::HashSet<String> = session
        .runtime
        .pause_reasons
        .iter()
        .map(|reason| reason.tool_call_id.clone())
        .collect();
    if let Some((_, paused)) = &session.confirmation_paused_at {
        ids.extend(paused.iter().cloned());
    }
    for set in &session.pending_questions {
        if set.status != refact_chat_api::PendingQuestionStatus::Pending {
            continue;
        }
        // The form lives in pending_questions. Only an unfinished tool batch needs a live suffix.
        if rebuilding && question_batch_completed(&session.messages, &set.tool_call_id) {
            continue;
        }
        ids.insert(set.tool_call_id.clone());
    }
    if matches!(
        session.runtime.state,
        SessionState::ExecutingTools
            | SessionState::Paused
            | SessionState::WaitingUserInput
            | SessionState::WaitingIde
    ) {
        let messages = active_context(&session.messages)
            .map(|v| v.messages)
            .unwrap_or_else(|_| session.messages.clone());
        if let Some(at) = messages
            .iter()
            .rposition(|m| m.role == "assistant" && m.tool_calls.is_some())
        {
            let answered: std::collections::HashSet<_> = messages[at + 1..]
                .iter()
                .filter(|m| matches!(m.role.as_str(), "tool" | "diff" | "context_file"))
                .map(|m| m.tool_call_id.as_str())
                .collect();
            ids.extend(
                messages[at]
                    .tool_calls
                    .iter()
                    .flatten()
                    .filter(|c| !answered.contains(c.id.as_str()))
                    .map(|c| c.id.clone()),
            );
        }
    }
    ids
}

fn question_batch_completed(messages: &[ChatMessage], id: &str) -> bool {
    let start = messages
        .iter()
        .rposition(refact_core::active_context::is_boundary_candidate)
        .map_or(0, |index| index + 1);
    refact_chat_history::history_patch::latest_tool_call_window(messages, start, Some(id))
        .is_some_and(|(index, ids)| {
            let (answered, _) = super::delivery::tool_window_tail(messages, index);
            ids.iter().all(|id| answered.contains(id.as_str()))
        })
}

pub fn explicit_context_ready(session: &ChatSession) -> bool {
    session.runtime.state != SessionState::Generating && context_stream_idle(session)
}

fn context_stream_idle(session: &ChatSession) -> bool {
    session.draft_message.is_none()
        && session.draft_usage.is_none()
        && session.stream_started_at.is_none()
        && !session.closed
}

fn rebuild_context_ready(
    session: &ChatSession,
    explicit: bool,
    runner_lease: Option<&str>,
) -> bool {
    if let Some(token) = runner_lease {
        session
            .runner_lease
            .as_ref()
            .is_some_and(|(owner, abort)| owner == token && !abort.load(Ordering::Acquire))
            && context_stream_idle(session)
            && !session.abort_flag.load(Ordering::Acquire)
    } else if explicit {
        explicit_context_ready(session)
    } else {
        idle(session)
    }
}

fn live_suffix_start(
    messages: &[ChatMessage],
    live_ids: &std::collections::HashSet<String>,
) -> usize {
    messages
        .iter()
        .position(|m| {
            m.tool_calls
                .iter()
                .flatten()
                .any(|c| live_ids.contains(&c.id))
        })
        .unwrap_or(messages.len())
}

pub fn split_live_suffix(
    messages: &[ChatMessage],
    live_ids: &std::collections::HashSet<String>,
) -> (Vec<ChatMessage>, Vec<ChatMessage>) {
    let at = live_suffix_start(messages, live_ids);
    (messages[..at].to_vec(), messages[at..].to_vec())
}

fn report_boundary(
    active: &ActiveContext,
    live_ids: &std::collections::HashSet<String>,
    stored_len: usize,
) -> Result<(usize, usize), String> {
    let start = live_suffix_start(&active.messages, live_ids);
    let at = active.positions[start..]
        .iter()
        .find_map(|origin| match origin {
            MessageOrigin::Stored {
                message_index,
            } => Some(*message_index),
            MessageOrigin::ReportPayload {
                ..
            } => None,
        })
        .unwrap_or(stored_len);
    // A late prefix snapshot would become a new turn after the report.
    if active.origins[..start].iter().any(
        |origin| matches!(origin, MessageOrigin::Stored { message_index } if *message_index >= at),
    ) {
        return Err(SKIP_PENDING_TOOLS.into());
    }
    Ok((start, at))
}

pub fn place_report_before_live_suffix(
    messages: &[ChatMessage],
    live_ids: &std::collections::HashSet<String>,
    report: &mut ChatMessage,
) -> Result<usize, String> {
    if live_ids.is_empty() {
        return Ok(messages.len());
    }
    let active = rebuild_context(messages).map_err(|e| e.to_string())?;
    let (start, at) = report_boundary(&active, live_ids, messages.len())?;
    let mut embedded: Vec<_> = active.messages[start..]
        .iter()
        .zip(&active.positions[start..])
        .take_while(|(_, origin)| matches!(origin, MessageOrigin::ReportPayload { .. }))
        .map(|(message, _)| message.clone())
        .collect();
    if !embedded.is_empty() {
        let payload = report
            .extra
            .get_mut("compression_report")
            .and_then(|r| r.pointer_mut("/payload/messages"))
            .and_then(serde_json::Value::as_array_mut)
            .ok_or("Missing reconstruction payload")?;
        let existing: std::collections::HashSet<String> = payload
            .iter()
            .filter_map(|m| {
                m.get("message_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        embedded.retain(|message| !existing.contains(&message.message_id));
        payload.extend(
            embedded
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?,
        );
    }
    Ok(at)
}

pub(crate) fn live_state_fingerprint(session: &ChatSession) -> serde_json::Value {
    serde_json::json!({"state": session.runtime.state, "pause_reasons": session.runtime.pause_reasons,
        "paused_message_index": session.runtime.paused_message_index,
        "questions": session.pending_questions, "approvals": session.approval_wrapper_calls,
        "confirmation": session.confirmation_paused_at.as_ref().map(|(_, ids)| { let mut ids: Vec<_> = ids.iter().collect(); ids.sort(); ids }),
        "abort": session.abort_flag.load(Ordering::SeqCst), "interrupt": session.user_interrupt_flag.load(Ordering::SeqCst)})
}

fn unique_message_id(base: String, used: &mut std::collections::HashSet<String>) -> String {
    let mut candidate = base.clone();
    let mut n = 1usize;
    while used.contains(&candidate) {
        candidate = format!("{base}-{n}");
        n += 1;
    }
    used.insert(candidate.clone());
    candidate
}

pub(crate) fn normalize_rebuild_input(
    messages: &[ChatMessage],
    live_ids: &std::collections::HashSet<String>,
) -> (Vec<ChatMessage>, Vec<AbandonedCall>) {
    let answered: std::collections::HashSet<&str> = messages
        .iter()
        .filter(|m| matches!(m.role.as_str(), "tool" | "diff" | "context_file"))
        .map(|m| m.tool_call_id.as_str())
        .collect();
    let Some(last_assistant) = messages.iter().rposition(|m| m.role == "assistant") else {
        return (messages.to_vec(), Vec::new());
    };
    let mut used_ids: std::collections::HashSet<String> =
        messages.iter().map(|m| m.message_id.clone()).collect();
    let mut abandoned = Vec::new();
    let mut output = Vec::with_capacity(messages.len());
    let mut pending: Vec<ChatMessage> = Vec::new();
    let mut window: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        let in_window = matches!(message.role.as_str(), "tool" | "diff" | "context_file")
            && window.contains(message.tool_call_id.as_str());
        if !in_window {
            output.append(&mut pending);
            window.clear();
        }
        output.push(message.clone());
        if message.role != "assistant" || index >= last_assistant {
            continue;
        }
        let calls = message.tool_calls.iter().flatten();
        let orphans: Vec<_> = calls
            .filter(|c| !answered.contains(c.id.as_str()) && !live_ids.contains(&c.id))
            .collect();
        if orphans.is_empty() {
            continue;
        }
        window = message
            .tool_calls
            .iter()
            .flatten()
            .map(|c| c.id.as_str())
            .collect();
        for call in orphans {
            let id = unique_message_id(format!("abandoned-result-{}", call.id), &mut used_ids);
            let mut result = ChatMessage::new("tool".into(), ABANDONED_OUTCOME_TEXT.into());
            result.message_id = id;
            result.tool_call_id = call.id.clone();
            result.tool_failed = Some(true);
            result.extra.insert(
                ABANDONED_RESULT_EXTRA.into(),
                serde_json::json!({"outcome": "unknown", "source": ABANDONED_NOTE_SOURCE}),
            );
            pending.push(result);
            abandoned.push(AbandonedCall {
                tool_call_id: call.id.clone(),
                name: call.function.name.clone(),
                assistant_message_id: message.message_id.clone(),
            });
        }
    }
    output.append(&mut pending);
    (output, abandoned)
}

fn abandoned_summary(abandoned: &[AbandonedCall]) -> serde_json::Value {
    serde_json::json!({
        "reason": "abandoned_tool_call",
        "outcome": "unknown",
        "count": abandoned.len(),
        "tool_calls": abandoned.iter().take(MAX_LISTED_ABANDONED_CALLS).collect::<Vec<_>>(),
        "truncated": abandoned.len() > MAX_LISTED_ABANDONED_CALLS,
    })
}

pub(crate) fn abandoned_calls_note(abandoned: &[AbandonedCall]) -> Option<ChatMessage> {
    if abandoned.is_empty() {
        return None;
    }
    let mut names: Vec<String> = abandoned
        .iter()
        .take(MAX_LISTED_ABANDONED_CALLS)
        .map(|c| format!("{} ({})", c.name, c.tool_call_id))
        .collect();
    if abandoned.len() > MAX_LISTED_ABANDONED_CALLS {
        names.push(format!(
            "and {} more",
            abandoned.len() - MAX_LISTED_ABANDONED_CALLS
        ));
    }
    Some(crate::chat::internal_roles::event(
        crate::chat::internal_roles::EventSubkind::CancellationNote,
        ABANDONED_NOTE_SOURCE,
        abandoned_summary(abandoned),
        format!(
            "Historical tool call(s) abandoned without a recorded result: {}. Outcome unknown — side effects were neither confirmed nor ruled out; verify before relying on them.",
            names.join(", ")
        ),
    ))
}

pub(crate) fn is_abandoned_note(message: &ChatMessage) -> bool {
    message.role == "event"
        && message.extra.get("event").is_some_and(|e| {
            e.get("subkind").and_then(serde_json::Value::as_str) == Some("cancellation_note")
                && e.get("source").and_then(serde_json::Value::as_str)
                    == Some(ABANDONED_NOTE_SOURCE)
        })
}

fn noted_call_ids(note: &ChatMessage) -> impl Iterator<Item = &str> {
    note.extra
        .get("event")
        .and_then(|e| e.pointer("/payload/tool_calls"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("tool_call_id").and_then(serde_json::Value::as_str))
}

pub(crate) fn rebuild_notes(
    source: &[ChatMessage],
    abandoned: &[AbandonedCall],
) -> Vec<ChatMessage> {
    let mut seen = std::collections::HashSet::new();
    let mut notes: Vec<ChatMessage> = source
        .iter()
        .filter(|m| is_abandoned_note(m) && seen.insert(m.message_id.clone()))
        .cloned()
        .collect();
    let noted: std::collections::HashSet<String> = notes
        .iter()
        .flat_map(|n| noted_call_ids(n).map(str::to_owned).collect::<Vec<_>>())
        .collect();
    let fresh: Vec<AbandonedCall> = abandoned
        .iter()
        .filter(|c| !noted.contains(&c.tool_call_id))
        .cloned()
        .collect();
    notes.extend(abandoned_calls_note(&fresh));
    notes
}

fn raw_rebuild_input(
    messages: &[ChatMessage],
    explicit: bool,
    live_ids: &std::collections::HashSet<String>,
) -> Result<Vec<ChatMessage>, String> {
    let active = if explicit {
        rebuild_context(messages)
    } else {
        active_context(messages)
    }
    .map_err(|e| e.to_string())?;
    if !live_ids.is_empty() {
        report_boundary(&active, live_ids, messages.len())?;
    }
    Ok(active.messages)
}

fn rebuild_prefix(session: &ChatSession, explicit: bool) -> Result<Vec<ChatMessage>, String> {
    let live_ids = rebuild_live_tool_call_ids(session);
    let messages = raw_rebuild_input(&session.messages, explicit, &live_ids)?;
    let (messages, abandoned) = normalize_rebuild_input(&messages, &live_ids);
    let (mut messages, live_tail) = split_live_suffix(&messages, &live_ids);
    messages.extend(abandoned_calls_note(&abandoned));
    if session.task_goal_messages.is_some() {
        messages.retain(|message| {
            !matches!(message.role.as_str(), "goal" | "plan")
                && !matches!(
                    message
                        .extra
                        .get("event")
                        .and_then(|event| event.get("subkind"))
                        .and_then(serde_json::Value::as_str),
                    Some("goal_delta" | "plan_delta" | "goal_pursuit")
                )
        });
        let tail_by_id: std::collections::HashMap<_, _> = live_tail
            .iter()
            .filter(|message| !message.message_id.is_empty())
            .map(|message| (message.message_id.as_str(), message))
            .collect();
        for control in session.try_accepted_control_projection()?.messages {
            if let Some(stored) = tail_by_id.get(control.message_id.as_str()) {
                if stored.role == control.role && matches!(control.role.as_str(), "goal" | "plan") {
                    return Err(SKIP_LIVE_CONTROL_BASE.into());
                }
            } else {
                messages.push(control);
            }
        }
    }
    Ok(messages)
}

fn pending_user_messages(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let after_last_reply = messages
        .iter()
        .rposition(|message| message.role == "assistant")
        .map_or(0, |index| index + 1);
    messages[after_last_reply..]
        .iter()
        .filter(|message| {
            message.role == "user" && super::generation::is_prompt_turn_message(message)
        })
        .cloned()
        .collect()
}

fn migration_continuation(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let last_reply = messages
        .iter()
        .rposition(|message| message.role == "assistant");
    let assistant = last_reply.map(|index| &messages[index]);
    let tool_ids: std::collections::HashSet<_> = assistant
        .into_iter()
        .flat_map(|message| message.tool_calls.iter().flatten())
        .map(|call| call.id.as_str())
        .collect();
    let mut carries_results = false;
    let mut pending = Vec::new();
    for message in &messages[last_reply.map_or(0, |index| index + 1)..] {
        let tool_result = matches!(message.role.as_str(), "tool" | "diff" | "context_file")
            && tool_ids.contains(message.tool_call_id.as_str());
        let pending_turn = super::generation::is_prompt_turn_message(message)
            && !message.extra.contains_key("legacy_summary_context")
            && !message.extra.contains_key(REBUILT_SUMMARY_EXTRA_KEY);
        let attached_context = matches!(message.role.as_str(), "context_file" | "plain_text")
            && (message.tool_call_id.is_empty()
                || message.tool_call_id == "manual_memory_enrichment")
            && !refact_chat_api::diagnostics::is_ui_only_message(message);
        if tool_result || pending_turn || attached_context {
            carries_results |= tool_result;
            pending.push(message.clone());
        }
    }
    if let Some(assistant) = assistant.filter(|_| carries_results) {
        pending.insert(0, assistant.clone());
    }
    pending
}

pub(crate) fn with_abandoned_notes(
    mut output: Vec<ChatMessage>,
    notes: Vec<ChatMessage>,
) -> Vec<ChatMessage> {
    let ids: std::collections::HashSet<String> =
        notes.iter().map(|n| n.message_id.clone()).collect();
    output.retain(|m| !is_abandoned_note(m) && !ids.contains(&m.message_id));
    let at = output
        .iter()
        .rposition(|m| m.role == "user")
        .unwrap_or(output.len());
    output.splice(at..at, notes);
    output
}

pub(crate) fn fold_controls_for_rebuild(
    messages: Vec<ChatMessage>,
    limits: ProjectionLimits,
) -> Vec<ChatMessage> {
    let messages = fold_role_messages(ProjectedRole::Plan, &messages, limits);
    fold_role_messages(ProjectedRole::Goal, &messages, limits)
}

fn idle(session: &ChatSession) -> bool {
    session.runtime.state == SessionState::Idle
        && session.draft_message.is_none()
        && session.draft_usage.is_none()
        && session.stream_started_at.is_none()
        && !session.closed
        && !session.abort_flag.load(Ordering::SeqCst)
}

pub(super) fn status(
    session: &mut ChatSession,
    phase: CompressionPhase,
    reason: Option<CompressionReason>,
) {
    let running = matches!(
        phase,
        CompressionPhase::Checking | CompressionPhase::Running
    );
    session.is_compressing = running;
    session.runtime.is_compressing = running;
    session.compression_phase = Some(phase);
    session.runtime.compression_phase = Some(phase);
    session.compression_reason = reason;
    session.runtime.compression_reason = reason;
    if !running {
        session.active_compression_attempt = None;
        session.compression_attempt_started_at_ms = None;
        session.compression_abort_flag = None;
        session.compression_abort_token = None;
        session.queue_notify.notify_waiters();
    }
    session.refresh_goal_runtime_mirror();
    let event = session.runtime_update_event(
        session.runtime.state,
        session.runtime.error.clone(),
        running,
        Some(phase),
        reason,
    );
    session.emit(event);
}
struct AttemptGuard {
    session: Arc<Mutex<ChatSession>>,
    attempt: u64,
    abort: Arc<AtomicBool>,
    abort_token: tokio_util::sync::CancellationToken,
    gcx: Option<Arc<GlobalContext>>,
}
impl Drop for AttemptGuard {
    fn drop(&mut self) {
        self.abort.store(true, Ordering::SeqCst);
        self.abort_token.cancel();
        let session = self.session.clone();
        let attempt = self.attempt;
        let gcx = self.gcx.take();
        let feeds = gcx.as_ref().map(|gcx| gcx.feeds.clone());
        let release = move |s: &mut ChatSession| {
            terminal_attempt(
                feeds.as_ref(),
                s,
                attempt,
                CompressionPhase::Failed,
                Some(CompressionReason::TransientFailure),
            )
        };
        let batch = match session.try_lock() {
            Ok(mut s) => Some(release(&mut s)),
            Err(_) => None,
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let batch = match batch {
                    Some(batch) => batch,
                    None => release(&mut *session.lock().await),
                };
                if let Some(gcx) = gcx {
                    finish_held_deliveries(gcx, session, batch).await;
                }
            });
        }
    }
}

fn terminal_attempt(
    feeds: Option<&Arc<crate::feeds::registry::Registry>>,
    session: &mut ChatSession,
    attempt: u64,
    phase: CompressionPhase,
    reason: Option<CompressionReason>,
) -> Option<crate::chat::delivery::DeliveryDrainBatch> {
    if session.active_compression_attempt != Some(attempt) {
        return None;
    }
    status(session, phase, reason);
    if let Some(feeds) = feeds {
        crate::feeds::delivery::withdraw_stale_for_registry(feeds, session);
    }
    Some(crate::chat::delivery::collect_boundary_deliveries(session))
}

async fn finish_held_deliveries(
    gcx: Arc<GlobalContext>,
    session: Arc<Mutex<ChatSession>>,
    batch: Option<crate::chat::delivery::DeliveryDrainBatch>,
) {
    if let Some(batch) = batch {
        let finalizer = tokio::spawn(async move {
            let app = crate::app_state::AppState::from_gcx(gcx).await;
            crate::chat::delivery::finalize_boundary_deliveries(app, session, batch).await;
        });
        let _ = finalizer.await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RebuildSource {
    migrate_model_contract: bool,
    runner_lease: Option<String>,
    messages: Vec<u8>,
    thread: Vec<u8>,
    task_goal: Vec<u8>,
    live_state: serde_json::Value,
    output_boost: Option<usize>,
}

impl RebuildSource {
    #[cfg(test)]
    pub(crate) fn capture(session: &ChatSession) -> Result<Self, String> {
        Self::capture_for(session, false, None)
    }

    fn capture_for(
        session: &ChatSession,
        migrate_model_contract: bool,
        runner_lease: Option<&str>,
    ) -> Result<Self, String> {
        Ok(Self {
            migrate_model_contract,
            runner_lease: runner_lease.map(str::to_owned),
            live_state: live_state_fingerprint(session),
            output_boost: session.pending_max_new_tokens_boost,
            messages: serde_json::to_vec(&session.messages).map_err(|e| e.to_string())?,
            thread: serde_json::to_vec(&session.thread).map_err(|e| e.to_string())?,
            task_goal: serde_json::to_vec(&(
                &session.task_goal_messages,
                session
                    .goal
                    .as_ref()
                    .map(|goal| (&goal.owner, goal.revision)),
            ))
            .map_err(|e| e.to_string())?,
        })
    }

    fn matches(&self, session: &ChatSession) -> bool {
        Self::capture_for(
            session,
            self.migrate_model_contract,
            self.runner_lease.as_deref(),
        )
        .is_ok_and(|current| current == *self)
    }
}

pub(crate) fn reported_context_tokens(message: &ChatMessage) -> Option<usize> {
    if message.role != "assistant" {
        return None;
    }
    let usage = message.usage.as_ref()?;
    let input = usage
        .prompt_tokens
        .saturating_add(usage.cache_read_tokens.unwrap_or(0))
        .saturating_add(usage.cache_creation_tokens.unwrap_or(0));
    (input > 0).then(|| input.saturating_add(usage.completion_tokens))
}

fn measure_rebuild(
    source: &[ChatMessage],
    output: &[ChatMessage],
) -> Result<serde_json::Value, String> {
    if !output
        .iter()
        .any(|m| !m.content.content_text_only().trim().is_empty())
        || pending_tools(output)
    {
        return Err("Reconstruction produced no useful completed context".into());
    }
    let before = crate::chat::trajectory_ops::approx_token_count(source);
    let after = crate::chat::trajectory_ops::approx_token_count(output);
    let saved = before.saturating_sub(after);
    Ok(serde_json::json!({
        "messages_before": source.len(),
        "messages_after": output.len(),
        "tokens_before": before,
        "tokens_after": after,
        "estimated_tokens_saved": saved,
        "reduction_percent": saved.saturating_mul(100).checked_div(before).unwrap_or(0),
    }))
}

fn commit_report(
    session: &mut ChatSession,
    mut report: ChatMessage,
    source: &RebuildSource,
    attempt: u64,
    abort: &AtomicBool,
) -> Result<(), String> {
    if session.active_compression_attempt != Some(attempt)
        || !rebuild_context_ready(session, true, source.runner_lease.as_deref())
        || abort.load(Ordering::SeqCst)
        || !source.matches(session)
    {
        return Err(SKIP_SESSION_CHANGED.into());
    }
    let version = session.trajectory_version.saturating_add(1);
    let mut snapshot = crate::chat::trajectories::trajectory_snapshot_from_session(session);
    let live_ids = rebuild_live_tool_call_ids(session);
    let at = place_report_before_live_suffix(&session.messages, &live_ids, &mut report)?;
    let snapshot_at = session.messages[..at]
        .iter()
        .filter(|message| crate::chat::trajectories::retain_in_snapshot(message))
        .count();
    snapshot.messages.insert(snapshot_at, report.clone());
    active_context(&snapshot.messages).map_err(|e| e.to_string())?;
    session.insert_persistence_message(at, &report);
    session.messages.insert(at, report);
    if let Some(index) = session.runtime.paused_message_index.as_mut() {
        if *index >= at {
            *index += 1;
        }
    }
    session.touch();
    session.thread.previous_response_id = None;
    session.thread.sent_provider_history = None;
    session.thread.codex_developer_instructions = true;
    session.thread.frozen_request_prefix = None;
    if source.migrate_model_contract {
        session.thread.model_contract_version = refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION;
    }
    session.thread.claude_code_identity = None;
    session.openai_codex_websocket = Default::default();
    session.reset_cache_guard_snapshot();
    session.provider_usage_stale = true;
    session.increment_version();
    session.last_rebuild_attempt_version = Some(version);
    let event = session.snapshot();
    session.emit(event);
    Ok(())
}

fn bounded_precompact_reason(reason: &str, max_bytes: usize) -> String {
    let message = format!("blocked by PreCompact hook: {reason}");
    if message.len() <= max_bytes {
        return message;
    }
    let mut end = max_bytes;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_string()
}

pub(super) async fn precompact_control(
    gcx: Arc<GlobalContext>,
    thread: &ThreadParams,
    trigger: &str,
    messages_before: usize,
) -> ControlVerdict {
    if !gcx.hooks_config.enabled {
        return ControlVerdict::Allow;
    }
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let project_dir = match &thread.worktree {
        Some(worktree) => worktree.root.to_string_lossy().into_owned(),
        None => get_project_dir_string(app.clone()).await,
    };
    let mut payload = HookPayload::new(&HookEvent::PreCompact, thread.id.clone(), project_dir);
    payload.extra.insert(
        "trigger".into(),
        serde_json::Value::String(trigger.to_string()),
    );
    payload.extra.insert(
        "messages_before".into(),
        serde_json::Value::from(messages_before),
    );
    crate::ext::hooks_runner::run_control_hooks(app, HookEvent::PreCompact, payload).await
}

pub(super) async fn postcompact_observation(
    gcx: Arc<GlobalContext>,
    thread: &ThreadParams,
    trigger: &str,
    messages_before: usize,
    messages_after: usize,
) {
    if !gcx.hooks_config.enabled {
        return;
    }
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let project_dir = match &thread.worktree {
        Some(worktree) => worktree.root.to_string_lossy().into_owned(),
        None => get_project_dir_string(app.clone()).await,
    };
    let mut payload = HookPayload::new(&HookEvent::PostCompact, thread.id.clone(), project_dir);
    payload.extra.insert(
        "trigger".into(),
        serde_json::Value::String(trigger.to_string()),
    );
    payload.extra.insert(
        "messages_before".into(),
        serde_json::Value::from(messages_before),
    );
    payload.extra.insert(
        "messages_after".into(),
        serde_json::Value::from(messages_after),
    );
    payload.extra.insert(
        "outcome".into(),
        serde_json::Value::String("applied".into()),
    );
    crate::ext::hooks_runner::run_observation_hooks(app, HookEvent::PostCompact, payload).await;
}

pub(super) async fn commit_report_then_observe(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<Mutex<ChatSession>>,
    report: ChatMessage,
    source: &RebuildSource,
    attempt: u64,
    thread: &ThreadParams,
    abort: &AtomicBool,
    trigger: &str,
    messages_before: usize,
) -> Result<(), String> {
    let (result, messages_after, batch) = {
        let mut session = session_arc.lock().await;
        let result = commit_report(&mut session, report, source, attempt, abort);
        let messages_after = active_context(&session.messages)
            .map(|view| view.messages.len())
            .unwrap_or(session.messages.len());
        let batch = terminal_attempt(
            Some(&gcx.feeds),
            &mut session,
            attempt,
            if result.is_ok() {
                CompressionPhase::Applied
            } else {
                CompressionPhase::Failed
            },
            result.as_ref().err().map(|error| {
                if is_routine_rebuild_skip(error) {
                    CompressionReason::SourceChanged
                } else {
                    CompressionReason::TransientFailure
                }
            }),
        );
        (result, messages_after, batch)
    };
    finish_held_deliveries(gcx.clone(), session_arc.clone(), batch).await;
    if result.is_ok() {
        postcompact_observation(gcx, thread, trigger, messages_before, messages_after).await;
    }
    result
}

async fn resolve_model(
    gcx: Arc<GlobalContext>,
    thread: &ThreadParams,
    requested: Option<&str>,
) -> Result<(String, Arc<crate::caps::ChatModelRecord>), String> {
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx, 0)
        .await
        .map_err(|e| e.message)?;
    let model = requested
        .filter(|m| !m.trim().is_empty())
        .unwrap_or(&thread.model);
    let model = if model.is_empty() {
        caps.defaults.chat_default_model.as_str()
    } else {
        model
    };
    let record = crate::caps::resolve_chat_model(caps.clone(), model)?;
    Ok((model.to_string(), record))
}

pub async fn preview_manual_context_rebuild(
    gcx: Arc<GlobalContext>,
    state: SessionState,
    compression_active: bool,
    messages: &[ChatMessage],
    live_ids: &std::collections::HashSet<String>,
    thread: &ThreadParams,
    requested_model: Option<&str>,
) -> ManualCompressionPreview {
    let input = raw_rebuild_input(messages, true, live_ids);
    let mut preview = ManualCompressionPreview {
        eligible: false,
        trajectory_version: None,
        resolved_model: None,
        context_window: None,
        source_messages: 0,
        approximate_source_tokens: 0,
        reason: None,
    };
    let input = match input {
        Ok(v) => v,
        Err(e) => {
            preview.reason = Some(e);
            return preview;
        }
    };
    preview.source_messages = input.len();
    preview.approximate_source_tokens = crate::chat::trajectory_ops::approx_token_count(&input);
    let (prefix, _) = split_live_suffix(&input, live_ids);
    let (normalized, _) = normalize_rebuild_input(&prefix, live_ids);
    let blocker = if state == SessionState::Generating {
        Some("The chat must be open with no active assistant response to rebuild context.")
    } else if compression_active {
        Some("Another context operation is pending. Try again after it finishes.")
    } else if prefix.is_empty() {
        Some("There is no completed context to rebuild before the pending turn.")
    } else if pending_tools(&normalized) {
        Some("A tool call in the current context has no result yet. Resolve the pending tool call before rebuilding.")
    } else {
        None
    };
    if let Some(blocker) = blocker {
        preview.reason = Some(blocker.into());
        return preview;
    }
    match resolve_model(gcx, thread, requested_model).await {
        Ok((model, record)) => {
            preview.resolved_model = Some(model);
            preview.context_window = Some(record.base.n_ctx);
            preview.eligible = true;
        }
        Err(e) => preview.reason = Some(e),
    }
    preview
}

/// Build off-lock, then CAS and durably append a report. The disk-only commit is
/// serialized with the ordinary writer. No provider/network await holds a lock.
pub async fn rebuild_session(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<Mutex<ChatSession>>,
    request: PendingContextRebuild,
    expected_version: Option<u64>,
    explicit: bool,
) -> Result<(), String> {
    rebuild_session_checked(
        gcx,
        session_arc,
        request,
        expected_version,
        explicit,
        None,
        None,
    )
    .await
    .map(|_| ())
}

enum AutoBudgetFence {
    ProviderUsage {
        thread: serde_json::Value,
        provider_context_tokens: usize,
    },
    ProviderOverflow(refact_chat_api::versioned_settings::SettingsRevision),
}

impl AutoBudgetFence {
    fn matches(&self, session: &ChatSession) -> bool {
        match self {
            Self::ProviderUsage {
                thread,
                provider_context_tokens,
            } => {
                let mut effective = session.effective_thread();
                effective.model = super::generation::effective_generation_model(
                    &effective.model,
                    session.active_command.model_override.as_deref(),
                )
                .to_owned();
                session.fresh_provider_context_tokens() == Some(*provider_context_tokens)
                    && serde_json::to_value(&effective).is_ok_and(|current| current == *thread)
            }
            Self::ProviderOverflow(settings) => {
                session.effective_thread().auto_compact_enabled_effective()
                    && session.settings_revision() == *settings
            }
        }
    }
}

async fn rebuild_session_checked(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<Mutex<ChatSession>>,
    request: PendingContextRebuild,
    expected_version: Option<u64>,
    explicit: bool,
    budget_fence: Option<AutoBudgetFence>,
    contract_migration: Option<ContractMigration<'_>>,
) -> Result<CompactionOutcome, String> {
    let mut guard = None;
    let result = rebuild_session_reserved(
        gcx.clone(),
        session_arc,
        request,
        expected_version,
        explicit,
        budget_fence.as_ref(),
        contract_migration,
        &mut guard,
    )
    .await;
    if let Some(mut guard) = guard.take() {
        let batch = {
            let mut session = session_arc.lock().await;
            terminal_attempt(
                Some(&gcx.feeds),
                &mut session,
                guard.attempt,
                CompressionPhase::Failed,
                Some(CompressionReason::TransientFailure),
            )
        };
        finish_held_deliveries(gcx, session_arc.clone(), batch).await;
        guard.gcx = None;
        drop(guard);
    }
    result
}

async fn retry_reconstruction_input<T, F, S>(
    messages: Vec<ChatMessage>,
    abort: &AtomicBool,
    abort_token: &tokio_util::sync::CancellationToken,
    spill: impl FnOnce(Vec<ChatMessage>) -> S,
    mut reconstruct: impl FnMut(Arc<Vec<ChatMessage>>) -> F,
) -> Result<(T, Vec<ChatMessage>), String>
where
    F: std::future::Future<Output = Result<T, ReconstructionFailure>> + Send,
    S: std::future::Future<Output = Result<Vec<ChatMessage>, String>> + Send,
{
    let cancelled = || abort.load(Ordering::SeqCst) || abort_token.is_cancelled();
    let mut messages = Arc::new(messages);
    let mut spill = Some(spill);
    loop {
        if cancelled() {
            return Err(SKIP_CANCELLED.into());
        }
        let outcome = reconstruct(messages.clone()).await;
        if cancelled() {
            return Err(SKIP_CANCELLED.into());
        }
        match outcome {
            Ok(output) => return Ok((output, result_references(&messages))),
            Err(err)
                if err.context_rejected
                    && !crate::subchat::terminal_provider_delivery_failure(&err.message) =>
            {
                let Some(spill) = spill.take() else {
                    return Err(err.message);
                };
                if !crate::python_tool::result_artifact::over_budget(&messages, 0) {
                    return Err(err.message);
                }
                messages = Arc::new(spill(Arc::unwrap_or_clone(messages)).await?);
            }
            Err(err) => return Err(err.message),
        }
    }
}

pub(crate) fn result_references(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut links = BTreeMap::<&str, BTreeSet<&std::path::Path>>::new();
    for message in messages {
        let current = message
            .extra
            .get("result_artifact")
            .and_then(|a| a["uri"].as_str());
        let previous = message
            .extra
            .get("result_references")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str());
        for uri in current.into_iter().chain(previous) {
            links
                .entry(uri)
                .or_default()
                .extend(crate::privacy::filename_filter::artifact_sources(message));
        }
    }
    links
        .into_iter()
        .map(|(uri, sources)| {
            let mut note = ChatMessage::new(
                "plain_text".into(),
                format!("Original tool and context evidence (read via Python):\n{uri}",),
            );
            note.message_id = uuid::Uuid::new_v4().to_string();
            note.extra
                .insert("result_references".into(), serde_json::json!([uri]));
            if !sources.is_empty() {
                note.extra
                    .insert("result_sources".into(), serde_json::json!(sources));
            }
            note
        })
        .collect()
}

async fn rebuild_session_reserved(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<Mutex<ChatSession>>,
    request: PendingContextRebuild,
    expected_version: Option<u64>,
    explicit: bool,
    budget_fence: Option<&AutoBudgetFence>,
    contract_migration: Option<ContractMigration<'_>>,
    guard: &mut Option<AttemptGuard>,
) -> Result<CompactionOutcome, String> {
    crate::tasks::goal::hydrate_session_task_goal(gcx.clone(), session_arc).await?;
    let migrate_model_contract = contract_migration.is_some();
    let runner_lease = contract_migration.and_then(|migration| migration.runner_lease);
    let (hook_messages, hook_thread, source, attempt, abort, abort_token) = {
        let mut session = session_arc.lock().await;
        if budget_fence.is_some_and(|fence| !fence.matches(&session)) {
            return Err(SKIP_SESSION_CHANGED.into());
        }
        if expected_version.is_some_and(|v| v != session.trajectory_version) {
            return Err(if explicit {
                "Chat changed since preview; preview again".into()
            } else {
                SKIP_SESSION_CHANGED.into()
            });
        }
        if session.pending_mode_handoff.is_some() || session.pending_context_rebuild.is_some() {
            return Err(SKIP_OTHER_PENDING.into());
        }
        if !rebuild_context_ready(&session, explicit, runner_lease)
            || compression_attempt_active(&session)
        {
            return Err(SKIP_NOT_IDLE.into());
        }
        if !explicit && requires_explicit_rebuild(&session.messages) {
            return Err("Legacy context requires an explicit rebuild".into());
        }
        let messages = rebuild_prefix(&session, explicit)?;
        let (normalized, _) =
            normalize_rebuild_input(&messages, &rebuild_live_tool_call_ids(&session));
        if messages.is_empty() || pending_tools(&normalized) {
            return Err(SKIP_PENDING_TOOLS.into());
        }
        if !explicit && session.last_rebuild_attempt_version == Some(session.trajectory_version) {
            return Err(SKIP_ALREADY_ATTEMPTED.into());
        }
        let source = RebuildSource::capture_for(&session, migrate_model_contract, runner_lease)?;
        session.compression_attempt_generation =
            session.compression_attempt_generation.wrapping_add(1);
        let attempt = session.compression_attempt_generation;
        let abort = Arc::new(AtomicBool::new(false));
        session.active_compression_attempt = Some(attempt);
        session.compression_abort_flag = Some(abort.clone());
        let abort_token = tokio_util::sync::CancellationToken::new();
        session.compression_abort_token = Some(abort_token.clone());
        session.compression_attempt_started_at_ms =
            Some(chrono::Utc::now().timestamp_millis() as u64);
        status(&mut session, CompressionPhase::Checking, None);
        (
            messages,
            session.thread.clone(),
            source,
            attempt,
            abort,
            abort_token,
        )
    };
    *guard = Some(AttemptGuard {
        session: session_arc.clone(),
        attempt,
        abort: abort.clone(),
        abort_token: abort_token.clone(),
        gcx: Some(gcx.clone()),
    });
    match precompact_control(
        gcx.clone(),
        &hook_thread,
        &request.trigger,
        hook_messages.len(),
    )
    .await
    {
        ControlVerdict::Deny(reason) => {
            let batch = {
                let mut session = session_arc.lock().await;
                if session.active_compression_attempt == Some(attempt)
                    && !explicit
                    && source.matches(&session)
                {
                    session.last_rebuild_attempt_version = Some(session.trajectory_version);
                }
                terminal_attempt(
                    Some(&gcx.feeds),
                    &mut session,
                    attempt,
                    CompressionPhase::Skipped,
                    Some(CompressionReason::PreCompactDenied),
                )
            };
            finish_held_deliveries(gcx.clone(), session_arc.clone(), batch).await;
            return Err(bounded_precompact_reason(
                &reason,
                crate::ext::hooks_runner::HookLimits::from(&gcx.hooks_config).max_output_bytes,
            ));
        }
        ControlVerdict::Rewrite(_) => tracing::debug!(
            "PreCompact hook rewrite ignored for session {}",
            hook_thread.id
        ),
        ControlVerdict::Allow => {}
    }
    let (
        messages,
        abandoned,
        rebuild_input,
        mode_scope,
        thread,
        version,
        messages_before,
        allowed_tools,
    ) = {
        let mut session = session_arc.lock().await;
        if session.active_compression_attempt != Some(attempt)
            || abort.load(Ordering::SeqCst)
            || !rebuild_context_ready(&session, explicit, runner_lease)
            || !source.matches(&session)
        {
            return Err(SKIP_CHANGED_DURING_HOOK.into());
        }
        if session.pending_mode_handoff.is_some() || session.pending_context_rebuild.is_some() {
            return Err(SKIP_OTHER_PENDING.into());
        }
        let raw = hook_messages;
        let (normalized, abandoned) =
            normalize_rebuild_input(&raw, &rebuild_live_tool_call_ids(&session));
        if normalized.is_empty() || pending_tools(&normalized) {
            return Err(SKIP_PENDING_TOOLS.into());
        }
        let rebuild_input = fold_controls_for_rebuild(
            normalized,
            crate::runtime_settings::plan_projection_limits(),
        );
        session.check_local_goal_import(&rebuild_input)?;
        let messages_before = raw.len();
        session.last_rebuild_attempt_version = Some(session.trajectory_version);
        status(&mut session, CompressionPhase::Running, None);
        (
            raw,
            abandoned,
            rebuild_input,
            crate::yaml_configs::mode_scope::chat_mode_scope(&gcx, &session.thread),
            session.thread.clone(),
            session.trajectory_version,
            messages_before,
            session.active_command.allowed_tools.clone(),
        )
    };
    let verbatim_continuation = if migrate_model_contract {
        migration_continuation(&rebuild_input)
    } else if budget_fence.is_some() {
        pending_user_messages(&rebuild_input)
    } else {
        Vec::new()
    };
    let (target_model, record) = resolve_model(gcx.clone(), &thread, None).await?;
    let mut migrated_preamble = Vec::new();
    if migrate_model_contract {
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let scope = mode_scope
            .as_ref()
            .ok_or("Missing migrated chat mode scope")?;
        let template = super::prompts::resolve_mode_system_prompt(
            app.clone(),
            Some(scope),
            &thread.mode,
            Some(&target_model),
        )
        .await?;
        let execution_scope = thread
            .worktree
            .as_ref()
            .map(|worktree| worktree.root.to_string_lossy());
        let intent = super::generation::tool_catalog_intent_for_thread(&app, &thread).await;
        let catalog = app
            .tool_registry
            .acquire_chat_tool_catalog(
                &thread.id,
                &thread.mode,
                Some(&record.base.id),
                execution_scope.as_deref(),
                intent,
                Some(&scope.to_catalog()),
            )
            .await;
        let catalog = crate::tools::tools_list::filter_tool_catalog_for_chat_with(
            &app,
            &thread.id,
            &allowed_tools,
            catalog,
        )
        .await;
        let tool_names = catalog
            .index
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        let meta = crate::call_validation::ChatMeta {
            chat_id: thread.id.clone(),
            chat_mode: thread.mode.clone(),
            chat_remote: false,
            current_config_file: String::new(),
            context_tokens_cap: thread.context_tokens_cap,
            include_project_info: thread.include_project_info,
            request_attempt_id: String::new(),
            worktree: thread.worktree.clone(),
        };
        let pinned = super::prompts::PinnedPrompt {
            thread: &thread,
            scope,
            allowed_tools: &allowed_tools,
            template: Some(&template),
        };
        let mut base = super::prompts::base_system_message();
        if let Some(startup) =
            crate::ext::skill_activation::StartupWorkflow::for_prompt(&thread.mode, &template)
        {
            startup.mark_preamble(&mut base);
        }
        migrated_preamble.push(base);
        migrated_preamble.extend(
            super::prompts::render_mode_runtime_context(
                &app, &meta, &template, tool_names, &pinned,
            )
            .await,
        );
        for message in &mut migrated_preamble {
            if message.message_id.is_empty() {
                message.message_id = uuid::Uuid::new_v4().to_string();
            }
        }
    }
    let live_agents =
        crate::agents::compression_context::collect_live_agents(gcx.clone(), &thread.id).await?;
    let rebuild_input = crate::agentic::mode_transition::replace_live_agents_context(
        &rebuild_input,
        live_agents.to_message(),
    );
    let mut notes = rebuild_notes(&rebuild_input, &abandoned);
    let (outcome, references) = retry_reconstruction_input(
        rebuild_input,
        &abort,
        &abort_token,
        |mut input| async {
            let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
            crate::python_tool::result_artifact::deliver(
                &app,
                &thread.id,
                &target_model,
                &mut input,
                0,
            )
            .await?;
            Ok(input)
        },
        |rebuild_input| {
            let gcx = gcx.clone();
            let model_override = request.model.clone();
            let abort_flag = Some(abort.clone());
            let abort_token = Some(abort_token.clone());
            let thread = &thread;
            let mode_scope = mode_scope.clone();
            let verbatim = &verbatim_continuation;
            async move {
                crate::agentic::mode_transition::reconstruct_context_with_failure(
                    gcx,
                    crate::agentic::mode_transition::ReconstructionRequest {
                        messages: &rebuild_input,
                        mode_scope,
                        target_mode: &thread.mode,
                        target_mode_description:
                            "Continue the current conversation in the same mode",
                        parent_chat_id: Some(&thread.id),
                        model_override,
                        chat_model: Some(thread.model.clone()),
                        abort_flag,
                        abort_token,
                        hints: None,
                        preserve_goal_messages: true,
                        live_agents_scope: Some(&thread.id),
                    },
                    verbatim,
                )
                .await
            }
        },
    )
    .await?;
    notes.extend(references);
    let mut output = with_abandoned_notes(outcome.messages, notes);
    if migrate_model_contract {
        output.retain(|message| {
            message.role != "system"
                && !verbatim_continuation
                    .iter()
                    .any(|pending| pending.message_id == message.message_id)
        });
    }
    output.extend(verbatim_continuation);
    let metrics = measure_rebuild(&messages, &output)?;
    if migrate_model_contract {
        output.splice(0..0, migrated_preamble);
    }
    let report = make_reconstruction_report(
        output,
        ReconstructionMetadata {
            source_version: Some(version),
            model: Some(outcome.model),
            trigger: Some(request.trigger.clone()),
            from_mode: Some(thread.mode.clone()),
            to_mode: Some(thread.mode.clone()),
            metrics: Some(metrics),
        },
    )
    .map(|mut report| {
        if !abandoned.is_empty() {
            report.extra.insert(
                NORMALIZATION_REPORT_EXTRA.into(),
                abandoned_summary(&abandoned),
            );
        }
        report
    })
    .map_err(|e| e.to_string())?;
    commit_report_then_observe(
        gcx,
        session_arc,
        report,
        &source,
        attempt,
        &thread,
        &abort,
        &request.trigger,
        messages_before,
    )
    .await?;
    Ok(CompactionOutcome::Applied)
}

pub async fn apply_manual_context_rebuild(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<Mutex<ChatSession>>,
    requested_model: Option<&str>,
    expected_version: Option<u64>,
) -> ManualCompressionApplyResult {
    let (messages, live_ids, thread, state, active, version) = {
        let s = session_arc.lock().await;
        (
            s.messages.clone(),
            rebuild_live_tool_call_ids(&s),
            s.thread.clone(),
            s.runtime.state,
            compression_attempt_active(&s),
            s.trajectory_version,
        )
    };
    let preview = preview_manual_context_rebuild(
        gcx.clone(),
        state,
        active,
        &messages,
        &live_ids,
        &thread,
        requested_model,
    )
    .await;
    let before = preview.approximate_source_tokens;
    let result = if expected_version != Some(version) {
        Err("Chat changed since preview; preview again".into())
    } else if !preview.eligible {
        Err(preview.reason.clone().unwrap_or_default())
    } else {
        rebuild_session(
            gcx,
            session_arc,
            PendingContextRebuild {
                model: requested_model.map(str::to_owned),
                trigger: "manual".into(),
            },
            expected_version,
            true,
        )
        .await
    };
    let after_messages = session_arc.lock().await.messages.clone();
    let after = active_context(&after_messages)
        .map(|v| v.messages)
        .unwrap_or(messages);
    ManualCompressionApplyResult {
        applied: result.is_ok(),
        resolved_model: preview.resolved_model,
        context_window: preview.context_window,
        source_messages: preview.source_messages,
        approximate_source_tokens: before,
        before_message_count: preview.source_messages,
        after_message_count: after.len(),
        before_approx_tokens: before,
        after_approx_tokens: crate::chat::trajectory_ops::approx_token_count(&after),
        reason: result.err(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionOutcome {
    Applied,
    NothingToCompact,
    LlmUnavailable,
}

pub async fn maybe_auto_compact(
    gcx: Arc<GlobalContext>,
    session: &Arc<Mutex<ChatSession>>,
    thread: &ThreadParams,
) -> CompactionOutcome {
    if !thread.auto_compact_enabled_effective() {
        return CompactionOutcome::NothingToCompact;
    }
    let (version, budget_fence) = {
        let Ok(caps) =
            crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0).await
        else {
            return CompactionOutcome::NothingToCompact;
        };
        let Ok(record) = crate::caps::resolve_chat_model(caps.clone(), &thread.model) else {
            return CompactionOutcome::NothingToCompact;
        };
        let n_ctx = if record.base.n_ctx > 0 {
            record.base.n_ctx
        } else {
            super::config::tokens().default_n_ctx
        };
        let cap = thread.effective_auto_compression_cap(n_ctx);
        let Ok(checked_thread) = serde_json::to_value(thread) else {
            return CompactionOutcome::NothingToCompact;
        };
        let s = session.lock().await;
        let Some(tokens) = s.fresh_provider_context_tokens() else {
            return CompactionOutcome::NothingToCompact;
        };
        let fence = AutoBudgetFence::ProviderUsage {
            thread: checked_thread,
            provider_context_tokens: tokens,
        };
        if tokens <= cap
            || !idle(&s)
            || s.last_rebuild_attempt_version == Some(s.trajectory_version)
            || !fence.matches(&s)
        {
            return CompactionOutcome::NothingToCompact;
        }
        (s.trajectory_version, fence)
    };
    match rebuild_session_checked(
        gcx,
        session,
        PendingContextRebuild {
            model: None,
            trigger: "automatic".into(),
        },
        Some(version),
        false,
        Some(budget_fence),
        None,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => record_rebuild_failure(&mut *session.lock().await, &e),
    }
}

pub(super) async fn compact_after_provider_overflow(
    gcx: Arc<GlobalContext>,
    session: &Arc<Mutex<ChatSession>>,
    source: super::generation::ContextOverflowSource,
    version: u64,
) -> CompactionOutcome {
    match super::stream_core::RECONSTRUCTION_DISPATCH
        .scope(
            source.dispatch,
            rebuild_session_checked(
                gcx,
                session,
                PendingContextRebuild {
                    model: None,
                    trigger: "automatic".into(),
                },
                Some(version),
                false,
                Some(AutoBudgetFence::ProviderOverflow(source.settings)),
                None,
            ),
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => record_rebuild_failure(&mut *session.lock().await, &error),
    }
}

pub(crate) fn record_rebuild_failure(s: &mut ChatSession, e: &str) -> CompactionOutcome {
    if e.starts_with("blocked by PreCompact hook:") {
        return CompactionOutcome::NothingToCompact;
    }
    if compression_attempt_active(s) || s.abort_flag.load(Ordering::SeqCst) {
        return CompactionOutcome::NothingToCompact;
    }
    if is_routine_rebuild_skip(e) {
        tracing::info!("context rebuild skipped for {}: {e}", s.chat_id);
        let reason = if matches!(e, SKIP_PENDING_TOOLS | SKIP_LIVE_CONTROL_BASE) {
            CompressionReason::PendingToolCalls
        } else {
            CompressionReason::SourceChanged
        };
        status(s, CompressionPhase::Skipped, Some(reason));
        return CompactionOutcome::NothingToCompact;
    }
    let detail = format!(
        "Context rebuild failed: {}",
        crate::chat::diagnostics::safe_provider_error_diagnostic(e)
    );
    s.append_error_message_deduped(&detail);
    s.last_rebuild_attempt_version = Some(s.trajectory_version);
    s.set_runtime_state(SessionState::Error, Some(detail));
    CompactionOutcome::LlmUnavailable
}

pub(crate) fn record_requested_rebuild_skip(
    session: &mut ChatSession,
    trigger: &str,
    error: &str,
) -> Result<(), String> {
    if !is_routine_rebuild_skip(error) && !error.starts_with("blocked by PreCompact hook:") {
        return Err(error.to_string());
    }
    record_rebuild_failure(session, error);
    let reason = crate::chat::diagnostics::safe_provider_error_diagnostic(error);
    session.add_message(crate::chat::internal_roles::event(
        crate::chat::internal_roles::EventSubkind::SystemNotice,
        "chat.context_rebuild",
        serde_json::json!({"trigger": trigger, "applied": false, "reason": reason}),
        format!("Requested context rebuild was not applied: {reason}. Request it again when the conversation is ready."),
    ));
    Ok(())
}

/// Drain only after every sibling tool result and post-tool side effect landed.
pub async fn drain_pending(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<Mutex<ChatSession>>,
) -> Result<bool, String> {
    let rebuild = {
        let mut s = session_arc.lock().await;
        if !idle(&s) || s.pending_mode_handoff.is_some() {
            return Ok(false);
        }
        s.pending_context_rebuild.take()
    };
    if let Some(request) = rebuild {
        let trigger = request.trigger.clone();
        if let Err(error) = rebuild_session(gcx, session_arc, request, None, true).await {
            let mut s = session_arc.lock().await;
            record_requested_rebuild_skip(&mut s, &trigger, &error)?;
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_core::chat_types::{DeliveryOutcome, PendingDelivery, PushMode};

    #[tokio::test]
    async fn reconstruction_overflow_references_full_evidence_without_modifying_archive_or_live_tail(
    ) {
        use refact_core::chat_types::ChatContent;

        let assistant = |id: &str| {
            let mut message = ChatMessage::new("assistant".into(), "invoking tool".into());
            message.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
                "id": id, "type": "function", "function": {"name": "cat", "arguments": "{}"},
            }))
            .unwrap()]);
            message
        };
        let mut linked = ChatMessage::new("tool".into(), "z".repeat(1024));
        linked.message_id = "old-result".into();
        linked.tool_call_id = "old-call".into();
        linked.tool_failed = Some(false);
        let mut file = ChatMessage::new("context_file".into(), String::new());
        file.content = ChatContent::ContextFiles(vec![serde_json::from_value(serde_json::json!({
            "file_name": "large.txt", "file_content": "f".repeat(2048), "line1": 1, "line2": 1,
        }))
        .unwrap()]);
        let user = ChatMessage::new("user".into(), "keep the request".repeat(4096));
        let protected = ChatMessage {
            preserve: Some(true),
            ..ChatMessage::new("context_file".into(), "keep this".repeat(4096))
        };
        let mut live_result = ChatMessage::new("tool".into(), "current data".repeat(4096));
        live_result.tool_call_id = "live-call".into();
        let archive = vec![
            user.clone(),
            assistant("old-call"),
            linked,
            file,
            protected.clone(),
            assistant("live-call"),
            live_result,
        ];
        let archive_before = serde_json::to_value(&archive).unwrap();
        let (input, live_tail) = split_live_suffix(
            &archive,
            &std::collections::HashSet::from(["live-call".to_owned()]),
        );
        let mut attempts = 0;
        let dir = tempfile::tempdir().unwrap();
        let workspace = crate::python_tool::workspace::PythonWorkspace::from_trajectory(
            &dir.path().join("thread.json"),
            "thread",
            dir.path().join("key"),
        );
        let (_, notes) = retry_reconstruction_input(
            input,
            &AtomicBool::new(false),
            &tokio_util::sync::CancellationToken::new(),
            |mut messages| async {
                crate::python_tool::result_artifact::publish(&workspace, &mut messages).await?;
                Ok(messages)
            },
            |messages| {
                attempts += 1;
                assert_eq!(messages.len(), 5);
                assert_eq!(messages[0].content, user.content);
                assert_eq!(messages[4].content, protected.content);
                assert!(!pending_tools(&messages));
                assert_eq!(messages[2].message_id, "old-result");
                assert_eq!(messages[2].tool_call_id, "old-call");
                assert_eq!(messages[2].tool_failed, Some(false));
                std::future::ready(if attempts == 1 {
                    assert_eq!(messages[2].content.content_text_only().len(), 1024);
                    Err(ReconstructionFailure {
                        message: "HTTP 413 Payload Too Large".into(),
                        context_rejected: true,
                    })
                } else {
                    let path = messages[2].extra["result_artifact"]["path"]
                        .as_str()
                        .unwrap();
                    let data: serde_json::Value = serde_json::from_slice(
                        &std::fs::read(workspace.artifacts_dir().join(path)).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(data[0]["content"], "z".repeat(1024));
                    assert_eq!(data[1]["content"][0]["file_content"], "f".repeat(2048));
                    Ok(())
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(notes.len(), 1);
        let next = result_references(&notes);
        assert_eq!(next.len(), 1);
        assert_eq!(notes[0].content, next[0].content);
        assert!(next[0]
            .content
            .content_text_only()
            .contains("refact://artifact/thread/"));
        assert_eq!(serde_json::to_value(&archive).unwrap(), archive_before);
        assert_eq!(
            serde_json::to_value(&live_tail).unwrap(),
            serde_json::to_value(&archive[5..]).unwrap()
        );
    }

    #[tokio::test]
    async fn reconstruction_retry_stops_at_exhaustion_or_unrelated_error() {
        for (error, expected_attempts) in [
            ("context_length_exceeded", 2),
            ("HTTP 503 Service Unavailable", 1),
            ("Incorrect API key", 1),
            ("No reconstruction analysis answer generated", 1),
            ("aborted", 1),
        ] {
            let mut attempts = 0;
            let result = retry_reconstruction_input(
                vec![
                    ChatMessage::new("user".into(), "preserve the conversation".into()),
                    ChatMessage::new("context_file".into(), "discardable file".repeat(64)),
                ],
                &AtomicBool::new(false),
                &tokio_util::sync::CancellationToken::new(),
                |mut messages| async move {
                    messages[1].content =
                        refact_core::chat_types::ChatContent::SimpleText("artifact receipt".into());
                    Ok(messages)
                },
                |messages| {
                    assert_eq!(messages.len(), 2);
                    attempts += 1;
                    std::future::ready(Err::<(), _>(ReconstructionFailure {
                        message: error.to_owned(),
                        context_rejected: error == "context_length_exceeded",
                    }))
                },
            )
            .await;
            assert_eq!(result.unwrap_err(), error);
            assert_eq!(attempts, expected_attempts, "{error}");
        }
    }

    #[tokio::test]
    async fn reconstruction_retry_does_not_prune_or_retry_a_cancelled_attempt() {
        for use_token in [false, true] {
            let abort = AtomicBool::new(false);
            let abort_token = tokio_util::sync::CancellationToken::new();
            let mut attempts = 0;
            let result = retry_reconstruction_input(
                vec![
                    ChatMessage::new("user".into(), "preserve the conversation".into()),
                    ChatMessage::new("context_file".into(), "discardable file".repeat(64)),
                ],
                &abort,
                &abort_token,
                |_| async { panic!("must not publish after cancellation") },
                |_| {
                    attempts += 1;
                    if use_token {
                        abort_token.cancel();
                    } else {
                        abort.store(true, Ordering::SeqCst);
                    }
                    std::future::ready(Err::<(), _>(ReconstructionFailure {
                        message: "context_length_exceeded".into(),
                        context_rejected: true,
                    }))
                },
            )
            .await;
            assert_eq!(result.unwrap_err(), SKIP_CANCELLED);
            assert_eq!(attempts, 1);
        }
    }

    fn fixture() -> (ChatSession, RebuildSource, u64, ChatMessage) {
        let mut s = ChatSession::new("transaction-test".into());
        s.add_message(ChatMessage::new(
            "user".into(),
            "ARCHIVED_SENTINEL ".repeat(100),
        ));
        let source = RebuildSource::capture(&s).unwrap();
        s.active_compression_attempt = Some(1);
        status(&mut s, CompressionPhase::Running, None);
        let mut context = ChatMessage::new("user".into(), "active request".into());
        context.message_id = "rebuilt-request".into();
        let report =
            make_reconstruction_report(vec![context], ReconstructionMetadata::default()).unwrap();
        let version = s.trajectory_version;
        (s, source, version, report)
    }

    #[tokio::test]
    async fn snapshot_across_a_live_batch_cannot_reopen_an_archived_call() {
        let (mut session, _, _, report) = fixture();
        let batch = |id: &str| -> ChatMessage {
            serde_json::from_value(serde_json::json!({
                "message_id": id, "role":"assistant", "content":"", "tool_calls":[{
                    "id":id, "type":"function", "function":{"name":"get_goal", "arguments":"{}"}
                }]
            }))
            .unwrap()
        };
        let mut completed = batch("completed");
        let mut result = ChatMessage::new("tool".into(), "done".into());
        result.tool_call_id = "completed".into();
        session
            .messages
            .extend([completed.clone(), result, batch("live")]);
        completed.tool_calls.as_mut().unwrap()[0].completed_at_ms = Some(42);
        session.messages.push(completed);
        session.runtime.state = SessionState::Paused;
        session.runtime.paused_message_index = Some(3);
        session.refresh_persistence_history();
        let source = RebuildSource::capture(&session).unwrap();
        let before = serde_json::to_vec(&session.messages).unwrap();
        assert_eq!(rebuild_live_tool_call_ids(&session), ["live".into()].into());
        assert_eq!(
            rebuild_prefix(&session, true).unwrap_err(),
            SKIP_PENDING_TOOLS
        );
        let outcome = commit_report(&mut session, report, &source, 1, &AtomicBool::new(false));
        assert_eq!(outcome, Err(SKIP_PENDING_TOOLS.into()));
        assert_eq!(serde_json::to_vec(&session.messages).unwrap(), before);
        assert_eq!(session.runtime.paused_message_index, Some(3));
        assert_eq!(rebuild_live_tool_call_ids(&session), ["live".into()].into());
    }

    #[tokio::test]
    async fn filtered_snapshot_commit_precedes_live_tool_suffix() {
        let (mut session, _, _, report) = fixture();
        let mut empty = ChatMessage::new("assistant".into(), "".into());
        empty.message_id = "filtered-prefix".into();
        session.messages.push(empty);
        let mut call = ChatMessage::new("assistant".into(), "pending batch".into());
        call.message_id = "live-batch".into();
        call.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id": "pending", "type": "function",
            "function": {"name": "ask_questions", "arguments": "{}"}
        }))
        .unwrap()]);
        session.messages.push(call);
        session.runtime.state = SessionState::Paused;
        session.runtime.paused_message_index = Some(2);
        let archive = serde_json::to_value(&session.messages[..2]).unwrap();
        let suffix = serde_json::to_value(&session.messages[2..]).unwrap();
        let retained =
            crate::chat::trajectories::trajectory_snapshot_from_session(&session).messages;
        assert_eq!(retained.len(), 2);
        assert!(live_tool_call_ids(&session).contains("pending"));
        let source = RebuildSource::capture(&session).unwrap();
        let report_value = serde_json::to_value(&report).unwrap();
        commit_report(&mut session, report, &source, 1, &AtomicBool::new(false)).unwrap();
        let persisted =
            crate::chat::trajectories::trajectory_snapshot_from_session(&session).messages;
        assert_eq!(persisted.len(), 3);
        assert_eq!(serde_json::to_value(&persisted[0]).unwrap(), archive[0]);
        assert_eq!(serde_json::to_value(&persisted[1]).unwrap(), report_value);
        assert_eq!(serde_json::to_value(&persisted[2..]).unwrap(), suffix);
        assert_eq!(
            serde_json::to_value(&session.messages[..2]).unwrap(),
            archive
        );
        assert_eq!(
            serde_json::to_value(&session.messages[2]).unwrap(),
            report_value
        );
        assert_eq!(
            serde_json::to_value(&session.messages[3..]).unwrap(),
            suffix
        );
        assert_eq!(session.runtime.paused_message_index, Some(3));
        let live_active = active_context(&session.messages).unwrap().messages;
        assert_eq!(live_active.last().unwrap().message_id, "live-batch");
        assert_eq!(
            serde_json::to_value(active_context(&persisted).unwrap().messages).unwrap(),
            serde_json::to_value(live_active).unwrap(),
        );
    }

    #[tokio::test]
    async fn live_batch_commit_keeps_raw_suffix_executable_and_rebases_pause() {
        use crate::call_validation::{ChatToolCall, ChatToolFunction};
        for (state, embedded) in [
            (SessionState::ExecutingTools, false),
            (SessionState::Paused, false),
            (SessionState::WaitingUserInput, false),
            (SessionState::WaitingUserInput, true),
        ] {
            let (mut session, _, _, report) = fixture();
            let mut call = ChatMessage::new("assistant".into(), "pending batch".into());
            call.message_id = "live-batch".into();
            call.tool_calls = Some(vec![ChatToolCall {
                id: "pending".into(),
                index: None,
                tool_type: "function".into(),
                function: ChatToolFunction {
                    name: "ask_questions".into(),
                    arguments: "{}".into(),
                },
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]);
            if embedded {
                let payload = vec![session.messages[0].clone(), call];
                session.messages =
                    vec![make_reconstruction_report(payload, Default::default()).unwrap()];
            } else {
                session.messages.push(call);
            }
            session.runtime.state = state;
            session.runtime.paused_message_index = if state == SessionState::Paused {
                Some(1)
            } else {
                None
            };
            let archive = serde_json::to_value(&session.messages[0]).unwrap();
            let suffix = serde_json::to_value(&session.messages[1..]).unwrap();
            let source = RebuildSource::capture(&session).unwrap();
            assert!(live_tool_call_ids(&session).contains("pending"));
            commit_report(&mut session, report, &source, 1, &AtomicBool::new(false)).unwrap();
            if !embedded {
                assert_eq!(
                    serde_json::to_value(&session.messages[2..]).unwrap(),
                    suffix
                );
            }
            assert_eq!(
                session.runtime.paused_message_index,
                if state == SessionState::Paused {
                    Some(2)
                } else {
                    None
                }
            );
            assert_eq!(serde_json::to_value(&session.messages[0]).unwrap(), archive);
            assert_eq!(session.runtime.state, state);
            assert!(!session.abort_flag.load(Ordering::SeqCst));
            let active = active_context(&session.messages).unwrap().messages;
            assert_eq!(active.last().unwrap().message_id, "live-batch");
            assert_eq!(
                active
                    .iter()
                    .flat_map(|m| m.tool_calls.iter().flatten())
                    .filter(|c| c.id == "pending")
                    .count(),
                1
            );
            assert!(!source.matches(&session));
        }
    }

    #[tokio::test]
    async fn registered_question_does_not_pin_later_history_and_accepts_a_late_answer() {
        use refact_chat_api::{
            PendingQuestionStatus, QuestionResponse, QuestionResponseItem, QuestionResponseValue,
        };

        let (mut session, _, _, report) = fixture();
        let mut call = ChatMessage::new("assistant".into(), String::new());
        call.message_id = "question-call".into();
        call.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id": "pending", "type": "function",
            "function": {"name": "ask_questions", "arguments": "{}"}
        }))
        .unwrap()]);
        session.add_message(call);
        let question = serde_json::from_value(serde_json::json!({
            "tool_call_id": "pending", "asked_at_ms": 42, "status": "pending",
            "questions": [{"id": "reviewer", "type": "free_text", "text": "Who reviews?"}]
        }))
        .unwrap();
        session.register_pending_questions(question).unwrap();
        assert_eq!(rebuild_prefix(&session, false).unwrap().len(), 1);
        let mut result = ChatMessage::new("tool".into(), "Question registered".into());
        result.tool_call_id = "pending".into();
        session.add_message(result);
        session.add_message(ChatMessage::new(
            "assistant".into(),
            "later work".repeat(500),
        ));
        session.add_message(ChatMessage::new("user".into(), "continue".into()));
        let archive = serde_json::to_value(&session.messages).unwrap();
        assert!(live_tool_call_ids(&session).contains("pending"));
        assert_eq!(rebuild_prefix(&session, false).unwrap().len(), 5);
        let source = RebuildSource::capture(&session).unwrap();
        commit_report(&mut session, report, &source, 1, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            serde_json::to_value(&session.messages[..5]).unwrap(),
            archive
        );
        assert_eq!(active_context(&session.messages).unwrap().messages.len(), 1);
        let snapshot = crate::chat::trajectories::trajectory_snapshot_from_session(&session);
        assert_eq!(snapshot.pending_questions, session.pending_questions);
        assert_eq!(
            snapshot.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
        let response = QuestionResponse {
            answers: vec![QuestionResponseItem {
                id: "reviewer".into(),
                value: QuestionResponseValue::Skipped,
                explanation: String::new(),
            }],
            ..Default::default()
        };
        assert!(session
            .submit_question_response("pending", 42, response, "late".into())
            .unwrap());
        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Answered
        );
    }

    #[tokio::test]
    async fn planner_rebuild_keeps_live_tail_goal_controls_once() {
        use crate::chat::internal_roles::{event, goal, EventSubkind};
        use refact_agentic::mode_transition::{
            assemble_reconstruction_with_mandatory, ParsedDecisions, TransitionContextBudget,
        };

        let (mut session, _, _, _) = fixture();
        session.thread.mode = "task_planner".into();
        let goal = goal(
            "task_planner",
            1,
            "Coordinate the cards",
            None,
            true,
            Default::default(),
        );
        let control = |text| {
            event(
                EventSubkind::GoalPursuit,
                "test",
                serde_json::json!({}),
                text,
            )
        };
        let canonical_only = control("canonical-only control");
        let canonical_tail = control("live-tail control");
        let mut stored_tail = canonical_tail.clone();
        stored_tail
            .extra
            .insert("delivery".into(), serde_json::json!({"source": "test"}));
        let mut call = ChatMessage::new("assistant".into(), "pending batch".into());
        call.message_id = "question-call".into();
        call.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id": "pending", "type": "function",
            "function": {"name": "ask_questions", "arguments": "{}"}
        }))
        .unwrap()]);
        let mut result = ChatMessage::new("tool".into(), "Question registered".into());
        result.message_id = "question-registered".into();
        result.tool_call_id = "pending".into();
        session
            .pending_questions
            .push(refact_chat_api::PendingQuestionSet {
                tool_call_id: "pending".into(),
                questions: vec![],
                asked_at_ms: 0,
                status: refact_chat_api::PendingQuestionStatus::Pending,
                answers: vec![],
                resolution_id: None,
                response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
                response: None,
                turn_client: None,
            });
        session.confirmation_paused_at =
            Some((std::time::Instant::now(), ["pending".into()].into()));
        session
            .messages
            .extend([goal.clone(), call, result, stored_tail.clone()]);
        session.task_goal_messages =
            Some(vec![goal.clone(), canonical_only.clone(), canonical_tail]);
        let suffix = serde_json::to_value(&session.messages[2..]).unwrap();
        assert!(live_tool_call_ids(&session).contains("pending"));

        let base = session.messages.remove(1);
        session.messages.insert(3, base);
        let before = serde_json::to_value(&session.messages).unwrap();

        let mut conflict = stored_tail.clone();
        conflict.content =
            crate::call_validation::ChatContent::SimpleText("Different accepted control".into());
        let controls = session.task_goal_messages.as_mut().unwrap();
        let last = controls.last_mut().unwrap();
        let canonical = std::mem::replace(last, conflict);
        assert_eq!(
            rebuild_prefix(&session, true).unwrap_err(),
            SKIP_LIVE_CONTROL_BASE
        );

        session.task_goal_messages.as_mut().unwrap()[0]
            .extra
            .get_mut("goal")
            .unwrap()["budget"] = serde_json::json!({"max_turns": 10});
        let error = rebuild_prefix(&session, true).unwrap_err();
        assert_eq!(error, SKIP_LIVE_CONTROL_BASE);
        assert!(is_routine_rebuild_skip(&error));
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        let base = session.messages.remove(3);
        session.messages.insert(1, base);
        session.task_goal_messages.as_mut().unwrap()[0] = goal.clone();

        let prefix = rebuild_prefix(&session, true).unwrap();
        assert!(!prefix
            .iter()
            .any(|m| m.message_id == stored_tail.message_id));
        *session
            .task_goal_messages
            .as_mut()
            .unwrap()
            .last_mut()
            .unwrap() = canonical;
        let prefix = fold_controls_for_rebuild(prefix, ProjectionLimits::default());
        let mut output = assemble_reconstruction_with_mandatory(
            &prefix,
            &ParsedDecisions {
                summary: "Card work in progress".into(),
                handoff_message: "Continue".into(),
                ..Default::default()
            },
            "task_planner",
            &[],
            TransitionContextBudget {
                previous_symbols: 16_000,
                total_symbols: 8_000,
                files_symbols: 0,
                messages_symbols: 8_000,
                max_images: 0,
            },
            true,
            &Default::default(),
            &[],
            false,
        )
        .await
        .unwrap();
        for (index, message) in output.iter_mut().enumerate() {
            if message.message_id.is_empty() {
                message.message_id = format!("generated-{index}");
            }
        }
        let report = make_reconstruction_report(output, Default::default()).unwrap();
        let source = RebuildSource::capture(&session).unwrap();
        commit_report(&mut session, report, &source, 1, &AtomicBool::new(false)).unwrap();

        assert_eq!(
            serde_json::to_value(&session.messages[3..]).unwrap(),
            suffix
        );
        let active = active_context(&session.messages).unwrap();
        for expected in [goal, canonical_only, stored_tail] {
            let actual = active
                .messages
                .iter()
                .find(|m| m.message_id == expected.message_id)
                .unwrap();
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn live_source_changes_invalidate_reconstruction_cas() {
        for change in 0..3 {
            let (mut session, source, _, report) = fixture();
            match change {
                0 => session.runtime.state = SessionState::WaitingUserInput,
                1 => session.abort_flag.store(true, Ordering::SeqCst),
                _ => session.runtime.paused_message_index = Some(0),
            }
            let before = serde_json::to_value(&session.messages).unwrap();
            assert!(
                commit_report(&mut session, report, &source, 1, &AtomicBool::new(false),).is_err()
            );
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        }
    }

    #[test]
    fn explicit_nonstreaming_preserves_state_and_cancellation() {
        let mut generating = ChatSession::new("generating".into());
        generating.runtime.state = SessionState::Generating;
        assert!(!explicit_context_ready(&generating));
        for state in [
            SessionState::Idle,
            SessionState::Error,
            SessionState::Completed,
            SessionState::Paused,
            SessionState::WaitingUserInput,
            SessionState::WaitingIde,
            SessionState::ExecutingTools,
        ] {
            let mut s = ChatSession::new("manual".into());
            s.runtime.state = state;
            s.abort_flag.store(true, Ordering::SeqCst);
            assert!(explicit_context_ready(&s));
            assert_eq!(s.runtime.state, state);
            assert!(s.abort_flag.load(Ordering::SeqCst));
            s.draft_message = Some(ChatMessage::default());
            assert!(!explicit_context_ready(&s));
        }
    }

    #[tokio::test]
    async fn success_applies_report_and_repeat_uses_active_only() {
        let (mut s, _, version, report) = fixture();
        let mut empty = ChatMessage::new("assistant".into(), " ".into());
        empty.message_id = "filtered-archive".into();
        s.messages.push(empty);
        let source = RebuildSource::capture(&s).unwrap();
        let archived = serde_json::to_value(&s.messages).unwrap();
        let retained = crate::chat::trajectories::trajectory_snapshot_from_session(&s).messages;
        assert_eq!(retained.len(), 1);
        let raw_at = s.messages.len();
        let report_value = serde_json::to_value(&report).unwrap();
        let committed_before = s.trajectory_committed_version;
        commit_report(&mut s, report, &source, 1, &AtomicBool::new(false)).unwrap();
        let snapshot = crate::chat::trajectories::trajectory_snapshot_from_session(&s);
        assert_eq!(snapshot.version, version + 1);
        assert_eq!(snapshot.messages.len(), 2);
        assert_eq!(
            serde_json::to_value(&snapshot.messages[..1]).unwrap(),
            serde_json::to_value(&retained).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&snapshot.messages[1]).unwrap(),
            report_value
        );
        assert!(snapshot.previous_response_id.is_none());
        assert!(snapshot.frozen_request_prefix.is_none());
        let persisted = snapshot.messages;
        assert_eq!(
            serde_json::to_value(&s.messages[..raw_at]).unwrap(),
            archived
        );
        assert_eq!(
            serde_json::to_value(&s.messages[raw_at]).unwrap(),
            report_value
        );
        assert_eq!(
            serde_json::to_value(active_context(&persisted).unwrap().messages).unwrap(),
            serde_json::to_value(active_context(&s.messages).unwrap().messages).unwrap()
        );
        assert_eq!(s.trajectory_version, version + 1);
        assert_eq!(s.trajectory_committed_version, committed_before);
        assert!(s.trajectory_dirty);
        assert!(s.provider_usage_stale);
        let active = active_context(&s.messages).unwrap().messages;
        assert_eq!(active.len(), 1);
        assert!(!serde_json::to_string(&active)
            .unwrap()
            .contains("ARCHIVED_SENTINEL"));
        s.add_message(ChatMessage::new("user".into(), "tail".into()));
        let second_input = active_context(&s.messages).unwrap().messages;
        assert_eq!(second_input.len(), 2);
        let report =
            make_reconstruction_report(second_input, ReconstructionMetadata::default()).unwrap();
        let source = RebuildSource::capture(&s).unwrap();
        commit_report(&mut s, report, &source, 1, &AtomicBool::new(false)).unwrap();
        assert_eq!(s.messages.len(), raw_at + 3);
        assert_eq!(active_context(&s.messages).unwrap().messages.len(), 2);
    }

    fn delivery(id: &str, push: PushMode) -> PendingDelivery {
        PendingDelivery::with_id(
            id,
            vec![ChatMessage::new("user".into(), format!("delivery {id}"))],
            push,
            "test",
            false,
        )
    }

    #[tokio::test]
    async fn abort_history_settings_and_owner_races_never_persist() {
        for race in 0..4 {
            let (mut s, source, _, report) = fixture();
            let abort = AtomicBool::new(false);
            match race {
                0 => abort.store(true, Ordering::SeqCst),
                1 => s.add_message(ChatMessage::new("user".into(), "race".into())),
                2 => s.thread.model = "changed".into(),
                _ => s.active_compression_attempt = Some(2),
            }
            let before = serde_json::to_value(&s.messages).unwrap();
            assert!(commit_report(&mut s, report, &source, 1, &abort).is_err());
            assert_eq!(serde_json::to_value(&s.messages).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn queued_deliveries_goal_and_runtime_changes_commit_with_current_state() {
        let mut s = ChatSession::new("queued-commit".into());
        s.install_goal(
            "agent",
            "ship",
            true,
            refact_chat_api::GoalBudget::default(),
        );
        s.add_message(ChatMessage::new(
            "user".into(),
            "ARCHIVED_SENTINEL ".repeat(100),
        ));
        let source = RebuildSource::capture(&s).unwrap();
        s.active_compression_attempt = Some(1);
        status(&mut s, CompressionPhase::Running, None);
        let mut rebuilt = ChatMessage::new("user".into(), "active request".into());
        rebuilt.message_id = "queued-rebuilt-request".into();
        let report =
            make_reconstruction_report(vec![rebuilt], ReconstructionMetadata::default()).unwrap();
        let history = serde_json::to_value(&s.messages).unwrap();
        for (id, push) in [
            ("append", PushMode::Append),
            ("idle", PushMode::WhenIdle),
            ("urgent", PushMode::Preempt),
        ] {
            assert_eq!(
                s.enqueue_delivery(delivery(id, push)).unwrap(),
                DeliveryOutcome::Queued
            );
        }
        assert_eq!(
            s.enqueue_delivery(delivery("append", PushMode::Append))
                .unwrap(),
            DeliveryOutcome::Duplicate
        );
        s.add_message(ChatMessage::new("event".into(), "legacy event".into()));
        assert!(s.goal_set_snooze(Some(123)));
        assert_eq!(serde_json::to_value(&s.messages).unwrap(), history);
        assert!(!s.abort_flag.load(Ordering::SeqCst));
        assert!(compression_attempt_active(&s));
        let current = s.trajectory_version;
        let ledger = s.goal_ledger.len();
        commit_report(&mut s, report, &source, 1, &AtomicBool::new(false)).unwrap();
        let snapshot = crate::chat::trajectories::trajectory_snapshot_from_session(&s);
        assert_eq!(snapshot.version, current + 1);
        assert_eq!(snapshot.pending_deliveries.len(), 4);
        assert_eq!(snapshot.goal_ledger.len(), ledger);
        assert_eq!(snapshot.goal.as_ref().unwrap().snoozed_until_ms, Some(123));
        assert_eq!(s.trajectory_version, current + 1);
        assert!(s.trajectory_dirty);
        assert_eq!(s.goal.as_ref().unwrap().snoozed_until_ms, Some(123));
        assert_eq!(s.pending_deliveries.len(), 4);
        status(&mut s, CompressionPhase::Applied, None);
        let (delivered, _) = s.drain_pending_deliveries();
        assert_eq!(delivered.len(), 4);
        assert_eq!(delivered[..3], ["append", "idle", "urgent"]);
        assert!(s.pending_deliveries.is_empty());
        let tail: Vec<_> = s.messages[history.as_array().unwrap().len() + 1..]
            .iter()
            .map(|m| m.content.content_text_only())
            .collect();
        assert_eq!(
            tail,
            vec![
                "delivery append",
                "delivery idle",
                "delivery urgent",
                "legacy event"
            ]
        );
        assert!(!s.abort_flag.load(Ordering::SeqCst));
        assert!(s.drain_pending_deliveries().0.is_empty());
    }

    #[tokio::test]
    async fn failed_or_denied_attempt_releases_held_deliveries() {
        for phase in [CompressionPhase::Failed, CompressionPhase::Skipped] {
            let (mut s, _, _, _) = fixture();
            assert_eq!(
                s.enqueue_delivery(delivery("held", PushMode::Append))
                    .unwrap(),
                DeliveryOutcome::Queued
            );
            assert!(s.drain_pending_deliveries().0.is_empty());
            status(&mut s, phase, Some(CompressionReason::TransientFailure));
            assert_eq!(s.drain_pending_deliveries().0, vec!["held"]);
        }
    }

    #[test]
    fn explicit_abort_still_cancels_rebuild_and_opens_boundary() {
        let (mut s, _, _, _) = fixture();
        let abort = Arc::new(AtomicBool::new(false));
        s.compression_abort_flag = Some(abort.clone());
        s.enqueue_delivery(delivery("held", PushMode::Append))
            .unwrap();
        s.abort_stream();
        assert!(abort.load(Ordering::SeqCst));
        assert!(!compression_attempt_active(&s));
        assert!(s.delivery_boundary_open(PushMode::Append));
    }

    #[tokio::test]
    async fn dropped_attempt_releases_after_contended_lock_without_clearing_new_owner() {
        let (s, _, _, _) = fixture();
        let session = Arc::new(Mutex::new(s));
        let abort = Arc::new(AtomicBool::new(false));
        let lock = session.lock().await;
        drop(AttemptGuard {
            session: session.clone(),
            attempt: 1,
            abort: abort.clone(),
            abort_token: tokio_util::sync::CancellationToken::new(),
            gcx: None,
        });
        assert!(abort.load(Ordering::SeqCst));
        drop(lock);
        tokio::task::yield_now().await;
        assert!(!compression_attempt_active(&*session.lock().await));
        session.lock().await.active_compression_attempt = Some(2);
        drop(AttemptGuard {
            session: session.clone(),
            attempt: 1,
            abort,
            abort_token: tokio_util::sync::CancellationToken::new(),
            gcx: None,
        });
        assert_eq!(session.lock().await.active_compression_attempt, Some(2));
    }

    #[test]
    fn overflow_finishes_stream_before_idle_and_preserves_text() {
        let mut s = ChatSession::new("overflow-test".into());
        let mut events = s.event_tx.subscribe();
        s.start_stream().unwrap();
        s.draft_message.as_mut().unwrap().content =
            crate::call_validation::ChatContent::SimpleText("accepted output".into());
        s.finish_stream_for_rebuild();
        assert!(idle(&s));
        assert_eq!(
            s.messages.last().unwrap().content.content_text_only(),
            "accepted output"
        );
        let mut recorded = Vec::new();
        while let Ok(event) = events.try_recv() {
            recorded.push(event.to_string());
        }
        assert!(recorded
            .iter()
            .any(|event| event.contains("stream_finished")));
    }

    #[test]
    fn pending_request_is_canceled_by_abort() {
        let mut s = ChatSession::new("abort-test".into());
        request_rebuild(
            &mut s,
            PendingContextRebuild {
                model: None,
                trigger: "tool".into(),
            },
        )
        .unwrap();
        s.abort_stream();
        assert!(s.pending_context_rebuild.is_none());
        assert!(!idle(&s));
    }

    #[tokio::test]
    async fn stale_manual_version_never_starts_builder() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut s = ChatSession::new("stale-test".into());
        s.add_message(ChatMessage::new("user".into(), "keep unchanged".into()));
        let before = serde_json::to_value(&s.messages).unwrap();
        let session = Arc::new(Mutex::new(s));
        let result = rebuild_session(
            gcx,
            &session,
            PendingContextRebuild {
                model: None,
                trigger: "test".into(),
            },
            Some(999),
            true,
        )
        .await;
        assert!(result.unwrap_err().contains("changed since preview"));
        let s = session.lock().await;
        assert_eq!(serde_json::to_value(&s.messages).unwrap(), before);
        assert!(!compression_attempt_active(&s));
    }

    #[tokio::test]
    async fn direct_rebuild_rejects_pending_owners_before_model_resolution() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        for handoff in [false, true] {
            let mut s = ChatSession::new("reserved-owner".into());
            s.add_message(ChatMessage::new("user".into(), "keep".into()));
            s.runtime.state = SessionState::Completed;
            s.abort_flag.store(true, Ordering::SeqCst);
            let request = PendingContextRebuild {
                model: None,
                trigger: "manual".into(),
            };
            if handoff {
                s.pending_mode_handoff = Some(serde_json::json!({"http_transition":"test"}));
            } else {
                s.pending_context_rebuild = Some(request.clone());
            }
            let before = serde_json::to_value(&s.messages).unwrap();
            let session = Arc::new(Mutex::new(s));
            let error = rebuild_session(gcx.clone(), &session, request, None, true)
                .await
                .unwrap_err();
            assert!(error.contains("operation is pending"));
            let s = session.lock().await;
            assert_eq!(serde_json::to_value(&s.messages).unwrap(), before);
            assert_eq!(s.runtime.state, SessionState::Completed);
            assert!(s.abort_flag.load(Ordering::SeqCst));
            assert!(s.active_compression_attempt.is_none());
        }
    }

    #[tokio::test]
    async fn disabled_automatic_compression_never_starts_a_rebuild() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut s = ChatSession::new("disabled-auto".into());
        s.thread.auto_compact_enabled = Some(false);
        s.add_message(ChatMessage::new("user".into(), "keep".into()));
        let thread = s.thread.clone();
        let before = serde_json::to_value(&s.messages).unwrap();
        let session = Arc::new(Mutex::new(s));
        let outcome = maybe_auto_compact(gcx, &session, &thread).await;
        assert_eq!(outcome, CompactionOutcome::NothingToCompact);
        let s = session.lock().await;
        assert_eq!(serde_json::to_value(&s.messages).unwrap(), before);
        assert!(s.last_rebuild_attempt_version.is_none());
    }

    #[tokio::test]
    async fn compression_completion_drops_a_stopped_feed_wake_but_lands_other_mail() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (mut s, _, _, _) = fixture();
        s.enqueue_delivery(crate::feeds::delivery::test_wake_delivery(
            &s.chat_id, "gone", 1,
        ))
        .unwrap();
        s.enqueue_delivery(delivery("kept", PushMode::Append))
            .unwrap();
        assert_eq!(s.pending_deliveries.len(), 2);
        terminal_attempt(Some(&gcx.feeds), &mut s, 1, CompressionPhase::Failed, None).unwrap();
        assert!(s.pending_deliveries.is_empty());
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[1].content.content_text_only(), "delivery kept");
    }

    #[tokio::test]
    async fn dropped_gcx_guard_flushes_once_and_preserves_new_owner() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        for replace_owner in [false, true] {
            let (mut s, _, _, _) = fixture();
            s.enqueue_delivery(delivery("held", PushMode::Append))
                .unwrap();
            let session = Arc::new(Mutex::new(s));
            let abort = Arc::new(AtomicBool::new(false));
            let mut lock = session.lock().await;
            drop(AttemptGuard {
                session: session.clone(),
                attempt: 1,
                abort: abort.clone(),
                abort_token: tokio_util::sync::CancellationToken::new(),
                gcx: Some(gcx.clone()),
            });
            assert!(abort.load(Ordering::SeqCst));
            let new_abort = Arc::new(AtomicBool::new(false));
            if replace_owner {
                lock.active_compression_attempt = Some(2);
                lock.compression_abort_flag = Some(new_abort.clone());
                status(&mut lock, CompressionPhase::Checking, None);
            }
            drop(lock);
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while Arc::strong_count(&session) != 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("guard finalizer must finish");
            let mut s = session.lock().await;
            assert!(s.command_queue.is_empty());
            assert!(!s.queue_processor_running.load(Ordering::SeqCst));
            if replace_owner {
                assert_eq!(s.active_compression_attempt, Some(2));
                assert_eq!(s.compression_phase, Some(CompressionPhase::Checking));
                assert!(!new_abort.load(Ordering::SeqCst));
                assert_eq!(s.pending_deliveries.len(), 1);
                assert_eq!(s.messages.len(), 1);
            } else {
                assert!(!compression_attempt_active(&s));
                assert_eq!(s.compression_phase, Some(CompressionPhase::Failed));
                assert!(s.pending_deliveries.is_empty());
                assert_eq!(s.messages.len(), 2);
                assert_eq!(s.messages[1].content.content_text_only(), "delivery held");
                assert!(s.drain_pending_deliveries().0.is_empty());
            }
        }
    }
}
