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
    active_context, active_context_mutable_start, legacy_rebuild_input, make_reconstruction_report,
    requires_explicit_rebuild, ReconstructionMetadata, COMPRESSION_REPORT_KEY,
};
use refact_chat_api::role_projection::{fold_role_messages, ProjectedRole, ProjectionLimits};
use refact_core::provider_types::ImageTokenMode;

#[derive(Clone, Debug)]
pub struct PendingContextRebuild {
    pub model: Option<String>,
    pub trigger: String,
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

pub(crate) fn compression_attempt_active(session: &ChatSession) -> bool {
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

pub(crate) fn is_routine_rebuild_skip(error: &str) -> bool {
    [
        SKIP_SESSION_CHANGED,
        SKIP_CHANGED_DURING_HOOK,
        SKIP_NOT_IDLE,
        SKIP_OTHER_PENDING,
        SKIP_ALREADY_ATTEMPTED,
        SKIP_PENDING_TOOLS,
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

pub(crate) fn live_tool_call_ids(session: &ChatSession) -> std::collections::HashSet<String> {
    let mut ids: std::collections::HashSet<String> = session
        .runtime
        .pause_reasons
        .iter()
        .map(|reason| reason.tool_call_id.clone())
        .collect();
    if let Some((_, paused)) = &session.confirmation_paused_at {
        ids.extend(paused.iter().cloned());
    }
    ids.extend(
        session
            .pending_questions
            .iter()
            .filter(|set| set.status == refact_chat_api::PendingQuestionStatus::Pending)
            .map(|set| set.tool_call_id.clone()),
    );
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

pub(crate) fn explicit_context_ready(session: &ChatSession) -> bool {
    session.runtime.state != SessionState::Generating
        && session.draft_message.is_none()
        && session.draft_usage.is_none()
        && session.stream_started_at.is_none()
        && !session.closed
}

pub(crate) fn split_live_suffix(
    messages: &[ChatMessage],
    live_ids: &std::collections::HashSet<String>,
) -> (Vec<ChatMessage>, Vec<ChatMessage>) {
    let at = messages
        .iter()
        .position(|m| {
            m.tool_calls
                .iter()
                .flatten()
                .any(|c| live_ids.contains(&c.id))
        })
        .unwrap_or(messages.len());
    (messages[..at].to_vec(), messages[at..].to_vec())
}

pub(crate) fn place_report_before_live_suffix(
    messages: &[ChatMessage],
    live_ids: &std::collections::HashSet<String>,
    report: &mut ChatMessage,
) -> Result<usize, String> {
    if live_ids.is_empty() {
        return Ok(messages.len());
    }
    let active = match active_context(messages) {
        Ok(active) => active,
        Err(refact_core::active_context::ActiveContextError::NeedsExplicitRebuild) => {
            let start = messages
                .iter()
                .rposition(|m| refact_core::active_context::is_reconstruction_report(m))
                .map_or(0, |index| index + 1);
            if start > 0 {
                let previous = active_context(&messages[..start]).map_err(|e| e.to_string())?;
                if previous.messages.iter().any(|m| {
                    m.tool_calls
                        .iter()
                        .flatten()
                        .any(|c| live_ids.contains(&c.id))
                }) {
                    return place_report_before_live_suffix(&messages[..start], live_ids, report);
                }
            }
            return Ok(messages[start..]
                .iter()
                .position(|m| {
                    m.tool_calls
                        .iter()
                        .flatten()
                        .any(|c| live_ids.contains(&c.id))
                })
                .map(|index| index + start)
                .unwrap_or(messages.len()));
        }
        Err(error) => return Err(error.to_string()),
    };
    let start = active
        .messages
        .iter()
        .position(|m| {
            m.tool_calls
                .iter()
                .flatten()
                .any(|c| live_ids.contains(&c.id))
        })
        .unwrap_or(active.messages.len());
    let mut at = messages.len();
    let mut embedded = Vec::new();
    for (message, origin) in active.messages[start..]
        .iter()
        .zip(&active.origins[start..])
    {
        match origin {
            refact_core::active_context::MessageOrigin::Stored {
                message_index,
            } => {
                at = *message_index;
                break;
            }
            refact_core::active_context::MessageOrigin::ReportPayload {
                ..
            } => embedded.push(message.clone()),
        }
    }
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

fn message_text_for_units(message: &ChatMessage) -> String {
    let mut text = if message.role == "event" {
        refact_llm::adapters::render_extra::render_event_message(message)
    } else {
        refact_core::edit_results::project_edit_result(message)
            .content
            .content_text_only()
    };
    if let Some(reasoning) = &message.reasoning_content {
        text.push_str(reasoning);
    }
    for call in message.tool_calls.iter().flatten() {
        text.push_str(&call.function.name);
        text.push_str(&call.function.arguments);
    }
    text
}

fn is_mandatory_control(message: &ChatMessage) -> bool {
    matches!(message.role.as_str(), "goal" | "plan")
        || refact_agentic::mode_transition::is_live_agents_snapshot(message)
        || message
            .extra
            .get("event")
            .and_then(|e| e.get("subkind"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|k| matches!(k, "plan_delta" | "goal_delta" | "goal_pursuit"))
}

pub(crate) fn token_cap_to_symbol_budget(
    messages: &[ChatMessage],
    cap_tokens: usize,
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
) -> usize {
    let (mut control_symbols, mut control_tokens) = (0usize, 0usize);
    let (mut symbols, mut tokens) = (0usize, 0usize);
    for message in messages {
        let text = message_text_for_units(message);
        let mut s = refact_agentic::mode_transition::message_symbols(message);
        if refact_agentic::mode_transition::is_live_agents_snapshot(message) {
            s = s.saturating_add(
                message
                    .extra
                    .get("event")
                    .map_or(0, |event| event.to_string().chars().count()),
            );
        }
        let t = crate::tokens::count_text_tokens(tokenizer.clone(), &text)
            .unwrap_or_else(|_| text.len() / 3 + 1);
        if is_mandatory_control(message) {
            control_symbols = control_symbols.saturating_add(s);
            control_tokens = control_tokens.saturating_add(t);
        } else {
            symbols = symbols.saturating_add(s);
            tokens = tokens.saturating_add(t);
        }
    }
    let Some(rest_tokens) = cap_tokens.checked_sub(control_tokens) else {
        return control_symbols;
    };
    let rest_symbols = if tokens == 0 {
        rest_tokens
    } else {
        ((rest_tokens as u128 * symbols as u128) / tokens as u128).min(usize::MAX as u128) as usize
    };
    control_symbols.saturating_add(rest_symbols.min(symbols.saturating_sub(1)))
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

fn notes_tokens(notes: &[ChatMessage], tokenizer: Option<Arc<tokenizers::Tokenizer>>) -> usize {
    notes
        .iter()
        .map(|note| {
            let text = format!(
                "{}{}",
                note.content.content_text_only(),
                serde_json::to_string(&note.extra).unwrap_or_default()
            );
            crate::tokens::count_text_tokens(tokenizer.clone(), &text)
                .unwrap_or_else(|_| text.len() / 3 + 1)
                .saturating_add(16)
        })
        .fold(0usize, usize::saturating_add)
}

fn raw_rebuild_input(messages: &[ChatMessage], explicit: bool) -> Result<Vec<ChatMessage>, String> {
    if explicit && requires_explicit_rebuild(messages) {
        legacy_rebuild_input(messages)
    } else {
        active_context(messages).map(|v| v.messages)
    }
    .map_err(|e| e.to_string())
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
pub(crate) fn emit_compression_skipped_status(
    session: &mut ChatSession,
    reason: CompressionReason,
) {
    if !compression_attempt_active(session) {
        status(session, CompressionPhase::Skipped, Some(reason));
    }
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
        let release = move |s: &mut ChatSession| {
            terminal_attempt(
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
    session: &mut ChatSession,
    attempt: u64,
    phase: CompressionPhase,
    reason: Option<CompressionReason>,
) -> Option<crate::chat::delivery::DeliveryDrainBatch> {
    if session.active_compression_attempt != Some(attempt) {
        return None;
    }
    status(session, phase, reason);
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
    messages: Vec<u8>,
    thread: Vec<u8>,
    task_goal: Vec<u8>,
    live_state: serde_json::Value,
    output_boost: Option<usize>,
}

impl RebuildSource {
    pub(crate) fn capture(session: &ChatSession) -> Result<Self, String> {
        Ok(Self {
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
        Self::capture(session).is_ok_and(|current| current == *self)
    }
}

async fn model_tokenizer(
    gcx: Arc<GlobalContext>,
    model: &str,
) -> Option<Arc<tokenizers::Tokenizer>> {
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .ok()?;
    let record = crate::caps::resolve_chat_model(caps.clone(), model).ok()?;
    crate::tokens::cached_tokenizer_for_caps(gcx, &record.base, &caps)
        .await
        .ok()
        .flatten()
}

fn estimated_tokens(
    messages: &[ChatMessage],
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
    fresh_usage: bool,
) -> usize {
    let Ok(visible) = crate::chat::linearize::apply_summarization_linearize(messages.to_vec())
    else {
        return usize::MAX;
    };
    let mut counts = HistoryTokenCounts::default();
    for message in &visible {
        counts.push(
            message_token_cost(message, &tokenizer),
            message.role == "system",
            reported_prompt_tokens(message),
        );
    }
    counts.history(fresh_usage)
}

#[derive(Clone, Copy, Default)]
struct MessageTokenCost {
    structural: usize,
    encoded: usize,
}

impl MessageTokenCost {
    fn add(&mut self, cost: Self) {
        self.structural = self.structural.saturating_add(cost.structural);
        self.encoded = self.encoded.saturating_add(cost.encoded);
    }

    fn total(self) -> usize {
        self.structural.max(self.encoded)
    }
}

#[derive(Clone, Copy, Default)]
struct HistoryTokenCounts {
    full: MessageTokenCost,
    first_system: Option<MessageTokenCost>,
    anchored: Option<(usize, MessageTokenCost)>,
}

impl HistoryTokenCounts {
    fn push(&mut self, cost: MessageTokenCost, is_system: bool, prompt_tokens: Option<usize>) {
        if is_system && self.first_system.is_none() {
            self.first_system = Some(cost);
        }
        self.full.add(cost);
        if let Some(prompt_tokens) = prompt_tokens {
            self.anchored = Some((prompt_tokens, MessageTokenCost::default()));
        }
        if let Some((_, tail)) = &mut self.anchored {
            tail.add(cost);
        }
    }

    fn history(self, fresh_usage: bool) -> usize {
        match self.anchored.filter(|_| fresh_usage) {
            Some((input, tail)) => input.saturating_add(tail.total()),
            None => self.full.total(),
        }
    }

    fn current_request(self, prefix: Option<(MessageTokenCost, usize)>, output: usize) -> usize {
        let mut messages = self.full;
        let tools = if let Some((system, tools)) = prefix {
            if let Some(existing) = self.first_system {
                messages.structural = messages.structural.saturating_sub(existing.structural);
                messages.encoded = messages.encoded.saturating_sub(existing.encoded);
            }
            messages.add(system);
            tools
        } else {
            0
        };
        messages
            .total()
            .saturating_add(tools)
            .saturating_add(output)
    }

    /// Fresh provider usage covers input the local estimate cannot see, such as preserved
    /// reasoning, so it can raise the estimate but never lowers it.
    fn next_request(
        self,
        prefix: Option<(MessageTokenCost, usize)>,
        output: usize,
        fresh_usage: bool,
    ) -> usize {
        let local = self.current_request(prefix, output);
        let Some((input, tail)) = self.anchored.filter(|_| fresh_usage) else {
            return local;
        };
        let mandatory = prefix.map_or(0, |(system, tools)| system.total().saturating_add(tools));
        input
            .max(mandatory)
            .saturating_add(tail.total())
            .saturating_add(output)
            .max(local)
    }
}

fn message_token_cost(
    message: &ChatMessage,
    tokenizer: &Option<Arc<tokenizers::Tokenizer>>,
) -> MessageTokenCost {
    request_message_token_cost(message, tokenizer, ImageTokenMode::default())
}

fn request_message_token_cost(
    message: &ChatMessage,
    tokenizer: &Option<Arc<tokenizers::Tokenizer>>,
    image_mode: ImageTokenMode,
) -> MessageTokenCost {
    let structural = refact_chat_history::trajectory_ops::approx_token_count_for_image_mode(
        std::slice::from_ref(message),
        image_mode,
    );
    let content = if message.role == "event" {
        crate::tokens::count_text_tokens(
            tokenizer.clone(),
            &refact_llm::adapters::render_extra::render_event_message(message),
        )
        .unwrap_or(0)
    } else {
        message
            .content
            .count_tokens(tokenizer.clone(), &None)
            .unwrap_or(0)
            .max(0) as usize
    };
    let calls = message
        .tool_calls
        .as_ref()
        .map(|calls| serde_json::to_string(calls).unwrap_or_default())
        .unwrap_or_default();
    let calls = crate::tokens::count_text_tokens(tokenizer.clone(), &calls)
        .unwrap_or_else(|_| calls.len() / 3 + 1);
    MessageTokenCost {
        structural,
        encoded: content.saturating_add(calls).saturating_add(8),
    }
}

struct MessageFingerprint(sha2::Sha256);

impl std::io::Write for MessageFingerprint {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn message_count_key(message: &ChatMessage) -> Option<[u8; 32]> {
    use crate::call_validation::ChatContent;
    use sha2::Digest;
    let mut digest = MessageFingerprint(sha2::Sha256::new());
    if let ChatContent::SimpleText(text) = &message.content {
        if !matches!(message.role.as_str(), "event" | "diff")
            && !(message.role == "tool" && message.extra.contains_key("edit_result"))
            && message.tool_calls.is_none()
            && message.thinking_blocks.is_none()
        {
            digest.0.update([0]);
            digest.0.update(text.as_bytes());
            return Some(digest.0.finalize().into());
        }
    }
    digest.0.update([1]);
    serde_json::to_writer(&mut digest, message).ok()?;
    Some(digest.0.finalize().into())
}

struct IncrementalHistory {
    revision: u64,
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
    image_mode: ImageTokenMode,
    counts: HistoryTokenCounts,
    costs: Vec<Option<([u8; 32], MessageTokenCost)>>,
    stored_len: usize,
}

impl IncrementalHistory {
    fn matches_budget(
        &self,
        tokenizer: &Option<Arc<tokenizers::Tokenizer>>,
        image_mode: ImageTokenMode,
    ) -> bool {
        self.image_mode == image_mode
            && match (&self.tokenizer, tokenizer) {
                (Some(cached), Some(current)) => Arc::ptr_eq(cached, current),
                (None, None) => true,
                _ => false,
            }
    }
}

struct HistoryCountEntry {
    session: std::sync::Weak<Mutex<ChatSession>>,
    history: Arc<IncrementalHistory>,
}

static HISTORY_COUNTS: std::sync::Mutex<Vec<HistoryCountEntry>> = std::sync::Mutex::new(Vec::new());

fn cached_history_counts(session: &Arc<Mutex<ChatSession>>) -> Option<Arc<IncrementalHistory>> {
    let weak = Arc::downgrade(session);
    let mut cache = HISTORY_COUNTS.lock().unwrap();
    cache.retain(|entry| entry.session.strong_count() != 0);
    let index = cache.iter().position(|entry| entry.session.ptr_eq(&weak))?;
    let entry = cache.remove(index);
    let history = entry.history.clone();
    cache.push(entry);
    Some(history)
}

fn cache_history_counts(session: &Arc<Mutex<ChatSession>>, history: Arc<IncrementalHistory>) {
    let weak = Arc::downgrade(session);
    let mut cache = HISTORY_COUNTS.lock().unwrap();
    cache.retain(|entry| entry.session.strong_count() != 0 && !entry.session.ptr_eq(&weak));
    if cache.len() >= 32 {
        cache.remove(0);
    }
    cache.push(HistoryCountEntry {
        session: weak,
        history,
    });
}

enum HistoryCountInput {
    Cached(Arc<IncrementalHistory>),
    Project {
        active_storage: Vec<ChatMessage>,
        previous: Option<Arc<IncrementalHistory>>,
        stored_len: usize,
    },
    Incremental(Vec<HistoryCountItem>),
}

struct HistoryCountItem {
    prompt_tokens: Option<usize>,
    is_system: bool,
    key: Option<[u8; 32]>,
    cost: Option<MessageTokenCost>,
    message: Option<ChatMessage>,
}

impl HistoryCountInput {
    fn prepare(
        messages: &[ChatMessage],
        revision: u64,
        previous: Option<Arc<IncrementalHistory>>,
        tokenizer: &Option<Arc<tokenizers::Tokenizer>>,
        image_mode: ImageTokenMode,
    ) -> Option<Self> {
        let previous = previous.filter(|entry| entry.matches_budget(tokenizer, image_mode));
        if let Some(entry) = previous
            .as_ref()
            .filter(|entry| entry.revision == revision && entry.stored_len == messages.len())
        {
            return Some(Self::Cached(entry.clone()));
        }
        if let Some(index) = messages.iter().rposition(|message| {
            message.extra.contains_key(COMPRESSION_REPORT_KEY)
                && !refact_core::active_context::is_static_compression_report(message)
                && (message.role == COMPRESSION_REPORT_KEY
                    || !refact_core::active_context::is_legacy_summary(message))
        }) {
            return Some(Self::Project {
                active_storage: messages[index..].to_vec(),
                previous,
                stored_len: messages.len(),
            });
        }
        if !matches!(active_context_mutable_start(messages), Ok(0)) {
            return None;
        }
        let mut items = Vec::with_capacity(messages.len());
        for (index, message) in messages.iter().enumerate() {
            if !refact_chat_history::linearize::reaches_wire(message) {
                items.push(HistoryCountItem {
                    prompt_tokens: None,
                    is_system: false,
                    key: None,
                    cost: None,
                    message: None,
                });
                continue;
            }
            let key = message_count_key(message);
            let cost = previous
                .as_ref()
                .and_then(|entry| entry.costs.get(index))
                .copied()
                .flatten()
                .filter(|(previous, _)| Some(*previous) == key)
                .map(|(_, cost)| cost);
            items.push(HistoryCountItem {
                prompt_tokens: reported_prompt_tokens(message),
                is_system: message.role == "system",
                key,
                cost,
                message: cost
                    .is_none()
                    .then(|| refact_core::edit_results::project_edit_result(message).into_owned()),
            });
        }
        Some(Self::Incremental(items))
    }

    fn count(
        self,
        revision: u64,
        tokenizer: Option<Arc<tokenizers::Tokenizer>>,
        image_mode: ImageTokenMode,
        mut encode: impl FnMut(&ChatMessage, &Option<Arc<tokenizers::Tokenizer>>) -> MessageTokenCost,
    ) -> Option<Arc<IncrementalHistory>> {
        let mut counts = HistoryTokenCounts::default();
        let (costs, stored_len) = match self {
            Self::Cached(entry) => return Some(entry),
            Self::Project {
                active_storage,
                previous,
                stored_len,
            } => {
                let visible =
                    crate::chat::linearize::apply_summarization_linearize(active_storage).ok()?;
                let costs = visible
                    .iter()
                    .enumerate()
                    .map(|(index, message)| {
                        let key = message_count_key(message);
                        let cost = previous
                            .as_ref()
                            .and_then(|entry| entry.costs.get(index))
                            .copied()
                            .flatten()
                            .filter(|(old, _)| Some(*old) == key)
                            .map(|(_, cost)| cost)
                            .unwrap_or_else(|| encode(message, &tokenizer));
                        counts.push(
                            cost,
                            message.role == "system",
                            reported_prompt_tokens(message),
                        );
                        key.map(|key| (key, cost))
                    })
                    .collect();
                (costs, stored_len)
            }
            Self::Incremental(items) => {
                let stored_len = items.len();
                (
                    items
                        .into_iter()
                        .map(|item| {
                            let cost = item.cost.or_else(|| {
                                item.message
                                    .as_ref()
                                    .map(|message| encode(message, &tokenizer))
                            })?;
                            counts.push(cost, item.is_system, item.prompt_tokens);
                            item.key.map(|key| (key, cost))
                        })
                        .collect(),
                    stored_len,
                )
            }
        };
        Some(Arc::new(IncrementalHistory {
            revision,
            tokenizer,
            image_mode,
            counts,
            costs,
            stored_len,
        }))
    }
}

pub(crate) fn reported_prompt_tokens(message: &ChatMessage) -> Option<usize> {
    if message.role != "assistant" {
        return None;
    }
    let usage = message.usage.as_ref()?;
    let input = usage
        .prompt_tokens
        .saturating_add(usage.cache_read_tokens.unwrap_or(0))
        .saturating_add(usage.cache_creation_tokens.unwrap_or(0));
    (input > 0).then_some(input)
}

fn fallback_message_token_bound(message: &ChatMessage) -> Option<usize> {
    if matches!(message.role.as_str(), "event" | "diff")
        || (message.role == "tool" && message.extra.contains_key("edit_result"))
    {
        return None;
    }
    use crate::call_validation::{ChatContent, ChatToolCall, ChatToolFunction};
    let (mut structural_bytes, content_tokens) = match &message.content {
        ChatContent::SimpleText(text) => (text.len(), text.len() / 3 + 1),
        ChatContent::ContextFiles(files) => {
            files
                .iter()
                .try_fold((0usize, 0usize), |(bytes, tokens), file| {
                    let len = file.file_content.len();
                    Some((bytes.checked_add(len)?, tokens.checked_add(len / 3 + 1)?))
                })?
        }
        ChatContent::Multimodal(_) => return None,
    };
    i32::try_from(content_tokens).ok()?;
    let mut calls_json_bytes = 0usize;
    if let Some(calls) = &message.tool_calls {
        calls_json_bytes = 2; // Array brackets.
        for call in calls {
            let ChatToolCall {
                id,
                index: _,
                function:
                    ChatToolFunction {
                        arguments,
                        name,
                    },
                tool_type,
                extra_content,
                started_at_ms: _,
                completed_at_ms: _,
            } = call;
            if extra_content.is_some() {
                return None;
            }
            structural_bytes = structural_bytes
                .checked_add(name.len())?
                .checked_add(arguments.len())?;
            let strings = id
                .len()
                .checked_add(name.len())?
                .checked_add(arguments.len())?
                .checked_add(tool_type.len())?;
            // JSON escaping can take six bytes per input byte. Allow 256 more for keys,
            // punctuation (including the separator), and the three optional integers.
            calls_json_bytes = calls_json_bytes
                .checked_add(strings.checked_mul(6)?)?
                .checked_add(256)?;
        }
    }
    for block in message.thinking_blocks.iter().flatten() {
        structural_bytes = structural_bytes.checked_add(
            block
                .get("thinking")
                .and_then(serde_json::Value::as_str)
                .map_or(64, str::len),
        )?;
    }
    // Match the two additive arms of estimated_tokens. The fallback for call JSON
    // is <= bytes / 3 + 1; the structural estimate adds ten tokens per message.
    let structural = structural_bytes / 4 + 10;
    let counted = content_tokens
        .checked_add(calls_json_bytes / 3 + 1)?
        .checked_add(8)?;
    Some(structural.max(counted))
}

fn auto_compaction_token_upper_bound(
    stored: &[ChatMessage],
    tokenizer: Option<&tokenizers::Tokenizer>,
    fresh_usage: bool,
) -> Option<usize> {
    // A custom tokenizer can expand input (normalization, pre-tokenization, etc.).
    // Raw storage can also expand on reconstruction; only bound the ordinary view.
    if tokenizer.is_some()
        || stored
            .iter()
            .any(|m| m.extra.contains_key(COMPRESSION_REPORT_KEY))
        || !matches!(active_context_mutable_start(stored), Ok(0))
    {
        return None;
    }
    let mut bound = 0usize;
    for message in stored.iter().rev() {
        if !refact_chat_history::linearize::reaches_wire(message) {
            continue;
        }
        bound = bound.checked_add(fallback_message_token_bound(message)?)?;
        if fresh_usage {
            if let Some(input) = reported_prompt_tokens(message) {
                return input.checked_add(bound);
            }
        }
    }
    Some(bound)
}

#[cfg(test)]
fn proven_below_auto_cap(
    messages: &[ChatMessage],
    tokenizer: Option<&tokenizers::Tokenizer>,
    fresh_usage: bool,
    cap: usize,
) -> bool {
    auto_compaction_token_upper_bound(messages, tokenizer, fresh_usage)
        .is_some_and(|bound| bound < cap)
}

fn at_auto_cap(used: usize, cap: usize) -> bool {
    cap > 0 && used >= cap
}

fn fallback_proves_below_budget(stored: &[ChatMessage], fresh_usage: bool, budget: usize) -> bool {
    let below = |fresh| {
        auto_compaction_token_upper_bound(stored, None, fresh).is_some_and(|bound| bound < budget)
    };
    below(false) && (!fresh_usage || below(true))
}

/// A prefix can budget the next request only when both mandatory parts are present
/// and the canonical tools are the array the wire adapters serialize.
fn budget_prefix_is_usable(prefix: &refact_chat_api::FrozenRequestPrefix) -> bool {
    prefix.schema_version == 1
        && crate::chat::trajectories::frozen_prefix_is_complete(prefix)
        && prefix
            .tools_canonical
            .as_ref()
            .is_some_and(serde_json::Value::is_array)
}

/// A snapshot-only evaluator: never generates prompts, runs tools, or mutates a session.
/// Missing mandatory request components are an unavailable estimate, not zero tokens.
fn mandatory_request_tokens(
    thread: &ThreadParams,
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
) -> Result<usize, String> {
    let (system, tools) = frozen_request_parts(thread)?;
    let serialized = serde_json::to_string(tools).map_err(|e| e.to_string())?;
    let system = crate::tokens::count_text_tokens(tokenizer.clone(), system)?;
    Ok(system.saturating_add(tool_request_tokens(&serialized, tokenizer)?))
}

fn frozen_request_parts(thread: &ThreadParams) -> Result<(&str, &[serde_json::Value]), String> {
    let prefix = thread
        .frozen_request_prefix
        .as_ref()
        .filter(|p| p.schema_version == 1)
        .ok_or("Next-request budget unavailable: no frozen request prefix")?;
    if !budget_prefix_is_usable(prefix) {
        return Err("Next-request budget unavailable: incomplete frozen request prefix".into());
    }
    let system = prefix
        .system_prompt
        .as_ref()
        .ok_or("Next-request budget unavailable: missing system prompt")?;
    let tools = prefix
        .tools_canonical
        .as_ref()
        .and_then(serde_json::Value::as_array)
        .ok_or("Next-request budget unavailable: missing canonical tools")?;
    Ok((system, tools))
}

fn frozen_request_cost(
    thread: &ThreadParams,
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
) -> Result<(MessageTokenCost, usize), String> {
    let (system, tools) = frozen_request_parts(thread)?;
    let system = message_token_cost(
        &ChatMessage::new("system".into(), system.into()),
        &tokenizer,
    );
    let tools = if tools.is_empty() {
        0
    } else {
        let serialized = serde_json::to_string(tools).map_err(|e| e.to_string())?;
        tool_request_tokens(&serialized, tokenizer)?
    };
    Ok((system, tools))
}

fn tool_request_tokens(
    serialized: &str,
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
) -> Result<usize, String> {
    Ok(crate::tokens::count_text_tokens(tokenizer, serialized)?.saturating_add(1024))
}

pub(super) fn estimate_request_input_tokens(
    messages: &[ChatMessage],
    tools: &[serde_json::Value],
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
    image_token_mode: ImageTokenMode,
) -> Result<usize, String> {
    let mut counts = MessageTokenCost::default();
    for message in messages {
        counts.add(request_message_token_cost(
            message,
            &tokenizer,
            image_token_mode,
        ));
    }
    let tool_tokens = if tools.is_empty() {
        0
    } else {
        tool_request_tokens(
            &serde_json::to_string(tools).map_err(|e| e.to_string())?,
            tokenizer,
        )?
    };
    Ok(counts.total().saturating_add(tool_tokens))
}

fn compression_output_reserve(desired: usize, context_window: usize, mandatory: usize) -> usize {
    desired.min((context_window.saturating_sub(mandatory) / 2).max(1))
}

fn payload_request_cap(
    thread: &ThreadParams,
    n_ctx: usize,
    output_reserve: usize,
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
) -> Result<usize, String> {
    let mandatory = mandatory_request_tokens(thread, tokenizer)?;
    let window = super::prepare::effective_context_window(n_ctx, thread.context_tokens_cap);
    window
        .checked_sub(mandatory)
        .and_then(|room| {
            room.checked_sub(compression_output_reserve(
                output_reserve,
                window,
                mandatory,
            ))
        })
        .filter(|v| *v > 0)
        .ok_or_else(|| "Mandatory system/tools and output reserve exceed request cap".into())
}

fn validate_output(
    source: &[ChatMessage],
    output: &[ChatMessage],
    cap: usize,
    tokenizer: Option<Arc<tokenizers::Tokenizer>>,
) -> Result<ReconstructionMetrics, String> {
    if !output
        .iter()
        .any(|m| !m.content.content_text_only().trim().is_empty())
        || pending_tools(output)
    {
        return Err("Reconstruction produced no useful completed context".into());
    }
    let before = estimated_tokens(source, tokenizer.clone(), false);
    let after = estimated_tokens(output, tokenizer, false);
    if before == usize::MAX || after == usize::MAX || after >= before || after > cap {
        return Err(format!(
            "Reconstruction must be smaller and fit request cap (before={before}, after={after}, cap={cap})"
        ));
    }
    Ok(ReconstructionMetrics {
        messages_before: source.len(),
        messages_after: output.len(),
        tokens_before: before,
        tokens_after: after,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReconstructionMetrics {
    messages_before: usize,
    messages_after: usize,
    tokens_before: usize,
    tokens_after: usize,
}

impl ReconstructionMetrics {
    fn to_json(self) -> serde_json::Value {
        let saved = self.tokens_before.saturating_sub(self.tokens_after);
        let reduction_percent = if self.tokens_before == 0 {
            0
        } else {
            saved.saturating_mul(100) / self.tokens_before
        };
        serde_json::json!({
            "messages_before": self.messages_before,
            "messages_after": self.messages_after,
            "tokens_before": self.tokens_before,
            "tokens_after": self.tokens_after,
            "estimated_tokens_saved": saved,
            "reduction_percent": reduction_percent,
        })
    }
}

fn commit_report(
    session: &mut ChatSession,
    mut report: ChatMessage,
    source: &RebuildSource,
    attempt: u64,
    abort: &AtomicBool,
) -> Result<(), String> {
    if session.active_compression_attempt != Some(attempt)
        || !explicit_context_ready(session)
        || abort.load(Ordering::SeqCst)
        || !source.matches(session)
    {
        return Err(SKIP_SESSION_CHANGED.into());
    }
    let version = session.trajectory_version.saturating_add(1);
    let mut snapshot = crate::chat::trajectories::trajectory_snapshot_from_session(session);
    let live_ids = live_tool_call_ids(session);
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
) -> Result<(String, usize), String> {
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
    let record = crate::caps::resolve_chat_model(caps.clone(), model).map_err(|e| e.to_string())?;
    Ok((model.to_string(), record.base.n_ctx))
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
    let input = raw_rebuild_input(messages, true);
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
        Ok((model, n_ctx)) => {
            preview.resolved_model = Some(model);
            preview.context_window = Some(n_ctx);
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
    rebuild_session_checked(gcx, session_arc, request, expected_version, explicit, None).await
}

struct AutoBudgetFence {
    thread: serde_json::Value,
    provider_usage_fresh: bool,
    output_boost: Option<usize>,
}

impl AutoBudgetFence {
    fn matches(&self, session: &ChatSession) -> bool {
        let mut effective = session.effective_thread();
        effective.model = super::generation::effective_generation_model(
            &effective.model,
            session.active_command.model_override.as_deref(),
        )
        .to_owned();
        session.provider_usage_fresh() == self.provider_usage_fresh
            && session.pending_max_new_tokens_boost == self.output_boost
            && serde_json::to_value(&effective).is_ok_and(|thread| thread == self.thread)
    }
}

async fn rebuild_session_checked(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<Mutex<ChatSession>>,
    request: PendingContextRebuild,
    expected_version: Option<u64>,
    explicit: bool,
    budget_fence: Option<AutoBudgetFence>,
) -> Result<(), String> {
    let mut guard = None;
    let result = rebuild_session_reserved(
        gcx.clone(),
        session_arc,
        request,
        expected_version,
        explicit,
        budget_fence.as_ref(),
        &mut guard,
    )
    .await;
    if let Some(mut guard) = guard.take() {
        let batch = {
            let mut session = session_arc.lock().await;
            terminal_attempt(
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

const REBUILD_OMITTED_OUTPUT: &str = "[Tool output omitted to fit reconstruction context.]";

fn drop_largest_rebuild_artifact(messages: &mut Vec<ChatMessage>) -> bool {
    use refact_core::chat_types::ChatContent;

    let mut largest = None;
    for (index, message) in messages.iter().enumerate() {
        if !matches!(message.role.as_str(), "tool" | "diff" | "context_file")
            || message.preserve == Some(true)
            || message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
            || message.extra.contains_key(ABANDONED_RESULT_EXTRA)
            || refact_chat_api::diagnostics::is_never_model_visible(message)
        {
            continue;
        }
        let mut consider = |file_index, bytes, whole_message| {
            let min_bytes = if whole_message && !message.tool_call_id.is_empty() {
                REBUILD_OMITTED_OUTPUT.len()
            } else if whole_message && messages.len() == 1 {
                return;
            } else {
                0
            };
            if bytes > min_bytes && largest.is_none_or(|(_, _, best)| bytes > best) {
                largest = Some((index, file_index, bytes));
            }
        };
        let visible = refact_core::edit_results::project_edit_result(message);
        match &visible.content {
            ChatContent::SimpleText(text) => consider(None, text.len(), true),
            ChatContent::Multimodal(elements) => consider(
                None,
                elements.iter().map(|element| element.m_content.len()).sum(),
                true,
            ),
            ChatContent::ContextFiles(files) => {
                for (file_index, file) in files.iter().enumerate() {
                    consider(
                        Some(file_index),
                        file.file_name.len() + file.file_content.len(),
                        files.len() == 1,
                    );
                }
            }
        }
    }
    let Some((index, file_index, _)) = largest else {
        return false;
    };
    let message = &mut messages[index];
    if let (Some(file_index), ChatContent::ContextFiles(files)) = (file_index, &mut message.content)
    {
        if files.len() > 1 {
            files.remove(file_index);
            return true;
        }
    }
    if message.tool_call_id.is_empty() {
        messages.remove(index);
    } else {
        message.role = "tool".into();
        message.content = ChatContent::SimpleText(REBUILD_OMITTED_OUTPUT.into());
        message.extra.remove("edit_result");
    }
    true
}

async fn retry_reconstruction_input<T, F>(
    messages: Vec<ChatMessage>,
    abort: &AtomicBool,
    abort_token: &tokio_util::sync::CancellationToken,
    mut reconstruct: impl FnMut(Arc<Vec<ChatMessage>>) -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, ReconstructionFailure>> + Send,
{
    let cancelled = || abort.load(Ordering::SeqCst) || abort_token.is_cancelled();
    let mut messages = Arc::new(messages);
    loop {
        if cancelled() {
            return Err(SKIP_CANCELLED.into());
        }
        let outcome = reconstruct(messages.clone()).await;
        if cancelled() {
            return Err(SKIP_CANCELLED.into());
        }
        if outcome
            .as_ref()
            .is_err_and(|err| err.context_rejected)
            && drop_largest_rebuild_artifact(Arc::make_mut(&mut messages))
        {
            continue;
        }
        return outcome.map_err(|err| err.message);
    }
}

async fn rebuild_session_reserved(
    gcx: Arc<GlobalContext>,
    session_arc: &Arc<Mutex<ChatSession>>,
    request: PendingContextRebuild,
    expected_version: Option<u64>,
    explicit: bool,
    budget_fence: Option<&AutoBudgetFence>,
    guard: &mut Option<AttemptGuard>,
) -> Result<(), String> {
    crate::tasks::goal::hydrate_session_task_goal(gcx.clone(), session_arc).await?;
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
        if !(if explicit {
            explicit_context_ready(&session)
        } else {
            idle(&session)
        }) || compression_attempt_active(&session)
        {
            return Err(SKIP_NOT_IDLE.into());
        }
        if !explicit && requires_explicit_rebuild(&session.messages) {
            return Err("Legacy context requires an explicit rebuild".into());
        }
        let messages = raw_rebuild_input(&session.messages, explicit)?;
        let (messages, abandoned) =
            normalize_rebuild_input(&messages, &live_tool_call_ids(&session));
        let (mut messages, _) = split_live_suffix(&messages, &live_tool_call_ids(&session));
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
            messages.extend(session.try_accepted_control_projection()?.messages);
        }
        let (normalized, _) = normalize_rebuild_input(&messages, &live_tool_call_ids(&session));
        if messages.is_empty() || pending_tools(&normalized) {
            return Err(SKIP_PENDING_TOOLS.into());
        }
        if !explicit && session.last_rebuild_attempt_version == Some(session.trajectory_version) {
            return Err(SKIP_ALREADY_ATTEMPTED.into());
        }
        let source = RebuildSource::capture(&session)?;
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
        thread,
        version,
        catalog,
        messages_before,
        output_boost,
    ) = {
        let mut session = session_arc.lock().await;
        if session.active_compression_attempt != Some(attempt)
            || abort.load(Ordering::SeqCst)
            || !(if explicit {
                explicit_context_ready(&session)
            } else {
                idle(&session)
            })
            || !source.matches(&session)
        {
            return Err(SKIP_CHANGED_DURING_HOOK.into());
        }
        if session.pending_mode_handoff.is_some() || session.pending_context_rebuild.is_some() {
            return Err(SKIP_OTHER_PENDING.into());
        }
        let raw = hook_messages;
        let (normalized, abandoned) = normalize_rebuild_input(&raw, &live_tool_call_ids(&session));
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
            session.thread.clone(),
            session.trajectory_version,
            session.tool_catalog.clone(),
            messages_before,
            session.pending_max_new_tokens_boost.unwrap_or(0),
        )
    };
    let (target_model, n_ctx) = resolve_model(gcx.clone(), &thread, None).await?;
    let tokenizer = model_tokenizer(gcx.clone(), &target_model).await;
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| e.message)?;
    let record =
        crate::caps::resolve_chat_model(caps.clone(), &target_model).map_err(|e| e.to_string())?;
    let request_window = super::prepare::effective_context_window(n_ctx, thread.context_tokens_cap);
    let requested = super::prepare::sampling_parameters_for_thread(
        &caps.user_defaults,
        &caps.defaults,
        &thread,
        &target_model,
    )
    .max_new_tokens;
    let output_reserve = super::prepare::requested_output_tokens(
        requested.max(output_boost),
        &record,
        request_window,
    );
    // Rebuild clears the persisted prefix. Prepare a local-only replacement when
    // absent or incomplete (first-use, legacy, and repaired transition chats),
    // using the reserved catalog.
    let mut budget_thread = thread.clone();
    if !budget_thread
        .frozen_request_prefix
        .as_ref()
        .is_some_and(budget_prefix_is_usable)
    {
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let scope = thread
            .worktree
            .as_ref()
            .map(|w| w.root.to_string_lossy().into_owned());
        let tools = match catalog {
            Some(catalog) => catalog.index.tools.clone(),
            None => app
                .tool_registry
                .get_tools_index_for_mode_and_scope(
                    &thread.mode,
                    Some(&record.base.id),
                    scope.as_deref(),
                )
                .await
                .tools
                .clone(),
        };
        let canonical = crate::chat::prepare::build_canonical_openai_tools(
            gcx.clone(),
            &tools,
            record.supports_strict_tools,
            record.supports_tools,
        )
        .await;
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
        // Do not call the preamble mixer: task briefing can run another LLM.
        let preamble = if let Some(system) = messages.iter().find(|m| m.role == "system") {
            system.content.content_text_only()
        } else {
            let base = crate::chat::prompts::get_mode_system_prompt(
                app.clone(),
                &thread.mode,
                Some(&target_model),
            )
            .await;
            crate::chat::prompts::system_prompt_add_extra_instructions(
                app,
                base,
                tools.iter().map(|t| t.name.clone()).collect(),
                &meta,
                &thread.task_meta,
                &thread.mode,
            )
            .await
        };
        budget_thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: String::new(),
            system_prompt: Some(preamble),
            tools_canonical: Some(serde_json::Value::Array(canonical.tools)),
        });
    }
    let request_cap = payload_request_cap(
        &budget_thread,
        request_window,
        output_reserve,
        tokenizer.clone(),
    )?;
    let live_agents =
        crate::agents::compression_context::collect_live_agents(gcx.clone(), &thread.id).await?;
    let rebuild_input = crate::agentic::mode_transition::replace_live_agents_context(
        &rebuild_input,
        live_agents.to_message(),
    );
    let notes = rebuild_notes(&rebuild_input, &abandoned);
    let live_tail = {
        let session = session_arc.lock().await;
        let active = raw_rebuild_input(&session.messages, explicit)?;
        split_live_suffix(&active, &live_tool_call_ids(&session)).1
    };
    let tail_tokens = if live_tail.is_empty() {
        0
    } else {
        estimated_tokens(&live_tail, tokenizer.clone(), false)
    };
    let request_cap = request_cap
        .checked_sub(tail_tokens)
        .filter(|cap| *cap > 0)
        .ok_or("Live tool context exceeds request cap")?;
    let builder_cap = request_cap
        .checked_sub(notes_tokens(&notes, tokenizer.clone()))
        .filter(|cap| *cap > 0)
        .ok_or("Abandoned-call notice exceeds the request cap")?;
    let outcome =
        retry_reconstruction_input(rebuild_input, &abort, &abort_token, |rebuild_input| {
            let target_budget_symbols =
                token_cap_to_symbol_budget(&rebuild_input, builder_cap, tokenizer.clone());
            let gcx = gcx.clone();
            let model_override = request.model.clone();
            let abort_flag = Some(abort.clone());
            let abort_token = Some(abort_token.clone());
            let thread = &thread;
            async move {
                crate::agentic::mode_transition::reconstruct_context_with_failure(
                    gcx,
                    crate::agentic::mode_transition::ReconstructionRequest {
                        messages: &rebuild_input,
                        target_mode: &thread.mode,
                        target_mode_description:
                            "Continue the current conversation in the same mode",
                        parent_chat_id: Some(&thread.id),
                        model_override,
                        chat_model: Some(thread.model.clone()),
                        abort_flag,
                        abort_token,
                        hints: None,
                        target_budget_symbols: Some(target_budget_symbols),
                        preserve_goal_messages: true,
                        live_agents_scope: Some(&thread.id),
                    },
                )
                .await
            }
        })
        .await?;
    let output = with_abandoned_notes(outcome.messages, notes);
    let metrics = validate_output(&messages, &output, request_cap, tokenizer)?;
    let report = make_reconstruction_report(
        output,
        ReconstructionMetadata {
            source_version: Some(version),
            model: Some(outcome.model),
            trigger: Some(request.trigger.clone()),
            from_mode: Some(thread.mode.clone()),
            to_mode: Some(thread.mode.clone()),
            metrics: Some(metrics.to_json()),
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
    .map_err(|e| e.to_string());
    let report = report?;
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
    .await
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
            live_tool_call_ids(&s),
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
impl CompactionOutcome {
    pub fn applied(self) -> bool {
        self == Self::Applied
    }
}

pub async fn apply_context_rebuild_with_reason(
    gcx: Arc<GlobalContext>,
    session: &Arc<Mutex<ChatSession>>,
    thread: &ThreadParams,
    force: bool,
    _reason: Option<CompressionReason>,
) -> CompactionOutcome {
    if !thread.auto_compact_enabled_effective() {
        return CompactionOutcome::NothingToCompact;
    }
    let (expected_version, budget_fence) = if force {
        (None, None)
    } else {
        let Ok(caps) =
            crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0).await
        else {
            return CompactionOutcome::NothingToCompact;
        };
        let Ok(record) = crate::caps::resolve_chat_model(caps.clone(), &thread.model) else {
            return CompactionOutcome::NothingToCompact;
        };
        let tokenizer = crate::tokens::cached_tokenizer_for_caps(gcx.clone(), &record.base, &caps)
            .await
            .ok()
            .flatten();
        let n_ctx = if record.base.n_ctx > 0 {
            record.base.n_ctx
        } else {
            super::config::tokens().default_n_ctx
        };
        let cap = thread.effective_auto_compression_cap(n_ctx);
        let fallback_mandatory = tokenizer
            .is_none()
            .then(|| frozen_request_cost(thread, None).ok())
            .flatten();
        let Ok(checked_thread) = serde_json::to_value(thread) else {
            return CompactionOutcome::NothingToCompact;
        };
        let previous = cached_history_counts(session);
        let image_mode = record.base.image_token_mode;
        let (input, fence, output, boosted_output, version) = {
            let s = session.lock().await;
            let fence = AutoBudgetFence {
                thread: checked_thread,
                provider_usage_fresh: s.provider_usage_fresh(),
                output_boost: s.pending_max_new_tokens_boost,
            };
            if !idle(&s)
                || s.last_rebuild_attempt_version == Some(s.trajectory_version)
                || !fence.matches(&s)
            {
                return CompactionOutcome::NothingToCompact;
            }
            let requested = super::prepare::sampling_parameters_for_thread(
                &caps.user_defaults,
                &caps.defaults,
                thread,
                &record.base.id,
            )
            .max_new_tokens;
            let request_window =
                super::prepare::effective_context_window(n_ctx, thread.context_tokens_cap);
            let output =
                super::prepare::requested_output_tokens(requested, &record, request_window);
            let boosted_output = super::prepare::requested_output_tokens(
                requested.max(s.pending_max_new_tokens_boost.unwrap_or(0)),
                &record,
                request_window,
            );
            if let Some((system, tools)) = fallback_mandatory {
                let mandatory = system.total().saturating_add(tools);
                let reserve = compression_output_reserve(boosted_output, cap, mandatory);
                let budget = cap.saturating_sub(mandatory.saturating_add(reserve));
                if fallback_proves_below_budget(&s.messages, s.provider_usage_fresh(), budget) {
                    return CompactionOutcome::NothingToCompact;
                }
            }
            let Some(input) = HistoryCountInput::prepare(
                &s.messages,
                s.trajectory_version,
                previous,
                &tokenizer,
                image_mode,
            ) else {
                return CompactionOutcome::NothingToCompact;
            };
            (input, fence, output, boosted_output, s.trajectory_version)
        };
        let (history, prefix) = {
            let tokenizer = tokenizer.clone();
            let budget_thread = ThreadParams {
                frozen_request_prefix: thread.frozen_request_prefix.clone(),
                ..Default::default()
            };
            let Ok(result) = tokio::task::spawn_blocking(move || {
                let history = input.count(
                    version,
                    tokenizer.clone(),
                    image_mode,
                    |message, tokenizer| request_message_token_cost(message, tokenizer, image_mode),
                );
                let prefix = frozen_request_cost(&budget_thread, tokenizer).ok();
                (history, prefix)
            })
            .await
            else {
                return CompactionOutcome::NothingToCompact;
            };
            result
        };
        let Some(history) = history else {
            return CompactionOutcome::NothingToCompact;
        };
        {
            let mut s = session.lock().await;
            if !idle(&s)
                || s.trajectory_version != version
                || !fence.matches(&s)
                || s.last_rebuild_attempt_version == Some(version)
            {
                return CompactionOutcome::NothingToCompact;
            }
            cache_history_counts(session, history.clone());
            let mandatory =
                prefix.map_or(0, |(system, tools)| system.total().saturating_add(tools));
            let fresh_usage = fence.provider_usage_fresh;
            let used = |desired: usize| {
                let reserve = compression_output_reserve(desired, cap, mandatory);
                history.counts.next_request(prefix, reserve, fresh_usage)
            };
            if !at_auto_cap(used(output), cap) {
                if boosted_output > output && at_auto_cap(used(boosted_output), cap) {
                    s.pending_max_new_tokens_boost = None;
                }
                return CompactionOutcome::NothingToCompact;
            }
        }
        (Some(version), Some(fence))
    };
    match rebuild_session_checked(
        gcx,
        session,
        PendingContextRebuild {
            model: None,
            trigger: if force { "overflow" } else { "automatic" }.into(),
        },
        expected_version,
        false,
        budget_fence,
    )
    .await
    {
        Ok(()) => CompactionOutcome::Applied,
        Err(e) => record_rebuild_failure(&mut *session.lock().await, &e),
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
        let reason = if e == SKIP_PENDING_TOOLS {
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
    async fn reconstruction_retry_drops_largest_artifacts_without_touching_archive_or_live_tail() {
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
        retry_reconstruction_input(
            input,
            &AtomicBool::new(false),
            &tokio_util::sync::CancellationToken::new(),
            |messages| {
                attempts += 1;
                assert_eq!(messages[0].content, user.content);
                assert_eq!(messages.last().unwrap().content, protected.content);
                assert!(!pending_tools(&messages));
                assert_eq!(messages[2].message_id, "old-result");
                assert_eq!(messages[2].tool_call_id, "old-call");
                assert_eq!(messages[2].tool_failed, Some(false));
                std::future::ready(match attempts {
                    1 => {
                        assert_eq!(messages.len(), 5);
                        assert_eq!(messages[2].content.content_text_only().len(), 1024);
                        Err(ReconstructionFailure {
                            message: "HTTP 413 Payload Too Large".into(),
                            context_rejected: true,
                        })
                    }
                    2 => {
                        assert_eq!(messages.len(), 4);
                        assert_eq!(messages[2].content.content_text_only().len(), 1024);
                        Err(ReconstructionFailure {
                            message: "Fallback model is not available".into(),
                            context_rejected: true,
                        })
                    }
                    3 => {
                        assert_eq!(messages.len(), 4);
                        assert_eq!(messages[2].content.content_text_only(), REBUILD_OMITTED_OUTPUT);
                        Ok(())
                    }
                    _ => panic!("unexpected reconstruction attempt"),
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(serde_json::to_value(&archive).unwrap(), archive_before);
        assert_eq!(
            serde_json::to_value(&live_tail).unwrap(),
            serde_json::to_value(&archive[5..]).unwrap(),
        );
    }

    #[test]
    fn reconstruction_retry_prunes_individual_files_in_a_linked_group() {
        use refact_core::chat_types::{ChatContent, ContextFile};

        let file = |name: &str, bytes: usize| -> ContextFile {
            serde_json::from_value(serde_json::json!({
                "file_name": name, "file_content": "x".repeat(bytes), "line1": 1, "line2": 1,
            }))
            .unwrap()
        };
        let mut linked = ChatMessage::new("context_file".into(), String::new());
        linked.tool_call_id = "read-files".into();
        linked.content = ChatContent::ContextFiles(vec![file("small", 512), file("large", 2048)]);
        let other = ChatMessage::new("tool".into(), "y".repeat(1024));
        let mut messages = vec![linked, other];

        assert!(drop_largest_rebuild_artifact(&mut messages));
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].content,
            ChatContent::ContextFiles(vec![file("small", 512)])
        );
        assert_eq!(messages[0].tool_call_id, "read-files");
        assert!(drop_largest_rebuild_artifact(&mut messages));
        assert_eq!(messages.len(), 1);
        assert!(drop_largest_rebuild_artifact(&mut messages));
        assert_eq!(messages[0].role, "tool");
        assert_eq!(messages[0].tool_call_id, "read-files");
        assert_eq!(
            messages[0].content.content_text_only(),
            REBUILD_OMITTED_OUTPUT
        );
        assert!(!drop_largest_rebuild_artifact(&mut messages));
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
                |messages| {
                    assert_eq!(messages.len(), 2 - attempts);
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
    fn unavailable_legacy_estimate_is_not_zero_or_a_successful_fit() {
        let mut legacy = ChatMessage::new("assistant".into(), "legacy".into());
        legacy.summarized_range = Some((0, 0));
        assert_eq!(estimated_tokens(&[legacy.clone()], None, false), usize::MAX);
        assert!(validate_output(
            &[legacy],
            &[ChatMessage::new("user".into(), "x".into())],
            usize::MAX,
            None
        )
        .is_err());
    }

    #[test]
    fn smaller_output_cannot_hide_mandatory_prefix_or_missing_budget() {
        let s = ChatSession::new("budget".into());
        let mut thread = s.thread.clone();
        assert!(payload_request_cap(&thread, 4096, 512, None).is_err());
        thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: String::new(),
            system_prompt: Some("system".repeat(2000)),
            tools_canonical: Some(serde_json::json!([])),
        });
        assert!(payload_request_cap(&thread, 4096, 512, None).is_err());
        thread.frozen_request_prefix.as_mut().unwrap().system_prompt = Some("system".into());
        let cap = payload_request_cap(&thread, 4096, 512, None).unwrap();
        let source = vec![ChatMessage::new("user".into(), "x".repeat(24000))];
        let output = vec![ChatMessage::new("user".into(), "x".repeat(9000))];
        assert!(validate_output(&source, &output, 4096, None).is_ok());
        assert!(validate_output(&source, &output, cap, None).is_err());
    }

    #[test]
    fn compression_does_not_reserve_the_inherited_grok_output_ceiling() {
        let mut thread = ThreadParams::default();
        thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            system_prompt: Some("prompt ".repeat(5_000)),
            tools_canonical: Some(serde_json::json!([{"description": "tool ".repeat(6_000)}])),
            ..Default::default()
        });
        let model = crate::caps::ChatModelRecord {
            max_output_tokens: Some(500_000),
            ..Default::default()
        };
        let window = 256_000;
        let mandatory = mandatory_request_tokens(&thread, None).unwrap();
        let automatic = super::super::prepare::requested_output_tokens(0, &model, window);
        assert_eq!(automatic, super::super::prepare::DEFAULT_OUTPUT_TOKENS);
        assert_eq!(
            payload_request_cap(&thread, window, automatic, None),
            Ok(window - mandatory - automatic)
        );
        assert_eq!(
            payload_request_cap(&thread, window, 8192, None),
            Ok(window - mandatory - 8192)
        );
        let room = window - mandatory;
        for desired in [room - 1, room, room + 1, 500_000] {
            assert_eq!(
                payload_request_cap(&thread, window, desired, None),
                Ok(room - room / 2)
            );
        }
    }

    #[test]
    fn incomplete_frozen_prefix_is_an_unavailable_budget_not_a_missing_prompt() {
        let s = ChatSession::new("incomplete-prefix".into());
        let mut thread = s.thread.clone();
        thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: String::new(),
            system_prompt: None,
            tools_canonical: Some(serde_json::json!([])),
        });
        let error = payload_request_cap(&thread, 4096, 512, None).unwrap_err();
        assert!(
            error.contains("incomplete frozen request prefix"),
            "{error}"
        );
        thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: String::new(),
            system_prompt: Some("system".into()),
            tools_canonical: None,
        });
        let error = payload_request_cap(&thread, 4096, 512, None).unwrap_err();
        assert!(
            error.contains("incomplete frozen request prefix"),
            "{error}"
        );
        assert!(!crate::chat::trajectories::frozen_prefix_is_complete(
            thread.frozen_request_prefix.as_ref().unwrap()
        ));
        thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: String::new(),
            system_prompt: Some("system".into()),
            tools_canonical: Some(serde_json::json!({})),
        });
        let error = payload_request_cap(&thread, 4096, 512, None).unwrap_err();
        assert!(
            error.contains("incomplete frozen request prefix"),
            "{error}"
        );
        assert!(!budget_prefix_is_usable(
            thread.frozen_request_prefix.as_ref().unwrap()
        ));
        thread
            .frozen_request_prefix
            .as_mut()
            .unwrap()
            .tools_canonical = Some(serde_json::json!([]));
        assert!(budget_prefix_is_usable(
            thread.frozen_request_prefix.as_ref().unwrap()
        ));
        assert!(payload_request_cap(&thread, 4096, 512, None).is_ok());
    }

    #[test]
    fn auto_compaction_uses_current_history_even_when_provider_usage_is_below_cap() {
        let system = ChatMessage::new("system".into(), "s".repeat(120_000));
        let user = ChatMessage::new("user".into(), "u".repeat(400_000));
        let mut answer = ChatMessage::new("assistant".into(), "answer".into());
        answer.usage = Some(crate::call_validation::ChatUsage {
            prompt_tokens: 1_592,
            completion_tokens: 542,
            total_tokens: 134_486,
            cache_read_tokens: Some(132_352),
            ..Default::default()
        });
        let follow_up = ChatMessage::new("user".into(), "continue".into());
        let messages = vec![system, user, answer, follow_up];
        let fresh = estimated_tokens(&messages, None, true);
        let counted =
            HistoryCountInput::prepare(&messages, 1, None, &None, ImageTokenMode::default())
                .unwrap()
                .count(1, None, ImageTokenMode::default(), message_token_cost)
                .unwrap();
        let cap = 160_000;
        assert!(!at_auto_cap(fresh, cap), "{fresh}");
        assert!(at_auto_cap(counted.counts.current_request(None, 0), cap));
        assert!(at_auto_cap(counted.counts.next_request(None, 0, true), cap));
    }

    #[test]
    fn fresh_provider_usage_reaches_a_cap_the_local_estimate_misses() {
        let mut answer = ChatMessage::new("assistant".into(), "answer".into());
        answer.usage = Some(crate::call_validation::ChatUsage {
            prompt_tokens: 2,
            completion_tokens: 126,
            total_tokens: 950_088,
            cache_creation_tokens: Some(945),
            cache_read_tokens: Some(949_015),
            ..Default::default()
        });
        let messages = vec![
            ChatMessage::new("system".into(), "s".repeat(4_000)),
            ChatMessage::new("user".into(), "u".repeat(40_000)),
            answer,
            ChatMessage::new("user".into(), "continue".into()),
        ];
        let counts =
            HistoryCountInput::prepare(&messages, 1, None, &None, ImageTokenMode::default())
                .unwrap()
                .count(1, None, ImageTokenMode::default(), message_token_cost)
                .unwrap()
                .counts;
        let cap = 784_800;
        assert!(!at_auto_cap(counts.current_request(None, 256), cap));
        assert!(!at_auto_cap(counts.next_request(None, 256, false), cap));
        assert!(at_auto_cap(counts.next_request(None, 256, true), cap));

        let mut tail = MessageTokenCost::default();
        tail.add(message_token_cost(&messages[2], &None));
        tail.add(message_token_cost(&messages[3], &None));
        let prefix = (
            MessageTokenCost {
                structural: 0,
                encoded: 10_000,
            },
            5_000,
        );
        assert_eq!(
            counts.next_request(Some(prefix), 256, true),
            949_962 + tail.total() + 256
        );

        assert!(fallback_proves_below_budget(&messages, false, cap));
        assert!(!fallback_proves_below_budget(&messages, true, cap));
    }

    #[test]
    fn current_request_counts_the_frozen_system_and_tools_once() {
        let mut messages = vec![
            ChatMessage::new("system".into(), "old system prompt ".repeat(300)),
            ChatMessage::new("user".into(), "request ".repeat(100)),
        ];
        let tools = vec![serde_json::json!({"name": "read"})];
        let system = "frozen prompt";
        let thread = ThreadParams {
            frozen_request_prefix: Some(refact_chat_api::FrozenRequestPrefix {
                schema_version: 1,
                system_prompt: Some(system.into()),
                tools_canonical: Some(serde_json::json!(tools)),
                ..Default::default()
            }),
            ..Default::default()
        };
        let image_mode = ImageTokenMode::default();
        let history = HistoryCountInput::prepare(&messages, 1, None, &None, image_mode)
            .unwrap()
            .count(1, None, image_mode, message_token_cost)
            .unwrap();
        let prefix = frozen_request_cost(&thread, None).unwrap();
        messages[0].content = crate::call_validation::ChatContent::SimpleText(system.into());
        let prepared = estimate_request_input_tokens(&messages, &tools, None, image_mode).unwrap();
        assert_eq!(
            history.counts.current_request(Some(prefix), 256),
            prepared + 256
        );
    }

    #[test]
    fn tokenizer_compaction_counts_only_changed_long_history_and_budgets_the_request() {
        use tokenizers::models::wordlevel::WordLevel;
        use tokenizers::pre_tokenizers::whitespace::Whitespace;

        let mut tokenizer = tokenizers::Tokenizer::new(
            WordLevel::builder()
                .vocab(
                    [("[UNK]".to_string(), 0), ("word".to_string(), 1)]
                        .into_iter()
                        .collect(),
                )
                .unk_token("[UNK]".into())
                .build()
                .unwrap(),
        );
        tokenizer.with_pre_tokenizer(Some(Whitespace));
        let tokenizer = Some(Arc::new(tokenizer));
        let long = "word ".repeat(1024);
        let mut messages: Vec<_> = (0..512)
            .map(|index| {
                ChatMessage::new(
                    if index % 2 == 0 { "user" } else { "assistant" }.into(),
                    long.clone(),
                )
            })
            .collect();
        let count = |input: HistoryCountInput, revision| {
            let start = std::time::Instant::now();
            let mut called = 0;
            let counted = input
                .count(
                    revision,
                    tokenizer.clone(),
                    ImageTokenMode::default(),
                    |message, tokenizer| {
                        called += 1;
                        message_token_cost(message, tokenizer)
                    },
                )
                .unwrap();
            (counted, called, start.elapsed())
        };
        let (first, cold, cold_elapsed) = count(
            HistoryCountInput::prepare(&messages, 1, None, &tokenizer, ImageTokenMode::default())
                .unwrap(),
            1,
        );
        let previous = first.counts.history(false);
        assert_eq!(cold, 512);
        let (_, same_revision, _) = count(
            HistoryCountInput::prepare(
                &messages,
                1,
                Some(first.clone()),
                &tokenizer,
                ImageTokenMode::default(),
            )
            .unwrap(),
            1,
        );
        assert_eq!(same_revision, 0);
        messages.push(ChatMessage::new("user".into(), "word".into()));
        let append_start = std::time::Instant::now();
        let (appended, append, _) = count(
            HistoryCountInput::prepare(
                &messages,
                2,
                Some(first),
                &tokenizer,
                ImageTokenMode::default(),
            )
            .unwrap(),
            2,
        );
        let append_elapsed = append_start.elapsed();
        assert_eq!(append, 1);
        assert!(appended.counts.history(false) > previous);
        messages[1].content = crate::call_validation::ChatContent::SimpleText("word".into());
        messages[1].usage = Some(crate::call_validation::ChatUsage {
            prompt_tokens: 67_000,
            ..Default::default()
        });
        let (edited, edit, _) = count(
            HistoryCountInput::prepare(
                &messages,
                3,
                Some(appended),
                &tokenizer,
                ImageTokenMode::default(),
            )
            .unwrap(),
            3,
        );
        assert_eq!(
            edit, 1,
            "an in-place edit with the same message ID must be recounted"
        );
        assert_eq!(
            edited.counts.history(false),
            estimated_tokens(&messages, tokenizer.clone(), false)
        );
        assert_eq!(
            edited.counts.history(true),
            estimated_tokens(&messages, tokenizer.clone(), true)
        );
        let thread = ThreadParams {
            frozen_request_prefix: Some(refact_chat_api::FrozenRequestPrefix {
                schema_version: 1,
                system_prompt: Some("word ".repeat(150)),
                tools_canonical: Some(
                    serde_json::json!([{"name": "tool", "description": "word ".repeat(250)}]),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let prefix = frozen_request_cost(&thread, tokenizer.clone()).unwrap();
        let mandatory = prefix.0.total() + prefix.1;
        assert!(mandatory >= 1024 + 150 + 250);
        let output = 4096;
        let history = edited.counts.history(false);
        let request = history + mandatory + output;
        assert!(!at_auto_cap(history, request));
        assert!(at_auto_cap(
            edited.counts.current_request(Some(prefix), output),
            request
        ));
        let report = make_reconstruction_report(
            messages
                .iter()
                .take(3)
                .cloned()
                .enumerate()
                .map(|(index, mut message)| {
                    message.message_id = format!("projected-{index}");
                    message
                })
                .collect(),
            ReconstructionMetadata::default(),
        )
        .unwrap();
        messages.push(report);
        let (projected, initial_projection, _) = count(
            HistoryCountInput::prepare(
                &messages,
                4,
                Some(edited),
                &tokenizer,
                ImageTokenMode::default(),
            )
            .unwrap(),
            4,
        );
        assert!(initial_projection <= 3);
        messages.push(ChatMessage::new("user".into(), "new tool turn".into()));
        let (_, projected_append, _) = count(
            HistoryCountInput::prepare(
                &messages,
                5,
                Some(projected),
                &tokenizer,
                ImageTokenMode::default(),
            )
            .unwrap(),
            5,
        );
        assert_eq!(projected_append, 1);
        eprintln!(
            "long history (512 × 5 KiB): cold {cold} counts in {cold_elapsed:?}; same revision {same_revision}; append {append} in {append_elapsed:?}; in-place edit {edit}"
        );
    }

    #[test]
    fn proactive_bound_includes_structural_and_serialized_tool_costs() {
        use crate::call_validation::{ChatContent, ChatToolCall, ContextFile};

        let mut answer = ChatMessage::new("assistant".into(), "é🦀".into());
        answer.tool_calls = Some(vec![ChatToolCall {
            id: "\0\"\\🦀".repeat(70),
            index: Some(usize::MAX),
            tool_type: "function".into(),
            function: crate::call_validation::ChatToolFunction {
                name: "write".into(),
                arguments: "\0\t\n\u{001f}🦀".repeat(300),
            },
            extra_content: None,
            started_at_ms: Some(u64::MAX),
            completed_at_ms: Some(u64::MAX),
        }]);
        answer.thinking_blocks = Some(vec![
            serde_json::json!({"thinking": "analysis".repeat(400)}),
            serde_json::json!({"signature": "hidden"}),
        ]);
        let files = ChatMessage {
            content: ChatContent::ContextFiles(vec![ContextFile::default(); 100]),
            ..ChatMessage::new("context_file".into(), String::new())
        };
        let mut thinking = ChatMessage::new("assistant".into(), "short".into());
        thinking.thinking_blocks = Some(vec![serde_json::json!({"thinking": "x".repeat(5000)})]);
        for messages in [vec![files], vec![answer], vec![thinking]] {
            let estimate = estimated_tokens(&messages, None, false);
            let bound = auto_compaction_token_upper_bound(&messages, None, false).unwrap();
            assert!(
                bound >= estimate && estimate >= 100,
                "bound={bound}, exact={estimate}"
            );
            assert!(!proven_below_auto_cap(&messages, None, false, bound));
            assert!(proven_below_auto_cap(&messages, None, false, bound + 1));
        }
    }

    #[test]
    fn proactive_bound_honors_fresh_cache_usage_and_ignores_stale_usage() {
        use crate::call_validation::ChatUsage;

        let mut older = ChatMessage::new("assistant".into(), "older".into());
        older.usage = Some(ChatUsage {
            prompt_tokens: 5000,
            ..Default::default()
        });
        let mut anchor = ChatMessage::new("assistant".into(), "tiny".into());
        anchor.usage = Some(ChatUsage {
            prompt_tokens: 10,
            cache_read_tokens: Some(700),
            cache_creation_tokens: Some(200),
            ..Default::default()
        });
        let mut empty_usage = ChatMessage::new("assistant".into(), "zero".into());
        empty_usage.usage = Some(ChatUsage::default());
        let messages = [
            older,
            anchor,
            empty_usage,
            ChatMessage::new("user".into(), "continue".into()),
        ];
        let estimate = estimated_tokens(&messages, None, true);
        let bound = auto_compaction_token_upper_bound(&messages, None, true).unwrap();
        assert!(bound >= estimate && estimate > 910 && bound < 5000);
        assert!(!proven_below_auto_cap(&messages, None, true, 910));
        assert!(proven_below_auto_cap(&messages, None, false, 910));
    }

    #[test]
    fn proactive_bound_defers_projections_images_and_custom_tokenizers() {
        use crate::call_validation::{ChatContent, MultimodalElement};

        let text = ChatMessage::new("user".into(), "a".into());
        let tokenizer = tokenizers::Tokenizer::new(
            tokenizers::models::wordlevel::WordLevel::builder()
                .build()
                .unwrap(),
        );
        assert!(!proven_below_auto_cap(
            std::slice::from_ref(&text),
            Some(&tokenizer),
            false,
            usize::MAX,
        ));

        let payload = "<&".repeat(1_000);
        let mut edit = ChatMessage::new("tool".into(), "tiny".into());
        edit.extra.insert(
            "edit_result".into(),
            serde_json::json!({"version": 1, "model_content": payload}),
        );
        let mut event = ChatMessage::new("event".into(), "tiny".into());
        event.extra.insert(
            "event".into(),
            serde_json::json!({"subkind": "tasks_snapshot", "payload": {"tasks": payload}}),
        );
        let report = make_reconstruction_report(
            vec![ChatMessage {
                message_id: "rebuilt".into(),
                ..ChatMessage::new("user".into(), payload)
            }],
            ReconstructionMetadata::default(),
        )
        .unwrap();
        for message in [edit, event, report] {
            assert!(!proven_below_auto_cap(
                std::slice::from_ref(&message),
                None,
                false,
                100,
            ));
            let view = active_context(&[message]).unwrap();
            assert!(at_auto_cap(
                estimated_tokens(&view.messages, None, false),
                100
            ));
        }

        let image = ChatMessage {
            content: ChatContent::Multimodal(vec![MultimodalElement {
                m_type: "image/png".into(),
                m_content: "not parsed by the fast path".into(),
            }]),
            ..ChatMessage::new("user".into(), String::new())
        };
        assert!(!proven_below_auto_cap(&[image], None, false, usize::MAX));
        let mut legacy = text.clone();
        legacy.summarized_range = Some((0, 0));
        assert!(!proven_below_auto_cap(&[legacy], None, false, usize::MAX));
        let mut text = text;
        text.message_id = "duplicate".into();
        assert!(!proven_below_auto_cap(
            &[text.clone(), text],
            None,
            false,
            usize::MAX,
        ));
    }

    #[test]
    fn exact_auto_boundary_and_no_savings_percentage_gate() {
        assert!(!at_auto_cap(850, 1000));
        assert!(!at_auto_cap(999, 1000));
        assert!(at_auto_cap(1000, 1000));
        assert!(at_auto_cap(1001, 1000));
        let source = vec![ChatMessage::new("user".into(), "a".repeat(1000))];
        let smaller = vec![ChatMessage::new("user".into(), "a".repeat(950))];
        assert!(validate_output(&source, &smaller, usize::MAX, None).is_ok());
        assert!(validate_output(&source, &source, usize::MAX, None).is_err());
        assert!(validate_output(&source, &smaller, 10, None).is_err());
        assert!(validate_output(&source, &[], usize::MAX, None).is_err());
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
    async fn disabled_automatic_compression_blocks_forced_rebuild_without_model_call() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut s = ChatSession::new("disabled-auto".into());
        s.thread.auto_compact_enabled = Some(false);
        s.add_message(ChatMessage::new("user".into(), "keep".into()));
        let thread = s.thread.clone();
        let before = serde_json::to_value(&s.messages).unwrap();
        let session = Arc::new(Mutex::new(s));
        for force in [false, true] {
            let outcome =
                apply_context_rebuild_with_reason(gcx.clone(), &session, &thread, force, None)
                    .await;
            assert_eq!(outcome, CompactionOutcome::NothingToCompact);
        }
        let s = session.lock().await;
        assert_eq!(serde_json::to_value(&s.messages).unwrap(), before);
        assert!(s.last_rebuild_attempt_version.is_none());
    }

    #[test]
    fn payload_heavy_event_output_must_fit_rendered_wire_budget() {
        let source = vec![ChatMessage::new("user".into(), "history ".repeat(30_000))];
        let mut event = ChatMessage::new("event".into(), "task snapshot".into());
        event.extra.insert(
            "event".into(),
            serde_json::json!({
                "subkind": "tasks_snapshot",
                "payload": {"tasks": "<& task detail > ".repeat(2_000)}
            }),
        );
        let wire = refact_llm::adapters::render_extra::render_event_message(&event);
        let wire_tokens = crate::tokens::count_text_tokens(None, &wire).unwrap();
        assert!(wire_tokens > 128);
        assert!(estimated_tokens(&[event.clone()], None, false) >= wire_tokens);
        assert!(validate_output(&source, &[event.clone()], usize::MAX, None).is_ok());
        assert!(validate_output(&source, &[event], 128, None).is_err());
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
