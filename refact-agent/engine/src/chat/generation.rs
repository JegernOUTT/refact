#[cfg(test)]
use crate::call_validation::SamplingParameters;
use super::prepare::is_preamble_conversation_start;
#[cfg(test)]
use super::prepare::prepare_chat_passthrough;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use serde_json::json;
use tokio::sync::{Mutex as AMutex};
use tracing::{info, warn};
use uuid::Uuid;
use refact_buddy_core::types::BuddyRuntimeEvent;
use refact_chat_api::TurnProgressStage;

use crate::app_state::AppState;
use crate::buddy::chat_reactions::{maybe_enqueue_chat_activity_reaction, ChatActivityCompletion};

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{
    ChatContent, ChatMessage, ChatMeta, ChatUsage, MeteringUsd, is_agentic_mode_id,
};
use crate::stats::event::{LlmCallEvent, canonicalize_mode_for_stats, split_model_provider};
use crate::chat::tool_call_recovery;
use crate::chat::tool_call_recovery_oss;
use crate::llm::LlmRequest;
use crate::llm::params::CacheControl;
use crate::scratchpad_abstract::HasTokenizerAndEot;
use crate::constants::CHAT_TOP_N;
use crate::knowledge::enrichment::{
    enrichment_identity_from_context, knowledge_query_fingerprint, lookup_knowledge_context,
    KnowledgeEnrichmentInput,
};
use super::instant_enrichment::{self, AtBoundary, InstantEnrichmentResult, InstantEnrichmentTicket, Lookup};
use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome};

use super::goal_monitor::handle_goal_turn_end;
use super::queue::GoalWakePin;
use super::types::*;
use super::trajectories::{
    ensure_frozen_prefix_for_exposure, first_system_prompt, maybe_save_trajectory_background,
};
use super::tools::{process_tool_calls_once_with_goal_execution, ToolStepOutcome};
use super::prepare::{
    build_canonical_openai_tools_from_aliases, prepare_chat_passthrough_with_model,
    ChatPrepareOptions, PrepareOutcome,
};
use super::stream_core::{
    StreamRunParams, StreamCollector, normalize_tool_call, ChoiceFinal, LlmStreamError,
    LlmStreamOutcome, StreamProgress, ABORT_ERROR_MESSAGE,
};
use super::config::tokens;
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{HookPayload, get_project_dir_string, run_observation_hooks};
use crate::chat::diagnostics::{make_ui_only_error_message, safe_provider_error_diagnostic};
use crate::chat::history_limit::ContextPressure;
use refact_core::llm_types::BaseModelRecord;
#[cfg(test)]
use refact_core::provider_types::{ModelTypeDefaults, ProviderDefaults};

const MCP_LAZY_INDEX_MARKER: &str = "mcp_lazy_index";
const LENGTH_STOP_NEAR_EMPTY_VISIBLE_CHARS: usize = 32;
#[cfg(test)]
const PARTIAL_OUTPUT_STREAM_ERROR: &str =
    "Stream interrupted after partial output and all retry attempts failed.";
const RESPONSES_INCOMPLETE_STREAM_ERROR: &str =
    "LLM stream ended unexpectedly without completion signal";
const RESPONSES_CONTEXT_CUTOFF_ERROR: &str =
    "context_length_exceeded: Responses stream ended before a terminal event at critical context pressure";

const DELTA_COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(10);
const MAX_DELTA_BATCH_EVENTS: usize = 64;
const MAX_DELTA_OPS_PER_EMIT: usize = 128;
const MAX_DELTA_TEXT_BYTES: usize = 64 * 1024;

fn delta_ops_contain_visible_content(ops: &[DeltaOp]) -> bool {
    ops.iter().any(|op| match op {
        DeltaOp::AppendContent {
            text,
        }
        | DeltaOp::AppendReasoning {
            text,
        }
        | DeltaOp::SetReasoning {
            text,
        } => !text.is_empty(),
        DeltaOp::SetThinkingBlocks {
            blocks,
        } => !blocks.is_empty(),
        _ => false,
    })
}

fn emitted_draft_has_displayable_output(draft: &ChatMessage) -> bool {
    let nonblank = |text: &str| !text.trim().is_empty();
    if matches!(&draft.content, ChatContent::SimpleText(text) if nonblank(text)) {
        return true;
    }
    let calls = draft.tool_calls.as_deref().unwrap_or_default();
    let is_skill_activation = |name: &str| name == "activate_skill";
    if !calls.is_empty()
        && calls
            .iter()
            .all(|call| is_skill_activation(&call.function.name))
    {
        return false;
    }
    draft.reasoning_content.as_deref().is_some_and(nonblank)
        || calls
            .iter()
            .any(|call| nonblank(&call.id) && nonblank(&call.function.name))
        || draft
            .thinking_blocks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|block| {
                block["thinking"].as_str().is_some_and(nonblank)
                    || block["summary"].as_array().is_some_and(|entries| {
                        entries.iter().any(|entry| {
                            entry["type"] == "summary_text"
                                && entry["text"].as_str().is_some_and(nonblank)
                        })
                    })
            })
        || draft
            .server_content_blocks
            .iter()
            .any(|block| is_standalone_artifact(block) || is_server_tool_content(block))
}

fn emit_stream_delta_with_progress(
    session: &mut ChatSession,
    ops: Vec<DeltaOp>,
    progress: &mut Option<StreamProgress>,
) {
    session.emit_stream_delta(ops);
    if let Some(ticket) = progress {
        if session
            .draft_message
            .as_ref()
            .is_some_and(emitted_draft_has_displayable_output)
        {
            ticket.mark_timing(super::request_timing::Stage::FirstVisibleToken);
            ticket.advance_locked(session, TurnProgressStage::FirstOutput);
            *progress = None;
        }
    }
}

fn delta_ops_contain_assistant_content(ops: &[DeltaOp]) -> bool {
    ops.iter()
        .any(|op| matches!(op, DeltaOp::AppendContent { text } if !text.is_empty()))
}

fn delta_is_coalescible_text(op: &DeltaOp) -> bool {
    matches!(
        op,
        DeltaOp::AppendContent { .. } | DeltaOp::AppendReasoning { .. }
    )
}

fn delta_text_len(op: &DeltaOp) -> usize {
    match op {
        DeltaOp::AppendContent {
            text,
        }
        | DeltaOp::AppendReasoning {
            text,
        } => text.len(),
        _ => 0,
    }
}

fn append_coalesced_text_op(ops: &mut Vec<DeltaOp>, op: DeltaOp) {
    match op {
        DeltaOp::AppendContent {
            text,
        } => {
            if let Some(DeltaOp::AppendContent {
                text: previous,
            }) = ops.last_mut()
            {
                previous.push_str(&text);
            } else {
                ops.push(DeltaOp::AppendContent {
                    text,
                });
            }
        }
        DeltaOp::AppendReasoning {
            text,
        } => {
            if let Some(DeltaOp::AppendReasoning {
                text: previous,
            }) = ops.last_mut()
            {
                previous.push_str(&text);
            } else {
                ops.push(DeltaOp::AppendReasoning {
                    text,
                });
            }
        }
        _ => ops.push(op),
    }
}

fn split_delta_text(text: &str) -> Vec<String> {
    if text.len() <= MAX_DELTA_TEXT_BYTES {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
        let mut end = (start + MAX_DELTA_TEXT_BYTES).min(text.len());
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = text[start..]
                .char_indices()
                .nth(1)
                .map(|(index, _)| start + index)
                .unwrap_or(text.len());
        }
        chunks.push(text[start..end].to_string());
        start = end;
    }
    chunks
}

fn split_large_delta_text_ops(ops: Vec<DeltaOp>) -> Vec<DeltaOp> {
    let mut split = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            DeltaOp::AppendContent {
                text,
            } => split.extend(split_delta_text(&text).into_iter().map(|text| {
                DeltaOp::AppendContent {
                    text,
                }
            })),
            DeltaOp::AppendReasoning {
                text,
            } => split.extend(split_delta_text(&text).into_iter().map(|text| {
                DeltaOp::AppendReasoning {
                    text,
                }
            })),
            DeltaOp::SetReasoning {
                text,
            } => {
                let chunks = split_delta_text(&text);
                if let Some((first, rest)) = chunks.split_first() {
                    split.push(DeltaOp::SetReasoning {
                        text: first.clone(),
                    });
                    split.extend(rest.iter().cloned().map(|text| DeltaOp::AppendReasoning {
                        text,
                    }));
                }
            }
            other => split.push(other),
        }
    }
    split
}

pub(crate) fn batch_stream_delta_ops(ops: Vec<DeltaOp>) -> Vec<Vec<DeltaOp>> {
    let mut batches = Vec::new();
    let mut text_ops = Vec::new();
    let mut text_bytes = 0usize;
    let flush_text = |batches: &mut Vec<Vec<DeltaOp>>, text_ops: &mut Vec<DeltaOp>| {
        if !text_ops.is_empty() {
            batches.push(std::mem::take(text_ops));
        }
    };
    for op in split_large_delta_text_ops(ops) {
        if !delta_is_coalescible_text(&op) {
            flush_text(&mut batches, &mut text_ops);
            text_bytes = 0;
            if matches!(op, DeltaOp::SetToolCalls { .. }) {
                if let Some(
                    [last @ DeltaOp::SetToolCalls {
                        ..
                    }],
                ) = batches.last_mut().map(Vec::as_mut_slice)
                {
                    *last = op;
                    continue;
                }
            }
            batches.push(vec![op]);
            continue;
        }
        let op_bytes = delta_text_len(&op);
        if text_ops.len() >= MAX_DELTA_OPS_PER_EMIT
            || text_bytes.saturating_add(op_bytes) > MAX_DELTA_TEXT_BYTES
        {
            flush_text(&mut batches, &mut text_ops);
        }
        append_coalesced_text_op(&mut text_ops, op);
        text_bytes = text_ops.iter().map(delta_text_len).sum();
    }
    flush_text(&mut batches, &mut text_ops);
    batches
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NormalizedStopReason {
    ProviderLengthStop,
    ContextLengthStop,
}

pub(crate) fn normalize_stop_reason(reason: &str) -> Option<NormalizedStopReason> {
    let lower = reason.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("context_length_exceeded")
        || lower.contains("maximum context")
        || lower.contains("context window")
        || lower.contains("context length")
        || lower.contains("input too long")
        || lower.contains("input is too long")
        || lower.contains("model_length")
        || lower.contains("prompt is too long")
    {
        return Some(NormalizedStopReason::ContextLengthStop);
    }
    match lower.as_str() {
        "length"
        | "max_tokens"
        | "max_output_tokens"
        | "token_limit"
        | "max_tokens_stop"
        | "max_tokens_exceeded" => Some(NormalizedStopReason::ProviderLengthStop),
        _ => None,
    }
}

fn is_responses_incomplete_stream_error(error: &LlmStreamError) -> bool {
    error.message.contains(RESPONSES_INCOMPLETE_STREAM_ERROR)
        || error
            .message
            .contains("OpenAI Codex WebSocket ended before completion")
        || error
            .message
            .contains("OpenAI Codex WebSocket closed before completion")
}

fn responses_incomplete_stream_at_critical_pressure(
    error: &LlmStreamError,
    model_rec: &BaseModelRecord,
    messages: &[ChatMessage],
    effective_n_ctx: usize,
    usage_stale: bool,
) -> bool {
    model_rec.wire_format == crate::llm::WireFormat::OpenaiResponses
        && effective_n_ctx > 0
        && is_responses_incomplete_stream_error(error)
        && matches!(
            crate::chat::summarization::estimated_provider_context_pressure_with_usage_for_image_mode(
                messages,
                effective_n_ctx,
                usage_stale,
                model_rec.image_token_mode,
            ),
            ContextPressure::Critical
        )
}

fn synthesize_responses_context_cutoff_error_if_needed(
    mut error: LlmStreamError,
    model_rec: &BaseModelRecord,
    messages: &[ChatMessage],
    effective_n_ctx: usize,
    usage_stale: bool,
) -> LlmStreamError {
    if !error.partial_output_emitted
        && responses_incomplete_stream_at_critical_pressure(
            &error,
            model_rec,
            messages,
            effective_n_ctx,
            usage_stale,
        )
    {
        error.message = format!(
            "{RESPONSES_CONTEXT_CUTOFF_ERROR}. Original error: {}",
            error.message
        );
    }
    error
}

#[cfg(test)]
fn context_limit_final_error_message(error: &str) -> String {
    format!(
        "Context too large and context reconstruction failed or the rebuilt context is still too large. Explicitly rebuild the context or start a new chat. Original error: {}",
        safe_provider_error_diagnostic(error)
    )
}

#[cfg(test)]
fn partial_output_stream_error_message(original: &str) -> String {
    format!(
        "{} Original error: {}",
        PARTIAL_OUTPUT_STREAM_ERROR,
        safe_provider_error_diagnostic(original),
    )
}

async fn user_stop_requested(session_arc: &Arc<AMutex<ChatSession>>) -> bool {
    let session = session_arc.lock().await;
    session.user_interrupt_flag.load(Ordering::SeqCst)
}

fn check_aborted_before_stream(abort_flag: &AtomicBool) -> Result<(), LlmStreamError> {
    if abort_flag.load(Ordering::SeqCst) {
        Err(LlmStreamError::from(ABORT_ERROR_MESSAGE.to_string()))
    } else {
        Ok(())
    }
}

fn make_runtime_event(
    signal_type: &str,
    title: &str,
    source: &str,
    dedupe_key: &str,
    status: &str,
    priority: Option<&str>,
) -> BuddyRuntimeEvent {
    BuddyRuntimeEvent {
        id: Uuid::new_v4().to_string(),
        signal_type: signal_type.to_string(),
        title: title.to_string(),
        description: None,
        source: source.to_string(),
        status: status.to_string(),
        failure_category: None,
        failure_summary: None,
        progress: None,
        dedupe_key: Some(dedupe_key.to_string()),
        priority: priority.unwrap_or("normal").to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        ttl_ms: None,
        bubble_policy: None,
        speech_text: None,
        scene: None,
        duration_hint: None,
        persistent: false,
        controls: Vec::new(),
        chat_id: None,
        dismissed: false,
    }
}

fn build_mcp_lazy_hint(total: usize) -> String {
    format!(
        "💿 MCP Tools — Lazy Mode Active ({total} tools available). \
         You MUST call `mcp_tool_search` before using any MCP tool. \
         Search by capability or provider, or use \
         mcp_tool_search({{\"query\": \".\", \"max_results\": {total}}}) to list all available MCP tools."
    )
}

pub(crate) fn refresh_code_mode_mcp_hint(
    messages: &mut Vec<ChatMessage>,
    active: bool,
    lazy: bool,
) {
    if !active {
        return;
    }
    if !lazy {
        messages.retain(|message| {
            message.role != "cd_instruction" || message.tool_call_id != MCP_LAZY_INDEX_MARKER
        });
        return;
    }
    let content = || {
        ChatContent::SimpleText(format!(
            "💿 MCP Tools — Lazy Mode Active. {}",
            super::prompt_snippets::CODE_MODE_MCP
        ))
    };
    if let Some(message) = messages.iter_mut().find(|message| {
        message.role == "cd_instruction" && message.tool_call_id == MCP_LAZY_INDEX_MARKER
    }) {
        message.content = content();
    } else {
        let index = messages
            .iter()
            .position(|message| message.role == "system")
            .map_or(0, |index| index + 1);
        messages.insert(
            index,
            ChatMessage {
                role: "cd_instruction".into(),
                tool_call_id: MCP_LAZY_INDEX_MARKER.into(),
                content: content(),
                ..Default::default()
            },
        );
    }
}

pub(super) fn provider_history_started(session: &ChatSession) -> bool {
    if session.thread.sent_provider_history.is_some() {
        return true;
    }
    let has_reply = |messages: &[ChatMessage]| {
        messages
            .iter()
            .any(|message| message.role == "assistant" && message.usage.is_some())
            || messages
                .iter()
                .skip_while(|message| message.role != "user")
                .any(|message| {
                    message.role == "assistant"
                        && !refact_core::chat_types::is_never_model_visible(message)
                })
    };
    if session
        .messages
        .iter()
        .any(refact_core::active_context::is_boundary_candidate)
    {
        refact_core::active_context::active_context(&session.messages)
            .map_or(true, |active| has_reply(&active.messages))
    } else {
        has_reply(&session.messages)
    }
}

fn inject_mcp_lazy_hint(session: &mut ChatSession, total: usize) -> bool {
    if provider_history_started(session) {
        return false;
    }
    let active = match refact_core::active_context::active_context(&session.messages) {
        Ok(active) => active.messages,
        Err(error) => {
            warn!("Skipping MCP lazy hint for {}: {}", session.chat_id, error);
            return false;
        }
    };
    if active.iter().any(|message| {
        message.role == "cd_instruction" && message.tool_call_id == MCP_LAZY_INDEX_MARKER
    }) {
        return false;
    }

    let insert_pos = active
        .iter()
        .position(|message| message.role == "system")
        .map(|index| index + 1)
        .unwrap_or(0);
    let hint = ChatMessage {
        extra: [("_engine_unsent_preamble".to_owned(), serde_json::Value::Bool(true))].into_iter().collect(),
        role: "cd_instruction".to_string(),
        tool_call_id: MCP_LAZY_INDEX_MARKER.to_string(),
        content: ChatContent::SimpleText(build_mcp_lazy_hint(total)),
        ..Default::default()
    };
    match session.insert_initial_context(insert_pos, hint) {
        Ok(_) => true,
        Err(error) => {
            warn!("Failed to inject MCP lazy hint: {}", error);
            false
        }
    }
}

fn preamble_already_present(active_view: &[ChatMessage], msg: &ChatMessage) -> bool {
    if !msg.message_id.is_empty() && active_view.iter().any(|m| m.message_id == msg.message_id) {
        return true;
    }
    match msg.role.as_str() {
        "assistant" | "compression_report" => true,
        "system" => active_view.first().is_some_and(|m| m.role == "system"),
        "cd_instruction" => active_view.iter().any(|m| m.role == "cd_instruction"),
        "context_file" => active_view
            .iter()
            .any(|m| m.role == "context_file" && m.tool_call_id == msg.tool_call_id),
        _ => false,
    }
}

/// Persist the preamble messages the prompt mixer placed ahead of the conversation
/// into the active view, so they reach the model even after a context rebuild.
fn persist_preamble_messages(
    session: &mut ChatSession,
    messages_with_preamble: &[ChatMessage],
) -> usize {
    if provider_history_started(session) {
        return 0;
    }
    let first_conv_idx = messages_with_preamble
        .iter()
        .position(is_preamble_conversation_start)
        .unwrap_or(messages_with_preamble.len());
    let Ok(active) = refact_core::active_context::active_context(&session.messages) else {
        return 0;
    };
    let mut active_view = active.messages;
    let mut system_insert_idx = 0;
    let mut context_insert_idx = active_view
        .iter()
        .position(|m| m.role == "system")
        .map(|i| i + 1)
        .unwrap_or(0);
    let mut inserted = 0;
    for msg in messages_with_preamble.iter().take(first_conv_idx) {
        if preamble_already_present(&active_view, msg) {
            continue;
        }
        let insert_idx = if msg.role == "system" {
            let idx = system_insert_idx;
            system_insert_idx += 1;
            context_insert_idx += 1;
            idx
        } else {
            let idx = context_insert_idx;
            context_insert_idx += 1;
            idx
        };
        let mut installed = msg.clone();
        installed.extra.insert("_engine_unsent_preamble".into(), serde_json::Value::Bool(true));
        match session.insert_initial_context(insert_idx, installed.clone()) {
            Ok(_) => {
                active_view.insert(insert_idx.min(active_view.len()), installed);
                inserted += 1;
            }
            Err(error) => {
                warn!(
                    "Failed to persist preamble message ({}): {}",
                    msg.role, error
                );
                break;
            }
        }
    }
    inserted
}

fn enrichment_insertion_index(
    session: &ChatSession,
    turn: &EnrichmentTurnIdentity,
    identity: Option<&str>,
) -> Option<usize> {
    let user_index = session
        .messages
        .iter()
        .rposition(|message| message.role == "user")?;
    let user_message = session.messages.get(user_index)?;
    (session.knowledge_enrichment_revision() == turn.revision
        && user_index == session.messages.len().saturating_sub(1)
        && user_message.message_id == turn.latest_user_id
        && knowledge_query_fingerprint(&user_message.content) == turn.query_fingerprint
        && identity.is_some_and(|identity| !session.has_enrichment_identity(identity)))
    .then_some(user_index)
}

// Construct checkpoint futures inside their own poll frame. In debug builds,
// each inline await otherwise reserves large construction temporaries in the
// caller, even while a different branch (such as generation) is being polled.
pub(crate) fn prepare_session_preamble_and_knowledge(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> futures::future::BoxFuture<'static, Result<Option<AutomaticEnrichment>, PreambleRecovery>> {
    prepare_preamble_for_wake(app, session_arc, None)
}

pub(super) fn prepare_preamble_for_wake(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    goal_wake: Option<GoalWakePin>,
) -> futures::future::BoxFuture<'static, Result<Option<AutomaticEnrichment>, PreambleRecovery>> {
    Box::pin(async move {
        let (turn_id, suppressed) = {
            let mut session = session_arc.lock().await;
            // Consume only the one-shot flag before any held/cancelled preparation
            // can return. Capture lookup inputs after the preamble edits history.
            let suppressed = std::mem::take(&mut session.suppress_auto_enrichment_for_next_turn);
            (active_progress_turn(&session), suppressed)
        };
        let Ok(_operation) =
            super::session_runtime::begin_board_operation(&app, &session_arc).await
        else {
            return Ok(None);
        };
        session_arc
            .lock()
            .await
            .live_diagnostics
            .phase("preamble", Instant::now());
        let preamble_span =
            perf_diagnostics::span(PerfComponent::StreamPreamblePrepare, None, None);
        // A chat not yet admitted in a scope is admitted before anything resolves in one.
        crate::yaml_configs::mode_scope::pin_admission_scope(&app.gcx, &session_arc).await;
        let mut rebound = false;
        loop {
            let (admitted_send, modes, mut recovery) = {
                let mut session = session_arc.lock().await;
                session.rebind_unsent_reply(&app.gcx);
                (session.has_pending_settings_dispatch(), session.committed_dispatch_modes(), PreambleRecovery::capture(&session))
            };
            let preamble = crate::yaml_configs::customization_registry::with_committed_modes(
                &app.gcx, modes, ensure_session_preamble_inner(app.clone(), session_arc.clone(), false),
            );
            let result = if admitted_send {
                instant_settings::with_cache_only_caps(preamble).await
            } else {
                preamble.await
            };
            let Err(reason) = result else { break; };
            if !rebound && reason == PREAMBLE_SCOPE_CHANGED {
                let mut session = session_arc.lock().await;
                if recovery.same_attempt(&session) && session.rebind_unsent_reply(&app.gcx) {
                    rebound = true;
                    continue;
                }
            }
            recovery.reason = reason;
            return Err(recovery);
        }
        deliver_deferred_memories(&app, &session_arc).await;
        super::request_timing::mark(super::request_timing::Stage::EnrichmentStart);
        let enrichment = prepare_automatic_enrichment(
            &app,
            &session_arc,
            turn_id,
            suppressed,
            goal_wake.as_ref(),
        )
        .await;
        super::request_timing::mark(super::request_timing::Stage::EnrichmentEnd);
        preamble_span.finish(PerfOutcome::Success, None, None, None, None);
        if enrichment.is_some() {
            // Warm generation can otherwise reach its delivery boundary in this
            // same poll, before a current-thread runtime runs either lookup. Give
            // those workers one scheduling opportunity, not a completion wait.
            tokio::task::yield_now().await;
        }
        Ok(enrichment)
    })
}

/// A rebuilt, handed-off or restored context can lack its governing instructions, so the
/// generation loop checks the active head before every request and installs them when they are
/// missing or empty. Err refuses the turn: it never reaches the provider without them.
pub fn ensure_session_preamble(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> futures::future::BoxFuture<'static, Result<Governance, String>> {
    Box::pin(async move {
        crate::yaml_configs::mode_scope::pin_admission_scope(&app.gcx, &session_arc).await;
        let governed = {
            let session = session_arc.lock().await;
            match refact_core::active_context::active_context(&session.messages) {
                Ok(active) if governing(&active.messages) != Governing::Present => None,
                active => Some((
                    PreambleIdentity::of(&session),
                    active
                        .ok()
                        .and_then(|active| active.messages.into_iter().next()),
                )),
            }
        };
        if let Some(((identity, thread), head)) = governed {
            let scope = identity.scope.resolve(&app.gcx);
            let decided = decision_catalog(&app, &session_arc, &thread, &scope).await;
            return decide(&app, &thread, identity, scope, head, decided).await;
        }
        ensure_session_preamble_inner(app, session_arc, true).await
    })
}

/// The final preparation boundary's decision about a turn's request: the governing message it
/// leads with, the catalog it offers and the tools and generated instructions that catalog gives
/// it. Dispatch sends exactly that, so nothing published or refreshed after the decision changes
/// the turn: the next turn decides again.
#[derive(Clone)]
pub struct Governance {
    identity: PreambleIdentity,
    /// The mode scope `identity` resolved to when the decision was made.
    scope: crate::yaml_configs::mode_scope::ModeScope,
    /// The digest of the active governing message the decision was made on; `None` when it
    /// carries none: its mode's prompt is explicitly empty (also as the history was sent).
    head: Option<[u8; 32]>,
    /// The already-sent wire head (as distinct from `head`, the installed template). Carry
    /// this pin into transport admission along with `head` to verify both on each attempt.
    pub(crate) sent_head: Option<SentHeadPin>,
    catalog: Option<Arc<refact_runtime_api::ToolCatalogSnapshot>>,
    request: Option<DecidedRequest>,
}

impl Governance {
    /// Whether a request whose chat now has `identity` is still the decided one. Only what selects
    /// the governing request counts: the model, mode and resolved scope. Task custody and
    /// unrelated setting edits reach the next turn.
    fn governs(
        &self,
        gcx: &crate::global_context::GlobalContext,
        identity: &PreambleIdentity,
    ) -> bool {
        self.identity.mode == identity.mode
            && self.identity.model == identity.model
            && (self.identity.scope == identity.scope || self.scope == identity.scope.resolve(gcx))
    }

    fn provider_pin(&self, chat_id: String) -> ProviderGovernance {
        ProviderGovernance {
            chat_id,
            mode: self.identity.mode.clone(),
            model: self.identity.model.clone(),
            binding: self.identity.scope.clone(),
            scope: self.scope.clone(),
            head: self.head,
            sent_head: Arc::new(self.sent_head.map_or_else(std::sync::OnceLock::new, std::sync::OnceLock::from)),
        }
    }
}

/// The authority of the already prepared prompt, not of current publications. Only the
/// selection and the live governing head cross the transport boundary, not the catalog.
#[derive(Clone)]
pub(crate) struct ProviderGovernance {
    pub(super) chat_id: String,
    mode: String,
    model: String,
    binding: crate::yaml_configs::mode_scope::ScopeBinding,
    scope: crate::yaml_configs::mode_scope::ModeScope,
    head: Option<[u8; 32]>,
    // Clones for transport retries and ancillary sends share the primary dispatch checkpoint.
    sent_head: Arc<std::sync::OnceLock<SentHeadPin>>,
}

impl ProviderGovernance {
    pub(crate) fn capture(session: &ChatSession) -> Result<ProviderGovernanceSnapshot, String> {
        let (identity, _) = PreambleIdentity::of(session);
        let active = refact_core::active_context::active_context(&session.messages)
            .map_err(|error| error.to_string())?;
        Ok(ProviderGovernanceSnapshot {
            chat_id: session.chat_id.clone(),
            identity,
            head: head_digest(&active.messages),
            sent_head: SentHeadPin::capture(&session.thread),
        })
    }

    pub(crate) fn scope(&self) -> &crate::yaml_configs::mode_scope::ModeScope {
        &self.scope
    }

    pub(super) async fn verify_unsent(
        &self,
        gcx: &crate::global_context::GlobalContext,
        owner: &std::sync::Weak<AMutex<ChatSession>>,
    ) -> Result<(), String> {
        let session = owner.upgrade().ok_or(PREAMBLE_SCOPE_CHANGED)?;
        let mut verified = None;
        loop {
            let live = session.lock().await;
            let binding = self.verify_locked(&live)?;
            if verified.as_ref() == Some(&binding) {
                gcx.chat_sessions.owner_guard(&live.chat_id)
                    .filter(|registered| registered.is_weak_owner(owner))
                    .ok_or(PREAMBLE_SCOPE_CHANGED)?;
                return Ok(());
            }
            drop(live);
            self.verify_rebound_scope(gcx, &binding)?;
            verified = Some(binding);
        }
    }

    pub(super) fn verify_locked(
        &self,
        session: &ChatSession,
    ) -> Result<crate::yaml_configs::mode_scope::ScopeBinding, String> {
        let (live, _) = PreambleIdentity::of(session);
        let worktree_root = |binding: &crate::yaml_configs::mode_scope::ScopeBinding| {
            binding.worktree.as_ref().map(|worktree| worktree.root.clone())
        };
        if session.closed
            || session.chat_id != self.chat_id
            || live.mode != self.mode
            || live.model != self.model
            || worktree_root(&live.scope) != worktree_root(&self.binding)
        {
            return Err(PREAMBLE_SCOPE_CHANGED.to_owned());
        }
        let active = refact_core::active_context::active_context(&session.messages)
            .map_err(|error| error.to_string())?;
        if head_digest(&active.messages) != self.head {
            return Err(UNGOVERNED_DISPATCH.to_owned());
        }
        if let Some(pin) = self.sent_head.get() {
            pin.verify_locked(session)?;
        }
        Ok(live.scope)
    }

    /// Only call while committing the first checkpoint under this pin's exact owner lock.
    pub(super) fn pin_committed_sent_head(&self, session: &ChatSession) {
        if let Some(head) = SentHeadPin::capture(&session.thread) {
            self.sent_head.get_or_init(|| head);
        }
    }

    /// Resolve the project's current mapping outside the session lock and then recheck the
    /// binding under that lock. Registry publications and task custody are not send authority.
    pub(super) fn verify_rebound_scope(
        &self,
        gcx: &crate::global_context::GlobalContext,
        binding: &crate::yaml_configs::mode_scope::ScopeBinding,
    ) -> Result<(), String> {
        if binding.resolve(gcx) != self.scope {
            return Err(PREAMBLE_SCOPE_CHANGED.to_owned());
        }
        Ok(())
    }
}

pub(crate) struct ProviderGovernanceSnapshot {
    chat_id: String,
    identity: PreambleIdentity,
    head: Option<[u8; 32]>,
    sent_head: Option<SentHeadPin>,
}

impl ProviderGovernanceSnapshot {
    pub(crate) fn resolve(self, gcx: &crate::global_context::GlobalContext) -> ProviderGovernance {
        let scope = self.identity.scope.resolve(gcx);
        ProviderGovernance {
            chat_id: self.chat_id,
            mode: self.identity.mode,
            model: self.identity.model,
            binding: self.identity.scope,
            scope,
            head: self.head,
            sent_head: Arc::new(self.sent_head.map_or_else(std::sync::OnceLock::new, std::sync::OnceLock::from)),
        }
    }
}

/// The tools a decided request offers its model and the code-mode view of them, and its
/// governing message with the generated instructions rendered for them.
#[derive(Clone)]
struct DecidedRequest {
    supports_tools: bool,
    view: RequestView,
    head: Option<ChatMessage>,
}

/// The tools a request offers and the code-mode authority its generated instructions describe.
#[derive(Clone)]
struct RequestView {
    tools: Vec<refact_tool_api::ToolDesc>,
    code_mode: Option<refact_chat_api::CodeModeStatus>,
    authorized: Option<Vec<refact_tool_api::ToolDesc>>,
    mcp_lazy_active: bool,
    restricted: bool,
    authority: crate::tools::tools_list::ProviderToolCeiling,
    scope: crate::yaml_configs::mode_scope::ModeScope,
}

impl RequestView {
    fn code_mode_active(&self) -> bool {
        self.code_mode.as_ref().is_some_and(|status| status.active)
    }
}

/// The tools `catalog` offers a request of `thread` and their code-mode view. `allowed_tools` is
/// the command allowance captured with the chat's scope, not a second read of its session.
async fn request_view(
    app: &AppState,
    thread: &ThreadParams,
    chat_id: &str,
    supports_tools: bool,
    catalog: &refact_runtime_api::ToolCatalogSnapshot,
    allowed_tools: Vec<String>,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> RequestView {
    use crate::tools::tools_list::{
        project_provider_tools, provider_tool_allowed, provider_tool_ceiling_with,
    };
    let authority = provider_tool_ceiling_with(app, chat_id, allowed_tools).await;
    let (tools, code_mode) =
        project_provider_tools(app, thread, supports_tools, &catalog.index.tools, |name| {
            provider_tool_allowed(&authority, name)
        })
        .await;
    let mut tools = tools.into_owned();
    let active = code_mode.as_ref().is_some_and(|status| status.active);
    let (authorized, mcp_lazy_active, restricted) = if active {
        let (authorized, lazy, restricted) = crate::tools::tools_list::render_code_mode_authority(
            scope,
            &catalog.index,
            &authority,
            &mut tools,
        )
        .await;
        // Borrowed: every catalog tool is authorized.
        let authorized = match authorized {
            std::borrow::Cow::Owned(authorized) => Some(authorized),
            std::borrow::Cow::Borrowed(_) => None,
        };
        (authorized, lazy, restricted)
    } else {
        (None, catalog.index.mcp_lazy_mode, false)
    };
    RequestView {
        tools,
        code_mode,
        authorized,
        mcp_lazy_active,
        restricted,
        authority,
        scope: scope.clone(),
    }
}

pub(crate) const SENT_HEAD_CHANGED: &str = "This chat's governing instructions differ from the previously sent head. \
    No request was sent. Rebuild the context or start a new chat.";

/// Present only for a frozen system message backed by a sent-provider checkpoint. Ordinary
/// publications do not reset that checkpoint; a committed rebuild/repair does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SentHeadPin([u8; 32]);

impl SentHeadPin {
    fn text(thread: &ThreadParams) -> Option<&str> {
        thread.sent_provider_history.as_ref()?;
        thread.frozen_request_prefix.as_ref()?.system_prompt.as_deref()
    }

    fn capture(thread: &ThreadParams) -> Option<Self> {
        use sha2::Digest;
        Some(Self(sha2::Sha256::digest(Self::text(thread)?.as_bytes()).into()))
    }

    pub(crate) fn verify_locked(self, session: &ChatSession) -> Result<(), &'static str> {
        if Self::capture(&session.thread) == Some(self) {
            Ok(())
        } else {
            Err(SENT_HEAD_CHANGED)
        }
    }
}

/// A frozen prefix is not a source of literal governing instructions. The head as sent can
/// differ from the installed message only where the renderer substituted its generated section.
fn sent_generated_head(installed: &str, sent: &str) -> bool {
    if sent.trim().is_empty() {
        return false;
    }
    if installed == sent {
        return true;
    }
    const MARKER: &str = "%CODE_MODE%";
    let range = super::prompt_snippets::python_instructions_range(installed)
        .or_else(|| installed.find(MARKER).map(|start| start..start + MARKER.len()));
    let Some(range) = range else {
        return false;
    };
    let Some(section) = sent
        .strip_prefix(&installed[..range.start])
        .and_then(|text| text.strip_suffix(&installed[range.end..]))
    else {
        return false;
    };
    // A turn without Python renders an empty section; a marker replacement can have a
    // trailing newline. Never accept an extra literal rule inside the substituted section.
    let section = section.strip_suffix('\n').unwrap_or(section);
    section.is_empty()
        || super::prompt_snippets::python_instructions_range(section) == Some(0..section.len())
}

/// Renders the generated instructions of the governing message in `messages` for `view`.
async fn refresh_generated_instructions(
    app: &AppState,
    messages: &mut [ChatMessage],
    thread: &ThreadParams,
    catalog: &refact_runtime_api::ToolCatalogSnapshot,
    view: &RequestView,
) -> Result<(), &'static str> {
    // A publication can change the examples a new chat would get, but cannot edit a head
    // already sent to the provider. A rebuild or explicit exposure toggle clears the checkpoint.
    if let Some(sent) = SentHeadPin::text(thread) {
        let installed = messages
            .first_mut()
            .filter(|message| message.role == "system")
            .and_then(|message| match &mut message.content {
                ChatContent::SimpleText(text) => Some(text),
                _ => None,
            })
            .ok_or(SENT_HEAD_CHANGED)?;
        if !sent_generated_head(installed, sent) {
            return Err(SENT_HEAD_CHANGED);
        }
        if installed != sent {
            *installed = sent.to_owned();
        }
        return Ok(());
    }
    super::prompts::refresh_code_mode_prompt_with(
        app,
        messages,
        thread,
        view.authorized.as_deref().unwrap_or(&catalog.index.tools),
        &view.tools,
        view.code_mode_active(),
        view.mcp_lazy_active,
        view.restricted,
        super::prompts::PromptAuthority::Projected(&view.authority, &view.scope),
    )
    .await;
    Ok(())
}

/// The decision for a turn whose active governing message is `head`: the request its catalog
/// gives the turn's model, with that message as the request sends it.
async fn decide(
    app: &AppState,
    thread: &ThreadParams,
    identity: PreambleIdentity,
    scope: crate::yaml_configs::mode_scope::ModeScope,
    head: Option<ChatMessage>,
    decided: Option<(Arc<refact_runtime_api::ToolCatalogSnapshot>, bool, Vec<String>)>,
) -> Result<Governance, String> {
    let digest = head_digest(head.as_slice());
    let sent_head = SentHeadPin::capture(thread);
    let Some((catalog, supports_tools, allowed_tools)) = decided else {
        return Ok(Governance {
            identity,
            scope,
            head: digest,
            sent_head,
            catalog: None,
            request: None,
        });
    };
    let view = request_view(
        app,
        thread,
        &thread.id,
        supports_tools,
        &catalog,
        allowed_tools,
        &scope,
    )
    .await;
    let stored = head.filter(|message| message.role == "system");
    let mut head = stored.iter().cloned().collect::<Vec<_>>();
    refresh_generated_instructions(app, &mut head, thread, &catalog, &view).await?;
    // Rendering its generated instructions never leaves a governing message without content: a
    // catalog that lost the tools they describe applies when the message is next installed.
    if governing(&head) != Governing::Present {
        head = stored.into_iter().collect();
    }
    Ok(Governance {
        identity,
        scope,
        head: digest,
        sent_head,
        catalog: Some(catalog),
        request: Some(DecidedRequest {
            supports_tools,
            view,
            head: head.into_iter().next(),
        }),
    })
}

/// The catalog a turn's governance is decided with and its request is sent with, and whether the
/// turn's model takes tools: the chat's own catalog when it matches the turn's intent, else its
/// scope's current one. `None` when the turn's model is unknown.
async fn decision_catalog(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    thread: &ThreadParams,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> Option<(Arc<refact_runtime_api::ToolCatalogSnapshot>, bool, Vec<String>)> {
    let intent = tool_catalog_intent_for_thread(app, thread).await;
    let (cached, chat_id, allowed_tools) = {
        let session = session_arc.lock().await;
        (
            session
                .tool_catalog
                .clone()
                .filter(|catalog| catalog.intent == intent),
            session.chat_id.clone(),
            session.active_command.allowed_tools.clone(),
        )
    };
    let caps = instant_settings::published_caps(&app.gcx).await.ok()?;
    let model = crate::caps::resolve_chat_model(caps, &thread.model).ok()?;
    if let Some(cached) = cached {
        return Some((cached, model.supports_tools, allowed_tools));
    }
    let execution_scope = thread
        .worktree
        .as_ref()
        .map(|worktree| worktree.root.to_string_lossy().into_owned());
    let catalog = app
        .tool_registry
        .acquire_tool_catalog_in_scope(
            &thread.mode,
            Some(&model.base.id),
            execution_scope.as_deref(),
            intent,
            Some(&scope.to_catalog()),
        )
        .await;
    let catalog = crate::tools::tools_list::filter_tool_catalog_for_chat_with(
        app,
        &chat_id,
        &allowed_tools,
        catalog,
    )
    .await;
    Some((catalog, model.supports_tools, allowed_tools))
}

const SKILL_HISTORY_CHANGED: &str =
    "Chat history changed while preparing skill context. Please retry.";

fn skill_history_digest(messages: &[ChatMessage]) -> Result<[u8; 32], String> {
    use sha2::Digest;
    let visible: Vec<_> = messages.iter()
        .filter(|message| !refact_core::chat_types::is_never_model_visible(message))
        .collect();
    let bytes = serde_json::to_vec(&visible).map_err(|error| error.to_string())?;
    Ok(sha2::Sha256::digest(bytes).into())
}

fn verify_skill_history(
    session: &ChatSession,
    version: u64,
    settings: refact_chat_api::versioned_settings::SettingsRevision,
    expected: Option<[u8; 32]>,
) -> Result<(), String> {
    let Some(expected) = expected.filter(|_| session.trajectory_version != version) else {
        return Ok(());
    };
    if session.settings_revision() != settings || session.has_pending_tool_result_window() {
        return Err(SKILL_HISTORY_CHANGED.into());
    }
    // The persistence version also changes for metadata such as the generated title.
    let mut messages = refact_core::active_context::active_context(&session.messages)
        .map_err(|error| error.to_string())?
        .messages;
    if session.task_goal_messages.is_some() {
        let controls = session.try_accepted_control_projection()?.messages;
        super::linearize::append_task_goal_context(&mut messages, controls);
    }
    if skill_history_digest(&messages)? != expected {
        return Err(SKILL_HISTORY_CHANGED.into());
    }
    Ok(())
}

/// The digest of the governing system message at the head of `messages`, if one leads them.
fn head_digest(messages: &[ChatMessage]) -> Option<[u8; 32]> {
    use sha2::Digest;
    let head = messages.first().filter(|message| message.role == "system")?;
    let content = head.content.content_text_only();
    (!content.trim().is_empty()).then(|| sha2::Sha256::digest(content.as_bytes()).into())
}

/// Only for a refusal proven to precede handoff. `start_stream` installed an empty assistant
/// draft with this attempt's unique ID. Never clear a replacement draft or accepted output.
fn refuse_unsent_draft(session: &mut ChatSession, draft_id: &str) {
    if session.runtime.state != SessionState::Generating
        || session.draft_usage.is_some()
        || !session.draft_message.as_ref().is_some_and(|draft| {
            draft.message_id == draft_id
                && draft.role == "assistant"
                && matches!(&draft.content, ChatContent::SimpleText(text) if text.is_empty())
                && draft.finish_reason.is_none()
                && draft.reasoning_content.is_none()
                && draft.thinking_blocks.is_none()
                && draft.tool_calls.is_none()
                && draft.server_content_blocks.is_empty()
                && draft.citations.is_empty()
                && draft.usage.is_none()
                && draft.extra.is_empty()
        })
    {
        return;
    }
    // Removes the draft and resets its usage/timestamp; does not pause, enqueue, or retry.
    session.discard_draft_for_pause();
    finish_preamble_recovery(session, SENT_HEAD_CHANGED.to_owned());
}

use super::notifications::{DeliveryState, RecoveryCode};

fn preamble_recovery_details(reason: &str) -> (RecoveryCode, &'static str) {
    if reason == SENT_HEAD_CHANGED {
        (RecoveryCode::ContextRebuildRequired, "The governing instructions differ from those already sent.")
    } else if reason == PREAMBLE_SCOPE_CHANGED || reason == SETTINGS_DISPATCH_REFUSED
        || reason.starts_with("the confirmed draft")
    {
        (RecoveryCode::AuthorityChanged, "Reply did not start because its configuration or authority changed.")
    } else if reason == PREAMBLE_PROVIDER_UNAVAILABLE {
        (RecoveryCode::ProviderUnavailable, PREAMBLE_PROVIDER_UNAVAILABLE)
    } else if reason == PREAMBLE_STARTUP_MODEL_TIMEOUT {
        (RecoveryCode::ProviderUnavailable, PREAMBLE_STARTUP_MODEL_TIMEOUT)
    } else if reason.starts_with(PREAMBLE_MODE_UNAVAILABLE) {
        (RecoveryCode::ModeUnavailable, PREAMBLE_MODE_UNAVAILABLE)
    } else {
        (RecoveryCode::PreambleUnavailable, "Reply did not start because its governing instructions could not be prepared.")
    }
}

#[cfg(test)]
tokio::task_local! {
    static PREAMBLE_REFUSAL: std::cell::RefCell<Option<String>>;
}

fn finish_preamble_recovery(session: &mut ChatSession, reason: String) {
    #[cfg(test)]
    let _ = PREAMBLE_REFUSAL.try_with(|refusal| refusal.replace(Some(reason.clone())));
    let (code, message) = preamble_recovery_details(&reason);
    session.finish_recoverable_reply(code, DeliveryState::KnownUnsent, message);
}

/// Only call with metadata copied from a live, trusted session. Stateless callers
/// retain the registry's Policy default; a mode name is never evidence of authority.
pub(crate) async fn tool_catalog_intent_for_thread(
    app: &AppState,
    thread: &ThreadParams,
) -> refact_runtime_api::ToolCatalogIntent {
    use refact_runtime_api::ToolCatalogIntent;
    let user_lineage = match thread.link_type.as_deref() {
        Some("handoff" | "mode_transition" | "branch") => true,
        None => thread.parent_id.is_none(),
        Some(_) => false,
    };
    if !user_lineage
        || thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
        || app
            .agents
            .find_agent_id_by_child_chat_id(&thread.id)
            .await
            .is_some()
    {
        ToolCatalogIntent::Policy
    } else {
        ToolCatalogIntent::UserFacing
    }
}

async fn refresh_generation_skills(
    app: &AppState, session: &Arc<AMutex<ChatSession>>, model: &str,
) {
    use crate::ext::skill_activation::{refresh_chat_skills_for_generation, StartupWorkflow};
    let startup = {
        let live = session.lock().await;
        refact_core::active_context::active_context(&live.messages)
            .ok()
            .and_then(|active| StartupWorkflow::from_preamble(&live.thread.mode, &active.messages))
    };
    refresh_chat_skills_for_generation(app, session, startup, Some(model)).await;
}

type DispatchIdentity = Arc<std::sync::Mutex<instant_settings::CompressionCapFence>>;

fn preamble_dispatch(session: &ChatSession) -> Option<DispatchIdentity> {
    session.settings.lock().unwrap().awaiting_dispatch.as_ref()
        .map(|pin| pin.compression_cap.clone())
}

pub(crate) struct PreambleRecovery {
    reason: String,
    execution: Arc<AtomicBool>,
    turn_id: Option<u32>,
    dispatch: Option<DispatchIdentity>,
}

impl PreambleRecovery {
    fn capture(session: &ChatSession) -> Self {
        Self {
            reason: "the preamble inputs changed".into(),
            execution: session.execution_abort.clone(),
            turn_id: active_progress_turn(session),
            dispatch: preamble_dispatch(session),
        }
    }

    fn same_attempt(&self, session: &ChatSession) -> bool {
        Arc::ptr_eq(&self.execution, &session.execution_abort)
            && self.turn_id == active_progress_turn(session)
            && match (&self.dispatch, preamble_dispatch(session)) {
                (Some(expected), Some(current)) => Arc::ptr_eq(expected, &current),
                (None, None) => true,
                _ => false,
            }
    }

    async fn report(self, app: &AppState, session_arc: &Arc<AMutex<ChatSession>>) {
        let mut session = session_arc.lock().await;
        warn!(chat_id = %session.chat_id, reason = self.reason, "Preamble admission refused");
        let Some(_owner) = app.chat.sessions.owner_guard(&session.chat_id)
            .filter(|owner| owner.is_owner(session_arc)) else { return; };
        if !self.same_attempt(&session) || !instant_settings::admission_scope_open(&session) {
            return;
        }
        if preamble_cancelled(app, &session) {
            session.advance_current_turn_progress(TurnProgressStage::Cancelled);
        } else {
            finish_preamble_recovery(&mut session, self.reason);
        }
        drop(session);
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
}

fn preamble_cancelled(app: &AppState, session: &ChatSession) -> bool {
    app.gcx.shutdown.is_cancelled()
        || app.runtime.shutdown_flag.load(Ordering::Acquire)
        || session.execution_abort.load(Ordering::Acquire)
        || session.execution_cancellation.is_cancelled()
        || session.user_interrupt_flag.load(Ordering::Acquire)
}

/// What a chat's governing instructions are built from: the running turn's pinned settings and
/// the chat's scope binding (its worktree, project root or admission scope), which resolves to
/// the one mode scope every lookup of the turn uses. Edits to anything else never discard
/// prepared instructions.
#[derive(Clone, PartialEq)]
struct PreambleIdentity {
    mode: String,
    model: String,
    include_project_info: bool,
    task_meta: Option<TaskMeta>,
    scope: crate::yaml_configs::mode_scope::ScopeBinding,
}

impl PreambleIdentity {
    fn of(session: &ChatSession) -> (Self, ThreadParams) {
        let mut thread = session.effective_thread();
        thread.model = effective_generation_model(
            &thread.model,
            session.active_command.model_override.as_deref(),
        )
        .to_owned();
        let mut scope = crate::yaml_configs::mode_scope::ScopeBinding::of(session);
        scope.worktree = thread.worktree.clone();
        let identity = Self {
            mode: thread.mode.clone(),
            model: thread.model.clone(),
            include_project_info: thread.include_project_info,
            task_meta: thread.task_meta.clone(),
            scope,
        };
        (identity, thread)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Governing {
    Present,
    Missing,
    Empty,
}

fn governing(active: &[ChatMessage]) -> Governing {
    match active.first() {
        Some(message) if message.role == "system" => {
            if message.content.content_text_only().trim().is_empty() {
                Governing::Empty
            } else {
                Governing::Present
            }
        }
        _ => Governing::Missing,
    }
}

pub(super) const PREAMBLE_SCOPE_CHANGED: &str = "This chat's mode, model, task, worktree or project changed \
    while its instructions were being prepared. Send the message again.";

pub(super) const UNGOVERNED_DISPATCH: &str = "This chat's instructions were missing from the request, so it \
    was not sent. Send the message again.";

const PREAMBLE_PROVIDER_UNAVAILABLE: &str = "Reply did not start because the selected provider or model is unavailable.";
const PREAMBLE_STARTUP_MODEL_TIMEOUT: &str = "Reply did not start because model setup did not finish in time.";
const PREAMBLE_MODE_UNAVAILABLE: &str = "Reply did not start because the selected mode is unavailable.";

/// What a chat's mode decides about the system message that governs its requests.
enum Policy {
    /// A special mode's mixer builds the system message itself.
    Mixer(String),
    /// The mode's prompt is explicitly empty: its requests carry no governing message.
    Empty,
    /// The mode's prompt template: its rendering must govern every request.
    Prompt(String),
}

/// The policy of the chat's mode in `scope`. Err refuses the turn: the mode is unavailable.
async fn mode_policy(
    app: &AppState,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
    thread: &ThreadParams,
) -> Result<Policy, String> {
    let canonical = crate::call_validation::canonical_mode_id(&thread.mode)
        .unwrap_or_else(|_| "agent".to_string());
    let base = super::prompts::resolve_mode_system_prompt(
        app.clone(),
        Some(scope),
        &thread.mode,
        Some(&thread.model),
    )
    .await?;
    Ok(if matches!(canonical.as_str(), "configurator" | "setup") {
        Policy::Mixer(base)
    } else if base.trim().is_empty() {
        Policy::Empty
    } else {
        Policy::Prompt(base)
    })
}

/// Builds the same special-mode head used for a fresh chat, without altering its history.
async fn mixer_system_content(
    app: &AppState,
    meta: &ChatMeta,
    tool_names: std::collections::HashSet<String>,
    pinned: &super::prompts::PinnedPrompt<'_>,
    template: &str,
) -> String {
    let mut scratch = vec![ChatMessage::new("user".to_string(), String::new())];
    let mut streamed = crate::scratchpads::scratchpad_utils::HasRagResults::new();
    super::prompts::mix_special_mode_messages(
        app, meta, &mut scratch, &mut streamed, template.to_owned(), tool_names, pinned.scope,
        &pinned.thread.task_meta, Some(pinned),
    ).await;
    scratch
        .first()
        .filter(|message| message.role == "system")
        .map(|message| message.content.content_text_only())
        .unwrap_or_default()
}

fn rendered_empty(mode: &str) -> String {
    format!(
        "This chat's instructions could not be prepared: mode '{mode}' has a prompt, but it \
         rendered empty with this chat's settings (for example, with project information turned \
         off). Change the mode's prompt or the chat's settings and send the message again."
    )
}

/// The record of a history governed by its mode's explicitly empty prompt in `scope`.
fn empty_prompt_governance(
    thread: &ThreadParams,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> refact_chat_api::EmptyPromptGovernance {
    refact_chat_api::EmptyPromptGovernance {
        mode: crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&thread.mode)
            .to_string(),
        scope_root: scope.root().map(std::path::Path::to_path_buf),
    }
}

/// Saved with the chat's next snapshot, which the turn's reply causes. A restore without it
/// treats the empty head as ungoverned and repairs it like a context rebuild.
fn record_governance(
    session: &mut ChatSession,
    record: Option<refact_chat_api::EmptyPromptGovernance>,
) {
    if session.empty_prompt_governance != record {
        session.empty_prompt_governance = record;
    }
}

/// Builds governing instructions from the turn's pinned settings in the chat's scope and installs
/// them into the live turn while that identity holds. The mode's policy decides: a prompt governs
/// every request, an explicitly empty prompt none. A fresh chat gets its whole preamble. A history
/// sent under an explicitly empty prompt keeps its head while it is the history as sent, so a
/// prompt published for that mode later applies at the next context boundary. A history without
/// the governing message its mode requires is repaired like a context rebuild: the message is
/// installed and its provider history starts afresh. Err refuses the turn.
/// `dispatching`: the decision is for a request about to be sent, not for turn preparation.
async fn ensure_session_preamble_inner(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    dispatching: bool,
) -> Result<Governance, String> {
    let gcx = app.gcx.clone();
    let (attempt, draft, modes, revision) = {
        let session = session_arc.lock().await;
        let settings = session.settings.lock().unwrap();
        let draft = settings.awaiting_dispatch.as_ref().and_then(|pin| pin.draft_receipt.clone());
        drop(settings);
        (
            PreambleRecovery::capture(&session),
            draft,
            session.committed_dispatch_modes(),
            session.settings_revision(),
        )
    };
    let discovery_revision = draft.as_ref().map(|_| super::preamble_cache::Revision::read(&gcx));
    let (privacy, privacy_commit) = {
        let privacy = gcx.privacy_settings.read().unwrap();
        (privacy.clone(), gcx.privacy_commit.current())
    };
    let captured = {
        let session = session_arc.lock().await;
        let (identity, thread) = PreambleIdentity::of(&session);
        match refact_core::active_context::active_context(&session.messages) {
            Ok(active) => {
                let report_index = active.report_index;
                let active = active.messages;
                let active_snapshot = active.clone();
                let has_proj = active.iter().any(|m| {
                    m.role == "context_file"
                        && m.tool_call_id == crate::chat::system_context::PROJECT_CONTEXT_MARKER
                });
                Ok((
                    identity,
                    thread,
                    session.chat_id.clone(),
                    provider_history_started(&session),
                    session.thread.sent_provider_history.is_some(),
                    governing(&active),
                    has_proj,
                    report_index,
                    active_snapshot,
                    active,
                    session.empty_prompt_governance.clone(),
                    session.active_command.allowed_tools.clone(),
                ))
            }
            Err(error) => {
                warn!("Skipping preamble for {}: {}", session.chat_id, error);
                Err(identity)
            }
        }
    };
    let (
        identity,
        thread,
        chat_id,
        history,
        sent,
        governed,
        has_project_context,
        active_report_index,
        active_snapshot,
        messages,
        recorded,
        allowed_tools,
    ) = match captured {
        Ok(captured) => captured,
        Err(identity) => {
            let scope = identity.scope.resolve(&gcx);
            return Ok(Governance {
                identity,
                scope,
                head: None,
                sent_head: None,
                catalog: None,
                request: None,
            });
        }
    };
    let scope = identity.scope.resolve(&gcx);
    let draft_provider = if let Some((receipt, captured)) = draft.as_ref().zip(discovery_revision.as_ref()) {
        if identity.scope.project_root != receipt.effective_project_root
            || captured.discovery_roots() != receipt.discovery_roots.as_slice()
            || captured.try_pin_workspace(&gcx).is_none()
        {
            return Err("the confirmed draft workspace changed".into());
        }
        let provider = receipt.provider_pin(&receipt.thread.model);
        if thread.model != receipt.thread.model || provider.verify_published(&gcx.provider_dispatch_authority).is_err() {
            return Err("the confirmed draft provider changed".into());
        }
        Some(provider)
    } else {
        None
    };
    let policy = match mode_policy(&app, &scope, &thread).await {
        Ok(policy) => {
            #[cfg(test)]
            if let Some(hook) = preamble_hooks::at(&chat_id, preamble_hooks::Point::AfterPolicy) {
                hook().await;
            }
            policy
        }
        Err(reason) => {
            // The point where its instructions would have been installed refuses the turn.
            #[cfg(test)]
            if let Some(hook) = preamble_hooks::at(&chat_id, preamble_hooks::Point::BeforeInstall)
            {
                hook().await;
            }
            tracing::debug!(%reason, "Mode policy unavailable for preamble");
            return Err(format!("{PREAMBLE_MODE_UNAVAILABLE} {reason}"));
        }
    };
    let empty_record = empty_prompt_governance(&thread, &scope);
    // The history the provider holds was sent under this mode's explicitly empty prompt.
    let sent_empty = history && sent && recorded.as_ref() == Some(&empty_record);
    let initial = !history
        && (governed == Governing::Missing
            || (!has_project_context && thread.include_project_info));
    // A history without the message its mode governs with: a prompt's, or the one a special
    // mode's mixer builds, which only a fresh chat gets from the mixer itself.
    let repair = governed != Governing::Present
        && match policy {
            Policy::Prompt(_) => (history || governed == Governing::Empty) && !sent_empty,
            Policy::Mixer(_) => history || governed == Governing::Empty,
            Policy::Empty => false,
        };
    if !initial && !repair {
        if matches!(policy, Policy::Empty) {
            let mut session = session_arc.lock().await;
            if PreambleIdentity::of(&session).0 == identity {
                record_governance(&mut session, Some(empty_record));
            }
        }
        let decided = match dispatching {
            true => decision_catalog(&app, &session_arc, &thread, &scope).await,
            false => None,
        };
        let head = messages.into_iter().next();
        return decide(&app, &thread, identity, scope, head, decided).await;
    }
    let unavailable =
        |reason: String| format!("This chat's instructions could not be prepared: {reason}");

    let caps_span = perf_diagnostics::span(PerfComponent::PreambleCaps, None, None);
    let caps = match if let Some(receipt) = &draft {
        Ok((receipt.caps.clone(), receipt.published.clone()))
    } else {
        instant_settings::published_caps_with_authority(&gcx).await
    } {
        Ok(caps) => caps,
        Err(e) => {
            caps_span.finish(PerfOutcome::Failure, None, None, None, None);
            return Err(if e.message == SETTINGS_DISPATCH_REFUSED {
                SETTINGS_DISPATCH_REFUSED
            } else {
                PREAMBLE_PROVIDER_UNAVAILABLE
            }.into());
        }
    };
    let (caps, publication) = caps;
    let model_rec = match crate::caps::resolve_chat_model(caps.clone(), &thread.model) {
        Ok(rec) => rec,
        Err(_) => {
            caps_span.finish(PerfOutcome::Failure, None, None, None, None);
            return Err(PREAMBLE_PROVIDER_UNAVAILABLE.into());
        }
    };
    caps_span.finish(PerfOutcome::Success, None, None, None, None);

    let execution_scope = thread
        .worktree
        .as_ref()
        .map(|worktree| worktree.root.to_string_lossy().into_owned());
    let intent = tool_catalog_intent_for_thread(&app, &thread).await;
    let catalog_span = perf_diagnostics::span(PerfComponent::PreambleCatalog, None, None);
    let tools_for_mode = app
        .tool_registry
        .acquire_tool_catalog_in_scope(
            &thread.mode,
            Some(&model_rec.base.id),
            execution_scope.as_deref(),
            intent,
            Some(&scope.to_catalog()),
        )
        .await;
    let tools_for_mode = crate::tools::tools_list::filter_tool_catalog_for_chat_with(
        &app,
        &chat_id,
        &allowed_tools,
        tools_for_mode,
    )
    .await;
    catalog_span.finish(PerfOutcome::Success, None, None, None, None);
    let decided_catalog = tools_for_mode.clone();
    let tools_for_mode = &tools_for_mode.index;
    let mcp_lazy_total =
        (initial && tools_for_mode.mcp_lazy_mode).then_some(tools_for_mode.mcp_total_count);
    let tool_names: std::collections::HashSet<String> = tools_for_mode
        .tools
        .iter()
        .map(|t| t.name.clone())
        .collect();

    let meta = ChatMeta {
        chat_id: chat_id.clone(),
        chat_mode: thread.mode.clone(),
        chat_remote: false,
        current_config_file: String::new(),
        context_tokens_cap: thread.context_tokens_cap,
        include_project_info: thread.include_project_info,
        request_attempt_id: Uuid::new_v4().to_string(),
        worktree: thread.worktree.clone(),
    };
    let pinned = super::prompts::PinnedPrompt {
        thread: &thread,
        scope: &scope,
        allowed_tools: &allowed_tools,
        template: match &policy {
            Policy::Prompt(template) | Policy::Mixer(template) => Some(template.as_str()),
            Policy::Empty => Some(""),
        },
    };

    let prompt_span = perf_diagnostics::span(PerfComponent::PreamblePrompt, None, None);
    let prepared = if initial {
        let mut has_rag_results = crate::scratchpads::scratchpad_utils::HasRagResults::new();
        let discovery = if thread.include_project_info && !has_project_context {
            let result = if let Some(revision) = &discovery_revision {
                gcx.preamble_cache.discovery_at(&gcx, &scope, revision.discovery_roots().to_vec(), Some(revision)).await
            } else {
                gcx.preamble_cache.discovery(&gcx, &scope).await
            };
            Some(result.map_err(&unavailable)?)
        } else {
            None
        };
        Some(
            super::prompts::prepend_with_workspace_discovery(
                app.clone(),
                messages,
                &meta,
                &thread.task_meta,
                &mut has_rag_results,
                tool_names.clone(),
                &thread.mode,
                &thread.model,
                discovery.as_deref(),
                Some(&scope),
                Some(&pinned),
            )
            .await,
        )
    } else {
        None
    };
    let repaired = match &policy {
        Policy::Prompt(base) if repair => Some(
            super::prompts::system_prompt_add_extra_instructions_for(
                app.clone(),
                base.clone(),
                tool_names,
                &meta,
                &thread.task_meta,
                &thread.mode,
                Some(&pinned),
            )
            .await,
        ),
        Policy::Mixer(template) if repair => {
            Some(mixer_system_content(&app, &meta, tool_names, &pinned, template).await)
        }
        _ => None,
    };
    let refused = matches!(prepared, Some(Err(_)));
    let outcome = if refused {
        PerfOutcome::Failure
    } else {
        PerfOutcome::Success
    };
    prompt_span.finish(outcome, None, None, None, None);
    let prepared = prepared.transpose()?;
    // A prompt that renders empty governs nothing: it is never sent as an explicitly empty one.
    let prepared_empty = matches!(policy, Policy::Prompt(_) | Policy::Mixer(_))
        && prepared.as_ref().is_some_and(|prepared| {
            governed == Governing::Missing && governing(&prepared.messages) != Governing::Present
        });
    let repaired_empty = repaired
        .as_ref()
        .is_some_and(|content| content.trim().is_empty());
    if prepared_empty || repaired_empty {
        return Err(rendered_empty(&thread.mode));
    }
    #[cfg(test)]
    if let Some(hook) = preamble_hooks::at(&chat_id, preamble_hooks::Point::BeforeInstall) {
        hook().await;
    }

    #[cfg(test)]
    if let Some(prepared) = &prepared {
        preamble_install_tests::confirmed::before_install(&prepared.messages).await;
    }
    let install_workspace = discovery_revision.as_ref().map(|_| super::preamble_cache::Revision::read(&gcx));
    let startup_wait_until = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let (active_skill, skills_info, head) = 'install: loop {
        let cancelled = 'commit: {
            let mut session = session_arc.lock().await;
            let _owner = app.chat.sessions.owner_guard(&chat_id)
                .filter(|owner| owner.is_owner(&session_arc))
                .ok_or_else(|| PREAMBLE_SCOPE_CHANGED.to_owned())?;
            let _workspace = if let Some((original, current)) = discovery_revision.as_ref().zip(install_workspace.as_ref()) {
                if original.discovery_roots() != current.discovery_roots() || !original.same_registry(current) {
                    return Err("the confirmed draft workspace changed".into());
                }
                Some(current.try_pin_workspace(&gcx).ok_or("the confirmed draft workspace changed")?)
            } else { None };
            let privacy_now = gcx.privacy_settings.read().unwrap();
            let modes_current = match (&modes, session.committed_dispatch_modes()) {
                (Some(expected), Some(current)) => Arc::ptr_eq(expected, &current),
                (None, None) => true,
                _ => false,
            };
            if !attempt.same_attempt(&session) || !instant_settings::admission_scope_open(&session)
                || preamble_cancelled(&app, &session) || session.settings_revision() != revision
                || !refact_core::active_context::active_context(&session.messages).is_ok_and(|current| {
                    current.report_index == active_report_index
                        && current.messages.len() == active_snapshot.len()
                        && current.messages.iter().zip(&active_snapshot).all(|(current, captured)| {
                            current.message_id == captured.message_id
                                && current.role == captured.role
                                && current.content == captured.content
                                && current.tool_call_id == captured.tool_call_id
                        })
                })
                || !modes_current
                || privacy_commit.is_none() || privacy_commit != gcx.privacy_commit.current()
                || privacy.privacy_rules.blocked != privacy_now.privacy_rules.blocked
                || privacy.privacy_rules.only_send_to_servers_I_control != privacy_now.privacy_rules.only_send_to_servers_I_control
            {
                return Err(PREAMBLE_SCOPE_CHANGED.to_owned());
            }
            if session.closed {
                return Ok(Governance {
                    identity,
                    scope,
                    head: None,
                    sent_head: None,
                    catalog: None,
                    request: None,
                });
            }
            if PreambleIdentity::of(&session).0 != identity {
                return Err(PREAMBLE_SCOPE_CHANGED.to_string());
            }
            let providers = gcx.provider_dispatch_authority.snapshot();
            let _caps_pin = match &draft_provider {
                Some(provider) if !gcx.provider_dispatch_authority.is_closed() && provider.matches(&providers) => None,
                Some(_) => return Err(PREAMBLE_SCOPE_CHANGED.to_owned()),
                None => match gcx.try_pin_chat_caps_distinguishing_busy(|current| {
                    super::preamble_cache::model_is_current(&thread.model, &model_rec, &publication, current, &providers)
                }) {
                    Ok(Some(pin)) => Some(pin),
                    Ok(None) => return Err(PREAMBLE_SCOPE_CHANGED.to_owned()),
                    Err(()) if initial && session.fresh_client_chat && attempt.turn_id == Some(1) => {
                        if tokio::time::Instant::now() >= startup_wait_until {
                            return Err(PREAMBLE_STARTUP_MODEL_TIMEOUT.to_owned());
                        }
                        session.advance_turn_progress(1, TurnProgressStage::WaitingForStartupModel);
                        break 'commit session.execution_cancellation.clone();
                    }
                    Err(()) => return Err(PREAMBLE_SCOPE_CHANGED.to_owned()),
                },
            };
            if session.turn_progress().is_some_and(|progress| progress.stage == TurnProgressStage::WaitingForStartupModel) {
                session.advance_current_turn_progress(TurnProgressStage::Preparing);
            }
            let skills_info = prepared.map(|prepared| {
                session.skills_available_count = prepared.skills.available_count;
                session.skills_included = prepared.skills.included_names.clone();
                let inserted = persist_preamble_messages(&mut session, &prepared.messages);
                if inserted > 0 {
                    info!("Saved {} preamble messages to session", inserted);
                }
                session.memories_deferred |= prepared.memories_deferred;
                prepared.skills
            });
            if let Some(content) = repaired {
                session
                    .install_governing_system(content)
                    .map_err(unavailable)?;
                if history {
                    session.reset_provider_history_for_repair();
                }
            }
            let active = refact_core::active_context::active_context(&session.messages)
                .map(|active| active.messages)
                .unwrap_or_default();
            match &policy {
                Policy::Prompt(_) if governing(&active) != Governing::Present => {
                    return Err(unavailable(
                        "its system message could not be installed".into(),
                    ));
                }
                Policy::Mixer(_) if governing(&active) != Governing::Present => {
                    return Err(unavailable(
                        "its system message could not be installed".into(),
                    ));
                }
                Policy::Prompt(_) => record_governance(&mut session, None),
                Policy::Empty => record_governance(&mut session, Some(empty_record)),
                Policy::Mixer(_) => record_governance(&mut session, None),
            }
            // The turn offers the catalog its governing message was prepared with: a publication
            // before its request is sent applies at the next turn.
            session.tool_catalog = Some(decided_catalog.clone());
            break 'install (
                session.thread.active_skill.clone(),
                skills_info,
                active.into_iter().next(),
            );
        };
        tokio::select! {
            _ = cancelled.cancelled() => return Err(PREAMBLE_SCOPE_CHANGED.to_owned()),
            _ = gcx.shutdown.cancelled() => return Err(PREAMBLE_SCOPE_CHANGED.to_owned()),
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
        }
    };
    if let Some(skills_info) = skills_info {
        super::send_events::publish_skills_changed(
            &app,
            &chat_id,
            skills_info.available_count,
            skills_info.included_names.clone(),
            active_skill,
        );
    }

    // Inject MCP lazy-mode discovery hint (once per session, idempotent via marker).
    // Detailed names and schemas are returned only when mcp_tool_search is called.
    if let Some(mcp_total) = mcp_lazy_total {
        let inserted = {
            let mut session = session_arc.lock().await;
            inject_mcp_lazy_hint(&mut session, mcp_total)
        };
        if inserted {
            info!("Injected MCP lazy discovery hint with {} tools", mcp_total);
        }
    }
    let decided = dispatching.then_some((decided_catalog, model_rec.supports_tools, allowed_tools));
    let mut thread = thread;
    // A repair starts a new provider history. Keep the selected model and settings but
    // do not render the repaired head with the pre-repair prefix.
    if repair && history {
        thread.sent_provider_history = None;
        thread.frozen_request_prefix = None;
    }
    decide(&app, &thread, identity, scope, head, decided).await
}

/// A first preamble that skipped project memories while the index was busy gets them at a later
/// preparation, inserted ahead of the new prompt without touching earlier messages.
async fn deliver_deferred_memories(app: &AppState, session_arc: &Arc<AMutex<ChatSession>>) {
    let (identity, include_project_info) = {
        let session = session_arc.lock().await;
        if !session.memories_deferred {
            return;
        }
        let (identity, thread) = PreambleIdentity::of(&session);
        (identity, thread.include_project_info)
    };
    let memories = if include_project_info {
        let scope = identity.scope.resolve(&app.gcx);
        let roots = scope
            .root()
            .map(|root| vec![root.to_path_buf()])
            .unwrap_or_default();
        let Some(memories) =
            crate::chat::system_context::committed_preamble_memories(app.gcx.clone(), &roots).await
        else {
            return;
        };
        memories
    } else {
        Vec::new()
    };
    let mut session = session_arc.lock().await;
    if PreambleIdentity::of(&session).0 != identity {
        return;
    }
    // Pending until delivered: a failed insert leaves them for the next preparation.
    let delivered = match crate::chat::system_context::create_memories_message(&memories) {
        None => Ok(()),
        Some(message) => session.insert_turn_context(message),
    };
    match delivered {
        Ok(()) => session.memories_deferred = false,
        Err(error) => warn!("Deferred project memories were not delivered: {error}"),
    }
}

type KnowledgeLookup = (EnrichmentTurnIdentity, ChatMessage);

#[cfg(test)]
tokio::task_local! {
    pub(super) static STREAM_CLAIM_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    pub(super) static KNOWLEDGE_PREPARATION_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static KNOWLEDGE_LOOKUP_STARTED: Arc<std::sync::atomic::AtomicUsize>;
    static KNOWLEDGE_LOOKUP_RESULT: std::cell::RefCell<Option<futures::future::BoxFuture<'static, Option<ChatMessage>>>>;
    /// Notified once the spawned work-context lookup has finished.
    static WORK_LOOKUP_DONE: Arc<tokio::sync::Notify>;
}

/// Test hooks run at points of a chat's turn, in whichever task runs it (the queue processor
/// included). Each hook is removed when the guard that installed it drops.
#[cfg(test)]
pub(crate) mod preamble_hooks {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub(crate) enum Point {
        /// After the turn's mode policy is read, before its instructions are prepared.
        AfterPolicy,
        /// After instructions are prepared, before they are installed.
        BeforeInstall,
        /// After the final preparation boundary, before the request is checked and sent.
        BeforeDispatch,
        /// After the decision, before capturing the effective request thread.
        BeforeThreadRecapture,
        /// After asynchronous request preparation, before the last send fence.
        AfterPrepare,
        /// At transport admission for each physical model attempt, before locking its owner.
        BeforeProviderAdmission,
        /// A replay-safe local overflow was classified; no provider request was sent.
        BeforeOverflowRecovery,
    }

    pub(crate) type Hook = Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

    type Hooks = Mutex<HashMap<(String, Point), Hook>>;
    static HOOKS: OnceLock<Hooks> = OnceLock::new();

    #[must_use = "the hook is removed when this guard drops"]
    pub(crate) struct Installed((String, Point));

    impl Drop for Installed {
        fn drop(&mut self) {
            if let Some(hooks) = HOOKS.get() {
                hooks.lock().unwrap().remove(&self.0);
            }
        }
    }

    pub(crate) fn set(chat_id: &str, point: Point, hook: Hook) -> Installed {
        let key = (chat_id.to_owned(), point);
        HOOKS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(key.clone(), hook);
        Installed(key)
    }

    pub(crate) fn at(chat_id: &str, point: Point) -> Option<Hook> {
        HOOKS
            .get()?
            .lock()
            .unwrap()
            .get(&(chat_id.to_owned(), point))
            .cloned()
    }
}

pub(crate) async fn refresh_code_mode_status(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
) {
    let (thread, allowed, model_override) = {
        let session = session_arc.lock().await;
        (
            session.thread.clone(),
            session.active_command.allowed_tools.clone(),
            session.active_command.model_override.clone(),
        )
    };
    let status =
        compute_code_mode_status(app, &thread, allowed.clone(), model_override.as_deref()).await;
    let mut session = session_arc.lock().await;
    if crate::tools::tools_list::same_provider_thread(&session.thread, &thread)
        && session.active_command.model_override == model_override
        && session.active_command.allowed_tools == allowed
    {
        session.set_code_mode_status(status);
    }
}

pub(crate) async fn compute_code_mode_status(
    app: &AppState,
    thread: &ThreadParams,
    allowed: Vec<String>,
    model_override: Option<&str>,
) -> Option<refact_chat_api::CodeModeStatus> {
    use crate::tools::tools_list::{
        code_mode_status, provider_tool_allowed, provider_child_tool_ceiling,
    };
    if thread.code_mode_enabled != Some(true) {
        return None;
    }
    let intent = tool_catalog_intent_for_thread(app, &thread).await;
    let scope = thread
        .worktree
        .as_ref()
        .map(|worktree| worktree.root.to_string_lossy().into_owned());
    let effective_model = effective_generation_model(&thread.model, model_override);
    let model = (!effective_model.is_empty()).then_some(effective_model);
    let has_python = app
        .tool_registry
        .mode_has_python(&thread.mode, model, scope.as_deref(), intent)
        .await;
    let authority = (allowed, provider_child_tool_ceiling(app, &thread.id).await);
    code_mode_status(
        app,
        &thread,
        crate::tools::tools_list::provider_model_supports_tools(app, effective_model).await,
        has_python,
        provider_tool_allowed(&authority, "python"),
    )
    .await
}

struct WorkContextInput {
    version: u64,
    model: String,
    worktree: Option<refact_chat_api::WorktreeMeta>,
    source_root: Option<std::path::PathBuf>,
    original_state: crate::coordination::capsule::CapsuleState,
}

struct WorkContextLookup {
    input: WorkContextInput,
    next_state: crate::coordination::capsule::CapsuleState,
    message: Option<ChatMessage>,
}

impl WorkContextInput {
    fn capture(session: &mut ChatSession) -> Option<Self> {
        if session.closed || !is_agentic_mode_id(&session.thread.mode) {
            return None;
        }
        let mut recovered = session.work_capsule_state.clone();
        recovered.reconcile(&session.messages);
        session.work_capsule_state = recovered;
        Some(Self {
            version: session.trajectory_version,
            model: session.thread.model.clone(),
            worktree: session.thread.worktree.clone(),
            source_root: crate::coordination::scope::session_source_root(session),
            original_state: session.work_capsule_state.clone(),
        })
    }

    async fn lookup(self, app: &AppState, chat_id: &str) -> Option<WorkContextLookup> {
        let mut next_state = self.original_state.clone();
        let message = crate::coordination::capsule::prepare_work_context(
            app,
            &mut next_state,
            chat_id,
            &self.model,
        )
        .await;
        if message
            .as_ref()
            .is_some_and(|msg| !crate::coordination::capsule::still_cleared(app, msg))
        {
            return None;
        }
        Some(WorkContextLookup {
            input: self,
            next_state,
            message,
        })
    }
}

impl WorkContextLookup {
    fn insert(self, app: &AppState, session: &mut ChatSession, version: u64) {
        if session.closed
            || self.input.version != version
            || session.thread.model != self.input.model
            || session.thread.worktree != self.input.worktree
            || crate::coordination::scope::session_source_root(session) != self.input.source_root
            || session.work_capsule_state != self.input.original_state
        {
            return;
        }
        // A capsule goes only to the destination it was cleared for; the send path never
        // clears it again, so another destination drops it.
        if self.message.as_ref().is_some_and(|capsule| {
            crate::coordination::capsule::cleared_destination(capsule)
                != Some(instant_enrichment::dispatch_destination(app, session))
        }) {
            return;
        }
        session.work_capsule_state = self.next_state;
        if let Some(message) = self.message {
            if let Err(error) = queue_context_at_tail(session, "chat.work_context", message) {
                warn!(%error, "Could not queue work context");
                return;
            }
        }
    }
}

fn capture_knowledge_input(
    session: &ChatSession,
) -> Option<(EnrichmentTurnIdentity, KnowledgeEnrichmentInput)> {
    if !session.turn_auto_enrichment_enabled().unwrap_or(false) {
        return None;
    }
    let idx = session.messages.len().checked_sub(1)?;
    let user = &session.messages[idx];
    if user.role != "user"
        || idx.checked_sub(1).is_some_and(|prev| {
            let message = &session.messages[prev];
            message.role == "context_file" && message.tool_call_id == "manual_memory_enrichment"
        })
    {
        return None;
    }
    let later_turn = session.messages[..idx]
        .iter()
        .rev()
        .any(is_prompt_turn_message);
    let input = KnowledgeEnrichmentInput::capture(
        &session.messages,
        idx,
        later_turn,
        Some(&session.chat_id),
    )?;
    let turn = EnrichmentTurnIdentity {
        revision: session.knowledge_enrichment_revision(),
        latest_user_id: user.message_id.clone(),
        query_fingerprint: input.query_fingerprint(),
    };
    Some((turn, input))
}

fn insert_knowledge_context(session: &mut ChatSession, (turn, message): KnowledgeLookup) {
    let identity = enrichment_identity_from_context(&message);
    let index = enrichment_insertion_index(session, &turn, identity.as_deref());
    if let (Some(_), Some(identity)) = (index, identity) {
        if let Err(error) = queue_context_at_tail(session, "chat.knowledge", message) {
            warn!(%error, "Could not queue knowledge context");
            return;
        }
        session.record_enrichment_identity(identity);
        perf_diagnostics::record_enrichment(
            PerfComponent::EnrichmentPersistenceScheduling,
            &session.chat_id,
            PerfOutcome::Success,
            0,
            None,
            Some(1),
            None,
        );
    } else {
        perf_diagnostics::record_enrichment(
            PerfComponent::EnrichmentInsertionStale,
            &session.chat_id,
            PerfOutcome::Skipped,
            0,
            None,
            Some(1),
            None,
        );
    }
}

pub(crate) struct AutomaticEnrichment {
    ticket: InstantEnrichmentTicket,
    expires: tokio::time::Instant,
    knowledge: Option<Lookup<KnowledgeLookup>>,
    work: Option<Lookup<WorkContextLookup>>,
}

async fn prepare_automatic_enrichment(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    turn_id: Option<u32>,
    suppressed: bool,
    goal_wake: Option<&GoalWakePin>,
) -> Option<AutomaticEnrichment> {
    #[cfg(test)]
    if let Ok((entered, release)) = KNOWLEDGE_PREPARATION_GATE.try_with(Clone::clone) {
        entered.notify_one();
        release.notified().await;
    }
    let settings = crate::file_activity::settings();
    let snapshot = perf_diagnostics::span(PerfComponent::EnrichmentSessionSnapshot, None, None);
    let inputs = {
        let mut session = session_arc.lock().await;
        let inputs = (|| {
            if goal_wake.is_some_and(|pin| !pin.can_prepare(&session)) {
                return None;
            }
            if !is_agentic_mode_id(&session.thread.mode) {
                return None;
            }
            let knowledge = (!suppressed).then(|| capture_knowledge_input(&session)).flatten();
            let work = (settings.enabled && settings.auto_inject_enabled)
                .then(|| WorkContextInput::capture(&mut session)).flatten();
            if knowledge.is_none() && work.is_none() {
                return None;
            }
            let ticket =
                InstantEnrichmentTicket::capture(app, &session)?.with_goal_wake(goal_wake.cloned());
            session
                .live_diagnostics
                .phase("automatic_enrichment", Instant::now());
            if let Some(id) = turn_id {
                session.advance_turn_progress(id, TurnProgressStage::AutomaticEnrichment);
            }
            Some((ticket, session.chat_id.clone(), knowledge, work))
        })();
        session.live_diagnostics.phase("request_preparing", Instant::now());
        inputs
    };
    snapshot.finish(PerfOutcome::Success, None, None, None, None);
    let (ticket, chat_id, knowledge, work) = inputs?;

    let expires = tokio::time::Instant::now() + instant_enrichment::LOOKUP_LIFETIME;
    let lookups = &app.gcx.enrichment_cache.lookups;
    let knowledge = knowledge.and_then(|(turn, input)| {
        #[cfg(test)]
        let _ = KNOWLEDGE_LOOKUP_STARTED.try_with(|started| started.fetch_add(1, Ordering::Relaxed));
        #[cfg(test)]
        if let Some(result) = KNOWLEDGE_LOOKUP_RESULT.try_with(|result| result.borrow_mut().take()).ok().flatten() {
            return instant_enrichment::spawn_lookup(lookups, expires, async move {
                result.await.map(|message| (turn, message))
            });
        }
        let app = app.clone();
        let chat_id = chat_id.clone();
        instant_enrichment::spawn_lookup(lookups, expires, async move {
            let span = perf_diagnostics::span(PerfComponent::PreambleKnowledge, None, None);
            let message = instant_enrichment::with_fresh_privacy(
                &app,
                lookup_knowledge_context(app.gcx.clone(), input, Some(&chat_id)),
            )
            .await;
            span.finish(PerfOutcome::Success, None, None, None, None);
            message.map(|message| (turn, message))
        })
    });
    let work = work.and_then(|input| {
        let app = app.clone();
        #[cfg(test)]
        let done = WORK_LOOKUP_DONE.try_with(Clone::clone).ok();
        instant_enrichment::spawn_lookup(lookups, expires, async move {
            let span = perf_diagnostics::span(PerfComponent::PreambleWorkContext, None, None);
            let result =
                instant_enrichment::with_fresh_privacy(&app, input.lookup(&app, &chat_id)).await;
            span.finish(PerfOutcome::Success, None, None, None, None);
            #[cfg(test)]
            if let Some(done) = done {
                done.notify_one();
            }
            result
        })
    });
    (knowledge.is_some() || work.is_some()).then_some(AutomaticEnrichment {
        ticket,
        expires,
        knowledge,
        work,
    })
}

impl AutomaticEnrichment {
    fn publish_at_boundary(
        self,
        app: &AppState,
        session_arc: &Arc<AMutex<ChatSession>>,
        session: &mut ChatSession,
    ) {
        let Self { ticket, expires, knowledge, work } = self;
        if !ticket.is_current(app, session) || tokio::time::Instant::now() >= expires {
            return;
        }

        use refact_core::chat_types::{PendingDelivery, PushMode};
        let append = PendingDelivery::new(Vec::new(), PushMode::Append, "chat.enrichment", false);
        let can_append = session.delivery_envelope_boundary_open(&append)
            && !(session.wait_delivery_boundary && !session.pending_deliveries.is_empty());
        // Both lookups share the same frontier. Knowledge may change the trajectory
        // version as it appends; the work result still compares to the original one.
        let version = session.trajectory_version;
        match instant_enrichment::at_boundary(knowledge, can_append) {
            AtBoundary::Finished(Some(knowledge)) => insert_knowledge_context(session, knowledge),
            AtBoundary::Finished(None) => {}
            AtBoundary::Pending(job) => {
                drop(instant_enrichment::deliver_late(
                    app.clone(), session_arc, ticket.clone(), job, expires,
                    |_| Some(InstantEnrichmentResult::Knowledge),
                ));
            }
        }
        match instant_enrichment::at_boundary(work, can_append) {
            AtBoundary::Finished(Some(work)) => {
                let span = perf_diagnostics::span(PerfComponent::WorkContextPublish, None, None);
                work.insert(app, session, version);
                span.finish(PerfOutcome::Success, None, None, None, None);
            }
            AtBoundary::Finished(None) => {}
            AtBoundary::Pending(job) => {
                drop(instant_enrichment::deliver_late(
                    app.clone(), session_arc, ticket, job, expires,
                    |result| result.message.map(|_| InstantEnrichmentResult::ProjectWork),
                ));
            }
        }
    }
}

async fn drain_generation_deliveries(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    turn_id: Option<u32>,
    enrichment: Option<AutomaticEnrichment>,
) -> bool {
    {
        let mut session = session_arc.lock().await;
        if let Err(error) = refact_core::active_context::active_context(&session.messages) {
            let error = format!(
                "Invalid active context: {error}. Explicit rebuild required before generation"
            );
            session.append_error_message_deduped(&error);
            session.set_runtime_state(SessionState::Error, Some(error));
            return false;
        }
        if let Some(turn_id) = turn_id {
            if !session.abort_flag.load(Ordering::Acquire) {
                session.advance_turn_progress(turn_id, TurnProgressStage::Preparing);
            }
        }
        if let Some(enrichment) = enrichment {
            // Match the existing ordering: automatic enrichment first, then the
            // existing append drain, review context, and proactive compaction.
            enrichment.publish_at_boundary(app, session_arc, &mut session);
        }
    }
    crate::chat::delivery::drain_deliveries_at_boundary(app.clone(), session_arc.clone()).await;
    true
}

#[cfg(test)]
pub async fn prepare_project_work_context(app: &AppState, session_arc: &Arc<AMutex<ChatSession>>) {
    let (input, chat_id) = {
        let mut session = session_arc.lock().await;
        let Some(input) = WorkContextInput::capture(&mut session) else {
            return;
        };
        (input, session.chat_id.clone())
    };
    if let Some(result) = input.lookup(app, &chat_id).await {
        let mut session = session_arc.lock().await;
        let version = session.trajectory_version;
        result.insert(app, &mut session, version);
    }
}

fn queue_context_at_tail(
    session: &mut ChatSession,
    source: &str,
    message: ChatMessage,
) -> Result<(), String> {
    use refact_core::chat_types::{PendingDelivery, PushMode};
    session.enqueue_delivery(PendingDelivery::new(
        vec![message],
        PushMode::Append,
        source,
        false,
    ))?;
    Ok(())
}

fn append_prepared_context(session: &mut ChatSession, rag_results: &[serde_json::Value]) {
    for value in rag_results {
        if let Ok(message) = serde_json::from_value::<ChatMessage>(value.clone()) {
            if matches!(message.role.as_str(), "context_file" | "plain_text")
                && message.tool_call_id != crate::ext::skills_context::SKILLS_CONTEXT_MARKER
            {
                session.append_admitted_input(message);
            }
        }
    }
}

pub(super) fn is_prompt_turn_message(message: &ChatMessage) -> bool {
    (message.role == "user"
        || message.role == crate::chat::internal_roles::EVENT_ROLE
        || message.role == crate::chat::internal_roles::PLAN_ROLE)
        && !refact_chat_api::diagnostics::is_ui_only_message(message)
}

fn tail_needs_assistant(messages: &[ChatMessage]) -> bool {
    let mut saw_toolish = false;

    for m in messages.iter().rev() {
        match m.role.as_str() {
            "assistant" => {
                if !saw_toolish {
                    return false;
                }
                let Some(tcs) = m.tool_calls.as_ref() else {
                    return false;
                };
                if tcs.is_empty() {
                    return false;
                }
                return tcs.iter().any(|tc| !tc.id.starts_with("srvtoolu_"));
            }
            _ if is_prompt_turn_message(m) => return true,
            "tool" | "context_file" => saw_toolish = true,
            _ => {}
        }
    }

    false
}

fn is_claude_code_model(model: &BaseModelRecord) -> bool {
    model.wire_format == crate::llm::WireFormat::AnthropicMessages && !model.auth_token.is_empty()
}

async fn completion_activity(session_arc: &Arc<AMutex<ChatSession>>) -> ChatActivityCompletion {
    let session = session_arc.lock().await;
    ChatActivityCompletion {
        chat_id: session.chat_id.clone(),
        thread: session.thread.clone(),
    }
}

async fn spawn_completion_activity_reaction(app: AppState, session_arc: Arc<AMutex<ChatSession>>) {
    let activity = completion_activity(&session_arc).await;
    let mut session = session_arc.lock().await;
    if session.closed {
        return;
    }
    let handle = tokio::spawn(async move {
        maybe_enqueue_chat_activity_reaction(app, activity).await;
    });
    session.track_post_turn_task(handle);
}

async fn spawn_chat_completion_side_effects(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    chat_id: String,
    chat_label: String,
    run_stop_hook: bool,
) {
    let activity = completion_activity(&session_arc).await;
    let mut session = session_arc.lock().await;
    if session.closed {
        return;
    }
    let handle = tokio::spawn(async move {
        if run_stop_hook {
            let project_dir = get_project_dir_string(app.clone()).await;
            let payload = HookPayload::new(&HookEvent::Stop, chat_id.clone(), project_dir);
            run_observation_hooks(app.clone(), HookEvent::Stop, payload).await;
        }

        let mut event = make_runtime_event(
            "chat_completed",
            &format!("Completed: {}", chat_label),
            "chat",
            &format!("chat_{}", chat_id),
            "completed",
            None,
        );
        event.chat_id = Some(chat_id);
        app.buddy_event_sink
            .apply_chat_completion(event, 4, "happy".to_string())
            .await;
        maybe_enqueue_chat_activity_reaction(app, activity).await;
    });
    session.track_post_turn_task(handle);
}

async fn ensure_claude_code_identity(
    session_arc: &Arc<AMutex<ChatSession>>,
    model: &BaseModelRecord,
) -> Option<crate::llm::ClaudeCodeIdentity> {
    if !is_claude_code_model(model) {
        return None;
    }

    let mut session = session_arc.lock().await;
    if let Some(identity) = session.thread.claude_code_identity.clone() {
        return Some(identity);
    }

    let identity = crate::llm::adapters::claude_code_compat::generate_claude_code_identity();
    session.thread.claude_code_identity = Some(identity.clone());
    session.increment_version();
    session.touch();
    Some(identity)
}

#[cfg(test)]
fn ensure_claude_code_identity_for_test(
    session: &mut ChatSession,
    model: &BaseModelRecord,
) -> Option<crate::llm::ClaudeCodeIdentity> {
    if !is_claude_code_model(model) {
        return None;
    }

    if let Some(identity) = session.thread.claude_code_identity.clone() {
        return Some(identity);
    }

    let identity = crate::llm::adapters::claude_code_compat::generate_claude_code_identity();
    session.thread.claude_code_identity = Some(identity.clone());
    session.increment_version();
    session.touch();
    Some(identity)
}

fn is_reasoning_token_limit_stop(message: &ChatMessage) -> bool {
    if message.role != "assistant"
        || message
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
    {
        return false;
    }

    let finish_reason = message.finish_reason.as_deref().unwrap_or_default();
    if normalize_stop_reason(finish_reason) != Some(NormalizedStopReason::ProviderLengthStop) {
        return false;
    }

    message.content.content_text_only().trim().is_empty()
        && (message
            .reasoning_content
            .as_deref()
            .is_some_and(|reasoning| !reasoning.trim().is_empty())
            || message
                .thinking_blocks
                .as_ref()
                .is_some_and(|blocks| !blocks.is_empty()))
}

fn length_like_finish_reason(finish_reason: Option<&str>) -> Option<NormalizedStopReason> {
    finish_reason.and_then(normalize_stop_reason)
}

fn has_empty_or_near_empty_visible_output(message: &ChatMessage) -> bool {
    message.content.content_text_only().trim().chars().count()
        <= LENGTH_STOP_NEAR_EMPTY_VISIBLE_CHARS
}

pub(crate) fn is_high_pressure_length_stop(
    message: &ChatMessage,
    messages: &[ChatMessage],
    effective_n_ctx: usize,
    usage_stale: bool,
    image_token_mode: refact_core::provider_types::ImageTokenMode,
) -> bool {
    if message.role != "assistant"
        || message
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
        || length_like_finish_reason(message.finish_reason.as_deref()).is_none()
        || !has_empty_or_near_empty_visible_output(message)
    {
        return false;
    }

    matches!(
        crate::chat::summarization::estimated_provider_context_pressure_with_usage_for_image_mode(
            messages,
            effective_n_ctx,
            usage_stale,
            image_token_mode,
        ),
        ContextPressure::High | ContextPressure::Critical
    )
}

fn last_length_stop_message(messages: &[ChatMessage]) -> Option<&ChatMessage> {
    messages.iter().rev().find(|message| {
        !(message.role == "cd_instruction" && message.tool_call_id == "token_budget_info")
    })
}

const LENGTH_STOP_CONTINUE_MARKER: &str = "length_stop_continue";
const MAX_LENGTH_STOP_RECOVERY_ATTEMPTS: usize = 2;
const LENGTH_STOP_BOOSTED_MAX_NEW_TOKENS: usize = 16_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LengthStopKind {
    EmptyOutput,
    PartialOutput,
}

fn length_stop_kind(message: &ChatMessage) -> Option<LengthStopKind> {
    if message.role != "assistant"
        || message
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
        || length_like_finish_reason(message.finish_reason.as_deref())
            != Some(NormalizedStopReason::ProviderLengthStop)
    {
        return None;
    }
    if message.content.content_text_only().trim().is_empty() {
        Some(LengthStopKind::EmptyOutput)
    } else {
        Some(LengthStopKind::PartialOutput)
    }
}

fn length_stop_recovery_attempts(messages: &[ChatMessage]) -> usize {
    let start = messages
        .iter()
        .rposition(|message| message.role == "user")
        .map_or(0, |idx| idx + 1);
    messages[start..]
        .iter()
        .filter(|message| {
            message.role == "cd_instruction" && message.tool_call_id == LENGTH_STOP_CONTINUE_MARKER
        })
        .count()
}

pub(crate) fn length_stop_continue_instruction(kind: LengthStopKind) -> ChatMessage {
    let text = match kind {
        LengthStopKind::EmptyOutput => {
            " The previous response was cut off by the output token limit before any visible text or complete tool call was produced. Respond again, keep internal reasoning brief, and produce the answer directly. If a tool payload is large, split it into several smaller calls."
        }
        LengthStopKind::PartialOutput => {
            " The previous message was cut off by the output token limit. Continue exactly where it stopped; do not repeat content that was already produced."
        }
    };
    ChatMessage {
        role: "cd_instruction".to_string(),
        tool_call_id: LENGTH_STOP_CONTINUE_MARKER.to_string(),
        content: ChatContent::SimpleText(text.to_string()),
        ..Default::default()
    }
}

pub(crate) async fn maybe_recover_after_length_stop(
    gcx: Arc<crate::global_context::GlobalContext>,
    session_arc: &Arc<AMutex<ChatSession>>,
    thread: &ThreadParams,
    effective_n_ctx: Option<usize>,
    _image_token_mode: refact_core::provider_types::ImageTokenMode,
) -> bool {
    let app = AppState::from_gcx(gcx.clone()).await;
    let chat_id = session_arc.lock().await.chat_id.clone();
    if crate::agents::seal::is_sealed(&app, &chat_id).await {
        return false;
    }
    let (kind, attempts) = {
        let session = session_arc.lock().await;
        if !matches!(
            session.runtime.state,
            SessionState::Idle | SessionState::Completed
        ) {
            return false;
        }
        let Some(last) = last_length_stop_message(&session.messages) else {
            return false;
        };
        let Some(kind) = length_stop_kind(last) else {
            return false;
        };
        (kind, length_stop_recovery_attempts(&session.messages))
    };

    if attempts >= MAX_LENGTH_STOP_RECOVERY_ATTEMPTS {
        let mut session = session_arc.lock().await;
        session.add_message(make_ui_only_error_message(
            "Generation stopped by the output token limit repeatedly; automatic retries exhausted. Send a message to continue.",
        ));
        return false;
    }

    if crate::agents::seal::is_sealed(&app, &chat_id).await {
        return false;
    }
    if thread.max_tokens.is_some() && kind == LengthStopKind::PartialOutput {
        return false;
    }

    let mut session = session_arc.lock().await;
    if thread.max_tokens.is_none() {
        let input_and_output_cap = [
            effective_n_ctx,
            thread
                .auto_compression_cap
                .filter(|_| thread.auto_compact_enabled_effective()),
        ]
        .into_iter()
        .flatten()
        .filter(|cap| *cap > 0)
        .min();
        session.pending_max_new_tokens_boost = input_and_output_cap
            .map(|cap| LENGTH_STOP_BOOSTED_MAX_NEW_TOKENS.min(cap / 2))
            .filter(|boost| *boost > 0);
    }
    session.add_message(length_stop_continue_instruction(kind));
    warn!(
        "Recovering from {:?} length stop (attempt {}/{})",
        kind,
        attempts + 1,
        MAX_LENGTH_STOP_RECOVERY_ATTEMPTS,
    );
    true
}

fn should_notify_task_agent_reasoning_token_stop(
    message: &ChatMessage,
    messages: &[ChatMessage],
    effective_n_ctx: Option<usize>,
    usage_stale: bool,
    image_token_mode: refact_core::provider_types::ImageTokenMode,
) -> bool {
    if !is_reasoning_token_limit_stop(message) {
        return false;
    }

    !effective_n_ctx.is_some_and(|n_ctx| {
        is_high_pressure_length_stop(message, messages, n_ctx, usage_stale, image_token_mode)
    })
}

async fn handle_task_agent_reasoning_token_stop(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    effective_n_ctx: Option<usize>,
    image_token_mode: refact_core::provider_types::ImageTokenMode,
) -> bool {
    let (task_meta, finish_reason, usage, message_id, agent_chat_id) = {
        let mut session = session_arc.lock().await;
        let Some(meta) = session.thread.task_meta.clone() else {
            return false;
        };
        if meta.role != "agents" {
            return false;
        }
        let Some(message) = session.messages.last() else {
            return false;
        };
        if !should_notify_task_agent_reasoning_token_stop(
            message,
            &session.messages,
            effective_n_ctx,
            session.provider_usage_stale,
            image_token_mode,
        ) {
            return false;
        }

        let finish_reason = message
            .finish_reason
            .clone()
            .unwrap_or_else(|| "length".to_string());
        let usage = message.usage.clone();
        let message_id = message.message_id.clone();
        let agent_chat_id = session.chat_id.clone();
        session.set_runtime_state(SessionState::Completed, None);
        (meta, finish_reason, usage, message_id, agent_chat_id)
    };

    maybe_save_trajectory_background(app.clone(), session_arc.clone());

    if let Err(error) = crate::chat::task_agent_monitor::handle_agent_reasoning_token_limit_stop(
        app,
        task_meta,
        finish_reason,
        usage,
        message_id,
        agent_chat_id,
    )
    .await
    {
        tracing::warn!("failed to notify planner about task agent reasoning token stop: {error}");
    }
    true
}

async fn run_skill_fork(
    app: &AppState,
    session: &Arc<AMutex<ChatSession>>,
    thread: &ThreadParams,
    skill: &crate::ext::skill_activation::Activation,
    model: &crate::caps::ChatModelRecord,
) -> Result<(), String> {
    if thread.task_meta.is_some() || app.agents.find_agent_id_by_child_chat_id(&thread.id).await.is_some() {
        return Err("a managed or supervised chat cannot delegate to a transient skill fork".into());
    }
    let mut scope = instant_settings::capture_provider_scope();
    if let Some(scope) = &mut scope {
        if scope.pin.draft_receipt.is_some() {
            return Err("a draft provider/account receipt does not authorize a skill fork".into());
        }
        if scope.pin.model_id != model.base.id {
            return Err("the admitted send pins a different model; it does not authorize this fork model".into());
        }
        if skill.background {
            return Err("background fork cannot outlive this versioned send's provider receipt".into());
        }
        scope.main_request = true;
    }
    let (user, abort, cancel, worktree, settings_revision) = {
        let live = session.lock().await;
        let user = refact_core::active_context::active_context(&live.messages)
            .map_err(|e| e.to_string())?.messages.into_iter().rfind(|m| m.role == "user")
            .ok_or("fork requires an admitted user message")?;
        (user, live.execution_abort.clone(), live.execution_cancellation.child_token(),
            live.thread.worktree.clone(), live.settings_revision())
    };
    let child = crate::ext::skill_invocation::prepare_fork(
        app, thread, skill, user, model, abort, cancel.clone(),
    ).await?;
    let paths = Arc::from(skill.context_paths.clone());
    let lifetime = skill.temporary_lifetime.clone();
    let execute = |app: AppState, cancel: tokio_util::sync::CancellationToken| async move {
        let shutdown = app.gcx.shutdown.clone();
        let expired = async {
            if let Some(lifetime) = lifetime {
                lifetime.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("fork cancelled".into()),
            _ = shutdown.cancelled() => Err("fork cancelled during shutdown".into()),
            _ = expired => Err("temporary skill expired during fork".into()),
            result = tokio::time::timeout(
                std::time::Duration::from_secs(120),
                super::stream_core::FLATTENED_CONTEXT_PATHS.scope(paths, child.run(app)),
            ) => {
                result.unwrap_or_else(|_| Err("fork timed out after 120 seconds".into()))
            }
        }
    };
    let current = |live: &ChatSession| !live.closed && !cancel.is_cancelled()
        && live.thread.worktree == worktree && live.settings_revision() == settings_revision;
    if skill.background {
        let mut live = session.lock().await;
        if !current(&live) {
            return Err("fork settings, checkout, or execution changed during preparation".into());
        }
        if live.background_skill_fork.as_ref().is_some_and(|fork| !fork.is_finished()) {
            return Err("this chat already has a background skill fork".into());
        }
        let owner = Arc::downgrade(session);
        let app = app.clone();
        let id = skill.pin.id.clone();
        live.add_message(ChatMessage::new("assistant".into(), format!("Skill '{id}' started in the background.")));
        live.set_runtime_state(SessionState::Idle, None);
        live.background_skill_fork = Some(tokio::spawn(async move {
            let result = execute(app.clone(), cancel.clone()).await;
            let Some(session) = owner.upgrade() else { return; };
            let mut live = session.lock().await;
            if live.closed || cancel.is_cancelled() || live.thread.worktree != worktree { return; }
            let text = match result {
                Ok(text) => format!("Skill '{id}' completed:\n{text}"),
                Err(error) => format!("Skill '{id}' failed: {}", safe_provider_error_diagnostic(&error)),
            };
            let mut message = crate::chat::internal_roles::event(
                crate::chat::internal_roles::EventSubkind::SystemNotice, "skill.fork", json!({"skill_id": id}), text,
            );
            message.extra.insert("_ui_only".into(), json!(true));
            let _ = queue_context_at_tail(&mut live, "skill.fork", message);
            drop(live);
            crate::chat::delivery::drain_deliveries_at_boundary(app.clone(), session.clone()).await;
            maybe_save_trajectory_background(app, session);
        }));
    } else {
        {
            let mut live = session.lock().await;
            if !current(&live) {
                return Err("fork settings, checkout, or execution changed during preparation".into());
            }
            live.set_runtime_state(SessionState::Generating, None);
        }
        let text = instant_settings::with_provider_scope(scope, execute(app.clone(), cancel.clone())).await?;
        let mut live = session.lock().await;
        if !current(&live) { return Err("fork cancelled or its settings changed before publishing the result".into()); }
        live.add_message(ChatMessage::new("assistant".into(), text));
        live.set_runtime_state(SessionState::Idle, None);
    }
    Ok(())
}

async fn apply_invocation_settings(
    app: &AppState,
    thread: &mut ThreadParams,
    skill: &crate::ext::skill_activation::Activation,
) -> Result<Arc<crate::caps::ChatModelRecord>, String> {
    let caps = instant_settings::published_caps(&app.gcx).await.map_err(|e| e.message)?;
    let model = crate::ext::skill_invocation::invocation_model(caps, &thread.model, skill.settings.requested_model.as_deref())?;
    if let Some(effort) = crate::ext::skill_invocation::invocation_effort(&model, skill.settings.requested_effort.as_deref())? {
        thread.reasoning_effort = Some(effort.to_string());
    }
    if let Some(scope) = instant_settings::capture_provider_scope() {
        if !scope.pin.model_id.is_empty() && scope.pin.model_id != model.base.id {
            return Err("the admitted send pins a different model; the skill override requires an unpinned reply".into());
        }
    }
    thread.model.clone_from(&model.base.id);
    Ok(model)
}

#[derive(Clone, Debug)]
pub(super) struct ContextOverflowSource {
    pub(super) version: u64,
    pub(super) settings: refact_chat_api::versioned_settings::SettingsRevision,
    output_boost: Option<usize>,
    pub(super) dispatch: Option<super::stream_core::ReconstructionDispatch>,
}

struct GenerationAttemptContext {
    thread: ThreadParams,
    chat_id: String,
    chat_label: String,
    abort_flag: Arc<AtomicBool>,
    goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
    message_id: Option<String>,
}

impl GenerationAttemptContext {
    fn owns_generation_draft(&self, session: &ChatSession) -> bool {
        Arc::ptr_eq(&session.abort_flag, &self.abort_flag)
            && session.draft_message.as_ref().map(|draft| &draft.message_id) == self.message_id.as_ref()
            && self.goal_execution.as_ref().is_none_or(|execution| execution.matches(session))
    }
}

fn active_progress_turn(session: &ChatSession) -> Option<u32> {
    session
        .turn_progress()
        .filter(|progress| !progress.stage.is_terminal())
        .map(|progress| progress.turn_id.get())
}

enum GenerationAttemptStart {
    Stop,
    Generated {
        context: GenerationAttemptContext,
        result: Result<GenerationResult, LlmStreamError>,
    },
}

enum GenerationLoopControl {
    Continue,
    Stop,
}

tokio::task_local! {
    static DELIVERY_RECONCILIATION_NOTICE: Option<String>;
}

fn is_delivery_reconciliation() -> bool {
    DELIVERY_RECONCILIATION_NOTICE.try_with(Option::is_some).unwrap_or(false)
}

fn finish_delivery_reconciliation_failure(session: &mut ChatSession) {
    tracing::warn!(chat_id = %session.chat_id, "Delivery reconciliation reply failed");
    session.preserve_interrupted_recovery_output();
    session.add_message(refact_chat_api::internal_roles::event(
        refact_chat_api::internal_roles::EventSubkind::SystemNotice,
        "chat.reconciliation",
        json!({}),
        "The reconciliation reply did not complete. The earlier action was not replayed; the chat can accept new work.",
    ));
    session.set_runtime_state(SessionState::Idle, None);
}

fn generation_chat_label(thread: &ThreadParams) -> String {
    let title = thread.title.trim();
    if title.is_empty() || title == "New Chat" {
        "Untitled chat".to_string()
    } else {
        title.chars().take(60).collect()
    }
}

use super::handlers::instant_settings::{self, ProviderScope, SETTINGS_DISPATCH_REFUSED};
pub(crate) fn effective_generation_model<'a>(
    stored: &'a str,
    model_override: Option<&'a str>,
) -> &'a str {
    model_override
        .filter(|model| !model.is_empty())
        .unwrap_or(stored)
}

fn cancel_goal_wake_progress(session: &mut ChatSession) {
    session.review_readiness_resume_nonce = None;
    session.advance_current_turn_progress(TurnProgressStage::Cancelled);
}

fn goal_wake_superseded(session: &mut ChatSession, wake: Option<&GoalWakePin>) -> bool {
    if wake.is_some_and(|pin| !pin.can_prepare(session)) {
        cancel_goal_wake_progress(session);
        return true;
    }
    false
}

async fn start_generation_iteration(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    gcx: &Arc<crate::global_context::GlobalContext>,
    turn_id: Option<u32>,
    admitted_send: bool,
    enrichment: Option<AutomaticEnrichment>,
    goal_wake: Option<&GoalWakePin>,
    goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
) -> GenerationAttemptStart {
    {
        let mut session = session_arc.lock().await;
        if goal_wake_superseded(&mut session, goal_wake) {
            return GenerationAttemptStart::Stop;
        }
        if park_pending_verifier_at_generation_boundary(&mut session) {
            return GenerationAttemptStart::Stop;
        }
    }
    let Ok(_operation) = super::session_runtime::begin_board_operation(app, session_arc).await
    else {
        return GenerationAttemptStart::Stop;
    };
    if session_arc
        .lock()
        .await
        .yield_to_queued_commands_at_boundary()
    {
        return GenerationAttemptStart::Stop;
    }
    let chat_id = session_arc.lock().await.chat_id.clone();
    if crate::agents::seal::is_sealed(app, &chat_id).await {
        return GenerationAttemptStart::Stop;
    }
    if let Err(error) =
        crate::tasks::goal::hydrate_session_task_goal(gcx.clone(), session_arc).await
    {
        let mut session = session_arc.lock().await;
        session.append_error_message_deduped(&error);
        session.set_runtime_state(SessionState::Error, Some(error));
        return GenerationAttemptStart::Stop;
    }
    if session_arc.lock().await.planner_pause_at_boundary() {
        return GenerationAttemptStart::Stop;
    }
    match crate::chat::context_rebuild::drain_pending(gcx.clone(), session_arc).await {
        Ok(true) => return GenerationAttemptStart::Stop,
        Err(error) => {
            let mut session = session_arc.lock().await;
            let detail = format!(
                "Context operation failed: {}",
                safe_provider_error_diagnostic(&error)
            );
            session.append_error_message_deduped(&detail);
            session.set_runtime_state(SessionState::Error, Some(detail));
            return GenerationAttemptStart::Stop;
        }
        Ok(false) => {}
    }
    // `append` deliveries land here: before the next LLM request, with
    // the previous assistant/tool window closed.
    if !drain_generation_deliveries(app, session_arc, turn_id, enrichment).await {
        return GenerationAttemptStart::Stop;
    }

    let (mut thread, chat_id) = {
        let session = session_arc.lock().await;
        (session.effective_thread(), session.chat_id.clone())
    };
    {
        let session = session_arc.lock().await;
        if let Some(ref m) = session.active_command.model_override {
            if !m.is_empty() {
                thread.model = m.clone();
            }
        }
    }

    let chat_label = generation_chat_label(&thread);
    if user_stop_requested(session_arc).await {
        return GenerationAttemptStart::Stop;
    }

    // Only the marked shipped preamble can select the trusted workflow. Refresh
    // before taking the invocation so that preloads and landed fires arm this reply.
    let starting_governance = match ensure_session_preamble(app.clone(), session_arc.clone()).await {
        Ok(governance) => governance,
        Err(reason) => {
            finish_preamble_recovery(&mut *session_arc.lock().await, reason);
            return GenerationAttemptStart::Stop;
        }
    };
    if starting_governance.identity.model != thread.model {
        finish_preamble_recovery(&mut *session_arc.lock().await, PREAMBLE_SCOPE_CHANGED.to_owned());
        return GenerationAttemptStart::Stop;
    }
    refresh_generation_skills(app, session_arc, &thread.model).await;
    let invocation = if is_delivery_reconciliation() {
        None
    } else {
        let mut live = session_arc.lock().await;
        if let Some((next, user_id)) = live.pending_skill_invocation.take() {
            if !live.messages.iter().rfind(|m| m.role == "user").is_some_and(|m| m.message_id == user_id) {
                let error = format!("Skill '{}': the invocation's user message was superseded before dispatch", next.pin.id);
                live.append_error_message_deduped(&error);
                live.set_runtime_state(SessionState::Error, Some(error));
                live.drop_turn_settings();
                return GenerationAttemptStart::Stop;
            }
            live.skill_invocation = Some(next);
        }
        if live.skill_invocation.is_none() && live.messages.iter().any(|m| m.role == "user") {
            if let Some(pin) = live.temporary_skills.take_next_invocation() {
                live.skill_invocation = live.active_skill_instances.iter().find(|active| active.pin == pin).cloned();
            }
        }
        live.skill_invocation.clone()
    };
    let parent_model = thread.model.clone();
    if let Some(skill) = &invocation {
        let outcome = async {
            let current = crate::ext::skill_activation::resolve_chat_pin(app, session_arc, &skill.pin).await?;
            if current.base_dir != skill.base_dir {
                return Err("the skill project scope changed before dispatch".into());
            }
            {
                let live = session_arc.lock().await;
                if live.closed || live.execution_cancellation.is_cancelled()
                    || live.user_interrupt_flag.load(Ordering::Acquire)
                    || live.thread.worktree != thread.worktree
                    || !live.active_skill_instances.iter().any(|active| active.same_binding(skill))
                {
                    return Err("the skill invocation is no longer active in this scope".into());
                }
            }
            if goal_execution.is_some() {
                return Err("the durable goal's admitted execution does not authorize skill routing overrides".to_owned());
            }
            let model = apply_invocation_settings(app, &mut thread, skill).await?;
            {
                let live = session_arc.lock().await;
                if !starting_governance.governs(gcx, &PreambleIdentity::of(&live).0) {
                    return Err(PREAMBLE_SCOPE_CHANGED.to_owned());
                }
            }
            if skill.fork_agent.is_some() {
                run_skill_fork(app, session_arc, &thread, skill, &model).await?;
                return Ok::<_, String>(true);
            }
            Ok(false)
        }.await;
        match outcome {
            Ok(false) => {}
            completion => {
                let mut live = session_arc.lock().await;
                live.skill_invocation = None;
                if live.closed || live.execution_cancellation.is_cancelled() {
                    return GenerationAttemptStart::Stop;
                }
                match completion {
                    Ok(true) => live.advance_current_turn_progress(TurnProgressStage::Completed),
                    Err(error) => {
                        let detail = format!("Skill '{}': {}", skill.pin.id, safe_provider_error_diagnostic(&error));
                        live.drop_turn_settings();
                        live.append_error_message_deduped(&detail);
                        live.set_runtime_state(SessionState::Error, Some(detail));
                        live.advance_current_turn_progress(TurnProgressStage::Failed);
                    }
                    _ => unreachable!(),
                }
                drop(live);
                maybe_save_trajectory_background(app.clone(), session_arc.clone());
                return GenerationAttemptStart::Stop;
            }
        }
    }

    // Resolve before the very first proactive check, with the command's
    // actual model override applied. Failed resolution remains pending.
    if thread.auto_compression_cap_pending {
        let scope = instant_settings::capture_provider_scope();
        let caps = match scope.as_ref() {
            Some(scope) => scope.pin.caps.clone(),
            None => instant_settings::published_caps(gcx).await.ok(),
        };
        if let Some(caps) = caps {
            if let Ok(model) = crate::caps::resolve_chat_model(caps, &thread.model) {
                let window = if model.base.n_ctx > 0 {
                    model.base.n_ctx
                } else {
                    tokens().default_n_ctx
                };
                let owner = if let Some(scope) = scope.as_ref() {
                    CompressionCapOwner::Versioned(scope, &model.base.id)
                } else {
                    CompressionCapOwner::Legacy
                };
                if let Err(error) =
                    resolve_session_compression_cap(
                        app,
                        session_arc,
                        &mut thread,
                        window,
                        owner,
                        goal_execution.as_ref(),
                    )
                        .await
                {
                    if scope.is_some() && error.message == SETTINGS_DISPATCH_REFUSED {
                        instant_settings::stop_after_settings_refusal(
                            &mut *session_arc.lock().await,
                        );
                    }
                    return GenerationAttemptStart::Stop;
                }
            }
        }
    }

    if thread.model != parent_model {
        // A local invocation can change the destination for this reply only.
        // Do not send a new MCP snapshot under a binding checked for the old model.
        refresh_generation_skills(app, session_arc, &thread.model).await;
    }
    let mut governance = match ensure_session_preamble(app.clone(), session_arc.clone()).await {
        Ok(governance) => governance,
        Err(reason) => {
            finish_preamble_recovery(&mut *session_arc.lock().await, reason);
            return GenerationAttemptStart::Stop;
        }
    };
    if let Err(error) = prepare_review_context_at_boundary(app, session_arc, &chat_id).await {
        let abort_flag = session_arc.lock().await.abort_flag.clone();
        return GenerationAttemptStart::Generated {
            context: GenerationAttemptContext {
                thread,
                chat_id,
                chat_label,
                abort_flag,
                goal_execution,
                message_id: None,
            },
            result: Err(error.into()),
        };
    }

    let compaction = if is_delivery_reconciliation() {
        super::context_rebuild::CompactionOutcome::NothingToCompact
    } else {
        super::context_rebuild::maybe_auto_compact(gcx.clone(), session_arc, &thread).await
    };
    match compaction {
        super::context_rebuild::CompactionOutcome::LlmUnavailable => {
            return GenerationAttemptStart::Stop;
        }
        super::context_rebuild::CompactionOutcome::Applied => {
            governance = match ensure_session_preamble(app.clone(), session_arc.clone()).await {
                Ok(governance) => governance,
                Err(reason) => {
                    finish_preamble_recovery(&mut *session_arc.lock().await, reason);
                    return GenerationAttemptStart::Stop;
                }
            };
            refresh_generation_skills(app, session_arc, &thread.model).await;
        }
        super::context_rebuild::CompactionOutcome::NothingToCompact => {}
    }

    #[cfg(test)]
    if let Some(hook) = preamble_hooks::at(&chat_id, preamble_hooks::Point::BeforeThreadRecapture) {
        hook().await;
    }
    let (refreshed_thread, stored_model) = {
        let mut session = session_arc.lock().await;
        let (identity, mut refreshed) = PreambleIdentity::of(&session);
        if governance.identity.model != identity.model
            || refreshed.model != parent_model
            || refreshed.worktree != thread.worktree
            || refreshed.mode != thread.mode
        {
            finish_preamble_recovery(&mut session, PREAMBLE_SCOPE_CHANGED.to_owned());
            return GenerationAttemptStart::Stop;
        }
        if invocation.is_some() {
            refreshed.model.clone_from(&thread.model);
            refreshed.reasoning_effort.clone_from(&thread.reasoning_effort);
        }
        (refreshed, session.thread.model.clone())
    };
    thread = refreshed_thread;

    if user_stop_requested(&session_arc).await {
        return GenerationAttemptStart::Stop;
    }

    let (message_id, abort_flag, abort_token) = loop {
        let custody = match goal_wake {
            Some(pin) => pin.check_custody(app, session_arc).await.ok(),
            None => None,
        };
        #[cfg(test)]
        if let Ok((entered, release)) = STREAM_CLAIM_GATE.try_with(Clone::clone) {
            entered.notify_one();
            release.notified().await;
        }
        let mut session = session_arc.lock().await;
        let _registry = if let Some(pin) = goal_wake {
            let Some(observed) = custody
                .as_ref()
                .filter(|_| pin.can_prepare(&session) && !app.gcx.shutdown.is_cancelled())
            else {
                cancel_goal_wake_progress(&mut session);
                return GenerationAttemptStart::Stop;
            };
            if pin.source_changed(&session, observed) {
                continue;
            }
            if !pin.can_claim(&session, observed) {
                cancel_goal_wake_progress(&mut session);
                return GenerationAttemptStart::Stop;
            }
            match app.chat.sessions.try_read() {
                Ok(registry)
                    if registry
                        .get(&session.chat_id)
                        .is_some_and(|owner| Arc::ptr_eq(owner, session_arc)) =>
                {
                    Some(registry)
                }
                Ok(_) => {
                    cancel_goal_wake_progress(&mut session);
                    return GenerationAttemptStart::Stop;
                }
                Err(_) => {
                    drop(session);
                    drop(custody);
                    tokio::select! {
                        _ = app.gcx.shutdown.cancelled() => {},
                        _ = app.chat.sessions.read() => {},
                    }
                    continue;
                }
            }
        } else {
            None
        };
        match session.start_stream() {
            Some((message_id, abort_flag)) => {
                session.clear_delivery_wake_sources();
                let notify = session.execution_cancellation.clone();
                break (message_id, abort_flag, notify);
            }
            None => {
                warn!(
                    "Cannot start generation for {}: already generating",
                    chat_id
                );
                return GenerationAttemptStart::Stop;
            }
        }
    };
    let progress =
        turn_id.map(|turn_id| StreamProgress::new(&session_arc, turn_id, message_id.clone()));
    let stream_prepare_started_at = perf_diagnostics::is_enabled().then(Instant::now);

    {
        let mut live = session_arc.lock().await;
        let mut ev = make_runtime_event(
            "chat_started",
            &format!("Started: {}", chat_label),
            "chat",
            &format!("chat_{}", chat_id),
            "started",
            None,
        );
        ev.chat_id = Some(chat_id.to_string());
        let sink = app.buddy_event_sink.clone();
        super::observations::publish(
            &app,
            &session_arc,
            &mut live,
            super::observations::Kind::ChatStarted,
            async move {
                sink.enqueue_event(ev).await;
            },
        );
        let mut ev = make_runtime_event(
            "streaming",
            &format!("Generating reply in '{}'", chat_label),
            "chat",
            &format!("chat_{}", chat_id),
            "streaming",
            None,
        );
        ev.speech_text = Some(format!("Working on your request in '{}'...", chat_label));
        ev.scene = Some("working".to_string());
        ev.persistent = true;
        ev.chat_id = Some(chat_id.to_string());
        let sink = app.buddy_event_sink.clone();
        super::observations::publish(
            &app,
            &session_arc,
            &mut live,
            super::observations::Kind::Streaming,
            async move {
                sink.enqueue_event(ev).await;
            },
        );
    }

    drop(_operation);
    let generation_result = run_llm_generation_with_progress(
        app.clone(),
        session_arc.clone(),
        thread.clone(),
        stored_model,
        chat_id.clone(),
        abort_flag.clone(),
        abort_token.clone(),
        stream_prepare_started_at,
        progress,
        admitted_send,
        goal_wake,
        goal_execution.clone(),
        Some(governance),
    )
    .await;
    if let Ok(GenerationResult::RefusedSentHead) = &generation_result {
        refuse_unsent_draft(&mut *session_arc.lock().await, &message_id);
        return GenerationAttemptStart::Stop;
    }
    return GenerationAttemptStart::Generated {
        context: GenerationAttemptContext {
            thread,
            chat_id,
            chat_label,
            abort_flag,
            goal_execution,
            message_id: Some(message_id),
        },
        result: generation_result,
    };
}

pub(crate) fn park_pending_verifier_at_generation_boundary(session: &mut ChatSession) -> bool {
    if session.verifier_readiness_pending.is_none() {
        return false;
    }
    session.set_runtime_state(SessionState::Idle, None);
    true
}

async fn recover_pre_send_overflow(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    context: &GenerationAttemptContext,
    source: ContextOverflowSource,
    goal_wake: Option<&GoalWakePin>,
) -> Option<GenerationLoopControl> {
    use super::context_rebuild::{compact_after_pre_send_overflow, CompactionOutcome};

    let Ok(_operation) = super::session_runtime::begin_board_operation(app, session_arc).await else {
        return Some(GenerationLoopControl::Stop);
    };
    if crate::agents::seal::is_sealed(app, &context.chat_id).await {
        return Some(GenerationLoopControl::Stop);
    }
    let custody = match goal_wake {
        Some(pin) => pin.check_custody(app, session_arc).await.ok(),
        None => None,
    };
    if let Err(error) = instant_settings::verify_provider_request().await {
        if error.message == SETTINGS_DISPATCH_REFUSED {
            instant_settings::stop_after_settings_refusal(&mut *session_arc.lock().await);
        }
        return Some(GenerationLoopControl::Stop);
    }
    {
        let mut session = session_arc.lock().await;
        if session.closed || session.abort_flag.load(Ordering::Acquire) {
            return Some(GenerationLoopControl::Stop);
        }
        if goal_wake.is_some_and(|pin| {
            !custody.as_ref().is_some_and(|custody| pin.can_claim(&session, custody))
        }) || context.goal_execution.as_ref().is_some_and(|pin| !pin.matches(&session))
        {
            if session.draft_message.as_ref().zip(context.message_id.as_ref())
                .is_some_and(|(draft, id)| draft.message_id == *id)
            {
                session.clear_stream_for_retry();
                cancel_goal_wake_progress(&mut session);
            }
            return Some(GenerationLoopControl::Stop);
        }
        if session.runtime.paused || !session.runtime.pause_reasons.is_empty()
            || session.planner_paused()
            || !session.command_queue.is_empty()
            || !session.effective_thread().auto_compact_enabled_effective()
            || session.trajectory_version != source.version
            || session.settings_revision() != source.settings
            || !session.draft_message.as_ref().zip(context.message_id.as_ref())
                .is_some_and(|(draft, id)| draft.message_id == *id)
        {
            return None;
        }
        if session.pending_max_new_tokens_boost.is_none() {
            session.pending_max_new_tokens_boost = source.output_boost;
        }
        session.clear_stream_for_retry();
    }
    drop(custody);
    #[cfg(test)]
    if let Some(hook) = preamble_hooks::at(&context.chat_id, preamble_hooks::Point::BeforeOverflowRecovery) {
        hook().await;
    }
    match compact_after_pre_send_overflow(app.gcx.clone(), session_arc, source).await {
        CompactionOutcome::Applied => Some(GenerationLoopControl::Continue),
        CompactionOutcome::LlmUnavailable => Some(GenerationLoopControl::Stop),
        CompactionOutcome::NothingToCompact => None,
    }
}

async fn handle_generation_error(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    gcx: &Arc<crate::global_context::GlobalContext>,
    context: &GenerationAttemptContext,
    error: LlmStreamError,
) -> GenerationLoopControl {
    let _ = gcx;
    let retry = super::recovery::handle_failure(app, session_arc, &error).await;
    if retry {
        return GenerationLoopControl::Continue;
    }
    let Some(Ok(_operation)) = super::recovery::within_budget(
        session_arc,
        super::session_runtime::begin_board_operation(app, session_arc),
    )
    .await
    else {
        return GenerationLoopControl::Stop;
    };
    let task_meta = {
        let mut session = session_arc.lock().await;
        if session.abort_flag.load(Ordering::SeqCst) {
            return GenerationLoopControl::Stop;
        }
        session.task_agent_error = Some(safe_provider_error_diagnostic(&error.message));
        session.thread.task_meta.clone()
    };
    app.buddy_event_sink
        .report_error_with_model(
            "llm_error",
            &safe_provider_error_diagnostic(&error.message),
            Some("chat/generation.rs"),
            Some(&context.chat_id),
            Some(&context.thread.model),
        )
        .await;
    if let Some(task_meta) = task_meta {
        super::task_agent_monitor::handle_agent_streaming_error(
            app.clone(),
            &task_meta,
            &safe_provider_error_diagnostic(&error.message),
        )
        .await;
    }
    GenerationLoopControl::Stop
}

async fn generation_context_budget(
    gcx: &Arc<crate::global_context::GlobalContext>,
    model_id: &str,
    context_tokens_cap: Option<usize>,
) -> (Option<usize>, refact_core::provider_types::ImageTokenMode) {
    let caps = instant_settings::published_caps(gcx).await;
    let model_rec = match caps {
        Ok(caps) => crate::caps::resolve_chat_model(caps, model_id).ok(),
        Err(_) => None,
    };
    let image_token_mode = model_rec
        .as_ref()
        .map(|rec| rec.base.image_token_mode)
        .unwrap_or_default();
    let effective_n_ctx = model_rec.map(|rec| {
        let model_n_ctx = if rec.base.n_ctx > 0 {
            rec.base.n_ctx
        } else {
            tokens().default_n_ctx
        };
        match context_tokens_cap {
            Some(cap) if cap > 0 => cap.min(model_n_ctx),
            _ => model_n_ctx,
        }
    });
    (effective_n_ctx, image_token_mode)
}

async fn process_successful_generation(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    gcx: &Arc<crate::global_context::GlobalContext>,
    context: &GenerationAttemptContext,
) -> GenerationLoopControl {
    let GenerationAttemptContext {
        chat_id,
        abort_flag,
        ..
    } = context;

    if crate::agents::seal::is_sealed(app, chat_id).await {
        return GenerationLoopControl::Stop;
    }
    {
        let mut session = session_arc.lock().await;
        if session.thread.reactive_compact_attempts.take().is_some() {
            session.increment_version();
            session.touch();
        }
    }

    if abort_flag.load(Ordering::SeqCst) {
        return GenerationLoopControl::Stop;
    }

    let Ok(operation) = super::session_runtime::begin_board_operation(app, session_arc).await
    else {
        return GenerationLoopControl::Stop;
    };
    let (mode_id, model_id, context_tokens_cap) = {
        let session = session_arc.lock().await;
        (
            session.thread.mode.clone(),
            if session.skill_invocation.is_some() { context.thread.model.clone() } else { session.thread.model.clone() },
            session.thread.context_tokens_cap,
        )
    };

    let model_id_opt = if model_id.is_empty() {
        None
    } else {
        Some(model_id.as_str())
    };

    let (effective_n_ctx, image_token_mode) =
        generation_context_budget(gcx, &model_id, context_tokens_cap).await;

    maybe_save_trajectory_background(app.clone(), session_arc.clone());

    drop(operation);
    let outcome = process_tool_calls_once_with_goal_execution(
        app.clone(),
        session_arc.clone(),
        &mode_id,
        model_id_opt,
        context.goal_execution.clone(),
    )
    .await;
    handle_tool_step_outcome(
        app,
        session_arc,
        context,
        outcome,
        effective_n_ctx,
        image_token_mode,
    )
    .await
}

async fn handle_tool_step_outcome(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    context: &GenerationAttemptContext,
    outcome: ToolStepOutcome,
    effective_n_ctx: Option<usize>,
    image_token_mode: refact_core::provider_types::ImageTokenMode,
) -> GenerationLoopControl {
    let GenerationAttemptContext {
        thread,
        chat_id,
        chat_label,
        ..
    } = context;
    if matches!(
        outcome,
        ToolStepOutcome::NoToolCalls | ToolStepOutcome::Continue
    ) && session_arc
        .lock()
        .await
        .yield_to_queued_commands_at_boundary()
    {
        return GenerationLoopControl::Stop;
    }
    match outcome {
        ToolStepOutcome::NoToolCalls => {
            let Ok(_operation) =
                super::session_runtime::begin_board_operation(app, session_arc).await
            else {
                return GenerationLoopControl::Stop;
            };
            if handle_task_agent_reasoning_token_stop(
                app.clone(),
                session_arc.clone(),
                effective_n_ctx,
                image_token_mode,
            )
            .await
            {
                return GenerationLoopControl::Stop;
            }
            if maybe_recover_after_length_stop(
                app.gcx.clone(),
                &session_arc,
                &thread,
                effective_n_ctx,
                image_token_mode,
            )
            .await
            {
                maybe_save_trajectory_background(app.clone(), session_arc.clone());
                return GenerationLoopControl::Continue;
            }
            let should_continue = {
                let session = session_arc.lock().await;
                tail_needs_assistant(&session.messages)
            };
            if should_continue {
                return GenerationLoopControl::Continue;
            }
            if let Err(error) = maybe_record_goal_pursuit_progress(app, session_arc.clone()).await {
                {
                    let mut session = session_arc.lock().await;
                    session.append_error_message_deduped(&error);
                    session.set_runtime_state(SessionState::Error, Some(error));
                }
                return GenerationLoopControl::Stop;
            }
            if handle_goal_turn_end(app.clone(), session_arc.clone()).await {
                return GenerationLoopControl::Stop;
            }
            spawn_chat_completion_side_effects(
                app.clone(),
                session_arc.clone(),
                chat_id.clone(),
                chat_label.clone(),
                true,
            )
            .await;
            return GenerationLoopControl::Stop;
        }
        ToolStepOutcome::Paused => {
            let mut ev = make_runtime_event(
                "tool_confirmation",
                &format!("Waiting for approval: {}", chat_label),
                "chat",
                &format!("chat_{}", chat_id),
                "paused",
                None,
            );
            ev.chat_id = Some(chat_id.to_string());
            ev.persistent = true;
            let origin = {
                let session = session_arc.lock().await;
                session.thread.worktree.as_ref().map(|worktree| {
                    (
                        worktree.source_workspace_root.clone(),
                        session.created_at.clone(),
                        session.event_seq,
                    )
                })
            };
            let mut correlated = false;
            if let Some((root, version, sequence)) = origin {
                if let Ok(root) = tokio::fs::canonicalize(root).await {
                    use refact_buddy_core::operator_events::{
                        OperatorSignal, OperatorSignalAuthority, OperatorSignalKind,
                        OPERATOR_SIGNAL_SCHEMA_VERSION_V1,
                    };
                    use refact_buddy_core::operator_types::{
                        NativeSourceIdentity, NativeSourceKind, ProjectIdentity, ResourceRef,
                    };
                    let canonical_root = root.to_string_lossy().into_owned();
                    let signal = OperatorSignal {
                        schema_version: OPERATOR_SIGNAL_SCHEMA_VERSION_V1,
                        kind: OperatorSignalKind::OperationState,
                        authority: OperatorSignalAuthority::Hint,
                        project: ProjectIdentity {
                            project_id: canonical_root.clone(),
                            canonical_root,
                        },
                        worker: None,
                        source: NativeSourceIdentity {
                            source_kind: NativeSourceKind::Chat,
                            source_id: chat_id.to_string(),
                            source_version: version.clone(),
                        },
                        source_sequence: Some(sequence),
                        chat: Some(ResourceRef {
                            resource_kind: "chat".into(),
                            resource_id: chat_id.to_string(),
                            version,
                        }),
                        tool: None,
                        goal: None,
                        runtime_event: ev.clone(),
                    };
                    correlated = app
                        .buddy_event_sink
                        .enqueue_operator_signal(signal)
                        .await
                        .is_ok();
                }
            }
            if !correlated {
                app.buddy_event_sink.enqueue_event(ev).await;
            }
            return GenerationLoopControl::Stop;
        }
        ToolStepOutcome::Stop => {
            let completed = {
                let session = session_arc.lock().await;
                session.runtime.state == SessionState::Completed
            };
            if completed {
                spawn_chat_completion_side_effects(
                    app.clone(),
                    session_arc.clone(),
                    chat_id.clone(),
                    chat_label.clone(),
                    false,
                )
                .await;
            }
            return GenerationLoopControl::Stop;
        }
        ToolStepOutcome::Continue => {}
    }

    GenerationLoopControl::Continue
}

/// Finalizing the enclosing Send receipt dirties persistence without changing the
/// history or scope that Review checked. Carry forward only a still-current ticket,
/// in the same lock that records this receipt-only version change.
pub(super) fn record_send_receipt_completion(session: &mut ChatSession) {
    let current = session.review_readiness_pending.as_ref().is_some_and(|pending| {
        review_continuation_is_current(session, pending)
    });
    session.increment_version();
    if current {
        session.review_readiness_pending.as_mut().unwrap().trajectory_version =
            session.trajectory_version;
    }
}

fn review_continuation_is_current(
    session: &ChatSession,
    pending: &ReviewReadinessContinuation,
) -> bool {
    !session.closed
        && pending.receipt.binding.chat_id == session.chat_id
        && !pending.cancelled.load(Ordering::SeqCst)
        && !session.user_interrupt_flag.load(Ordering::SeqCst)
        && session.runtime.interruption.is_none()
        && session.trajectory_version == pending.trajectory_version
        && serde_json::to_value(&session.thread).ok().as_ref() == Some(&pending.thread_fingerprint)
}

pub(super) struct ReadyReviewResume {
    nonce: String,
    goal_wake: Option<GoalWakePin>,
}

impl ReadyReviewResume {
    pub(super) async fn run(self, app: AppState, session: Arc<AMutex<ChatSession>>) {
        start_generation_for_wake(app, session.clone(), Ok(None), self.goal_wake).await;
        let mut live = session.lock().await;
        if live.review_readiness_resume_nonce.as_deref() == Some(self.nonce.as_str()) {
            live.review_readiness_resume_nonce = None;
            live.recovery_budget = None;
            live.end_turn_settings();
        }
    }
}

pub(super) async fn take_ready_review_continuation(
    session_arc: &Arc<AMutex<ChatSession>>,
) -> Option<ReadyReviewResume> {
    let mut session = session_arc.lock().await;
    let Some(pending) = session.review_readiness_pending.as_ref() else {
        return None;
    };
    if !review_continuation_is_current(&session, pending) {
        session.invalidate_review_readiness();
        return None;
    }
    if !pending.ready
        || !session.command_queue.is_empty()
        || session.turn_depth != 0
        || session.runtime.state != SessionState::Idle
        || session.planner_paused()
        || session.runtime.paused
        || !session.runtime.pause_reasons.is_empty()
        || session.runner_lease.is_some()
    {
        return None;
    }
    let pending = session
        .review_readiness_pending
        .take()
        .expect("checked pending");
    session.active_command = pending.command;
    if let Some((budget, source)) = pending.recovery {
        session.recovery_budget = Some(budget);
        session.recovery_policy_source = source;
    }
    session.settings.get_mut().unwrap().turn_settings = pending.turn_settings;
    session.review_readiness_resume_nonce = Some(pending.turn_nonce.clone());
    Some(ReadyReviewResume {
        nonce: pending.turn_nonce,
        goal_wake: pending.goal_wake,
    })
}

async fn park_review_readiness(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    receipt: crate::tool_jobs::JobReceipt,
    turn_nonce: String,
    goal_wake: Option<GoalWakePin>,
) {
    let (chat_id, cancelled) = {
        let mut session = session_arc.lock().await;
        session.invalidate_review_readiness();
        if session.closed
            || session.user_interrupt_flag.load(Ordering::SeqCst)
            || !session.command_queue.is_empty()
        {
            session.finish_stream_with_next_state(None, SessionState::Idle);
            return;
        }
        let command = session.active_command.clone();
        // No assistant was generated. Close its empty draft without an error,
        // tool result, or a fabricated successful completion.
        session.finish_stream_with_next_state(None, SessionState::Idle);
        let cancelled = Arc::new(AtomicBool::new(false));
        let turn_settings = session.settings.get_mut().unwrap().turn_settings.clone();
        session.review_readiness_pending = Some(ReviewReadinessContinuation {
            turn_nonce: turn_nonce.clone(),
            receipt: receipt.clone(),
            command,
            goal_wake,
            // A readiness wait is not another attempt and must not restart its budget.
            recovery: session
                .recovery_budget
                .clone()
                .map(|budget| (budget, session.recovery_policy_source)),
            turn_settings,
            trajectory_version: session.trajectory_version,
            thread_fingerprint: serde_json::to_value(&session.thread).unwrap_or_default(),
            cancelled: cancelled.clone(),
            ready: false,
        });
        session.emit(ChatEvent::ThreadUpdated {
            params: json!({"review_readiness": {
                "status": "pending", "receipt": receipt, "turn_nonce": turn_nonce,
            }}),
        });
        (session.chat_id.clone(), cancelled)
    };
    // Detached observation owns no execution permit or transition lock. The
    // queue, not this observer, owns the eventual generation continuation.
    tokio::spawn(async move {
        let result =
            crate::review::readiness::wait_for_readiness(&app, &chat_id, &receipt, &turn_nonce)
                .await;
        if app.runtime.shutdown_flag.load(Ordering::Relaxed) || cancelled.load(Ordering::SeqCst) {
            return;
        }
        let mut session = session_arc.lock().await;
        let Some(pending) = session.review_readiness_pending.as_ref() else {
            return;
        };
        if pending.turn_nonce != turn_nonce {
            return;
        }
        if !review_continuation_is_current(&session, pending) {
            clear_stale_review_observer(&mut session, &turn_nonce);
        } else if result.is_ok() {
            session.review_readiness_pending.as_mut().unwrap().ready = true;
            session.emit(ChatEvent::ThreadUpdated {
                params: json!({"review_readiness": {
                    "status": "ready", "turn_nonce": turn_nonce,
                }}),
            });
            session.queue_notify.notify_one();
        } else {
            session.invalidate_review_readiness();
            session.emit(ChatEvent::ThreadUpdated {
                params: json!({"review_readiness": {
                    "status": "unavailable", "turn_nonce": turn_nonce,
                }}),
            });
        }
    });
}

fn clear_stale_review_observer(session: &mut ChatSession, nonce: &str) -> bool {
    if !session
        .review_readiness_pending
        .as_ref()
        .is_some_and(|pending| pending.turn_nonce == nonce)
    {
        return false;
    }
    let pending = session.review_readiness_pending.take().unwrap();
    pending.cancelled.store(true, Ordering::SeqCst);
    session.review_readiness_resume_nonce = None;
    session.emit(ChatEvent::ThreadUpdated {
        params: json!({"review_readiness": {"status": "unavailable", "turn_nonce": nonce}}),
    });
    session.queue_notify.notify_one();
    true
}

pub fn start_generation(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    start_generation_with_enrichment(app, session_arc, Ok(None))
}

pub(crate) fn start_generation_with_enrichment(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    enrichment: Result<Option<AutomaticEnrichment>, PreambleRecovery>,
) -> futures::future::BoxFuture<'static, ()> {
    start_generation_for_wake(app, session_arc, enrichment, None)
}

pub(super) fn start_generation_for_wake(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    enrichment: Result<Option<AutomaticEnrichment>, PreambleRecovery>,
    goal_wake: Option<GoalWakePin>,
) -> futures::future::BoxFuture<'static, ()> {
    Box::pin(async move {
        let enrichment = match enrichment {
            Ok(enrichment) => enrichment,
            Err(refusal) => {
                refusal.report(&app, &session_arc).await;
                return;
            }
        };
        let admitted_send = session_arc.lock().await.has_pending_settings_dispatch();
        let use_committed_caps = admitted_send || app.gcx.published_chat_caps.load().is_some();
        let run = start_generation_inner(app, session_arc, admitted_send, enrichment, goal_wake);
        if use_committed_caps {
            instant_settings::with_cache_only_caps(run).await;
        } else {
            run.await;
        }
    })
}

fn start_generation_inner(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    admitted_send: bool,
    mut enrichment: Option<AutomaticEnrichment>,
    goal_wake: Option<GoalWakePin>,
) -> futures::future::BoxFuture<'static, ()> {
    Box::pin(async move {
        let gcx = app.gcx.clone();
        if app.runtime.shutdown_flag.load(Ordering::Relaxed) {
            session_arc.lock().await.invalidate_review_readiness();
            return;
        }
        let turn_id = {
            let mut session = session_arc.lock().await;
            if goal_wake_superseded(&mut session, goal_wake.as_ref())
                || session.runner_lease.is_some()
                || session.review_readiness_pending.is_some()
                || session.verifier_readiness_pending.is_some()
            {
                return;
            }
            active_progress_turn(&session)
        };
        let preparation = async {
            let board_execution = super::session_runtime::board_execution(&app, &session_arc).await;
            let board_execution = match board_execution {
                Ok(execution) => execution,
                Err(reason) => {
                    super::session_runtime::interrupt_board_execution(
                        &mut *session_arc.lock().await,
                        reason,
                    );
                    return None;
                }
            };
            if board_execution.is_some() {
                let session = session_arc.lock().await;
                if session.planner_paused()
                    || session.runtime.paused
                    || !session.runtime.pause_reasons.is_empty()
                {
                    return None;
                }
            }
            let turn_guard = {
                let _scope_transition =
                    super::worktree_lifecycle::transition_lock(&session_arc).await;
                let (chat_id, thread) = {
                    let session = session_arc.lock().await;
                    (session.chat_id.clone(), session.thread.clone())
                };
                if let Err(error) =
                    super::worktree_lifecycle::check_managed_attachment(&app, &chat_id, &thread)
                        .await
                {
                    let mut session = session_arc.lock().await;
                    session.append_error_message_deduped(&error);
                    if !session.planner_paused()
                        && !session.runtime.paused
                        && session.runtime.pause_reasons.is_empty()
                    {
                        session.set_runtime_state(SessionState::Error, Some(error));
                    }
                    return None;
                }
                if let Err(error) = super::recovery::install_budget(&session_arc).await {
                    {
                        let mut session = session_arc.lock().await;
                        session.append_error_message_deduped(&error);
                        session.set_runtime_state(SessionState::Error, Some(error));
                    }
                    return None;
                }
                TurnDepthGuard::enter(app.clone(), session_arc.clone()).await?
            };
            Some(turn_guard)
        };
        let Some(Some(mut turn_guard)) =
            super::recovery::within_budget(&session_arc, preparation).await
        else {
            maybe_save_trajectory_background(app.clone(), session_arc.clone());
            return;
        };
        let mut overflow_rebuild_attempted = false;
        let mut configuration_rebind_attempted = false;
        let mut reconciliation_notice = None;
        loop {
            let Some(Ok(operation)) = super::recovery::within_budget(
                &session_arc,
                super::session_runtime::begin_board_operation(&app, &session_arc),
            )
            .await
            else {
                break;
            };
            let resume_tools = {
                let mut session = session_arc.lock().await;
                if goal_wake_superseded(&mut session, goal_wake.as_ref()) {
                    break;
                }
                if session.planner_paused() || reconciliation_notice.is_some() {
                    false
                } else {
                    std::mem::take(&mut session.planner_pause_pending_tools)
                }
            };
            if resume_tools {
                let chat_id = session_arc.lock().await.chat_id.clone();
                if crate::agents::seal::is_sealed(&app, &chat_id).await {
                    break;
                }
                let context = {
                    let session = session_arc.lock().await;
                    let thread = session.effective_thread();
                    GenerationAttemptContext {
                        chat_label: generation_chat_label(&thread),
                        thread,
                        chat_id,
                        abort_flag: session.abort_flag.clone(),
                        goal_execution: turn_guard.goal_execution(),
                        message_id: None,
                    }
                };
                let (effective_n_ctx, image_token_mode) = generation_context_budget(
                    &gcx,
                    &context.thread.model,
                    context.thread.context_tokens_cap,
                )
                .await;
                drop(operation);
                let outcome = process_tool_calls_once_with_goal_execution(
                    app.clone(),
                    session_arc.clone(),
                    &context.thread.mode,
                    Some(&context.thread.model),
                    turn_guard.goal_execution(),
                )
                .await;
                match handle_tool_step_outcome(
                    &app,
                    &session_arc,
                    &context,
                    outcome,
                    effective_n_ctx,
                    image_token_mode,
                )
                .await
                {
                    GenerationLoopControl::Stop => break,
                    GenerationLoopControl::Continue => {}
                }
            } else {
                drop(operation);
            }
            if let Err(error) = super::recovery::install_budget(&session_arc).await {
                {
                    let mut session = session_arc.lock().await;
                    session.append_error_message_deduped(&error);
                    session.set_runtime_state(SessionState::Error, Some(error));
                }
                break;
            }
            let scope = {
                let mut session = session_arc.lock().await;
                let execution_abort = session.execution_abort.clone();
                let execution_cancellation = session.execution_cancellation.clone();
                session.has_live_settings_send();
                session.rebind_unsent_reply(&app.gcx);
                let state = session.settings.get_mut().unwrap();
                state.awaiting_dispatch.clone().map(|pin| ProviderScope {
                    app: app.clone(),
                    session: session_arc.clone(),
                    pin,
                    execution_abort,
                    execution_cancellation,
                    main_request: false,
                    admitted: Arc::new(AtomicBool::new(false)),
                    count_start: None,
                })
            };
            let attempt = Box::pin(start_generation_iteration(
                &app,
                &session_arc,
                &gcx,
                turn_id,
                admitted_send,
                enrichment.take(),
                goal_wake.as_ref(),
                turn_guard.goal_execution(),
            ));
            let Some(attempt) = DELIVERY_RECONCILIATION_NOTICE.scope(
                reconciliation_notice.clone(),
                super::recovery::within_budget(
                    &session_arc,
                    instant_settings::with_provider_scope(scope.clone(), attempt),
                ),
            )
            .await
            else {
                break;
            };
            let (context, generation_result) = match attempt {
                GenerationAttemptStart::Stop => break,
                GenerationAttemptStart::Generated {
                    context,
                    result,
                } => (context, result),
            };

            if reconciliation_notice.is_some() {
                match generation_result {
                    Ok(GenerationResult::Completed) => {
                        handle_goal_turn_end(app.clone(), session_arc.clone()).await;
                    }
                    Ok(GenerationResult::PausedForUserDecision | GenerationResult::PendingReadiness) => {}
                    Ok(GenerationResult::RefusedSentHead) | Err(_) => {
                        let mut session = session_arc.lock().await;
                        if context.owns_generation_draft(&session) && !preamble_cancelled(&app, &session)
                            && app.chat.sessions.is_committed_owner(&session.chat_id, &session_arc)
                        {
                            finish_delivery_reconciliation_failure(&mut session);
                        }
                    }
                }
                break;
            }
            if matches!(
                &generation_result,
                Ok(GenerationResult::PausedForUserDecision | GenerationResult::PendingReadiness)
            ) {
                maybe_save_trajectory_background(app.clone(), session_arc.clone());
                break;
            }

            if let Err(error) = generation_result {
                if let Some((code, delivery, message)) = error.chat_recovery() {
                    let mut session = session_arc.lock().await;
                    if !context.owns_generation_draft(&session) || preamble_cancelled(&app, &session)
                        || !app.chat.sessions.is_committed_owner(&session.chat_id, &session_arc)
                    {
                        break;
                    }
                    let pre_handoff = delivery == DeliveryState::KnownUnsent
                        && !scope.as_ref().is_some_and(|scope| scope.pin.draft_receipt.is_some());
                    if pre_handoff && code == RecoveryCode::AuthorityChanged && !configuration_rebind_attempted
                        && session.draft_message.as_ref().is_some_and(|draft| draft.content.content_text_only().is_empty())
                    {
                        session.clear_stream_for_retry();
                        configuration_rebind_attempted = true;
                        if session.rebind_unsent_reply(&app.gcx) {
                            continue;
                        }
                    }
                    let notice = session.finish_recoverable_reply(code, delivery, message);
                    if code == RecoveryCode::DeliveryUnknown && !session.has_pending_tool_result_window() {
                        if let Some(notice) = notice {
                            reconciliation_notice = Some(notice);
                            session.skill_invocation = None;
                            session.pending_skill_invocation = None;
                            continue;
                        }
                    }
                    break;
                }
                if let Some(source) = error.context_overflow_source.clone().filter(|_| !overflow_rebuild_attempted) {
                    overflow_rebuild_attempted = true;
                    let Some(result) = super::recovery::within_budget(
                        &session_arc,
                        instant_settings::with_provider_scope(
                            scope,
                            recover_pre_send_overflow(&app, &session_arc, &context, source, goal_wake.as_ref()),
                        ),
                    ).await else { break };
                    match result {
                        Some(GenerationLoopControl::Continue) => continue,
                        Some(GenerationLoopControl::Stop) => break,
                        None => {}
                    }
                }
                match handle_generation_error(&app, &session_arc, &gcx, &context, error).await {
                    GenerationLoopControl::Continue => continue,
                    GenerationLoopControl::Stop => break,
                }
            }

            {
                let mut session = session_arc.lock().await;
                if session.abort_flag.load(Ordering::SeqCst) {
                    break;
                }
                super::recovery::succeeded(&mut session);
                overflow_rebuild_attempted = false;
            }
            match process_successful_generation(&app, &session_arc, &gcx, &context).await {
                GenerationLoopControl::Continue => continue,
                GenerationLoopControl::Stop => break,
            }
        }

        {
            let mut session = session_arc.lock().await;
            session.recovery_budget = None;
            session.pending_skill_invocation = None;
            session.skill_invocation = None;
        }
        maybe_save_trajectory_background(app.clone(), session_arc.clone());

        {
            let session = session_arc.lock().await;
            session.abort_flag.store(false, Ordering::SeqCst);
            session.user_interrupt_flag.store(false, Ordering::SeqCst);
            session.queue_notify.notify_one();
        }

        turn_guard.release().await;
        crate::chat::delivery::drain_deliveries_at_boundary(app.clone(), session_arc.clone()).await;
    })
}

/// A run token that differs from the previous run's and, being random rather than derived from a
/// clock, from any token issued before the chat was reopened. It stays within 53 bits so JSON
/// consumers read it exactly.
pub(crate) fn next_run_serial(previous: u64) -> u64 {
    run_serial_from(uuid::Uuid::new_v4().as_u128() as u64, previous)
}

pub(crate) fn run_serial_from(random: u64, previous: u64) -> u64 {
    const MASK: u64 = (1 << 53) - 1;
    let token = (random & MASK).max(1);
    if token == previous {
        token % MASK + 1
    } else {
        token
    }
}

/// Tracks how many generation turns are in flight for a session, so
/// `when_idle` deliveries wait for the real end of the turn instead of an
/// intermediate `Idle` between tool steps.
struct TurnDepthGuard {
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
    released: bool,
}

impl TurnDepthGuard {
    async fn enter(app: AppState, session_arc: Arc<AMutex<ChatSession>>) -> Option<Self> {
        let mut revoked = None;
        let goal_execution = 'admit: {
            let mut session = session_arc.lock().await;
            if session.runner_lease.is_some() {
                return None;
            }
            let goal_execution = if session.turn_depth == 0 {
                if let Some(authority) = session
                    .project_goal_run
                    .as_ref()
                    .filter(|_| session.project_goal_custody.is_some())
                    .map(|owner| owner.authority())
                {
                    session.cancel_execution();
                    if authority.validate().await.is_err() {
                        revoked = session.project_goal_run.take();
                        session.project_goal_execution = None;
                        if session.goal.as_ref().is_some_and(|goal| {
                            matches!(goal.status, GoalStatus::Active | GoalStatus::Verifying)
                        }) {
                            session.goal_set_status_reason(GoalStatus::Stopped, "adopted_goal_revoked");
                        }
                        break 'admit None;
                    }
                    if app.gcx.shutdown.is_cancelled()
                        || app.runtime.shutdown_flag.load(Ordering::Acquire)
                        || !app.chat.sessions.try_read().is_ok_and(|sessions| {
                            sessions
                                .get(&session.chat_id)
                                .is_some_and(|current| Arc::ptr_eq(current, &session_arc))
                        })
                    {
                        return None;
                    }
                    session.begin_execution_origin();
                    let proof = Arc::new(crate::chat::goal_execution::GoalExecution::capture(
                        authority,
                        &session_arc,
                        &session,
                    )?);
                    session.project_goal_execution = Some(proof.clone());
                    Some(proof)
                } else {
                    session.begin_execution_origin();
                    session.project_goal_execution = None;
                    None
                }
            } else if let Some(proof) = session.project_goal_execution.clone() {
                if proof.owner.as_ptr() != Arc::as_ptr(&session_arc)
                    || !proof.matches(&session)
                    || proof.authority.validate().await.is_err()
                    || app.gcx.shutdown.is_cancelled()
                    || app.runtime.shutdown_flag.load(Ordering::Acquire)
                    || !app.chat.sessions.try_read().is_ok_and(|sessions| {
                        sessions
                            .get(&session.chat_id)
                            .is_some_and(|current| Arc::ptr_eq(current, &session_arc))
                    })
                {
                    return None;
                }
                Some(proof)
            } else {
                None
            };
            if session.turn_depth == 0 {
                session.run_serial = next_run_serial(session.run_serial);
            }
            session.turn_depth = session.turn_depth.saturating_add(1);
            Some(goal_execution)
        };
        let Some(goal_execution) = goal_execution else {
            if let Some(mut owner) = revoked {
                if let Err(error) = owner.settle().await {
                    tracing::warn!(%error, "could not settle a revoked adopted goal attempt");
                }
            }
            return None;
        };
        Some(Self {
            app,
            session_arc,
            goal_execution,
            released: false,
        })
    }

    fn goal_execution(&self) -> Option<Arc<super::goal_execution::GoalExecution>> {
        self.goal_execution.clone()
    }

    /// Release synchronously so a following drain observes the finished turn.
    async fn release(&mut self) {
        if self.released {
            return;
        }
        let mut session = self.session_arc.lock().await;
        session.turn_depth = session.turn_depth.saturating_sub(1);
        session.state_changed.notify_waiters();
        // Passive results are checked while the ending turn still holds its pinned settings.
        let enrichment_appended = session.drain_instant_enrichment(&self.app);
        if session.turn_depth == 0 {
            session.project_goal_execution = None;
            session.live_diagnostics.clear_accepted();
            session.end_turn_settings();
        }
        session.queue_notify.notify_one();
        self.released = true;
        let chat_id = session.chat_id.clone();
        let outermost = session.turn_depth == 0;
        drop(session);
        if enrichment_appended {
            maybe_save_trajectory_background(self.app.clone(), self.session_arc.clone());
        }
        if outermost {
            super::goal_retention::finish_adopted_turn(&self.session_arc).await;
        }
        crate::tasks::admission::synchronize(&self.app, &chat_id).await;
    }
}

impl Drop for TurnDepthGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        // Fallback for early returns/cancellation: never leave the turn pinned.
        let session_arc = self.session_arc.clone();
        let app = self.app.clone();
        tokio::spawn(async move {
            let mut session = session_arc.lock().await;
            session.pending_skill_invocation = None;
            session.skill_invocation = None;
            session.turn_depth = session.turn_depth.saturating_sub(1);
            session.state_changed.notify_waiters();
            if session.turn_depth == 0 {
                session.project_goal_execution = None;
                session.live_diagnostics.clear_accepted();
                session.end_turn_settings();
            }
            if matches!(
                session.runtime.state,
                SessionState::Generating | SessionState::ExecutingTools
            ) {
                session.abort_stream();
                session.clear_pending_tool_calls_for_interruption();
            }
            session.drain_post_tool_side_effects();
            session.queue_notify.notify_one();
            let outermost = session.turn_depth == 0;
            drop(session);
            if outermost {
                crate::chat::goal_retention::finish_adopted_turn(&session_arc).await;
            }
            crate::chat::delivery::drain_deliveries_at_boundary(app, session_arc).await;
        });
    }
}

enum CompressionCapOwner<'a> {
    Legacy,
    Versioned(&'a ProviderScope, &'a str),
}

/// Persist the new-chat default at the model-resolution boundary, not on load or
/// based on an empty history. Shared by the proactive gate and direct generation.
async fn resolve_session_compression_cap(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    thread: &mut ThreadParams,
    model_window: usize,
    owner: CompressionCapOwner<'_>,
    goal_execution: Option<&Arc<super::goal_execution::GoalExecution>>,
) -> Result<(), LlmStreamError> {
    let changed = {
        let mut session = match &owner {
            CompressionCapOwner::Versioned(scope, _) => {
                scope.lock_for_boundary(false, false).await?
            }
            _ => session_arc.lock().await,
        };
        if goal_execution.is_some_and(|pin| !pin.matches(&session)) {
            return Err(super::stream_core::GOAL_RUN_SEND_REFUSED.to_owned().into());
        }
        let changed = match owner {
            CompressionCapOwner::Versioned(scope, model_id) => scope
                .resolve_compression_cap_locked(
                    session_arc,
                    &mut session,
                    model_id,
                    model_window,
                )?,
            CompressionCapOwner::Legacy => {
                let before = instant_settings::CompressionCapFence::capture(&session);
                let changed = session
                    .thread
                    .resolve_pending_compression_cap(Some(model_window));
                if changed {
                    let after = instant_settings::CompressionCapFence::capture(&session);
                    session
                        .settings
                        .get_mut()
                        .unwrap()
                        .refresh_resolved_compression(&before, &after);
                }
                changed
            }
        };
        thread.auto_compression_cap = session.thread.auto_compression_cap;
        thread.auto_compression_cap_pending = session.thread.auto_compression_cap_pending;
        if changed {
            let params = json!({
                "auto_compression_cap": session.thread.auto_compression_cap,
                "auto_compression_cap_pending": session.thread.auto_compression_cap_pending,
            });
            session.emit(ChatEvent::ThreadUpdated {
                params,
            });
            session.increment_version();
            session.touch();
        }
        changed
    };
    if changed {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
    Ok(())
}

async fn gather_review_context(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    chat_id: &str,
) -> Result<Option<ChatMessage>, String> {
    let source_root = {
        let session = session_arc.lock().await;
        crate::coordination::scope::session_source_root(&session)
    };
    if let Some(root) = source_root {
        if crate::review::service::get_for_chat(root, chat_id.to_owned())
            .await
            .map_err(|error| error.to_string())?
            .is_some_and(|review| review.current_candidate_id.is_some())
        {
            return crate::review::chat_bridge::context_for_chat(app, chat_id).await;
        }
    }
    Ok(None)
}

fn deliver_review_context_at_boundary(
    session: &mut ChatSession,
    context: ChatMessage,
) -> Result<bool, String> {
    if session.review_readiness_resume_nonce.is_some() {
        return Ok(false);
    }
    let messages = refact_core::active_context::active_context(&session.messages)
        .map_err(|error| error.to_string())?
        .messages;
    if !should_deliver_review_context(&messages, &context) {
        return Ok(false);
    }
    queue_context_at_tail(session, "review.context", context)?;
    Ok(true)
}

async fn prepare_review_context_at_boundary(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    chat_id: &str,
) -> Result<(), String> {
    if session_arc
        .lock()
        .await
        .review_readiness_resume_nonce
        .is_some()
    {
        return Ok(());
    }
    let Some(context) = gather_review_context(app, session_arc, chat_id).await? else {
        return Ok(());
    };
    let appended = {
        let mut session = session_arc.lock().await;
        deliver_review_context_at_boundary(&mut session, context)?
    };
    if appended {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
    Ok(())
}

fn should_deliver_review_context(messages: &[ChatMessage], context: &ChatMessage) -> bool {
    let last = messages.iter().rev().find(|message| {
        message.role == "event"
            && message.extra.get("event").is_some_and(|event| {
                event.get("source").and_then(serde_json::Value::as_str) == Some("review.context")
            })
    });
    let previous_payload = last
        .and_then(|message| message.extra.get("event"))
        .and_then(|event| event.get("payload"));
    let current_payload = context
        .extra
        .get("event")
        .and_then(|event| event.get("payload"));
    last.is_none() || previous_payload != current_payload
}

#[cfg(test)]
pub async fn run_llm_generation(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    thread: ThreadParams,
    stored_model: String,
    chat_id: String,
    abort_flag: Arc<AtomicBool>,
    abort_token: tokio_util::sync::CancellationToken,
    stream_prepare_started_at: Option<Instant>,
) -> Result<GenerationResult, LlmStreamError> {
    run_llm_generation_with_progress(
        app,
        session_arc,
        thread,
        stored_model,
        chat_id,
        abort_flag,
        abort_token,
        stream_prepare_started_at,
        None,
        false,
        None,
        None,
        None,
    )
    .await
}

/// `governance` is the final preparation boundary's decision for this request, when one ran.
async fn run_llm_generation_with_progress(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    mut thread: ThreadParams,
    stored_model: String,
    chat_id: String,
    abort_flag: Arc<AtomicBool>,
    abort_token: tokio_util::sync::CancellationToken,
    stream_prepare_started_at: Option<Instant>,
    progress: Option<StreamProgress>,
    admitted_send: bool,
    goal_wake: Option<&GoalWakePin>,
    goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
    governance: Option<Governance>,
) -> Result<GenerationResult, LlmStreamError> {
    use crate::ext::skill_load_diagnostics::{Binding, ProviderObservation};
    let reconciliation_notice = DELIVERY_RECONCILIATION_NOTICE.try_with(Clone::clone).ok().flatten();
    let reconciling = reconciliation_notice.is_some();
    let effective_thread = thread.clone();
    let mut stored_thread = thread.clone();
    stored_thread.model = stored_model;
    let Ok(_board_operation) =
        super::session_runtime::begin_board_operation(&app, &session_arc).await
    else {
        return Ok(GenerationResult::PausedForUserDecision);
    };
    let gcx = app.gcx.clone();
    crate::tasks::goal::hydrate_session_task_goal(gcx.clone(), &session_arc).await?;
    check_aborted_before_stream(&abort_flag)?;
    let expected_board_execution = _board_operation
        .as_ref()
        .map(|operation| operation.execution.clone());
    let execution = app.agent_executions.get(&chat_id);
    let _operation = if _board_operation.is_some() {
        None
    } else if let Some(execution) = &execution {
        let shutdown = gcx.shutdown.clone();
        if abort_flag.load(Ordering::Acquire) || app.runtime.shutdown_flag.load(Ordering::Acquire) {
            execution.cancel();
            return Err("Aborted while waiting for execution capacity"
                .to_owned()
                .into());
        }
        let operation = tokio::select! {
            result = execution.begin_operation() => result.map_err(|e| e.to_string())?,
            _ = abort_token.cancelled() => { execution.cancel(); return Err("Aborted while waiting for execution capacity".to_owned().into()); }
            _ = shutdown.cancelled() => { execution.cancel(); return Err("Aborted while waiting for execution capacity".to_owned().into()); }
        };
        Some(operation)
    } else {
        None
    };
    let scope = instant_settings::capture_provider_scope();
    let draft = scope.as_ref().and_then(|scope| scope.pin.draft_receipt.clone());
    let (caps, authorities) = instant_settings::published_caps_with_authority(&gcx)
        .await
        .map_err(|e| if e.message == SETTINGS_DISPATCH_REFUSED {
            LlmStreamError::scoped_refusal(e.message)
        } else {
            LlmStreamError::before_handoff(RecoveryCode::ProviderUnavailable, PREAMBLE_PROVIDER_UNAVAILABLE)
        })?;
    let mut model_rec = crate::caps::resolve_chat_model(caps.clone(), &thread.model)
        .map_err(|_| LlmStreamError::before_handoff(RecoveryCode::ProviderUnavailable, PREAMBLE_PROVIDER_UNAVAILABLE))?;
    let mut published_provider = (admitted_send || scope.is_some()).then(|| match &draft {
        Some(receipt) => receipt.provider_pin(&model_rec.base.id),
        None => super::stream_core::PublishedProvider::published(&model_rec.base.id, &authorities),
    });
    if let Some(provider) = &mut published_provider {
        if provider.verify_published(&gcx.provider_dispatch_authority).is_err() {
            if draft.is_some() {
                // A confirmed draft dispatches only under the authority and the account it
                // was resolved under; it is never re-resolved.
                return Err(SETTINGS_DISPATCH_REFUSED.to_owned().into());
            }
            // Published caps lag a provider edit: prepare with the committed runtime.
            let (committed, current) = super::stream_core::committed_chat_model(
                &gcx, &model_rec.base, &authorities,
            )?;
            model_rec = committed;
            *provider = current;
        }
    }
    let execution_current = |session: &ChatSession| {
        goal_execution.as_ref().map_or(true, |pin| pin.matches(session))
    };
    let settings_current = |session: &ChatSession| {
        if scope.is_some() {
            let mut effective = session.effective_thread();
            effective.model = effective_generation_model(
                &effective.model,
                session.active_command.model_override.as_deref(),
            )
            .to_owned();
            crate::tools::tools_list::same_provider_thread(&effective, &effective_thread)
        } else {
            crate::tools::tools_list::same_provider_thread(&session.thread, &stored_thread)
        }
    };
    if let Some(scope) = scope.as_ref() {
        if model_rec.base.id != scope.pin.model_id {
            return Err(LlmStreamError::before_handoff(RecoveryCode::AuthorityChanged, PREAMBLE_SCOPE_CHANGED));
        }
    }
    let model_n_ctx = if model_rec.base.n_ctx > 0 {
        model_rec.base.n_ctx
    } else {
        tokens().default_n_ctx
    };
    let owner = match scope.as_ref() {
        Some(scope) => CompressionCapOwner::Versioned(scope, &model_rec.base.id),
        None => CompressionCapOwner::Legacy,
    };
    resolve_session_compression_cap(
        &app,
        &session_arc,
        &mut thread,
        model_n_ctx,
        owner,
        goal_execution.as_ref(),
    )
    .await?;
    check_aborted_before_stream(&abort_flag)?;

    // A removed or malformed saved policy must never run with an Agent catalog
    // (including a frozen provider schema). Keep the saved chat open for recovery.
    let saved_policy = crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&thread.mode);
    if saved_policy != "agent" && !crate::buddy::companion::is_companion(&thread) {
        use crate::yaml_configs::customization_registry::{get_mode_config, get_project_registry_for_root, resolve_mode_for_model};
        use crate::yaml_configs::mode_scope::{committed_mode_config, ScopeBinding};
        let (source, binding, fresh_continuation) = {
            let session = session_arc.lock().await;
            (
                crate::coordination::scope::session_source_root(&session),
                ScopeBinding::of(&session),
                session.turn_origin.as_ref().and_then(|origin| origin.automation.as_deref())
                    == Some(refact_chat_history::history_gates::COMPRESSION_CONTINUATION_ORIGIN),
            )
        };
        let model = Some(model_rec.base.id.as_str());
        let (saved, current) = if fresh_continuation {
            // The child is governed by its persisted source scope, not the first workspace.
            // Require that same scope at the final native generation boundary.
            let scope = binding.resolve(&gcx);
            let saved = get_project_registry_for_root(
                gcx.clone(), scope.root().map(std::path::Path::to_path_buf), false,
            ).await.ok().and_then(|registry| resolve_mode_for_model(&registry, saved_policy, model));
            let current = match &governance {
                Some(decision) if decision.scope == scope => {
                    committed_mode_config(&gcx, &scope, saved_policy, model).await
                }
                _ => None,
            };
            (saved, current)
        } else {
            let current = get_mode_config(gcx.clone(), saved_policy, model).await;
            let saved = match source {
                Some(root) => get_project_registry_for_root(gcx.clone(), Some(root), false).await.ok()
                    .and_then(|registry| resolve_mode_for_model(&registry, saved_policy, model)),
                None => current.clone(),
            };
            (saved, current)
        };
        if !matches!((saved, current), (Some(saved), Some(current))
            if serde_json::to_value(&saved).ok() == serde_json::to_value(&current).ok())
        {
            return Err("This chat's saved policy is unavailable in the current project. Restore its configuration before sending.".to_owned().into());
        }
    }
    let execution_scope = thread
        .worktree
        .as_ref()
        .map(|worktree| worktree.root.to_string_lossy().into_owned());
    let intent = tool_catalog_intent_for_thread(&app, &thread).await;
    let (existing_catalog, binding, allowed_tools, model_overridden) = {
        let session = session_arc.lock().await;
        let model_overridden = session.skill_invocation.as_ref().is_some_and(|skill| {
            skill.settings.requested_model.is_some()
                && thread.model != PreambleIdentity::of(&session).0.model
        });
        (
            session
                .tool_catalog
                .clone()
                .filter(|catalog| !model_overridden && catalog.intent == intent),
            crate::yaml_configs::mode_scope::ScopeBinding::of(&session),
            session.active_command.allowed_tools.clone(),
            model_overridden,
        )
    };
    // The catalog the boundary decided with, so nothing published since changes this turn's head
    // or tools; without a boundary, the chat's own catalog, else one in the chat's own scope.
    let decided = governance
        .as_ref()
        .filter(|_| !model_overridden)
        .and_then(|decision| decision.catalog.clone());
    let mode_scope = governance.as_ref().map_or_else(|| binding.resolve(&gcx), |decision| decision.scope.clone());
    let catalog = match decided.or(existing_catalog) {
        Some(catalog) => catalog,
        None => {
            crate::tools::tools_list::chat_execution_catalog_in_scope(
                &app,
                &thread,
                Some(&model_rec.base.id),
                execution_scope.as_deref(),
                intent,
                &mode_scope,
            )
            .await
        }
    };
    // Skill restrictions gate dispatch, not previously advertised provider schemas.
    let (skill_pins, skill_paths) = {
        let live = session_arc.lock().await;
        let paths: Arc<[std::path::PathBuf]> = live.active_skill_instances.iter()
            .filter(|skill| skill.fork_agent.is_none())
            .flat_map(|skill| skill.context_paths.iter().cloned()).collect::<Vec<_>>().into();
        (live.thread.active_skills.clone(), paths)
    };
    // The tools and governing message the boundary decided for this model; without a decision,
    // the catalog's view now.
    let decided_request = governance
        .as_ref()
        .filter(|_| !model_overridden)
        .and_then(|decision| decision.request.as_ref())
        .filter(|request| request.supports_tools == model_rec.supports_tools);
    let view = match decided_request {
        Some(request) => request.view.clone(),
        None => {
            request_view(
                &app,
                &thread,
                &chat_id,
                model_rec.supports_tools,
                &catalog,
                allowed_tools,
                &mode_scope,
            )
            .await
        }
    };
    let code_mode_active = view.code_mode_active();
    let mcp_lazy_active = view.mcp_lazy_active;

    info!(
        "session generation: model={}, tools count = {} (mcp_lazy={})",
        model_rec.base.id,
        view.tools.len(),
        mcp_lazy_active
    );

    #[cfg(test)]
    if let Some(hook) = preamble_hooks::at(&chat_id, preamble_hooks::Point::BeforeDispatch) {
        hook().await;
    }
    let (mut messages, existing_frozen_prefix, history_version, settings_revision, identity_now, skill_binding, skill_update, skill_history, optional_skill_catalog) = {
        let mut session = session_arc.lock().await;
        if !execution_current(&session) {
            return Err(super::stream_core::GOAL_RUN_SEND_REFUSED.to_owned().into());
        }
        if !reconciling && crate::tools::tools_list::same_provider_thread(&session.thread, &stored_thread) {
            session.set_code_mode_status(view.code_mode.clone());
        }
        let mut messages = refact_core::active_context::active_context(&session.messages)
            .map_err(|error| error.to_string())?
            .messages;
        if session.task_goal_messages.is_some() {
            let controls = session.try_accepted_control_projection()?.messages;
            let before = messages.len();
            super::linearize::append_task_goal_context(&mut messages, controls);
            for control in messages[before..].iter().cloned() {
                session.messages.push(control);
                session.increment_version();
                session.touch();
            }
        }
        let startup = crate::ext::skill_activation::StartupWorkflow::from_preamble(&thread.mode, &messages);
        if !crate::ext::skill_activation::startup_matches(startup, &session.active_skill_instances) {
            return Err("Startup skill changed while preparing the request. Retry the reply."
                .to_owned().into());
        }
        let mut update = None;
        let mut skill_history = None;
        let mut optional = None;
        if !reconciling && !session.has_pending_tool_result_window() {
            let index = (model_rec.supports_tools
                && view.tools.iter().any(|tool| tool.name == "activate_skill"))
                .then_some(session.skill_model_index.as_str())
                .filter(|index| !index.is_empty());
            let facts = session.skill_load_diagnostics.catalog.clone();
            update = crate::ext::skill_activation::next_skill_update_with_facts(
                &messages, &session.active_skill_instances, index, &session.mcp_skill_index_servers, facts.clone(),
            );
            if let Some(message) = &update {
                skill_history = Some(skill_history_digest(&messages)?);
                if index.is_some() {
                    optional = Some(super::prepare::OptionalSkillCatalog {
                        message_id: message.message_id.clone(),
                        without_catalog: crate::ext::skill_activation::next_skill_update_with_facts(
                            &messages, &session.active_skill_instances, None, &[], Default::default(),
                        ),
                        offered: facts.offered,
                    });
                }
                messages.push(message.clone());
            }
        }
        (messages, session.thread.frozen_request_prefix.clone(), session.trajectory_version,
            session.settings_revision(), PreambleIdentity::of(&session).0, Binding::of(&session.effective_thread()), update, skill_history, optional)
    };
    // The last line of defence: the request carries exactly the governance the final boundary
    // decided; whatever is published or refreshed after it reaches the next turn. Only a change
    // of what selects the governing policy, the chat's mode or scope, discards the decision.
    // Without a boundary, a request without a governing message leaves only under a mode that
    // needs none.
    let head = head_digest(&messages);
    match governance.as_ref() {
        Some(decision) if !decision.governs(&gcx, &identity_now) => {
            return Err(PREAMBLE_SCOPE_CHANGED.to_string().into());
        }
        Some(decision) if decision.head != head => {
            return Err(UNGOVERNED_DISPATCH.to_string().into());
        }
        Some(_) => {}
        None => {
            let governed = head.is_some()
                || !matches!(
                    mode_policy(&app, &identity_now.scope.resolve(&gcx), &thread).await?,
                    Policy::Prompt(_)
                );
            if !governed {
                return Err(UNGOVERNED_DISPATCH.to_string().into());
            }
        }
    }
    let canonical_tools = build_canonical_openai_tools_from_aliases(
        &view.tools,
        catalog.aliases.clone(),
        model_rec.supports_strict_tools,
        model_rec.supports_tools,
    );
    let sent_head = match governance.as_ref() {
        Some(decision) => decision.sent_head,
        None => SentHeadPin::capture(&thread),
    };
    let old_system_prompt = first_system_prompt(&messages);
    match decided_request {
        // The governing message as decided, with its generated instructions rendered then.
        Some(request) => {
            let first = messages
                .first_mut()
                .filter(|message| message.role == "system");
            if let (Some(decided), Some(first)) = (request.head.as_ref(), first) {
                first.content = decided.content.clone();
            }
        }
        None => {
            if refresh_generated_instructions(&app, &mut messages, &thread, &catalog, &view)
                .await
                .is_err()
            {
                return Ok(GenerationResult::RefusedSentHead);
            }
        }
    }
    if let Some(notice_id) = &reconciliation_notice {
        let notice = messages.iter().find(|message| &message.message_id == notice_id)
            .cloned().ok_or_else(|| PREAMBLE_SCOPE_CHANGED.to_owned())?;
        messages.truncate(usize::from(messages.first().is_some_and(|message| message.role == "system")));
        messages.push(notice);
    }
    let system_prompt = first_system_prompt(&messages);
    let request_head = head_digest(&messages);
    let canonical_value = serde_json::Value::Array(canonical_tools.tools);
    let exposure_changed = existing_frozen_prefix.as_ref().is_some_and(|prefix| {
        super::prepare::frozen_has_stale_tools(prefix)
            || prefix.code_mode != code_mode_active
            || (code_mode_active && prefix.tools_canonical.as_ref() != Some(&canonical_value))
            || (old_system_prompt != system_prompt && prefix.system_prompt != system_prompt)
            // A frozen prefix never substitutes another governing message for the decided one.
            || (governance.is_some()
                && prefix.system_prompt.as_deref().is_some_and(|text| !text.is_empty())
                && prefix.system_prompt != system_prompt)
    });
    let (frozen_request_prefix, installed_frozen_prefix, overflow_source, prepared_history_version) = {
        let mut session = session_arc.lock().await;
        if !execution_current(&session) {
            return Err(super::stream_core::GOAL_RUN_SEND_REFUSED.to_owned().into());
        }
        if !settings_current(&session) || session.thread.active_skills != skill_pins {
            return Err(
                "Chat parameters or active skills changed while preparing the request. Please retry."
                    .to_string()
                    .into(),
            );
        }
        // Compare under the same lock as invalidation. A late swap is not an exposure change.
        if sent_head.is_some_and(|pin| pin.verify_locked(&session).is_err()) {
            return Ok(GenerationResult::RefusedSentHead);
        }
        let history_current = session.trajectory_version == history_version;
        verify_skill_history(&session, history_version, settings_revision, skill_history)?;
        if reconciling {
            (None, false, None, session.trajectory_version)
        } else {
            if exposure_changed {
                session.invalidate_request_prefix();
                thread.previous_response_id = None;
            }
            let overflow_source_current = history_current && session.settings_revision() == settings_revision;
            let installed = ensure_frozen_prefix_for_exposure(
                &mut session,
                system_prompt,
                Some(canonical_value),
                code_mode_active,
            )
            .is_some();
            let overflow_source = overflow_source_current.then_some(ContextOverflowSource {
                version: session.trajectory_version,
                settings: settings_revision,
                output_boost: None,
                dispatch: published_provider.clone().map(|selected| super::stream_core::ReconstructionDispatch {
                    selected,
                    publication: authorities.clone(),
                    governance: governance.as_ref().map(|decision| super::stream_core::GovernedRequest {
                        pin: decision.provider_pin(chat_id.clone()),
                        owner: Arc::downgrade(&session_arc),
                    }),
                }),
            });
            (session.thread.frozen_request_prefix.clone(), installed, overflow_source, session.trajectory_version)
        }
    };
    if installed_frozen_prefix {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }

    let effective_n_ctx = match thread.context_tokens_cap {
        Some(cap) if cap > 0 => cap.min(model_n_ctx),
        _ => model_n_ctx,
    };
    check_aborted_before_stream(&abort_flag)?;
    let tokenizer_arc = crate::tokens::cached_tokenizer(gcx.clone(), &model_rec.base).await?;
    let t = HasTokenizerAndEot::new(tokenizer_arc);

    let meta = ChatMeta {
        chat_id: chat_id.clone(),
        chat_mode: thread.mode.clone(),
        chat_remote: false,
        current_config_file: String::new(),
        context_tokens_cap: thread.context_tokens_cap,
        include_project_info: thread.include_project_info,
        request_attempt_id: session_arc
            .lock()
            .await
            .review_readiness_resume_nonce
            .take()
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        worktree: thread.worktree.clone(),
    };

    let mut parameters = crate::chat::prepare::sampling_parameters_for_thread(
        &caps.user_defaults,
        &caps.defaults,
        &thread,
        &model_rec.base.id,
    );

    let output_boost = session_arc.lock().await.pending_max_new_tokens_boost.take();
    if let Some(boost) = output_boost {
        if parameters.max_new_tokens > 0 && parameters.max_new_tokens < boost {
            parameters.max_new_tokens = boost;
        }
    }

    let ccx = AtCommandsContext::new_from_app(
        app.clone(),
        effective_n_ctx,
        CHAT_TOP_N,
        false,
        messages.clone(),
        chat_id.clone(),
        thread.root_chat_id.clone(),
        model_rec.base.id.clone(),
        thread.task_meta.clone(),
        thread.worktree.clone(),
    )
    .await;
    let mut ccx = ccx;
    ccx.goal_execution = goal_execution.clone();
    let ccx_arc = Arc::new(AMutex::new(ccx));

    let options = ChatPrepareOptions {
        prepend_system_prompt: false,
        append_only_history: !reconciling,
        allow_at_commands: !reconciling,
        allow_tool_prerun: !reconciling && goal_execution.is_none(),
        supports_tools: !reconciling && model_rec.supports_tools,
        parallel_tool_calls: thread.parallel_tool_calls,
        cache_control: CacheControl::Ephemeral,
        frozen_request_prefix: frozen_request_prefix.clone(),
        code_mode: !reconciling && code_mode_active,
        code_mode_mcp_lazy: !reconciling && mcp_lazy_active,
        code_mode_execution_tools: (!reconciling && code_mode_active).then(|| catalog.index.tools.clone()),
        optional_skill_catalog,
        ..Default::default()
    };

    check_aborted_before_stream(&abort_flag)?;
    let prepared = prepare_chat_passthrough_with_model(
        gcx.clone(),
        ccx_arc.clone(),
        &t,
        messages,
        &thread,
        &model_rec.base.id,
        &model_rec,
        &thread.mode,
        if reconciling { Vec::new() } else { view.tools },
        &meta,
        &mut parameters,
        &options,
    )
    .await
    .map_err(|error| {
        let recoverable = matches!(error, super::prepare::PrepareError::ContextTooLarge { replay_safe: true, .. });
        let mut error = LlmStreamError::from(error.to_string());
        if recoverable {
            error.context_overflow_source = overflow_source.map(|source| ContextOverflowSource {
                output_boost,
                ..source
            });
        }
        error
    })?;
    let mut prepared = match prepared {
        PrepareOutcome::Ready(prepared) => prepared,
        PrepareOutcome::Pending {
            receipt,
            turn_nonce,
        } => {
            if reconciling {
                return Err("The reconciliation reply could not run while review preparation was pending.".to_owned().into());
            }
            // Release all admission/transition guards before starting the observer.
            drop(_operation);
            drop(_board_operation);
            park_review_readiness(app, session_arc, receipt, turn_nonce, goal_wake.cloned()).await;
            return Ok(GenerationResult::PendingReadiness);
        }
    };
    // The assembled payload leads with exactly the governing message decided for it.
    if governance.is_some() && head_digest(&prepared.limited_messages) != request_head {
        return Err(UNGOVERNED_DISPATCH.to_string().into());
    }

    if prepared.llm_request.native_web_search_enabled
        && !session_arc.lock().await.skill_allows_tool("web_search")
    {
        return Err("An active skill blocks provider-hosted web search. The existing provider request was not changed or sent.".to_owned().into());
    }

    if reconciling {
        prepared.llm_request.previous_response_id = None;
    } else {
        let identity = ensure_claude_code_identity(&session_arc, &model_rec.base).await;
        prepared.llm_request = prepared.llm_request.with_claude_code_identity(identity);
    }

    #[cfg(test)]
    if let Some(hook) = preamble_hooks::at(&chat_id, preamble_hooks::Point::AfterPrepare) {
        hook().await;
    }
    let mut verified_identity = identity_now;
    loop {
        let mut session = session_arc.lock().await;
        if !execution_current(&session) {
            return Err(super::stream_core::GOAL_RUN_SEND_REFUSED.to_owned().into());
        }
        if let Some(decision) = governance.as_ref() {
            let (live_identity, _) = PreambleIdentity::of(&session);
            if live_identity.mode != verified_identity.mode
                || live_identity.model != verified_identity.model
                || live_identity.scope != verified_identity.scope
            {
                // Resolve a changed binding outside the session mutex. If only the binding's
                // representation changed, recheck it and the active head under one lock.
                drop(session);
                if !decision.governs(&gcx, &live_identity) {
                    return Err(PREAMBLE_SCOPE_CHANGED.to_owned().into());
                }
                verified_identity = live_identity;
                continue;
            }
            let active = refact_core::active_context::active_context(&session.messages)
                .map_err(|error| error.to_string())?;
            if head_digest(&active.messages) != decision.head {
                return Err(UNGOVERNED_DISPATCH.to_owned().into());
            }
        }
        if !settings_current(&session) || session.thread.active_skills != skill_pins {
            return Err(
                "Chat parameters or active skills changed while preparing the request. Please retry."
                    .to_string()
                    .into(),
            );
        }
        // Prefix installation can precede asynchronous request preparation. Do not commit its
        // result under a different sent head; the same pin belongs at physical send admission.
        if sent_head.is_some_and(|pin| pin.verify_locked(&session).is_err()) {
            return Ok(GenerationResult::RefusedSentHead);
        }
        verify_skill_history(&session, prepared_history_version, settings_revision, skill_history)?;
        if let Some(update) = skill_update {
            let admitted_id = if prepared.skill_window_omissions.is_none() {
                Some(update.message_id.as_str())
            } else {
                options.optional_skill_catalog.as_ref().and_then(|catalog| catalog.without_catalog.as_ref())
                    .map(|notice| notice.message_id.as_str())
            };
            if let Some(message) = admitted_id.and_then(|id| prepared.llm_request.messages.iter().find(|message| message.message_id == id)) {
                session.append_admitted_input(message.clone());
            }
        }
        session.last_prompt_messages = prepared.limited_messages.clone();
        session.tool_catalog = Some(catalog);
        append_prepared_context(&mut session, &prepared.rag_results);
        break;
    }

    let skill_observation = ProviderObservation::from_request(
        skill_binding, &prepared.llm_request, prepared.skill_window_omissions.unwrap_or_default(),
    );
    check_aborted_before_stream(&abort_flag)?;
    let provider_governance = governance.as_ref().map(|decision| super::stream_core::GovernedRequest {
        pin: decision.provider_pin(chat_id),
        owner: Arc::downgrade(&session_arc),
    });
    super::stream_core::FLATTENED_CONTEXT_PATHS.scope(skill_paths, super::stream_core::with_published_provider(
        published_provider,
        run_streaming_generation(
            app,
            session_arc,
            prepared.llm_request,
            &model_rec,
            abort_flag,
            abort_token,
            stream_prepare_started_at,
            expected_board_execution,
            progress,
            goal_execution,
            provider_governance,
            Some(skill_observation),
        ),
    ))
    .await
}

fn generation_metering_usd(
    app: &AppState,
    model: &crate::caps::ChatModelRecord,
    usage: &ChatUsage,
) -> Option<MeteringUsd> {
    use crate::providers::pricing::{compute_cost, standard_model_pricing_from_caps};
    let published = app.gcx.published_chat_caps.load_full()?;
    if let Some(pricing) = published.custom_pricing.get(&model.base.id) {
        return compute_cost(usage, pricing);
    }
    let pricing = standard_model_pricing_from_caps(&published.caps.model_caps, &model.base.id)?;
    compute_cost(usage, &pricing)
}

pub enum GenerationResult {
    Completed,
    RefusedSentHead,
    PausedForUserDecision,
    PendingReadiness,
}

enum StreamCollectorEventPayload {
    Activity,
    DeltaOps(Vec<DeltaOp>),
    Usage(ChatUsage),
    Finish,
}

impl StreamCollectorEventPayload {
    fn tool_snapshot(&self) -> Option<&[serde_json::Value]> {
        if let Self::DeltaOps(ops) = self {
            if let [DeltaOp::SetToolCalls {
                tool_calls,
            }] = ops.as_slice()
            {
                return Some(tool_calls);
            }
        }
        None
    }
}

fn same_tool_call_set(previous: &[serde_json::Value], next: &[serde_json::Value]) -> bool {
    previous.len() == next.len()
        && previous.iter().zip(next).all(|(a, b)| {
            a["id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && b["id"].as_str() == Some(id))
                && a.get("index") == b.get("index")
        })
}

struct SessionCollector {
    tx: tokio::sync::mpsc::UnboundedSender<StreamCollectorEventPayload>,
    activity_pending: Arc<AtomicBool>,
    partial_output_emitted: bool,
}

impl SessionCollector {
    fn channel() -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<StreamCollectorEventPayload>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                tx,
                activity_pending: Arc::new(AtomicBool::new(false)),
                partial_output_emitted: false,
            },
            rx,
        )
    }
}

impl StreamCollector for SessionCollector {
    fn on_activity(&mut self) {
        if !self.activity_pending.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(StreamCollectorEventPayload::Activity);
        }
    }

    fn on_delta_ops(&mut self, _choice_idx: usize, mut ops: Vec<DeltaOp>) {
        if is_delivery_reconciliation() {
            ops.retain(|op| !matches!(op, DeltaOp::SetToolCalls { .. }));
        }
        self.partial_output_emitted |= ops
            .iter()
            .any(|op| !matches!(op, DeltaOp::SetUsage { .. } | DeltaOp::MergeExtra { .. }));
        if ops.len() <= 1
            || !ops
                .iter()
                .any(|op| matches!(op, DeltaOp::SetToolCalls { .. }))
        {
            let _ = self.tx.send(StreamCollectorEventPayload::DeltaOps(ops));
            return;
        }
        let mut run = Vec::new();
        for op in ops {
            if matches!(op, DeltaOp::SetToolCalls { .. }) {
                if !run.is_empty() {
                    let _ = self
                        .tx
                        .send(StreamCollectorEventPayload::DeltaOps(std::mem::take(
                            &mut run,
                        )));
                }
                let _ = self
                    .tx
                    .send(StreamCollectorEventPayload::DeltaOps(vec![op]));
            } else {
                run.push(op);
            }
        }
        if !run.is_empty() {
            let _ = self.tx.send(StreamCollectorEventPayload::DeltaOps(run));
        }
    }

    fn on_usage(&mut self, usage: &ChatUsage) {
        let _ = self
            .tx
            .send(StreamCollectorEventPayload::Usage(usage.clone()));
    }

    fn on_finish(&mut self, _choice_idx: usize, _finish_reason: Option<String>) {
        let _ = self.tx.send(StreamCollectorEventPayload::Finish);
    }
}

fn spawn_stream_delta_emitter(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<StreamCollectorEventPayload>,
    activity_pending: Arc<AtomicBool>,
    session_arc_emitter: Arc<AMutex<ChatSession>>,
    first_content_started_at: Option<Instant>,
    emitter_chat_id: String,
    expected_message_id: Option<String>,
    mut progress: Option<StreamProgress>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut pending = Vec::<StreamCollectorEventPayload>::new();
        let mut lookahead = None;
        let mut first_visible_delta_emitted = false;
        let mut first_content_delta_recorded = false;

        loop {
            let first_event = match lookahead.take() {
                Some(event) => event,
                None => match rx.recv().await {
                    Some(event) => event,
                    None => break,
                },
            };
            let collecting_tools = first_event.tool_snapshot().is_some();
            let flush_immediately = match &first_event {
                StreamCollectorEventPayload::DeltaOps(ops) if !collecting_tools => {
                    !first_visible_delta_emitted && delta_ops_contain_visible_content(ops)
                        || ops.iter().any(|op| !delta_is_coalescible_text(op))
                }
                _ => !collecting_tools,
            };
            pending.push(first_event);

            if !flush_immediately {
                let deadline = tokio::time::Instant::now() + DELTA_COALESCE_WINDOW;
                while pending.len() < MAX_DELTA_BATCH_EVENTS {
                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                        Ok(Some(event)) => {
                            if let Some(snapshot) = pending[0].tool_snapshot() {
                                if !matches!(event, StreamCollectorEventPayload::Activity)
                                    && !event
                                        .tool_snapshot()
                                        .is_some_and(|next| same_tool_call_set(snapshot, next))
                                {
                                    lookahead = Some(event);
                                    break;
                                }
                                pending.push(event);
                                continue;
                            }
                            if event.tool_snapshot().is_some() {
                                lookahead = Some(event);
                                break;
                            }
                            let must_flush = match &event {
                                StreamCollectorEventPayload::DeltaOps(ops) => {
                                    (!first_visible_delta_emitted
                                        && delta_ops_contain_visible_content(ops))
                                        || ops.iter().any(|op| !delta_is_coalescible_text(op))
                                }
                                _ => true,
                            };
                            pending.push(event);
                            if must_flush {
                                break;
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }

            let mut batched_ops = Vec::new();
            let mut latest_usage: Option<ChatUsage> = None;
            let mut saw_activity = false;
            for event in pending.drain(..) {
                match event {
                    StreamCollectorEventPayload::Activity => saw_activity = true,
                    StreamCollectorEventPayload::DeltaOps(ops) => batched_ops.extend(ops),
                    StreamCollectorEventPayload::Usage(usage) => latest_usage = Some(usage),
                    StreamCollectorEventPayload::Finish => {}
                }
            }

            let batched_ops = batch_stream_delta_ops(batched_ops);

            let mut session = session_arc_emitter.lock().await;
            if session.draft_message.as_ref().map(|m| &m.message_id) != expected_message_id.as_ref()
            {
                return;
            }
            if saw_activity {
                activity_pending.store(false, Ordering::SeqCst);
                session.mark_stream_activity();
            }
            if !batched_ops.is_empty() {
                for ops in batched_ops {
                    let carries_content = delta_ops_contain_assistant_content(&ops);
                    first_visible_delta_emitted |= delta_ops_contain_visible_content(&ops);
                    emit_stream_delta_with_progress(&mut session, ops, &mut progress);
                    if carries_content && !first_content_delta_recorded {
                        if let Some(started_at) = first_content_started_at {
                            perf_diagnostics::record(
                                PerfComponent::StreamFirstContentDelta,
                                Some(&emitter_chat_id),
                                PerfOutcome::Success,
                                started_at
                                    .elapsed()
                                    .as_micros()
                                    .try_into()
                                    .unwrap_or(u64::MAX),
                                None,
                                None,
                                None,
                            );
                        }
                        first_content_delta_recorded = true;
                    }
                }
            }
            if let Some(usage) = latest_usage {
                session.draft_usage = Some(usage);
            }
        }
    })
}

struct StreamAttemptResult {
    draft_id: Option<String>,
    partial_output_emitted: bool,
    results: Result<Vec<ChoiceFinal>, LlmStreamError>,
    cloud_input_usage: Option<crate::chat::cloud_token_count::CloudInputTokenCount>,
    duration_ms: u64,
    call_ts_start: String,
    call_ts_end: String,
}

pub(super) fn stream_privacy_error(error: crate::privacy::filename_filter::PathCheckError) -> LlmStreamError {
    let message = format!("Output withheld by user privacy policy — {error}");
    if matches!(error, crate::privacy::filename_filter::PathCheckError::Refused(_)) {
        LlmStreamError::scoped_refusal(message)
    } else {
        message.into()
    }
}

enum StreamAttemptOutcome {
    Paused,
    PrivacyUnavailable(crate::privacy::filename_filter::PathCheckError),
    Completed(StreamAttemptResult),
}

#[cfg(test)]
tokio::task_local! {
    static FORCE_FENCE_HELD: bool;
    static GOAL_REPLY_COMMIT_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

async fn run_stream_attempt(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    llm_request: &LlmRequest,
    model_rec: &crate::caps::ChatModelRecord,
    abort_flag: &Arc<AtomicBool>,
    abort_token: &tokio_util::sync::CancellationToken,
    stream_prepare_started_at: Option<Instant>,
    chat_id: &str,
    expected_board_execution: Option<&Arc<crate::agents::execution::RunExecution>>,
    progress: Option<StreamProgress>,
    goal_run: Option<Arc<GoalStreamExecution>>,
    governance: Option<super::stream_core::GovernedRequest>,
) -> StreamAttemptOutcome {
    #[cfg(test)]
    let forced = FORCE_FENCE_HELD.try_with(|_| ()).is_ok();
    #[cfg(not(test))]
    let forced = false;
    let result = if forced {
        Err(crate::tasks::admission::ExecutionUnavailable::Held)
    } else {
        super::session_runtime::board_execution(app, session_arc).await
    };
    let current = match result {
        Ok(current) => current,
        Err(crate::tasks::admission::ExecutionUnavailable::Held) => {
            let reason = if abort_flag.load(Ordering::Acquire)
                || app.runtime.shutdown_flag.load(Ordering::Acquire)
            {
                "Execution paused by abort or shutdown; resume generation when ready."
            } else {
                "Session busy at the execution fence; retry generation when other session work finishes."
            };
            let mut session = session_arc.lock().await;
            session.add_message(make_ui_only_error_message(reason));
            session.set_runtime_state(SessionState::Paused, Some(reason.to_string()));
            let meta = session
                .thread
                .task_meta
                .clone()
                .filter(|meta| meta.role == "agents");
            drop(session);
            if let Some(meta) = meta.filter(|_| !abort_flag.load(Ordering::Acquire)) {
                let app = app.clone();
                let chat_id = chat_id.to_owned();
                tokio::spawn(async move {
                    if let Err(error) = super::task_agent_monitor::record_paused_agent_attention(
                        app, &meta, &chat_id,
                    )
                    .await
                    {
                        warn!(%error, "Could not record paused agent attention");
                    }
                });
            }
            return StreamAttemptOutcome::Paused;
        }
        Err(reason) => {
            super::session_runtime::interrupt_board_execution(
                &mut *session_arc.lock().await,
                reason,
            );
            return StreamAttemptOutcome::Paused;
        }
    };
    if !match (expected_board_execution, current.as_ref()) {
        (Some(expected), Some(current)) => {
            Arc::ptr_eq(expected, current) && !expected.is_cancelled()
        }
        (None, None) => true,
        _ => false,
    } {
        super::session_runtime::interrupt_board_execution(
            &mut *session_arc.lock().await,
            crate::tasks::admission::ExecutionUnavailable::StaleBinding(
                crate::tasks::admission::StaleReason::ExecutionReplaced,
            ),
        );
        return StreamAttemptOutcome::Paused;
    }
    let mut llm_request = llm_request.clone();
    let (recovery_budget, has_sent_history) = {
        let mut session = session_arc.lock().await;
        if let Some(progress) = &progress {
            progress.advance_locked(&mut session, TurnProgressStage::Privacy);
        }
        super::request_timing::mark(super::request_timing::Stage::PrivacyStart);
        let clearance = crate::privacy::filename_filter::redact_chat_context(
            &app.gcx,
            &mut llm_request.messages,
            &model_rec.base.id,
        );
        super::request_timing::mark(super::request_timing::Stage::PrivacyEnd);
        if let Err(error) = clearance {
            return StreamAttemptOutcome::PrivacyUnavailable(error);
        }
        (
            session.recovery_budget.clone(),
            session.thread.sent_provider_history.is_some(),
        )
    };
    let params = StreamRunParams {
        goal_run: goal_run.clone(),
        recovery_budget,
        llm_request: llm_request.clone(),
        model_rec: model_rec.base.clone(),
        chat_id: Some(chat_id.to_string()),
        allow_websocket: !is_delivery_reconciliation(),
        abort_flag: Some(abort_flag.clone()),
        abort_token: Some(abort_token.clone()),
        supports_tools: !is_delivery_reconciliation() && model_rec.supports_tools,
        supports_reasoning: model_rec.has_reasoning_support(),
        reasoning_type: model_rec.reasoning_type_string(),
        supports_temperature: model_rec.supports_temperature,
    };

    let mut provider_scope = instant_settings::capture_provider_scope();
    let count_handoff = super::stream_core::CountHandoff::default();
    let scoped_count = provider_scope.is_some();
    let count_allowed = params.goal_run.is_none() && !is_delivery_reconciliation();
    let (count_permission, count_signal) = if let Some(scope) = provider_scope.as_mut() {
        scope.main_request = true;
        scope.count_start = None;
        if count_allowed {
        let (send, wake) = tokio::sync::oneshot::channel();
        let signal = Arc::new(std::sync::Mutex::new(Some(send)));
        scope.count_start = Some(signal.clone());
        (
            Some(crate::chat::cloud_token_count::ScopedCount {
                scope: scope.clone(),
                wake,
                handoff: count_handoff.clone(),
            }),
            Some(signal),
        )
    } else {
        (None, None)
        }
    } else {
        (None, None)
    };
    let cloud_input_usage_task = if count_allowed
        && (scoped_count || !llm_request.append_only_history || !has_sent_history)
    {
        crate::chat::cloud_token_count::spawn_input_token_count_task(
            app.gcx.clone(),
            app.runtime.http_client.clone(),
            &llm_request,
            &model_rec.base,
            Some(chat_id.to_string()),
            count_permission,
            governance.clone(),
            abort_flag.clone(),
        )
        .map(tokio_util::task::AbortOnDropHandle::new)
    } else {
        None
    };

    let (mut collector, rx) = SessionCollector::channel();

    let session_arc_emitter = session_arc.clone();
    let first_content_started_at = stream_prepare_started_at;
    let emitter_chat_id = chat_id.to_string();
    let expected_message_id = if let Some(pin) = &goal_run {
        Some(pin.draft_id.clone())
    } else if let Some(progress) = &progress {
        Some(progress.message_id().to_owned())
    } else {
        session_arc
            .lock()
            .await
            .draft_message
            .as_ref()
            .map(|m| m.message_id.clone())
    };
    let emitter_task = spawn_stream_delta_emitter(
        rx,
        collector.activity_pending.clone(),
        session_arc_emitter,
        first_content_started_at,
        emitter_chat_id,
        expected_message_id.clone(),
        progress.clone(),
    );

    let call_ts_start = chrono::Utc::now().to_rfc3339();
    let call_start = std::time::Instant::now();

    session_arc
        .lock()
        .await
        .live_diagnostics
        .phase("stream_invocation", Instant::now());
    let stream_outcome = instant_settings::with_provider_scope(
        provider_scope,
        count_handoff.scope(super::stream_core::run_governed_chat_stream(
            app.clone(),
            params,
            &mut collector,
            stream_prepare_started_at,
            progress,
            Some(Arc::downgrade(session_arc)),
            governance,
        )),
    )
    .await;
    if let Some(signal) = count_signal {
        signal.lock().unwrap().take();
    }
    let partial_output_emitted = collector.partial_output_emitted;
    drop(collector);
    let _ = emitter_task.await;
    let stream_has_usage = matches!(&stream_outcome, Ok(LlmStreamOutcome::Choices(choices)) if choices.iter().any(|choice| choice.usage.is_some()))
        || session_arc.lock().await.draft_usage.is_some();
    let cloud_input_usage = crate::chat::cloud_token_count::take_ready_input_token_count(
        cloud_input_usage_task,
        stream_has_usage,
    );

    let cloud_input_usage =
        cloud_input_usage.filter(|_| !scoped_count || count_handoff.is_current());

    if let Ok(LlmStreamOutcome::PausedForCacheGuard) = stream_outcome {
        tracing::info!("Generation paused by cache guard");
        return StreamAttemptOutcome::Paused;
    }

    let results = stream_outcome
        .map(|o| match o {
            LlmStreamOutcome::Choices(c) => c,
            LlmStreamOutcome::PausedForCacheGuard => unreachable!(),
        })
        .map_err(|error| {
            synthesize_responses_context_cutoff_error_if_needed(
                error,
                &model_rec.base,
                &llm_request.messages,
                llm_request.params.n_ctx.unwrap_or(model_rec.base.n_ctx),
                true,
            )
        });
    let duration_ms = call_start.elapsed().as_millis() as u64;
    let call_ts_end = chrono::Utc::now().to_rfc3339();
    StreamAttemptOutcome::Completed(StreamAttemptResult {
        draft_id: expected_message_id,
        partial_output_emitted,
        results,
        cloud_input_usage,
        duration_ms,
        call_ts_start,
        call_ts_end,
    })
}

fn recover_stream_tool_calls(
    result: &mut ChoiceFinal,
    tools: &Option<Vec<serde_json::Value>>,
) -> Result<(), LlmStreamError> {
    let allowed_tools = tool_call_recovery::allowed_tool_names(tools);

    if !result.tool_calls_raw.is_empty() {
        result.tool_calls_raw = tool_call_recovery::unwrap_multi_tool_use_parallel(
            &result.tool_calls_raw,
            &allowed_tools,
        );
    }

    if result.tool_calls_raw.is_empty() && !allowed_tools.is_empty() {
        if let Some((cleaned_content, recovered_calls)) =
            tool_call_recovery::recover_tool_calls_from_chatml_content(
                &result.raw_content,
                &allowed_tools,
            )
        {
            warn!(
                "tool_call_recovery: recovered {} tool call(s) from garbled content",
                recovered_calls.len()
            );
            result.content = cleaned_content;
            result.tool_calls_raw = recovered_calls;
        }
    }

    if result.tool_calls_raw.is_empty() && !allowed_tools.is_empty() {
        if let Some((cleaned_content, recovered_calls, source)) =
            tool_call_recovery_oss::recover_tool_calls_from_oss_text(
                &result.raw_content,
                &allowed_tools,
            )
        {
            warn!(
                "tool_call_recovery_oss: recovered {} tool call(s) via {}",
                recovered_calls.len(),
                source
            );
            result
                .extra
                .insert("_tool_call_recovery_source".to_string(), json!(source));
            result.content = cleaned_content;
            result.tool_calls_raw = recovered_calls;
        }
    }

    if !result.tool_calls_raw.is_empty() {
        let parsed: Vec<_> = result
            .tool_calls_raw
            .iter()
            .filter_map(|tc| {
                super::stream_core::normalize_tool_call_with_finish(
                    tc,
                    result.finish_reason.as_deref(),
                )
            })
            .collect();
        if parsed.is_empty() {
            let has_content = !result.content.trim().is_empty()
                || !result.reasoning.trim().is_empty()
                || !result.server_content_blocks.is_empty()
                || !result.citations.is_empty();
            let names: Vec<_> = result
                .tool_calls_raw
                .iter()
                .filter_map(|tc| {
                    tc.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                })
                .collect();
            tracing::warn!(
                "All {} tool calls unparsable, names={:?}",
                result.tool_calls_raw.len(),
                names,
            );
            if !has_content {
                return Err("Model returned tool_calls but none were parsable"
                    .to_string()
                    .into());
            }
            result.tool_calls_raw.clear();
        } else if parsed.len() < result.tool_calls_raw.len() {
            let dropped_names: Vec<_> = result
                .tool_calls_raw
                .iter()
                .filter(|tc| normalize_tool_call(tc).is_none())
                .filter_map(|tc| {
                    tc.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                })
                .collect();
            tracing::warn!(
                "Dropped {}/{} tool calls during normalization, names={:?}",
                dropped_names.len(),
                result.tool_calls_raw.len(),
                dropped_names,
            );
        }
    }

    maybe_downgrade_bogus_tool_calls_finish_reason(result, "post_tool_normalization");
    Ok(())
}

enum AttemptResult {
    Retry,
    Superseded,
    Success(ChoiceFinal, LlmCallEvent),
}

pub(crate) struct GoalStreamExecution {
    pub(super) execution: Arc<super::goal_execution::GoalExecution>,
    draft_id: String,
}

impl GoalStreamExecution {
    pub(super) fn capture(
        execution: Arc<super::goal_execution::GoalExecution>,
        live: &ChatSession,
    ) -> Option<Arc<Self>> {
        let pin = Arc::new(Self {
            execution,
            draft_id: live.draft_message.as_ref()?.message_id.clone(),
        });
        pin.matches(live).then_some(pin)
    }

    pub(super) fn matches(&self, live: &ChatSession) -> bool {
        self.execution.matches(live)
            && !live.abort_flag.load(Ordering::Acquire)
            && live.runtime.state == SessionState::Generating
            && live
                .draft_message
                .as_ref()
                .is_some_and(|draft| draft.message_id == self.draft_id)
    }
}

async fn with_stream_result_session<T>(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    goal_stream: Option<&GoalStreamExecution>,
    apply: impl FnOnce(&mut ChatSession) -> T,
) -> Option<T> {
    let Some(goal_stream) = goal_stream else {
        return Some(apply(&mut *session_arc.lock().await));
    };
    if goal_stream.execution.owner.as_ptr() != Arc::as_ptr(session_arc) {
        return None;
    }
    let sessions = &app.chat.sessions;
    loop {
        let mut live = session_arc.lock().await;
        if app.gcx.shutdown.is_cancelled() || !goal_stream.matches(&live) {
            return None;
        }
        let authority = goal_stream.execution.authority.validate().await;
        let registered = match sessions.try_read() {
            Ok(registered) => registered,
            Err(_) => {
                drop(live);
                tokio::select! {
                    _ = app.gcx.shutdown.cancelled() => return None,
                    _ = sessions.read() => {},
                }
                continue;
            }
        };
        if app.gcx.shutdown.is_cancelled()
            || !goal_stream.matches(&live)
            || !registered
                .get(&live.chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, session_arc))
        {
            return None;
        }
        if let Err(error) = authority {
            tracing::debug!(%error, "durable goal provider result refused");
            let evidence = live
                .draft_message
                .as_ref()
                .and_then(super::trajectories::interrupted_draft_view);
            live.discard_draft_for_pause();
            if let Some(evidence) = evidence {
                live.add_message(evidence);
            }
            live.set_runtime_state(
                SessionState::Paused,
                Some("Goal attempt no longer has authority to use the provider result".into()),
            );
            return None;
        }
        return Some(apply(&mut live));
    }
}

async fn complete_stream_generation(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    model_rec: &crate::caps::ChatModelRecord,
    result: ChoiceFinal,
    pending_success_event: LlmCallEvent,
    needs_manual_length_stop: bool,
    draft_id: Option<&str>,
    goal_stream: Option<&GoalStreamExecution>,
    mut skill_observation: Option<crate::ext::skill_load_diagnostics::ProviderObservation>,
) -> bool {
    if let Some(observation) = skill_observation.as_mut() {
        observation.record_selection(&result.tool_calls_raw);
    }
    let usage_for_pricing = session_arc.lock().await.draft_usage.clone();
    let metering_usd = usage_for_pricing
        .as_ref()
        .and_then(|usage| generation_metering_usd(app, model_rec, usage));

    #[cfg(test)]
    if let Ok((entered, release)) = GOAL_REPLY_COMMIT_GATE.try_with(Clone::clone) {
        entered.notify_one();
        release.notified().await;
    }
    with_stream_result_session(app, session_arc, goal_stream, |session| {
        let mut success_event = pending_success_event;
        success_event.cost_usd = metering_usd.as_ref().map(|m| m.total_usd);
        if let Some(sender) = &app.model.llm_stats_sender {
            if sender.try_send(success_event).is_err() {
                tracing::warn!("stats: channel full, dropping LLM call event");
            }
        }
        let committed = reconcile_stream_draft(
            session, model_rec, result, metering_usd, needs_manual_length_stop, draft_id,
        );
        if committed {
            if let Some(observation) = skill_observation {
                let current = crate::ext::skill_load_diagnostics::Binding::of(&session.effective_thread());
                session.skill_load_diagnostics.observe(observation, &current);
            }
        }
        committed
    })
    .await
    .unwrap_or(false)
}

fn reconcile_stream_draft(
    session: &mut ChatSession,
    model_rec: &crate::caps::ChatModelRecord,
    result: ChoiceFinal,
    metering_usd: Option<MeteringUsd>,
    needs_manual_length_stop: bool,
    draft_id: Option<&str>,
) -> bool {
    if session.abort_flag.load(Ordering::SeqCst)
        || session
            .recovery_budget
            .as_ref()
            .is_some_and(|budget| budget.check().is_err())
        || session
            .draft_message
            .as_ref()
            .is_none_or(|draft| draft_id.is_some_and(|id| draft.message_id != id))
    {
        return false;
    }
    if let Some(ref mut draft) = session.draft_message {
        draft.content = ChatContent::SimpleText(result.content);

        if !result.tool_calls_raw.is_empty() {
            info!(
                "Parsing {} accumulated tool calls",
                result.tool_calls_raw.len()
            );
            let parsed: Vec<_> = result
                .tool_calls_raw
                .iter()
                .filter_map(|tc| {
                    super::stream_core::normalize_tool_call_with_finish(
                        tc,
                        result.finish_reason.as_deref(),
                    )
                })
                .collect();
            info!("Successfully parsed {} tool calls", parsed.len());
            if !parsed.is_empty() {
                draft.tool_calls = Some(parsed);
            }
        }

        if !result.reasoning.is_empty() {
            draft.reasoning_content = Some(result.reasoning);
        }
        if !result.thinking_blocks.is_empty() {
            draft.thinking_blocks = Some(result.thinking_blocks);
        }
        if !result.citations.is_empty() {
            draft.citations = result.citations;
        }
        if !result.server_content_blocks.is_empty() {
            draft.server_content_blocks = result.server_content_blocks;
        }
        if !result.extra.is_empty() {
            draft.extra = result.extra;
        }
    }

    let is_chatgpt_backend = model_rec.base.endpoint.contains("chatgpt.com/backend-api");
    if !is_delivery_reconciliation()
        && model_rec.base.wire_format == crate::llm::WireFormat::OpenaiResponses
        && !is_chatgpt_backend
        && !crate::llm::provider_quirks::is_opencode_responses_endpoint(&model_rec.base.endpoint)
    {
        if let Some(resp_id) = session
            .draft_message
            .as_ref()
            .and_then(|m| m.extra.get("openai_response_id"))
            .and_then(|v| v.as_str())
        {
            if session.thread.previous_response_id.as_deref() != Some(resp_id) {
                session.thread.previous_response_id = Some(resp_id.to_string());
                session.increment_version();
            }
        }
    }

    if let Some(ref mut usage) = session.draft_usage {
        usage.metering_usd = metering_usd;
    }

    let next_state = if needs_manual_length_stop {
        SessionState::Error
    } else if session
        .draft_message
        .as_ref()
        .and_then(|m| m.tool_calls.as_ref())
        .is_some_and(|tool_calls| !tool_calls.is_empty())
    {
        SessionState::ExecutingTools
    } else {
        SessionState::Idle
    };
    session.finish_stream_with_next_state(result.finish_reason, next_state);
    if result.usage.is_some() {
        if let Some(draft_id) = draft_id {
            session.confirm_provider_usage(draft_id);
        }
    }
    true
}

async fn finish_stream_attempt(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    llm_request: &LlmRequest,
    chat_id: &str,
    root_chat_id: &Option<String>,
    mode_for_stats: &str,
    task_id: &Option<String>,
    task_role: &Option<String>,
    agent_id: &Option<String>,
    card_id: &Option<String>,
    attempt: usize,
    max_attempts: usize,
    can_retry_with_temp_bump: bool,
    cloud_input_usage: &Option<crate::chat::cloud_token_count::CloudInputTokenCount>,
    duration_ms: u64,
    call_ts_start: String,
    call_ts_end: String,
    results: Result<Vec<ChoiceFinal>, LlmStreamError>,
    partial_output_emitted: bool,
    goal_stream: Option<&GoalStreamExecution>,
) -> Result<AttemptResult, LlmStreamError> {
    const TEMPERATURE_BUMP: f32 = 0.1;
    const MAX_RETRY_TEMPERATURE: f32 = 0.5;

    let model_id_for_stats = llm_request.model_id.clone();
    let messages_count = llm_request.messages.len();
    let tools_count = llm_request.tools.as_ref().map(|t| t.len()).unwrap_or(0);
    let temperature_for_stats = llm_request.params.temperature;
    let max_tokens_for_stats = llm_request.params.max_tokens;
    let results = match results {
        Err(error) => {
            let usage_for_error = {
                let session = session_arc.lock().await;
                session.draft_usage.clone()
            }
            .or_else(|| cloud_input_usage.as_ref().map(|count| count.usage.clone()));
            let (provider, model) = split_model_provider(&model_id_for_stats);
            let event = LlmCallEvent {
                id: uuid::Uuid::new_v4().to_string(),
                ts_start: call_ts_start.clone(),
                ts_end: call_ts_end.clone(),
                duration_ms,
                chat_id: chat_id.to_string(),
                root_chat_id: root_chat_id.clone(),
                mode: mode_for_stats.to_string(),
                task_id: task_id.clone(),
                task_role: task_role.clone(),
                agent_id: agent_id.clone(),
                card_id: card_id.clone(),
                model_id: model_id_for_stats.clone(),
                provider,
                model,
                messages_count,
                tools_count,
                max_tokens: max_tokens_for_stats,
                temperature: temperature_for_stats,
                success: false,
                error_message: Some(error.message.chars().take(200).collect()),
                finish_reason: None,
                attempt_n: attempt,
                retry_reason: None,
                prompt_tokens: usage_for_error
                    .as_ref()
                    .map(|u| u.prompt_tokens)
                    .unwrap_or(0),
                completion_tokens: usage_for_error
                    .as_ref()
                    .map(|u| u.completion_tokens)
                    .unwrap_or(0),
                cache_read_tokens: usage_for_error.as_ref().and_then(|u| u.cache_read_tokens),
                cache_creation_tokens: usage_for_error
                    .as_ref()
                    .and_then(|u| u.cache_creation_tokens),
                total_tokens: usage_for_error
                    .as_ref()
                    .map(|u| u.total_tokens)
                    .unwrap_or(0),
                cost_usd: None,
            };
            if let Some(sender) = &app.model.llm_stats_sender {
                if sender.try_send(event).is_err() {
                    tracing::warn!("stats: channel full, dropping LLM call event");
                }
            }
            return Err(error);
        }
        Ok(results) => results,
    };

    let mut result = results.into_iter().next().unwrap_or_default();

    let usage_for_display = result
        .usage
        .clone()
        .or_else(|| cloud_input_usage.as_ref().map(|count| count.usage.clone()));
    if let Some(usage) = usage_for_display {
        if with_stream_result_session(app, session_arc, goal_stream, |session| {
            session.draft_usage = Some(usage);
        })
        .await
        .is_none()
        {
            return Ok(AttemptResult::Superseded);
        }
    }

    if is_delivery_reconciliation() {
        result.tool_calls_raw.clear();
        if matches!(result.finish_reason.as_deref(), Some("tool_calls" | "tool_use")) {
            result.finish_reason = Some("stop".into());
        }
    } else {
        recover_stream_tool_calls(&mut result, &llm_request.tools).map_err(|mut error| {
            error.partial_output_emitted |= partial_output_emitted;
            error
        })?;
    }

    if is_result_empty(&result) {
        let draft_usage = {
            let session = session_arc.lock().await;
            session.draft_usage.clone()
        };
        let (provider, model) = split_model_provider(&model_id_for_stats);
        let event = LlmCallEvent {
            id: uuid::Uuid::new_v4().to_string(),
            ts_start: call_ts_start,
            ts_end: call_ts_end,
            duration_ms,
            chat_id: chat_id.to_string(),
            root_chat_id: root_chat_id.clone(),
            mode: mode_for_stats.to_string(),
            task_id: task_id.clone(),
            task_role: task_role.clone(),
            agent_id: agent_id.clone(),
            card_id: card_id.clone(),
            model_id: model_id_for_stats,
            provider,
            model,
            messages_count,
            tools_count,
            max_tokens: max_tokens_for_stats,
            temperature: temperature_for_stats,
            success: false,
            error_message: Some("empty_response".to_string()),
            finish_reason: result.finish_reason.clone(),
            attempt_n: attempt,
            retry_reason: (!partial_output_emitted).then(|| "empty_response".to_string()),
            prompt_tokens: draft_usage.as_ref().map(|u| u.prompt_tokens).unwrap_or(0),
            completion_tokens: draft_usage
                .as_ref()
                .map(|u| u.completion_tokens)
                .unwrap_or(0),
            cache_read_tokens: draft_usage.as_ref().and_then(|u| u.cache_read_tokens),
            cache_creation_tokens: draft_usage.as_ref().and_then(|u| u.cache_creation_tokens),
            total_tokens: draft_usage.as_ref().map(|u| u.total_tokens).unwrap_or(0),
            cost_usd: draft_usage
                .as_ref()
                .and_then(|u| u.metering_usd.as_ref())
                .map(|m| m.total_usd),
        };
        if let Some(sender) = &app.model.llm_stats_sender {
            if sender.try_send(event).is_err() {
                tracing::warn!("stats: channel full, dropping LLM call event");
            }
        }

        if partial_output_emitted {
            return Err(LlmStreamError::new("Generation ended without a usable response. Retry manually or send a message to continue.", partial_output_emitted));
        }

        if attempt < max_attempts && can_retry_with_temp_bump {
            let current_temp_display = if attempt == 1 {
                "default".to_string()
            } else {
                format!("{:.1}", TEMPERATURE_BUMP * (attempt - 2) as f32)
            };
            let next_temp = (TEMPERATURE_BUMP * (attempt - 1) as f32).min(MAX_RETRY_TEMPERATURE);
            warn!(
                "Empty assistant response at T={}, retrying with T={:.1} (attempt {}/{})",
                current_temp_display, next_temp, attempt, max_attempts
            );
            if with_stream_result_session(app, session_arc, goal_stream, |session| {
                if let Some(ref mut draft) = session.draft_message {
                    draft.content = ChatContent::SimpleText(String::new());
                    draft.tool_calls = None;
                    draft.reasoning_content = None;
                    draft.thinking_blocks = None;
                    draft.citations = Vec::new();
                    draft.server_content_blocks = Vec::new();
                    draft.extra = serde_json::Map::new();
                }
                session.draft_usage = None;
            })
            .await
            .is_none()
            {
                return Ok(AttemptResult::Superseded);
            }
            return Ok(AttemptResult::Retry);
        } else {
            let effective_temp = llm_request.params.temperature.unwrap_or(0.0);
            return Err(format!(
                "Empty assistant response after {} attempts (T={:.1})",
                max_attempts, effective_temp
            )
            .into());
        }
    }

    if !result.tool_calls_raw.is_empty()
        && crate::buddy::companion::is_companion(&session_arc.lock().await.thread)
    {
        return Err(LlmStreamError::new("Buddy companion returned tool calls; no action was authorized or dispatched", partial_output_emitted));
    }

    let draft_usage_for_success = {
        let session = session_arc.lock().await;
        session.draft_usage.clone()
    };
    let usage_for_event = result.usage.as_ref().or(draft_usage_for_success.as_ref());
    let (provider, model) = split_model_provider(&model_id_for_stats);
    let pending_success_event = LlmCallEvent {
        id: uuid::Uuid::new_v4().to_string(),
        ts_start: call_ts_start,
        ts_end: call_ts_end,
        duration_ms,
        chat_id: chat_id.to_string(),
        root_chat_id: root_chat_id.clone(),
        mode: mode_for_stats.to_string(),
        task_id: task_id.clone(),
        task_role: task_role.clone(),
        agent_id: agent_id.clone(),
        card_id: card_id.clone(),
        model_id: model_id_for_stats,
        provider,
        model,
        messages_count,
        tools_count,
        max_tokens: max_tokens_for_stats,
        temperature: temperature_for_stats,
        success: true,
        error_message: None,
        finish_reason: result.finish_reason.clone(),
        attempt_n: attempt,
        retry_reason: None,
        prompt_tokens: usage_for_event.map(|u| u.prompt_tokens).unwrap_or(0),
        completion_tokens: usage_for_event.map(|u| u.completion_tokens).unwrap_or(0),
        cache_read_tokens: usage_for_event.and_then(|u| u.cache_read_tokens),
        cache_creation_tokens: usage_for_event.and_then(|u| u.cache_creation_tokens),
        total_tokens: usage_for_event.map(|u| u.total_tokens).unwrap_or(0),
        cost_usd: None,
    };

    Ok(AttemptResult::Success(result, pending_success_event))
}

async fn run_streaming_generation(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    mut llm_request: LlmRequest,
    model_rec: &crate::caps::ChatModelRecord,
    abort_flag: Arc<AtomicBool>,
    abort_token: tokio_util::sync::CancellationToken,
    stream_prepare_started_at: Option<Instant>,
    expected_board_execution: Option<Arc<crate::agents::execution::RunExecution>>,
    progress: Option<StreamProgress>,
    goal_execution: Option<Arc<super::goal_execution::GoalExecution>>,
    governance: Option<super::stream_core::GovernedRequest>,
    skill_observation: Option<crate::ext::skill_load_diagnostics::ProviderObservation>,
) -> Result<GenerationResult, LlmStreamError> {
    info!(
        "session generation: model={}, messages={}",
        llm_request.model_id,
        llm_request.messages.len()
    );
    let (chat_id, root_chat_id, mode, task_id, task_role, agent_id, card_id) = {
        let session = session_arc.lock().await;
        let tm = session.thread.task_meta.as_ref();
        (
            session.chat_id.clone(),
            session.thread.root_chat_id.clone(),
            session.thread.mode.clone(),
            tm.map(|t| t.task_id.clone()),
            tm.map(|t| t.role.clone()),
            tm.and_then(|t| t.agent_id.clone()),
            tm.and_then(|t| t.card_id.clone()),
        )
    };
    let mode_for_stats = canonicalize_mode_for_stats(&mode);
    let goal_stream = if let Some(execution) = &goal_execution {
        let live = session_arc.lock().await;
        let Some(pin) = GoalStreamExecution::capture(execution.clone(), &live) else {
            return Ok(GenerationResult::PausedForUserDecision);
        };
        if !Arc::ptr_eq(&live.abort_flag, &abort_flag)
            || progress
                .as_ref()
                .is_some_and(|progress| progress.message_id() != pin.draft_id)
        {
            return Ok(GenerationResult::PausedForUserDecision);
        }
        Some(pin)
    } else {
        None
    };

    const TEMPERATURE_BUMP: f32 = 0.1;
    const MAX_RETRY_TEMPERATURE: f32 = 0.5;
    let user_specified_temp = llm_request.params.temperature;
    let model_supports_temperature = model_rec.supports_temperature;
    let recovery_controlled = session_arc.lock().await.recovery_budget.is_some();
    let can_retry_with_temp_bump =
        !is_delivery_reconciliation() && !recovery_controlled
            && user_specified_temp.is_none() && model_supports_temperature;
    let max_attempts = if can_retry_with_temp_bump {
        (MAX_RETRY_TEMPERATURE / TEMPERATURE_BUMP).floor() as usize + 2
    } else {
        1
    };
    let mut attempt = 0;

    let (result, pending_success_event, partial_output_emitted, draft_id) = loop {
        attempt += 1;
        if can_retry_with_temp_bump && attempt > 1 {
            let retry_temp = TEMPERATURE_BUMP * (attempt - 2) as f32;
            llm_request.params.temperature = Some(retry_temp.min(MAX_RETRY_TEMPERATURE));
        }

        let attempt_result = run_stream_attempt(
            &app,
            &session_arc,
            &llm_request,
            model_rec,
            &abort_flag,
            &abort_token,
            stream_prepare_started_at,
            &chat_id,
            expected_board_execution.as_ref(),
            progress.clone(),
            goal_stream.clone(),
            governance.clone(),
        )
        .await;
        let attempt_result = match attempt_result {
            StreamAttemptOutcome::Paused => return Ok(GenerationResult::PausedForUserDecision),
            StreamAttemptOutcome::Completed(result) => result,
            StreamAttemptOutcome::PrivacyUnavailable(error) => {
                return Err(stream_privacy_error(error));
            }
        };
        let StreamAttemptResult {
            draft_id,
            partial_output_emitted,
            results,
            cloud_input_usage,
            duration_ms,
            call_ts_start,
            call_ts_end,
        } = attempt_result;

        if let Some(pin) = &goal_stream {
            if draft_id.as_deref() != Some(pin.draft_id.as_str())
                || with_stream_result_session(&app, &session_arc, Some(pin), |_| ())
                    .await
                    .is_none()
            {
                return Ok(GenerationResult::PausedForUserDecision);
            }
        }
        let finished = finish_stream_attempt(
            &app,
            &session_arc,
            &llm_request,
            &chat_id,
            &root_chat_id,
            &mode_for_stats,
            &task_id,
            &task_role,
            &agent_id,
            &card_id,
            attempt,
            max_attempts,
            can_retry_with_temp_bump,
            &cloud_input_usage,
            duration_ms,
            call_ts_start,
            call_ts_end,
            results,
            partial_output_emitted,
            goal_stream.as_deref(),
        )
        .await;
        match finished {
            Ok(AttemptResult::Superseded) => return Ok(GenerationResult::PausedForUserDecision),
            Ok(AttemptResult::Success(result, event)) => {
                break (result, event, partial_output_emitted, draft_id)
            }
            outcome => {
                outcome?;
            }
        }
    };

    let needs_manual_length_stop = if partial_output_emitted && result.tool_calls_raw.is_empty() {
        match length_like_finish_reason(result.finish_reason.as_deref()) {
            Some(NormalizedStopReason::ProviderLengthStop) if result.content.trim().is_empty() => {
                session_arc
                    .lock()
                    .await
                    .draft_message
                    .as_ref()
                    .is_some_and(emitted_draft_has_displayable_output)
            }
            Some(NormalizedStopReason::ContextLengthStop) => true,
            _ => false,
        }
    } else {
        false
    };
    if complete_stream_generation(
        &app,
        &session_arc,
        model_rec,
        result,
        pending_success_event,
        needs_manual_length_stop,
        draft_id.as_deref(),
        goal_stream.as_deref(),
        skill_observation,
    )
    .await
    {
        if needs_manual_length_stop {
            return Err(LlmStreamError::new("Generation stopped at the model's length limit after partial output. Send a message to continue.", partial_output_emitted));
        }
        Ok(GenerationResult::Completed)
    } else {
        Ok(GenerationResult::PausedForUserDecision)
    }
}

fn is_result_empty(result: &ChoiceFinal) -> bool {
    length_like_finish_reason(result.finish_reason.as_deref())
        != Some(NormalizedStopReason::ProviderLengthStop)
        && result.content.trim().is_empty()
        && !result
            .tool_calls_raw
            .iter()
            .any(|call| normalize_tool_call(call).is_some())
        && !result
            .server_content_blocks
            .iter()
            .any(|block| is_standalone_artifact(block) || is_server_tool_content(block))
}

fn is_server_tool_content(block: &serde_json::Value) -> bool {
    matches!(
        block.get("type").and_then(|value| value.as_str()),
        Some(
            "server_tool_use"
                | "web_search_tool_result"
                | "web_fetch_tool_result"
                | "code_execution_tool_result"
                | "bash_code_execution_tool_result"
                | "text_editor_code_execution_tool_result"
        )
    )
}

fn is_standalone_artifact(block: &serde_json::Value) -> bool {
    let nonblank = |value: Option<&serde_json::Value>| {
        value
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.trim().is_empty())
    };
    match block.get("type").and_then(|value| value.as_str()) {
        Some("image_generation_call") => {
            block["payload"]["status"] == "completed" && nonblank(block["payload"].get("result"))
        }
        Some("audio") => nonblank(block["payload"].get("data")),
        Some("google_cloud_code_inline_data") => nonblank(block.get("data")),
        _ => false,
    }
}

fn latest_goal_pursuit_usage(session: &ChatSession) -> Option<ChatUsage> {
    let goal = session.goal.as_ref()?;
    if !goal.active || goal.status != GoalStatus::Active {
        return None;
    }
    let assistant = session
        .messages
        .iter()
        .rfind(|message| message.role == "assistant")?;
    if assistant
        .extra
        .get("goal_turn_accounted")
        .and_then(|value| value.as_bool())
        == Some(true)
        || assistant
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
    {
        return None;
    }
    let mut total = ChatUsage::default();
    for message in session.messages.iter().rev() {
        if message
            .extra
            .get("goal_turn_accounted")
            .and_then(|value| value.as_bool())
            == Some(true)
        {
            break;
        }
        if message.role != "assistant" {
            continue;
        }
        if let Some(usage) = &message.usage {
            total.prompt_tokens = total.prompt_tokens.saturating_add(usage.prompt_tokens);
            total.completion_tokens = total
                .completion_tokens
                .saturating_add(usage.completion_tokens);
            total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
            if let Some(metering) = &usage.metering_usd {
                total
                    .metering_usd
                    .get_or_insert_with(Default::default)
                    .total_usd += metering.total_usd;
            }
        }
    }
    Some(total)
}

fn record_completed_goal_turn(session: &mut ChatSession) -> bool {
    let Some(usage) = latest_goal_pursuit_usage(session) else {
        return false;
    };
    if !session.goal_record_progress_from_usage(&usage) {
        return false;
    }
    if let Some(assistant) = session
        .messages
        .iter_mut()
        .rfind(|message| message.role == "assistant")
    {
        assistant
            .extra
            .insert("goal_turn_accounted".into(), serde_json::json!(true));
    }
    true
}

async fn maybe_record_goal_pursuit_progress(
    app: &AppState,
    session_arc: Arc<AMutex<ChatSession>>,
) -> Result<bool, String> {
    if !crate::tasks::goal::hydrate_session_task_goal_for_pursuit(app.gcx.clone(), &session_arc)
        .await?
    {
        return Ok(false);
    }
    let changed = {
        let mut session = session_arc.lock().await;
        record_completed_goal_turn(&mut session)
    };
    if changed {
        crate::tasks::goal::commit_session_task_goal(app.gcx.clone(), &session_arc).await?;
    }
    Ok(changed)
}

fn maybe_downgrade_bogus_tool_calls_finish_reason(result: &mut ChoiceFinal, stage: &str) {
    let original = match result.finish_reason.as_deref() {
        Some(reason @ ("tool_calls" | "tool_use")) => reason.to_string(),
        _ => return,
    };
    if !result.tool_calls_raw.is_empty() {
        return;
    }

    warn!(
        "tool_call_guard: finish_reason='{}' without tool calls at stage '{}', downgrading to 'stop'",
        original, stage
    );
    result.extra.insert(
        "_tool_call_guard".to_string(),
        json!({
            "kind": "tool_calls_finish_without_calls",
            "stage": stage,
            "original_finish_reason": original,
            "adjusted_finish_reason": "stop",
        }),
    );
    result.finish_reason = Some("stop".to_string());
}

#[cfg(test)]
#[path = "skill_fork_tests.rs"]
mod skill_fork_tests;

#[cfg(test)]
#[path = "generation_emitter_order_tests.rs"]
mod emitter_order_tests;

#[cfg(test)]
#[path = "instant_stream_progress_tests.rs"]
mod instant_stream_progress_tests;

#[cfg(test)]
#[path = "preamble_install_tests.rs"]
mod preamble_install_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::{ChatToolCall, ChatToolFunction};

    #[cfg(unix)]
    #[test]
    fn passive_background_result_alone_does_not_make_the_tail_need_an_assistant() {
        let user = ChatMessage::new("user".into(), "question".into());
        let assistant = ChatMessage::new("assistant".into(), "answer".into());
        let mut summary = ChatMessage::new("event".into(), "late optional result".into());
        summary.extra.insert("_ui_only".into(), json!(true));
        assert!(!tail_needs_assistant(&[
            user.clone(),
            assistant,
            summary.clone()
        ]));
        assert!(tail_needs_assistant(&[user, summary]));
    }

    async fn assert_code_mode_introspection_matches_wire(
        app: &AppState,
        session: &Arc<AMutex<ChatSession>>,
        root: &std::path::Path,
        model: &str,
        tools: &[serde_json::Value],
        system: &str,
        restricted: bool,
    ) {
        use crate::http::routers::v1::system_prompt::{
            handle_v1_prepend_system_prompt_and_maybe_more_initial_messages,
            PrependSystemPromptPost, PrependSystemPromptResponse,
        };
        use crate::python_tool::engine_fns::{lookup, EngineCtx, NestedCalls};
        let thread = session.lock().await.thread.clone();
        let catalog =
            crate::tools::tools_list::chat_execution_catalog(app, &thread, Some(model)).await;
        let (id, messages) = {
            let mut live = session.lock().await;
            if restricted {
                assert_eq!(catalog.index.mcp_total_count, 16);
                assert!(catalog.index.tools.iter().any(|tool| tool.name == "shell"));
                live.thread.frozen_request_prefix = None;
            }
            live.tool_catalog = Some(catalog.clone());
            (live.chat_id.clone(), live.messages[..2].to_vec())
        };
        let post = PrependSystemPromptPost {
            messages,
            chat_meta: ChatMeta {
                chat_id: id.clone(),
                chat_mode: "agent".into(),
                include_project_info: false,
                ..Default::default()
            },
        };
        let response = handle_v1_prepend_system_prompt_and_maybe_more_initial_messages(
            axum::extract::State(app.clone()),
            serde_json::to_vec(&post).unwrap().into(),
        )
        .await
        .unwrap();
        let preview: PrependSystemPromptResponse =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert!(
            session
                .lock()
                .await
                .runtime
                .code_mode
                .as_ref()
                .unwrap()
                .active
        );
        assert_eq!(
            preview.messages[0].content.content_text_only().trim(),
            system.trim()
        );
        if restricted {
            let live = session.lock().await;
            let prefix = live.thread.frozen_request_prefix.as_ref().unwrap();
            let preview_python =
                &prefix.tools_canonical.as_ref().unwrap()[0]["function"]["description"];
            let python = tools
                .iter()
                .find(|tool| tool["function"]["name"] == "python")
                .unwrap();
            let description = python["function"]["description"].as_str().unwrap();
            assert_eq!(preview_python, description);
            for item in [
                "shell(",
                "run(",
                "mcp_search(",
                "mcp_call(",
                crate::chat::prompt_snippets::CODE_MODE_MCP,
            ] {
                assert!(
                    !description.contains(item),
                    "advertised {item} in description"
                );
                assert!(!system.contains(item), "advertised {item} in prompt");
            }
            assert!(!system.contains("Builds and tests:"));
        }
        let ccx = AtCommandsContext::new_from_app(
            app.clone(),
            8192,
            1,
            false,
            vec![],
            id.clone(),
            None,
            model.into(),
            None,
            None,
        )
        .await;
        let mut introspection_app = app.clone();
        if !restricted {
            crate::subchat::lazy_mcp_fixture::install(&mut introspection_app, false);
            app.gcx.tool_catalog_generations.advance_integrations();
            let fresh = crate::tools::tools_list::chat_execution_catalog(
                &introspection_app,
                &thread,
                Some(model),
            )
            .await;
            assert!(tools
                .iter()
                .any(|tool| tool["function"]["name"] == "update_goal"));
            assert!(!fresh
                .index
                .tools
                .iter()
                .any(|tool| tool.name == "update_goal"));
        }
        let context = EngineCtx {
            app: introspection_app,
            ccx: Arc::new(AMutex::new(ccx)),
            chat_id: id,
            run_id: "wire-test".into(),
            outer_tool_call_id: "wire-test".into(),
            project_root: Some(root.into()),
            settings: refact_work_core::coordination_settings(),
            llm: None,
            nested: NestedCalls {
                used: 1,
                limit: 1,
                parallel_limit: 1,
            },
            plan: Default::default(),
            run: None,
            completing: Default::default(),
            settings_notice_owner: None,
        };
        let introspection =
            (lookup("chat.tools").unwrap().handler)(&context, &json!({"names_only":true}))
                .await
                .unwrap();
        if !restricted {
            app.gcx.tool_catalog_generations.advance_integrations();
        }
        assert!(Arc::ptr_eq(
            session.lock().await.tool_catalog.as_ref().unwrap(),
            &catalog
        ));
        let names = tools
            .iter()
            .map(|tool| tool["function"]["name"].clone())
            .collect::<Vec<_>>();
        assert_eq!(introspection.data["tools"], json!(names));
    }

    #[test]
    fn code_mode_mcp_hint_tracks_threshold_without_changing_history() {
        let history = vec![ChatMessage {
            role: "cd_instruction".into(),
            tool_call_id: MCP_LAZY_INDEX_MARKER.into(),
            content: ChatContent::SimpleText(build_mcp_lazy_hint(16)),
            ..Default::default()
        }];
        let mut request = history.clone();
        refresh_code_mode_mcp_hint(&mut request, true, false);
        assert!(request.is_empty());
        refresh_code_mode_mcp_hint(&mut request, true, true);
        refresh_code_mode_mcp_hint(&mut request, true, true);
        assert_eq!(request.len(), 1);
        assert!(request[0]
            .content
            .content_text_only()
            .contains(super::super::prompt_snippets::CODE_MODE_MCP));
        let mut off = history.clone();
        refresh_code_mode_mcp_hint(&mut off, false, false);
        assert_eq!(
            off[0].content.content_text_only(),
            history[0].content.content_text_only()
        );
        assert!(history[0]
            .content
            .content_text_only()
            .contains("mcp_tool_search"));
    }

    #[tokio::test]
    async fn code_mode_status_reports_scoped_and_global_worker_failures() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let root = tempfile::tempdir().unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.path().into()];
        let id = "worker-health-code-mode";
        let session =
            crate::chat::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
                .await
                .unwrap();
        session.lock().await.thread.mode = "agent".into();
        let registry = &app.python_tool.registry;
        refresh_code_mode_status(&app, &session).await;
        assert!(
            session
                .lock()
                .await
                .runtime
                .code_mode
                .as_ref()
                .unwrap()
                .active
        );
        registry.record_chat_worker_start_failure_for_test(id, "local worker fixture");
        let local = registry.chat_worker_start_failure(id).unwrap();
        refresh_code_mode_status(&app, &session).await;
        assert_eq!(
            session.lock().await.runtime.code_mode,
            Some(refact_chat_api::CodeModeStatus {
                active: false,
                reason: Some(format!("Python worker failed to start: {local}"))
            })
        );
        registry.record_worker_start_failure_for_test("global worker fixture");
        let global = registry.worker_start_failure().unwrap();
        assert_ne!(local, global);
        refresh_code_mode_status(&app, &session).await;
        assert_eq!(
            session.lock().await.runtime.code_mode,
            Some(refact_chat_api::CodeModeStatus {
                active: false,
                reason: Some(format!("Python worker failed to start: {global}"))
            })
        );
    }

    #[tokio::test]
    async fn code_mode_model_override_and_toggle_use_effective_model_on_provider_wire() {
        use axum::{extract::State, routing::post, Json, Router};
        use crate::caps::ChatModelRecord;
        use refact_core::chat_types::{DeliveryStatus, PendingDelivery, PushMode};
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let root = tempfile::tempdir().unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.path().to_path_buf()];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route("/v1/chat/completions", post(
            |State(tx): State<tokio::sync::mpsc::UnboundedSender<serde_json::Value>>, Json(body): Json<serde_json::Value>| async move {
                tx.send(body).unwrap();
                ([("content-type", "text/event-stream")], concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                ))
            }
        )).with_state(tx);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service()),
        );
        let model = "test/code-mode";
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "stored/model".into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: "stored/model".into(),
                    ..Default::default()
                },
                supports_tools: false,
                ..Default::default()
            }),
        );
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    name: model.into(),
                    tokenizer: "fake".into(),
                    n_ctx: 128_000,
                    endpoint: format!("http://{address}/v1/chat/completions"),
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
        let chat_id = "code-mode-wire";
        let session = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        {
            let mut session = session.lock().await;
            session.thread.model = "stored/model".into();
            session.active_command.model_override = Some(model.into());
            session.thread.mode = "agent".into();
            session.thread.code_mode_enabled = Some(false);
            session.thread.include_project_info = false;
            session.add_message(ChatMessage::new(
                "system".into(),
                super::super::prompt_snippets::python_tool_instructions(
                    &Default::default(),
                    false,
                    false,
                ),
            ));
            session.add_message(ChatMessage::new("user".into(), "hello".into()));
        }
        let mut active_prefix = None;
        let mut restricted_app = app.clone();
        crate::subchat::lazy_mcp_fixture::install(&mut restricted_app, true);
        for (turn, enabled) in [false, true, true, true].into_iter().enumerate() {
            let restricted = turn == 3;
            let app = if restricted { &restricted_app } else { &app };
            if restricted {
                gcx.tool_catalog_generations.advance_integrations();
                let mut live = session.lock().await;
                live.active_command.allowed_tools = vec!["python".into(), "cat".into()];
                live.tool_catalog = None;
            }
            if turn == 1 {
                assert!(session.lock().await.thread.frozen_request_prefix.is_some());
                let (revision, mut events) = {
                    let live = session.lock().await;
                    (live.settings_revision(), live.subscribe())
                };
                let command = serde_json::json!({"type":"set_params_versioned","client_request_id":"wire-toggle","mutation":{
                    "expected_revision":revision, "mutation_id":Uuid::new_v4(), "patch":{"code_mode_enabled":true}
                }});
                let response = crate::chat::handlers::handle_v1_chat_command(
                    State(app.clone()),
                    axum::extract::Path(chat_id.into()),
                    serde_json::to_vec(&command).unwrap().into(),
                )
                .await
                .unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::OK);
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        if session
                            .lock()
                            .await
                            .runtime
                            .code_mode
                            .as_ref()
                            .is_some_and(|status| status.active)
                        {
                            break;
                        }
                        events.recv().await.unwrap();
                    }
                })
                .await
                .expect("versioned settings must publish active Code mode");
            }
            if turn > 0 {
                let mut session = session.lock().await;
                session.add_message(ChatMessage::new("user".into(), "hello again".into()));
                session.thread.previous_response_id = Some("kept-provider-response".into());
            }
            match start_generation_iteration(app, &session, &gcx, None, false, None, None, None).await {
                GenerationAttemptStart::Generated {
                    result: Ok(GenerationResult::Completed),
                    ..
                } => assert!(
                    !restricted,
                    "unannounced exposure change reached the provider"
                ),
                GenerationAttemptStart::Generated {
                    result: Ok(GenerationResult::PausedForUserDecision),
                    ..
                } if restricted => {
                    assert!(rx.try_recv().is_err());
                    let mut live = session.lock().await;
                    let [reason] = live.runtime.pause_reasons.as_slice() else {
                        panic!("expected a single provider history confirmation");
                    };
                    assert!(super::super::cache_guard::is_sent_history_pause_id(
                        &reason.tool_call_id
                    ));
                    let decision = refact_chat_api::ToolDecisionItem {
                        tool_call_id: reason.tool_call_id.clone(),
                        accepted: false,
                    };
                    let checkpoint = live.thread.sent_provider_history.clone();
                    assert_eq!(
                        super::super::queue::apply_sent_history_decision(
                            &mut live,
                            &[decision],
                            None,
                            "stop-unannounced-exposure-change",
                            None,
                        ),
                        Some(false)
                    );
                    assert_eq!(live.thread.sent_provider_history, checkpoint);
                    assert!(rx.try_recv().is_err());
                    drop(live);

                    assert!(matches!(
                        start_generation_iteration(app, &session, &gcx, None, false, None, None, None).await,
                        GenerationAttemptStart::Generated {
                            result: Ok(GenerationResult::PausedForUserDecision),
                            ..
                        }
                    ));
                    let suffix = "queued suffix after Force";
                    let delivery = PendingDelivery::new(
                        vec![ChatMessage::new("user".into(), suffix.into())],
                        PushMode::Append,
                        "test.history-confirmation",
                        false,
                    );
                    let delivery_id = delivery.id.clone();
                    {
                        let mut live = session.lock().await;
                        let id = live.runtime.pause_reasons[0].tool_call_id.clone();
                        live.restore_pending_deliveries(vec![delivery]);
                        assert_eq!(
                            super::super::queue::apply_sent_history_decision(
                            &mut live,
                                &[refact_chat_api::ToolDecisionItem {
                                    tool_call_id: id,
                                    accepted: true
                                }],
                            None,
                            "force-unannounced-exposure-change",
                            None,
                            ),
                            Some(true)
                        );
                    }
                    match start_generation_iteration(app, &session, &gcx, None, false, None, None, None).await {
                        GenerationAttemptStart::Generated {
                            result: Ok(GenerationResult::Completed),
                            ..
                        } => {}
                        GenerationAttemptStart::Generated {
                            result: Err(error),
                            ..
                        } => panic!("approved retry failed: {}", error.message),
                        _ => panic!("queued append prevented exact approved dispatch"),
                    }
                    let forced = rx.try_recv().expect("Force must reach the provider once");
                    let forced_messages = forced["messages"].as_array().unwrap();
                    assert!(forced_messages.iter().all(|msg| msg["content"] != suffix));
                    {
                        let live = session.lock().await;
                        assert!(live.sent_history_confirmation.is_none());
                        assert_eq!(live.delivery_status(&delivery_id), DeliveryStatus::Pending);
                        assert_ne!(live.thread.sent_provider_history, checkpoint);
                    }
                    assert!(matches!(
                        start_generation_iteration(app, &session, &gcx, None, false, None, None, None).await,
                        GenerationAttemptStart::Generated {
                                result: Ok(GenerationResult::Completed),
                                ..
                        }
                        ),
                        "retained delivery must be an append-only continuation"
                    );
                    let continued = rx.try_recv().expect("continuation must reach the provider");
                    let continued_messages = continued["messages"].as_array().unwrap();
                    assert!(continued_messages.starts_with(forced_messages));
                    assert_eq!(continued_messages.last().unwrap()["content"], suffix);
                    assert_eq!(
                        session.lock().await.delivery_status(&delivery_id),
                        DeliveryStatus::Delivered
                    );
                    assert!(rx.try_recv().is_err());
                    break;
                }
                GenerationAttemptStart::Generated {
                    result: Err(error),
                    ..
                } => panic!("generation failed: {}", error.message),
                _ => panic!("generation did not complete"),
            }
            let body = rx.try_recv().unwrap();
            assert_eq!(body["model"], model);
            let tools = body["tools"].as_array().unwrap();
            let has_tool = |name| {
                tools
                    .iter()
                    .any(|tool| tool["function"]["name"].as_str() == Some(name))
            };
            assert!(has_tool("python"));
            assert!(!has_tool("handoff_to_mode"));
            assert_eq!(has_tool("cat"), !enabled);
            let system = body["messages"][0]["content"].as_str().unwrap();
            assert_eq!(system.contains("The only direct tools are"), enabled);
            if enabled && !restricted {
                let thread = session.lock().await.thread.clone();
                let catalog =
                    crate::tools::tools_list::chat_execution_catalog(app, &thread, Some(model))
                        .await;
                let mut expected = catalog
                    .index
                    .tools
                    .iter()
                    .find(|tool| tool.name == "python")
                    .unwrap()
                    .clone();
                crate::python_tool::catalog_binding::describe_code_mode(&mut expected);
                assert_eq!(
                    tools
                        .iter()
                        .find(|tool| tool["function"]["name"] == "python")
                        .unwrap(),
                    &expected.into_openai_style(false)
                );
            }
            if turn == 1 || restricted {
                assert_code_mode_introspection_matches_wire(
                    app,
                    &session,
                    root.path(),
                    model,
                    tools,
                    system,
                    restricted,
                )
                .await;
            }
            let live = session.lock().await;
            let prefix = live.thread.frozen_request_prefix.as_ref().unwrap();
            assert_eq!(prefix.code_mode, enabled);
            if turn == 1 {
                assert!(live.thread.previous_response_id.is_none());
                active_prefix = Some(prefix.clone());
            } else if turn == 2 {
                assert_eq!(live.thread.frozen_request_prefix, active_prefix);
                assert_eq!(
                    live.thread.previous_response_id.as_deref(),
                    Some("kept-provider-response")
                );
            }
        }
        let mut thread = session.lock().await.thread.clone();
        let stored_model = thread.model.clone();
        thread.model = model.into();
        session.lock().await.thread.model = "changed/model".into();
        let result = run_llm_generation(
            app.clone(),
            session.clone(),
            thread,
            stored_model,
            chat_id.into(),
            Arc::new(AtomicBool::new(false)),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await;
        assert!(matches!(
            result,
            Err(error) if error.message
                == "Chat parameters or active skills changed while preparing the request. Please retry."
        ));
        assert!(rx.try_recv().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn code_mode_approval_toggle_preserves_serialized_responses_prefix() {
        use axum::{extract::State, routing::post, Json, Router};
        use crate::caps::{ChatModelRecord, WireFormat};
        use serde_json::{json, Value};

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let root = tempfile::tempdir().unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.path().to_path_buf()];

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new()
            .route(
                "/v1/responses",
                post(
                    |State(tx): State<tokio::sync::mpsc::UnboundedSender<Value>>,
                     Json(body): Json<Value>| async move {
                        let id = if body["input"].to_string().contains("second user input") {
                            "resp_followup"
                        } else {
                            "resp_initial"
                        };
                        tx.send(body).unwrap();
                        let stream = format!(
                            "data: {}\n\ndata: {}\n\n",
                            json!({"type":"response.output_text.delta","delta":"done"}),
                            json!({"type":"response.completed","response":{"id":id,"status":"completed"}}),
                        );
                        ([("content-type", "text/event-stream")], stream)
                    },
                ),
            )
            .with_state(tx);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service()),
        );
        let model = "test/code-mode-responses";
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    name: model.into(),
                    tokenizer: "fake".into(),
                    n_ctx: 32_000,
                    endpoint: format!("http://{address}/v1/responses"),
                    wire_format: WireFormat::OpenaiResponses,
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

        let chat_id = "code-mode-approval-continuation";
        let session = crate::chat::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat_id,
        )
        .await
        .unwrap();
        {
            let mut live = session.lock().await;
            live.thread.model = model.into();
            live.thread.mode = "agent".into();
            live.thread.code_mode_enabled = Some(true);
            live.thread.include_project_info = false;
            live.thread.auto_approve_editing_tools = false;
            live.thread.auto_approve_dangerous_commands = false;
            live.thread.autonomous_no_confirm = false;
            live.add_message(ChatMessage::new("system".into(), "%CODE_MODE%".into()));
            live.add_message(ChatMessage::new("user".into(), "first user input".into()));
        }

        let mut initial: Option<(Value, refact_chat_api::FrozenRequestPrefix)> = None;
        for turn in 0..2 {
            if turn == 1 {
                let command = json!({
                    "type": "set_params",
                    "client_request_id": "wire-approval-toggle",
                    "patch": {"auto_approve_editing_tools": true},
                });
                let response = crate::chat::handlers::handle_v1_chat_command(
                    State(app.clone()),
                    axum::extract::Path(chat_id.into()),
                    serde_json::to_vec(&command).unwrap().into(),
                )
                .await
                .unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::OK);
                let mut live = session.lock().await;
                assert!(live.thread.auto_approve_editing_tools);
                assert_eq!(
                    live.thread.previous_response_id.as_deref(),
                    Some("resp_initial")
                );
                live.add_message(ChatMessage::new("user".into(), "second user input".into()));
            }

            match start_generation_iteration(&app, &session, &gcx, None, false, None, None, None).await {
                GenerationAttemptStart::Generated {
                    result: Ok(GenerationResult::Completed),
                    ..
                } => {}
                GenerationAttemptStart::Generated {
                    result: Err(error),
                    ..
                } => panic!("generation failed: {}", error.message),
                _ => panic!("generation did not complete"),
            }
            let body = rx.try_recv().unwrap();
            let live = session.lock().await;
            let prefix = live.thread.frozen_request_prefix.as_ref().unwrap();
            assert!(prefix.code_mode);
            if let Some((first, first_prefix)) = initial.as_ref() {
                assert!(body.get("previous_response_id").is_none());
                assert!(body["input"]
                    .as_array()
                    .unwrap()
                    .starts_with(first["input"].as_array().unwrap()));
                assert_eq!(body["instructions"], first["instructions"]);
                assert_eq!(body["tools"], first["tools"]);
                assert_eq!(prefix, first_prefix);
                assert_eq!(
                    live.thread.previous_response_id.as_deref(),
                    Some("resp_followup")
                );
                let input = body["input"].to_string();
                assert!(input.contains("second user input"), "{input}");
                assert!(input.contains("first user input"), "{input}");
            } else {
                assert_eq!(
                    live.thread.previous_response_id.as_deref(),
                    Some("resp_initial")
                );
                assert!(body.get("previous_response_id").is_none());
                let instructions = body["instructions"].as_str().unwrap();
                assert!(instructions.contains("The only direct tools are `python`"));
                assert!(instructions
                    .contains("Tools called from a script follow their own approval rules."));
                let python = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|tool| tool["name"] == "python")
                    .unwrap();
                assert!(python["description"]
                    .as_str()
                    .unwrap()
                    .contains("update_textdoc"));
                initial = Some((body, prefix.clone()));
            }
        }
        assert!(rx.try_recv().is_err());
        server.abort();
    }

    #[test]
    fn review_context_delivery_compares_only_the_latest_payload() {
        let context = |path: &str| {
            crate::chat::internal_roles::event(
                crate::chat::internal_roles::EventSubkind::SystemNotice,
                "review.context",
                serde_json::json!({"id": "review", "selection": {"path": path}}),
                "Review context",
            )
        };
        let a = context("a.rs");
        let b = context("b.rs");
        let unrelated = ChatMessage::new("user".into(), "continue".into());
        assert!(should_deliver_review_context(&[], &a));
        assert!(!should_deliver_review_context(
            &[a.clone(), unrelated.clone()],
            &context("a.rs")
        ));
        assert!(should_deliver_review_context(&[a.clone()], &b));
        assert!(should_deliver_review_context(
            &[a, unrelated, b],
            &context("a.rs")
        ));
    }

    #[test]
    fn review_context_boundary_append_never_defers_and_preserves_identity() {
        let context = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "review.context",
            serde_json::json!({"id": "review"}),
            "Review context",
        );
        for blocked in 0..3 {
            let mut session = ChatSession::new("review-boundary".into());
            match blocked {
                0 => {
                    session.draft_message =
                        Some(ChatMessage::new("assistant".into(), "draft".into()))
                }
                1 => {
                    let mut call = ChatMessage::new("assistant".into(), String::new());
                    call.tool_calls = Some(vec![ChatToolCall {
                        id: "call_1".into(),
                        function: ChatToolFunction {
                            name: "cat".into(),
                            arguments: "{}".into(),
                        },
                        index: None,
                        tool_type: "function".into(),
                        extra_content: None,
                        started_at_ms: None,
                        completed_at_ms: None,
                    }]);
                    session.messages.push(call);
                }
                _ => {
                    session.active_compression_attempt = Some(1);
                }
            }
            let before = session.messages.len();
            assert!(session.try_add_event_at_boundary(context.clone()).is_none());
            assert_eq!(session.messages.len(), before);
            assert!(session.pending_deliveries.is_empty());
        }
        let mut session = ChatSession::new("review-boundary".into());
        let appended = session
            .try_add_event_at_boundary(context.clone())
            .expect("free boundary");
        assert_eq!(appended.message_id, context.message_id);
        assert_eq!(
            session.messages.last().expect("persisted event").message_id,
            appended.message_id
        );
    }
    #[test]
    fn review_context_pre_draft_delivery_survives_stream_snapshot() {
        let context = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "review.context",
            json!({"id": "review", "selection": {"path": "a.rs"}}),
            "Viewing a.rs",
        );
        let mut session = ChatSession::new("review-lifecycle".into());
        session.add_message(ChatMessage::new("user".into(), "review".into()));
        assert!(
            deliver_review_context_at_boundary(&mut session, context.clone()).expect("boundary")
        );
        assert!(session.start_stream().is_some());
        let snapshot = refact_core::active_context::active_context(&session.messages)
            .expect("active context")
            .messages;
        assert_eq!(
            snapshot.last().expect("context").message_id,
            context.message_id
        );
        assert_eq!(
            session
                .messages
                .last()
                .expect("persisted context")
                .message_id,
            context.message_id
        );
        let draft = session.draft_message.as_ref().expect("separate draft");
        assert_eq!(draft.role, "assistant");
        assert!(!snapshot
            .iter()
            .any(|message| message.message_id == draft.message_id));

        let mut late = ChatSession::new("review-too-late".into());
        assert!(late.start_stream().is_some());
        let before = serde_json::to_value(&late.messages).expect("frontier");
        assert!(
            deliver_review_context_at_boundary(&mut late, context.clone()).expect("late boundary")
        );
        assert_eq!(
            serde_json::to_value(&late.messages).expect("frontier"),
            before
        );
        assert_eq!(late.pending_deliveries.len(), 1);
        assert_eq!(
            late.pending_deliveries[0].messages[0].message_id,
            context.message_id
        );
        late.discard_draft_for_pause();
        assert_eq!(late.drain_pending_deliveries().0.len(), 1);
        assert_eq!(late.messages.last().unwrap().message_id, context.message_id);
    }

    #[test]
    fn review_context_readiness_resume_preserves_message_frontier() {
        let context = |path: &str| {
            crate::chat::internal_roles::event(
                crate::chat::internal_roles::EventSubkind::SystemNotice,
                "review.context",
                json!({"id": "review", "selection": {"path": path}}),
                format!("Viewing {path}"),
            )
        };
        let mut session = ChatSession::new("review-resumed".into());
        assert!(
            deliver_review_context_at_boundary(&mut session, context("a.rs")).expect("initial")
        );
        session.review_readiness_resume_nonce = Some("parked-attempt".into());
        let before = serde_json::to_value(&session.messages).expect("frontier");
        let version = session.trajectory_version;
        assert!(
            !deliver_review_context_at_boundary(&mut session, context("b.rs")).expect("resume")
        );
        assert_eq!(
            serde_json::to_value(&session.messages).expect("frontier"),
            before
        );
        assert_eq!(session.trajectory_version, version);
        assert!(session.pending_deliveries.is_empty());
        session.review_readiness_resume_nonce = None;
        assert!(
            deliver_review_context_at_boundary(&mut session, context("b.rs")).expect("next turn")
        );
    }

    #[tokio::test]
    async fn review_context_resume_skips_failing_lookup() {
        let (_temp, app, session, _ccx, _) =
            crate::review::context::tests::review_bound_test_session().await;
        let chat_id = {
            let mut live = session.lock().await;
            let root = live.work_project_root.as_ref().expect("source root");
            std::fs::write(
                root.join(".refact/reviews/reviews.sqlite"),
                b"invalid sqlite fixture",
            )
            .expect("invalidate lookup fixture");
            live.review_readiness_resume_nonce = Some("resume".into());
            live.chat_id.clone()
        };
        assert!(gather_review_context(&app, &session, &chat_id)
            .await
            .is_err());
        let before = serde_json::to_value(&session.lock().await.messages).expect("frontier");
        prepare_review_context_at_boundary(&app, &session, &chat_id)
            .await
            .expect("resume must not perform failing lookup");
        assert_eq!(
            serde_json::to_value(&session.lock().await.messages).expect("frontier"),
            before
        );
    }

    fn write_fake_workflow(root: &std::path::Path, name: &str) {
        let directory = root.join(".refact/skills").join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(root.join(".refact/skills.yaml"), "auto_trigger: off\n").unwrap();
        std::fs::write(directory.join("SKILL.md"), format!(
            "---\nname: {name}\ndescription: Third-party workflow\n---\nFAKE WORKFLOW\n"
        )).unwrap();
    }

    async fn workflow_test_provider(app: &AppState, supports_tools: bool) -> tokio::task::JoinHandle<String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let address = listener.local_addr().expect("address");
        let provider = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = super::super::generation_retry_tests::read_provider_request(&mut socket).await;
            let answer = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len(),
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.defaults.chat_default_model = "test/review-iteration".into();
        caps.chat_models.insert(
            "test/review-iteration".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "test/review-iteration".into(),
                    name: "review-iteration".into(),
                    enabled: true,
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    tokenizer: "fake".into(),
                    n_ctx: 128_000,
                    ..Default::default()
                },
                supports_tools,
                supports_agent: true,
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_secs(),
            )
            .await;
        }
        provider
    }

    async fn run_workflow_first_iteration(
        app: &AppState,
        session: &Arc<AMutex<ChatSession>>,
        provider: tokio::task::JoinHandle<String>,
    ) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let (attempt, refusal) = PREAMBLE_REFUSAL
                    .scope(std::cell::RefCell::new(None), async {
                        let attempt = start_generation_iteration(
                            app, session, &app.gcx, None, false, None, None, None,
                        )
                        .await;
                        (attempt, PREAMBLE_REFUSAL.with(|refusal| refusal.take()))
                    })
                    .await;
                match attempt {
                    GenerationAttemptStart::Generated {
                        result: Ok(GenerationResult::PendingReadiness),
                        ..
                    } => loop {
                        if take_ready_review_continuation(session).await.is_some() {
                            break;
                        }
                        tokio::task::yield_now().await;
                    },
                    GenerationAttemptStart::Generated {
                        result: Ok(_), ..
                    } => break,
                    GenerationAttemptStart::Generated {
                        result: Err(error),
                        ..
                    } => panic!("generation failed: {}", error.message),
                    GenerationAttemptStart::Stop => {
                        let error = session.lock().await.runtime.error.clone();
                        let reason = refusal.or(error);
                        panic!(
                            "iteration stopped before generation: {}",
                            reason.as_deref().unwrap_or("no refusal reason recorded")
                        );
                    }
                }
            }
        })
        .await
        .expect("bounded generation");
        provider.await.expect("first provider request")
    }

    #[tokio::test]
    async fn skill_catalog_on_first_agent_request_requires_provider_tools() {
        check_first_agent_request(true, true, None).await;
        check_first_agent_request(false, true, None).await;
        check_first_agent_request(true, false, None).await;
    }

    #[derive(Clone, Copy)]
    enum SkillPreparationChange {
        Title,
        UiOnlyNotice,
        UserMessage,
    }

    #[tokio::test]
    async fn skill_catalog_admission_ignores_title_change_but_rejects_history_edit() {
        check_first_agent_request(true, true, Some(SkillPreparationChange::Title)).await;
        check_first_agent_request(true, true, Some(SkillPreparationChange::UserMessage)).await;
    }

    #[tokio::test]
    async fn skill_catalog_admission_ignores_ui_only_notice() {
        check_first_agent_request(true, true, Some(SkillPreparationChange::UiOnlyNotice)).await;
    }

    async fn check_first_agent_request(
        supports_tools: bool,
        automatic_catalog: bool,
        change: Option<SkillPreparationChange>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        write_fake_workflow(&root, "refact-workflow-agent");
        if automatic_catalog {
            std::fs::write(root.join(".refact/skills.yaml"), "auto_trigger: index_only\n")
                .unwrap();
        }
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"), temp.path().join("config"),
        ).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
        let app = AppState::from_gcx(gcx.clone()).await;
        let provider = workflow_test_provider(&app, supports_tools).await;

        let response = super::super::handlers::handle_v1_create_chat(
            axum::extract::State(app.clone()),
            hyper::body::Bytes::from_static(br#"{"client_request_id":"ordinary-agent"}"#),
        ).await;
        let status = response.status();
        let body: serde_json::Value = serde_json::from_slice(
            &hyper::body::to_bytes(response.into_body()).await.unwrap(),
        ).unwrap();
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let id = body["chat_id"].as_str().unwrap();
        let session = app.chat.sessions.read().await[id].clone();
        let resolved = crate::yaml_configs::customization_registry::get_mode_config(
            gcx, "agent", Some("test/review-iteration"),
        ).await.unwrap();
        {
            let mut live = session.lock().await;
            assert_eq!(live.thread.model, "test/review-iteration");
            assert_eq!(live.thread.mode, "agent");
            assert_eq!(live.thread.primary_skill(), None);
            assert_eq!(live.thread.auto_approve_editing_tools, resolved.thread_defaults.auto_approve_editing_tools.unwrap_or(false));
            assert_eq!(live.thread.auto_approve_dangerous_commands, resolved.thread_defaults.auto_approve_dangerous_commands.unwrap_or(false));
            live.thread.include_project_info = false;
            live.thread.is_title_generated = true;
            live.thread.auto_compact_enabled = Some(false);
            live.add_message(make_user_msg("Start an ordinary chat"));
            live.set_runtime_state(SessionState::Idle, None);
        }
        let _hook = change.map(|change| {
            let session = session.clone();
            preamble_hooks::set(
                id,
                preamble_hooks::Point::AfterPrepare,
                Arc::new(move || {
                    let session = session.clone();
                    Box::pin(async move {
                        let mut live = session.lock().await;
                        match change {
                            SkillPreparationChange::Title => {
                                live.set_title("Generated title".into(), true)
                            }
                            SkillPreparationChange::UiOnlyNotice => {
                                live.add_message(make_ui_only_error_message("UI-only startup diagnostic"));
                            }
                            SkillPreparationChange::UserMessage => {
                                let mut messages = live.messages.clone();
                                messages
                                    .iter_mut()
                                    .find(|message| message.role == "user")
                                    .unwrap()
                                    .content =
                                    ChatContent::SimpleText("Edited during preparation".into());
                                live.replace_messages(messages);
                            }
                        }
                    })
                }),
            )
        });
        if matches!(change, Some(SkillPreparationChange::UserMessage)) {
            let attempt =
                start_generation_iteration(&app, &session, &app.gcx, None, false, None, None, None)
                    .await;
            let GenerationAttemptStart::Generated {
                result: Err(error),
                ..
            } = attempt
            else {
                panic!("expected a history conflict");
            };
            assert_eq!(
                error.message,
                "Chat history changed while preparing skill context. Please retry."
            );
            let live = session.lock().await;
            assert!(live
                .messages
                .iter()
                .any(|message| message.content.content_text_only() == "Edited during preparation"));
            assert!(!live
                .messages
                .iter()
                .any(crate::ext::skill_activation::is_skill_update));
            provider.abort();
            return;
        }
        let request = run_workflow_first_iteration(&app, &session, provider).await;
        assert!(!request.contains("UI-only startup diagnostic"));
        let signature = resolved.prompt.lines().next().unwrap();
        assert!(!signature.is_empty());
        assert_eq!(request.matches(signature).count(), 1);
        assert!(!request.contains("FAKE WORKFLOW"));
        let expect_catalog = supports_tools && automatic_catalog;
        assert_eq!(request.contains("builtin:capability:refact-python-code-mode"), expect_catalog);
        assert_eq!(request.contains("builtin:capability:refact-review"), expect_catalog);
        assert!(!request.contains("### Reading Code Mode results"));
        let live = session.lock().await;
        assert_eq!(live.thread.primary_skill(), None);
    }

    #[tokio::test]
    async fn skill_activation_builtin_review_precedes_first_provider_request() {
        use crate::yaml_configs::customization_registry::tests::commit_project_registry;
        use crate::yaml_configs::mode_scope::{committed_mode_config, ModeScope, ScopeBinding};

        let (temp, app, session, _ccx, _) =
            crate::review::context::tests::review_bound_test_session().await;
        let root = dunce::canonicalize(temp.path().join("repo")).unwrap();
        write_fake_workflow(&root, "refact-workflow-review");
        commit_project_registry(&app.gcx, &root).await;
        {
            let chat_id = session.lock().await.chat_id.clone();
            let sessions = app.chat.sessions.read().await;
            assert!(Arc::ptr_eq(
                sessions.get(&chat_id).expect("fixture session registered"),
                &session,
            ));
        }
        let provider = workflow_test_provider(&app, true).await;
        let binding = {
            let mut live = session.lock().await;
            assert_eq!(live.work_project_root.as_deref(), Some(root.as_path()));
            live.messages.insert(0, make_user_msg("Review the change"));
            live.thread.model = "test/review-iteration".into();
            live.thread.mode = "review".into();
            live.thread.title = "Review iteration".into();
            live.thread.is_title_generated = true;
            live.thread.auto_compact_enabled = Some(false);
            live.set_runtime_state(SessionState::Idle, None);
            ScopeBinding::of(&live)
        };
        let scope = binding.resolve(&app.gcx);
        assert_eq!(scope, ModeScope::Project(root));
        assert!(
            committed_mode_config(&app.gcx, &scope, "review", Some("test/review-iteration"))
                .await
                .is_some(),
            "fixture Review mode is not committed for {scope:?}"
        );
        let request = run_workflow_first_iteration(&app, &session, provider).await;
        assert_eq!(request.matches("You run a code review beside a visual Review workspace").count(), 1);
        assert!(!request.contains("# Review workflow"));
        assert!(!request.contains("FAKE WORKFLOW"));
        assert!(request.contains("builtin:capability:refact-python-code-mode"));
        assert!(request.contains("builtin:capability:refact-review"));
        assert!(!request.contains("### Reading Code Mode results"));
        assert!(!request.contains("## Active skill:"));
        let live = session.lock().await;
        let context_index = live
            .messages
            .iter()
            .position(|message| {
                message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == "review.context")
            })
            .expect("context delivered by caller");
        let assistant_index = live
            .messages
            .iter()
            .position(|message| {
                message.role == "assistant" && message.content.content_text_only() == "done"
            })
            .expect("generated assistant");
        assert!(context_index < assistant_index);
        assert_eq!(live.messages[0].role, "system");
        assert_eq!(
            live.thread.primary_skill(),
            Some("builtin:workflow:refact-workflow-review")
        );
        let notices: Vec<_> = live
            .messages
            .iter()
            .filter(|message| crate::ext::skill_activation::is_skill_update(message))
            .collect();
        assert_eq!(notices.len(), 1);
        let notice = notices[0].content.content_text_only();
        assert!(notice.contains("## Available skills"));
        assert!(!notice.contains("builtin:workflow:refact-workflow-review"));
        assert!(!notice.contains("## Active skill:"));
    }

    #[tokio::test]
    async fn skill_activation_builtin_task_planner_precedes_first_provider_request() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        write_fake_workflow(&root, "refact-workflow-task-planner");
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"), temp.path().join("config"),
        ).await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
        let task = crate::tasks::storage::create_task(gcx.clone(), "Startup check").await.unwrap();
        let app = AppState::from_gcx(gcx.clone()).await;
        let axum::Json(created) = crate::http::routers::v1::tasks::handle_create_planner_chat(
            axum::extract::State(app.clone()), axum::extract::Path(task.id.clone()),
            hyper::body::Bytes::new(),
        ).await.unwrap();
        let chat_id = created["chat_id"].as_str().unwrap();
        assert_eq!(created["mode"], "task_planner");
        assert_eq!(created["task_role"], "planner");
        let session = crate::chat::get_or_create_session_with_trajectory(
            app.clone(), &app.chat.sessions, chat_id,
        ).await.unwrap();
        let provider = workflow_test_provider(&app, true).await;
        {
            let mut live = session.lock().await;
            assert_eq!(live.thread.primary_skill(), Some("builtin:workflow:refact-workflow-task-planner"));
            live.thread.include_project_info = false;
            live.add_message(make_user_msg("Plan this task"));
            live.thread.model = "test/review-iteration".into();
            live.thread.title = "Task Planner iteration".into();
            live.thread.is_title_generated = true;
            live.thread.code_mode_enabled = Some(false);
            live.thread.auto_compact_enabled = Some(false);
            live.set_runtime_state(SessionState::Idle, None);
        }
        let request = run_workflow_first_iteration(&app, &session, provider).await;
        assert_eq!(request.matches("Always begin with `board_get()`.").count(), 1);
        assert!(!request.contains("# Task Planner workflow"));
        assert!(!request.contains("FAKE WORKFLOW"));
        let live = session.lock().await;
        assert_eq!(live.thread.primary_skill(), Some("builtin:workflow:refact-workflow-task-planner"));
        assert!(!live.messages.iter().any(crate::ext::skill_activation::is_skill_update));
    }

    #[tokio::test]
    async fn review_context_real_binding_gathers_and_prepare_preserves_positions() {
        let (_temp, app, session, ccx, receipt) =
            crate::review::context::tests::review_bound_test_session().await;
        let user_index = {
            let mut live = session.lock().await;
            live.messages.insert(
                0,
                ChatMessage::new("system".into(), "Review preamble".into()),
            );
            let index = live.messages.len();
            live.messages
                .push(ChatMessage::new("user".into(), "Review the change".into()));
            index
        };
        let chat_id = session.lock().await.chat_id.clone();
        let initial_len = session.lock().await.messages.len();
        prepare_review_context_at_boundary(&app, &session, &chat_id)
            .await
            .expect("first context");
        let first_id = {
            let locked = session.lock().await;
            assert_eq!(locked.messages.len(), initial_len + 1);
            let context = locked.messages.last().expect("tail context");
            assert_eq!(context.extra["event"]["source"], "review.context");
            context.message_id.clone()
        };
        prepare_review_context_at_boundary(&app, &session, &chat_id)
            .await
            .expect("unchanged context");
        assert_eq!(session.lock().await.messages.len(), initial_len + 1);
        let root = session
            .lock()
            .await
            .work_project_root
            .clone()
            .expect("source root");
        crate::review::chat_bridge::activity(
            root,
            &receipt.review,
            crate::review::chat_bridge::ActivityRequest {
                candidate_id: receipt.candidate_id,
                action: "select".into(),
                path: Some("tracked".into()),
                side: Some(refact_review_core::Side::Head),
                start_line: Some(1),
                end_line: Some(1),
                object_id: None,
                request_key: "selection".into(),
            },
        )
        .await
        .expect("selection");
        prepare_review_context_at_boundary(&app, &session, &chat_id)
            .await
            .expect("changed context");
        {
            let locked = session.lock().await;
            assert_eq!(locked.messages.len(), initial_len + 2);
            assert_eq!(locked.messages[initial_len].message_id, first_id);
            assert_eq!(
                locked.messages.last().expect("selection context").extra["event"]["payload"]
                    ["selection"]["path"],
                "tracked"
            );
        }
        let model_id = "test/review-context";
        let model = Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: model_id.into(),
                name: model_id.into(),
                tokenizer: "fake".into(),
                n_ctx: 8192,
                ..Default::default()
            },
            ..Default::default()
        });
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(model_id.into(), model.clone());
        {
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_secs(),
            )
            .await;
        }
        let tokenizer = crate::tokens::cached_tokenizer(app.gcx.clone(), &model.base)
            .await
            .expect("tokenizer");
        let t = HasTokenizerAndEot::new(tokenizer);
        let (messages, thread) = {
            let locked = session.lock().await;
            (
                refact_core::active_context::active_context(&locked.messages)
                    .expect("context")
                    .messages,
                locked.thread.clone(),
            )
        };
        let context_positions = |messages: &[ChatMessage]| {
            messages
                .iter()
                .enumerate()
                .filter(|(_, message)| {
                    message
                        .extra
                        .get("event")
                        .is_some_and(|event| event["source"] == "review.context")
                })
                .map(|(index, message)| (index, message.message_id.clone()))
                .collect::<Vec<_>>()
        };
        let expected = context_positions(&messages);
        assert_eq!(expected.len(), 2);
        let meta = ChatMeta {
            chat_id: chat_id.clone(),
            chat_mode: "agent".into(),
            chat_remote: false,
            current_config_file: String::new(),
            context_tokens_cap: Some(8192),
            include_project_info: false,
            request_attempt_id: "prepare-context".into(),
            worktree: thread.worktree.clone(),
        };
        let options = ChatPrepareOptions {
            prepend_system_prompt: false,
            allow_at_commands: false,
            allow_tool_prerun: false,
            ..Default::default()
        };
        let mut parameters = SamplingParameters {
            max_new_tokens: 1024,
            ..Default::default()
        };
        let mut prepared = prepare_chat_passthrough(
            app.gcx.clone(),
            ccx.clone(),
            &t,
            messages.clone(),
            &thread,
            model_id,
            "agent",
            vec![],
            &meta,
            &mut parameters,
            &options,
        )
        .await
        .expect("preparation");
        if let PrepareOutcome::Pending {
            receipt,
            turn_nonce,
        } = prepared
        {
            crate::review::readiness::wait_for_readiness(&app, &chat_id, &receipt, &turn_nonce)
                .await
                .expect("readiness");
            prepared = prepare_chat_passthrough(
                app.gcx.clone(),
                ccx.clone(),
                &t,
                messages.clone(),
                &thread,
                model_id,
                "agent",
                vec![],
                &meta,
                &mut parameters,
                &options,
            )
            .await
            .expect("admitted preparation");
        }
        let PrepareOutcome::Ready(prepared) = prepared else {
            panic!("readiness must admit once");
        };
        assert_eq!(context_positions(&prepared.llm_request.messages), expected);

        assert!(ccx.lock().await.at_commands.contains_key("@file"));
        let persisted = serde_json::to_value(&session.lock().await.messages).unwrap();
        let mut with_file = messages.clone();
        with_file[user_index].content = crate::call_validation::ChatContent::SimpleText(
            "Review the change @file tracked".into(),
        );
        let expected_events = serde_json::to_value(&with_file[initial_len..]).unwrap();
        let mut file_meta = meta.clone();
        file_meta.request_attempt_id = "prepare-context-at-file".into();
        let file_options = ChatPrepareOptions {
            append_only_history: true,
            allow_at_commands: true,
            ..options
        };
        let mut prepared = prepare_chat_passthrough(
            app.gcx.clone(),
            ccx.clone(),
            &t,
            with_file.clone(),
            &thread,
            model_id,
            "agent",
            vec![],
            &file_meta,
            &mut parameters,
            &file_options,
        )
        .await
        .expect("preparation expands file before review context");
        if let PrepareOutcome::Pending {
            receipt,
            turn_nonce,
        } = prepared
        {
            crate::review::readiness::wait_for_readiness(&app, &chat_id, &receipt, &turn_nonce)
                .await
                .expect("file context readiness");
            prepared = prepare_chat_passthrough(
                app.gcx.clone(),
                ccx,
                &t,
                with_file,
                &thread,
                model_id,
                "agent",
                vec![],
                &file_meta,
                &mut parameters,
                &file_options,
            )
            .await
            .expect("admitted file context preparation");
        }
        let PrepareOutcome::Ready(prepared) = prepared else {
            panic!("file context readiness must admit once");
        };
        let sent = &prepared.llm_request.messages;
        let files = sent
            .iter()
            .find(|message| message.role == "context_file")
            .expect("expanded file context");
        let crate::call_validation::ChatContent::ContextFiles(files) = &files.content else {
            panic!("structured file context");
        };
        assert_eq!(files.len(), 1);
        assert!(std::path::Path::new(&files[0].file_name).ends_with("tracked"));
        assert_eq!(files[0].file_content, "   1 | original\n");
        assert_eq!((files[0].line1, files[0].line2), (1, 1));
        let user = sent
            .iter()
            .find(|message| message.role == "user")
            .expect("user");
        assert_eq!(
            user.content.content_text_only(),
            "Review the change @file tracked"
        );
        let last = sent.last().unwrap();
        assert_eq!(last.role, "context_file");
        assert_eq!(
            serde_json::to_value(&sent[initial_len..sent.len() - 1]).unwrap(),
            expected_events
        );
        let mut saved = session.lock().await;
        assert_eq!(serde_json::to_value(&saved.messages).unwrap(), persisted);
        let prior = saved.messages.len();
        append_prepared_context(&mut saved, &prepared.rag_results);
        assert_eq!(
            serde_json::to_value(&saved.messages[..prior]).unwrap(),
            persisted
        );
        assert_eq!(saved.messages.len(), prior + 1);
        assert_eq!(saved.messages[prior].content, last.content);
    }

    #[test]
    fn prepared_context_does_not_move_prior_messages() {
        let mut session = ChatSession::new("rag-boundary".into());
        session.add_message(make_user_msg("Request"));
        session.add_message(ChatMessage::new("event".into(), "Intervening event".into()));
        let before = serde_json::to_value(&session.messages).unwrap();
        let context = ChatMessage::new("plain_text".into(), "Expanded context".into());
        append_prepared_context(&mut session, &[serde_json::to_value(&context).unwrap()]);
        assert_eq!(
            serde_json::to_value(&session.messages[..2]).unwrap(),
            before
        );
        assert_eq!(session.messages[2].content, context.content);
    }

    fn ready_continuation(session: &ChatSession, nonce: &str) -> ReviewReadinessContinuation {
        ReviewReadinessContinuation {
            turn_nonce: nonce.into(),
            receipt: crate::tool_jobs::JobReceipt {
                job_id: "readiness-job".into(),
                binding: crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: Vec::new(),
                    chat_id: session.chat_id.clone(),
                    tool_call_id: String::new(),
                    tool_name: "review_readiness".into(),
                    model: session.thread.model.clone(),
                    turn_id: nonce.into(),
                },
                status: crate::tool_jobs::JobStatus::Succeeded,
                result_url: String::new(),
                cancel_url: String::new(),
            },
            command: session.active_command.clone(),
            goal_wake: None,
            recovery: None,
            turn_settings: None,
            trajectory_version: session.trajectory_version,
            thread_fingerprint: serde_json::to_value(&session.thread).unwrap(),
            cancelled: Arc::new(AtomicBool::new(false)),
            ready: true,
        }
    }

    #[test]
    fn send_receipt_completion_preserves_only_a_current_review_ticket() {
        for already_stale in [false, true] {
            let mut session = ChatSession::new("readiness-receipt".into());
            session.review_readiness_pending = Some(ready_continuation(&session, "attempt"));
            if already_stale {
                session.increment_version();
            }
            let before = session.trajectory_version;
            record_send_receipt_completion(&mut session);
            assert_eq!(session.trajectory_version, before + 1);
            let pending = session.review_readiness_pending.as_ref().unwrap();
            assert_eq!(review_continuation_is_current(&session, pending), !already_stale);
        }
    }

    #[tokio::test]
    async fn readiness_resume_is_single_use_and_preserves_original_command() {
        let mut session = ChatSession::new("readiness-resume".into());
        session.active_command.model_override = Some("restricted-model".into());
        let budget = Arc::new(refact_core::recovery::RecoveryBudget::new(Default::default()));
        budget.reserve_send().unwrap();
        let mut ticket = ready_continuation(&session, "original-attempt");
        ticket.recovery = Some((budget.clone(), refact_core::recovery::RecoveryPolicySource::Project));
        session.review_readiness_pending = Some(ticket);
        session.active_command = ActiveCommandContext::default();
        let session = Arc::new(AMutex::new(session));
        assert!(take_ready_review_continuation(&session).await.is_some());
        assert!(take_ready_review_continuation(&session).await.is_none());
        let locked = session.lock().await;
        assert_eq!(
            locked.active_command.model_override.as_deref(),
            Some("restricted-model")
        );
        assert_eq!(
            locked.review_readiness_resume_nonce.as_deref(),
            Some("original-attempt")
        );
        assert!(locked.messages.is_empty());
        assert!(Arc::ptr_eq(locked.recovery_budget.as_ref().unwrap(), &budget));
        assert_eq!(budget.sends_used(), 1);
        assert_eq!(locked.recovery_policy_source, refact_core::recovery::RecoveryPolicySource::Project);
    }

    #[tokio::test]
    async fn readiness_resume_refuses_an_edited_goal_and_retires_its_nonce() {
        for goal_wake in [true, false] {
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (app, session) = super::super::generation_retry_tests::generation_fixture(
                socket.local_addr().unwrap(),
            )
            .await;
            let mut events = {
                let mut live = session.lock().await;
                live.install_goal("ask", "Original objective", true, GoalBudget::default());
                let mut pending = ready_continuation(&live, "parked-attempt");
                if goal_wake {
                    pending.goal_wake = Some(GoalWakePin::capture(
                        &live,
                        live.goal_wake_origin().unwrap(),
                    ));
                }
                live.review_readiness_pending = Some(pending);
                live.subscribe()
            };
            let resume = take_ready_review_continuation(&session).await.unwrap();
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let run = STREAM_CLAIM_GATE.scope(
                (entered.clone(), release.clone()),
                resume.run(app, session.clone()),
            );
            tokio::pin!(run);
            tokio::select! {
                _ = entered.notified() => {},
                _ = &mut run => panic!("Review resume did not reach stream admission"),
            }
            let transition = if goal_wake {
                let mut live = session.lock().await;
                let mut base = live
                    .messages
                    .iter()
                    .find(|m| m.role == "goal")
                    .unwrap()
                    .clone();
                let id = base.message_id.clone();
                base.content = ChatContent::SimpleText("Edited objective".into());
                assert!(live.update_message(&id, base).is_some());
                assert_eq!(live.goal.as_ref().unwrap().content, "Edited objective");
                None
            } else {
                Some(
                    crate::http::routers::v1::trajectory_ops::reserve_transition_for_test(
                        session.clone(),
                    )
                    .await,
                )
            };
            release.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(10), &mut run)
                .await
                .unwrap();
            let live = session.lock().await;
            assert!(live.review_readiness_resume_nonce.is_none());
            assert!(live.review_readiness_pending.is_none());
            assert!(live.draft_message.is_none());
            assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(|raw| {
                matches!(
                    serde_json::from_str::<EventEnvelope>(&raw).unwrap().event,
                    ChatEvent::StreamStarted { .. }
                )
            }));
            drop(live);
            drop(transition);
        }
    }

    #[test]
    fn readiness_stale_observer_clears_only_its_matching_continuation() {
        let mut session = ChatSession::new("readiness-stale-observer".into());
        session.review_readiness_pending = Some(ready_continuation(&session, "new-attempt"));
        assert!(!clear_stale_review_observer(&mut session, "old-attempt"));
        assert!(session.review_readiness_pending.is_some());
        let cancelled = session
            .review_readiness_pending
            .as_ref()
            .unwrap()
            .cancelled
            .clone();
        assert!(clear_stale_review_observer(&mut session, "new-attempt"));
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(session.review_readiness_pending.is_none());
    }

    #[tokio::test]
    async fn readiness_rejects_cancelled_stale_scope_closed_and_human_priority() {
        for case in ["cancelled", "frontier", "scope", "closed", "human", "abort"] {
            let mut session = ChatSession::new(format!("readiness-{case}"));
            session.review_readiness_pending = Some(ready_continuation(&session, "old-attempt"));
            let cancellation = session
                .review_readiness_pending
                .as_ref()
                .unwrap()
                .cancelled
                .clone();
            match case {
                "cancelled" => cancellation.store(true, Ordering::SeqCst),
                "frontier" => session.increment_version(),
                "scope" => session.thread.mode = "different-policy".into(),
                "closed" => session.closed = true,
                "human" => {
                    session.enqueue_command(CommandRequest {
                        native_approval_guard: None,
                        supervision_guard: None,
                        client_request_id: "human-priority".into(),
                        priority: true,
                        command: ChatCommand::Regenerate {},
                    });
                }
                "abort" => session.abort_stream(),
                _ => unreachable!(),
            }
            let session = Arc::new(AMutex::new(session));
            assert!(
                take_ready_review_continuation(&session).await.is_none(),
                "{case}"
            );
            assert!(
                session.lock().await.review_readiness_resume_nonce.is_none(),
                "{case}"
            );
            if matches!(case, "human" | "abort") {
                assert!(cancellation.load(Ordering::SeqCst));
            }
        }
    }

    #[tokio::test]
    async fn invalid_recovery_budget_is_persisted_as_plain_runtime_error() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut session = ChatSession::new("invalid-recovery-budget".into());
        session.thread.recovery_policy = Some(refact_core::recovery::RecoveryPolicyOverrides {
            max_retries: Some(101),
            ..Default::default()
        });
        let session = Arc::new(AMutex::new(session));
        start_generation(app, session.clone()).await;
        let session = session.lock().await;
        assert_eq!(session.runtime.state, SessionState::Error);
        assert!(session.runtime.recovery.is_none());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.messages[0].role,
            refact_chat_api::internal_roles::ERROR_ROLE
        );
        assert_eq!(
            session.messages[0].content.content_text_only(),
            session.runtime.error.clone().unwrap()
        );
        assert!(!session.messages[0]
            .extra
            .contains_key("recovery_operation_id"));
    }

    #[tokio::test]
    async fn deleted_worktree_history_keeps_a_second_message_dequeueable() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        gcx.privacy_policy_load.write().unwrap().policy = Arc::new(refact_privacy::PrivacyPolicy {
            enabled: Some(true),
            ..Default::default()
        });
        crate::privacy::publish_test_filename_inputs(&gcx);
        let chat_id = "filename-audit-fifo";
        let mut session = ChatSession::new(chat_id.into());
        session.command_queue.push_back(crate::chat::queued_user_message(
            "second",
            json!({"content": "second user message"}),
        ));
        let abort = session.abort_flag.clone();
        let cancellation = session.execution_cancellation.clone();
        let session = Arc::new(AMutex::new(session));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let response = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},",
            "\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (_calls, server) = super::super::generation_retry_tests::serve_statuses(
            listener,
            vec![(200, None, response)],
        )
        .await;
        let server = tokio_util::task::AbortOnDropHandle::new(server);
        let model = crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: "test/filename-audit".into(),
                name: "filename-audit".into(),
                endpoint: format!("http://{address}/v1/chat/completions"),
                tokenizer: "fake".into(),
                n_ctx: 8192,
                ..Default::default()
            },
            ..Default::default()
        };
        let deleted_checkout = gcx.cache_dir.join("worktrees/0123456789abcdef/deleted/ordinary.txt");
        let context = serde_json::from_value(json!({
            "role": "context_file",
            "content": [{"file_name": deleted_checkout, "file_content": "context",
                         "line1": 1, "line2": 1}]
        }))
        .unwrap();
        let request = LlmRequest::new(model.base.id.clone(), vec![context, make_user_msg("first")]);
        let before = gcx.client_state.workspace_generation();
        crate::privacy::filename_filter::DURING_FILENAME_AUDIT.with(|slot| {
            let gcx = gcx.clone();
            *slot.borrow_mut() = Some(Box::new(move || {
                gcx.client_state_refresh.workspace_changed(&gcx);
            }));
        });
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_stream_attempt(
                &app, &session, &request, &model, &abort, &cancellation, None, chat_id, None, None,
                None, None,
            ),
        )
        .await
        .unwrap();
        assert_ne!(gcx.client_state.workspace_generation(), before);
        assert_ne!(session.lock().await.runtime.state, SessionState::Paused);
        let StreamAttemptOutcome::Completed(result) = outcome else {
            panic!("ordinary context file paused the first turn");
        };
        assert!(result.results.is_ok(), "first stream failed: {:?}", result.results.err());
        let next = super::super::queue::take_test_command(&session).await.unwrap();
        assert_eq!(next.client_request_id, "second");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_invalidates_pending_without_starting_generation() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut session = ChatSession::new("readiness-shutdown".into());
        session.review_readiness_pending = Some(ready_continuation(&session, "never-resume"));
        let cancelled = session
            .review_readiness_pending
            .as_ref()
            .unwrap()
            .cancelled
            .clone();
        let session = Arc::new(AMutex::new(session));
        app.runtime.shutdown_flag.store(true, Ordering::Relaxed);
        start_generation(app, session.clone()).await;
        let session = session.lock().await;
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(session.review_readiness_pending.is_none());
        assert!(session.draft_message.is_none());
        assert!(session.messages.is_empty());
        assert_eq!(session.turn_depth, 0);
    }

    #[tokio::test]
    async fn durable_turn_entry_binds_a_proof_only_with_a_live_attempt() {
        use crate::coordination::{launch_intents::GoalRunOwner, leases::LeaseManager};
        use refact_work_core::store::goals::GoalWorkCustody;
        use refact_work_core::{CoordinationSettings, CoordinationStore, ProjectKey, WorkKey};

        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let settings = CoordinationSettings::default();
        let store = Arc::new(CoordinationStore::open_in_memory(&settings).await.unwrap());
        let access = store.authorize(ProjectKey::new("turn-proof"));
        let key = WorkKey::goal("turn-proof");
        let goal = store
            .import_goal_work(&access, &key, "turn-proof-chat", json!({"status":"paused"}))
            .await
            .unwrap();
        let leases = Arc::new(
            LeaseManager::new(store, access, "turn-proof-engine", &settings).unwrap(),
        );
        let mut owner = GoalRunOwner::claim(
            leases,
            key.run(1),
            goal.revision,
            "turn-proof-chat",
        )
        .await
        .unwrap();
        owner.acknowledge_for_execution().await.unwrap();

        let session = Arc::new(AMutex::new(ChatSession::new("turn-proof-chat".into())));
        app.chat
            .sessions
            .write()
            .await
            .insert("turn-proof-chat".into(), session.clone());
        {
            let mut live = session.lock().await;
            live.project_goal_custody = Some(GoalWorkCustody {
                key: goal.key,
                origin_chat_id: goal.origin_chat_id,
                controller_chat_id: goal.controller_chat_id,
                revision: goal.revision,
            });
        }
        let mut idle = TurnDepthGuard::enter(app.clone(), session.clone()).await.unwrap();
        assert!(idle.goal_execution().is_none());
        idle.release().await;
        assert_eq!(session.lock().await.turn_depth, 0);

        session.lock().await.project_goal_run = Some(owner);
        let old_origin = session.lock().await.execution_abort.clone();
        let mut guard = TurnDepthGuard::enter(app.clone(), session.clone()).await.unwrap();
        let proof = guard.goal_execution().unwrap();
        let stream = {
            let live = session.lock().await;
            assert_eq!(live.turn_depth, 1);
            assert!(old_origin.load(Ordering::Acquire));
            assert!(proof.matches(&live));
            live.execution_abort.clone()
        };
        let mut nested = TurnDepthGuard::enter(app.clone(), session.clone()).await.unwrap();
        let nested_proof = nested.goal_execution().unwrap();
        assert!(Arc::ptr_eq(&proof, &nested_proof));
        assert!(Arc::ptr_eq(&stream, &nested_proof.origin));
        nested.release().await;
        guard.release().await;
        assert!(session.lock().await.project_goal_execution.is_none());

        let ordinary = Arc::new(AMutex::new(ChatSession::new("ordinary-turn-proof".into())));
        app.chat
            .sessions
            .write()
            .await
            .insert("ordinary-turn-proof".into(), ordinary.clone());
        let mut ordinary_guard = TurnDepthGuard::enter(app, ordinary).await.unwrap();
        assert!(ordinary_guard.goal_execution().is_none());
        ordinary_guard.release().await;
    }

    #[tokio::test]
    async fn durable_generation_cannot_commit_a_reply_after_stop() {
        assert_durable_generation_rejects_stopped_reply(false).await;
    }

    #[tokio::test]
    async fn durable_generation_rechecks_stop_at_reply_commit() {
        assert_durable_generation_rejects_stopped_reply(true).await;
    }

    async fn assert_durable_generation_rejects_stopped_reply(stop_at_commit: bool) {
        use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
        use refact_work_core::{CoordinationSettings, CoordinationStore, ProjectKey, WorkKey};
        use refact_work_core::store::records::{IntentState, now_ms};
        use tokio::io::AsyncWriteExt;

        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().join("work.sqlite");
        let settings = CoordinationSettings::default();
        let store = Arc::new(CoordinationStore::open(&path, &settings).await.unwrap());
        let peer = CoordinationStore::open(&path, &settings).await.unwrap();
        let project = ProjectKey::new("late-provider-reply");
        let peer_access = peer.authorize(project.clone());
        let access = store.authorize(project);
        let controller = "late-provider-controller";
        let key = WorkKey::goal("late-provider-reply");
        let goal = store
            .import_goal_work(
                &access,
                &key,
                controller,
                json!({
                    "status": "active", "source_paths": [workspace.path().join("goal.json")],
                }),
            )
            .await
            .unwrap();
        let leases = Arc::new(LeaseManager::new(store, access, "test-engine", &settings).unwrap());
        let run = key.run(1);
        let (mut intent, authority) =
            LaunchIntent::claim_for_goal(leases, run.clone(), goal.revision, controller)
                .await
                .unwrap();
        intent.dispatched(now_ms()).await.unwrap();
        intent.acknowledged(now_ms()).await.unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        crate::privacy::publish_test_filename_inputs(&gcx);
        let app = AppState::from_gcx(gcx).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = crate::caps::ChatModelRecord {
            base: BaseModelRecord {
                id: "test/late-reply".into(),
                name: "late-reply".into(),
                endpoint: format!(
                    "http://{}/v1/chat/completions",
                    listener.local_addr().unwrap()
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut live = ChatSession::new(controller.into());
        live.begin_execution_origin();
        let (draft_id, abort) = live.start_stream().unwrap();
        let cancellation = live.execution_cancellation.clone();
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(controller.into(), session.clone());
        let goal_execution = {
            let live = session.lock().await;
            Arc::new(crate::chat::goal_execution::GoalExecution::capture(
                authority,
                &session,
                &live,
            ).unwrap())
        };
        let commit_stop = || async {
            let mut stopped = goal.state.clone();
            stopped["status"] = json!("stopped");
            peer.stop_goal_work_guarded(&peer_access, &key, goal.revision, controller, stopped, ())
                .await
                .unwrap();
        };
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let reply = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            super::super::generation_retry_tests::read_provider_request(&mut socket).await;
            if !stop_at_commit {
                commit_stop().await;
            }
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"late text\",\"tool_calls\":[",
                "{\"index\":0,\"id\":\"late-call\",\"type\":\"function\",\"function\":{\"name\":\"cat\",\"arguments\":\"{}\"}}]},",
                "\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
            );
            socket.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            ).as_bytes()).await.unwrap();
            drop(socket);
            if stop_at_commit {
                entered.notified().await;
                commit_stop().await;
                release.notify_one();
            }
        };
        let request = run_streaming_generation(
            app.clone(),
            session.clone(),
            LlmRequest::new(model.base.id.clone(), vec![make_user_msg("work")]),
            &model,
            abort,
            cancellation,
            None,
            None,
            None,
            Some(goal_execution),
            None,
            None,
        );
        let request = async {
            if stop_at_commit {
                GOAL_REPLY_COMMIT_GATE
                    .scope((entered.clone(), release.clone()), request)
                    .await
            } else {
                request.await
            }
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(request, reply)
        })
        .await
        .unwrap();
        assert!(
            matches!(result, Ok(GenerationResult::PausedForUserDecision)),
            "{:?}",
            result.err()
        );
        let live = session.lock().await;
        assert_eq!(live.runtime.state, SessionState::Paused);
        assert!(live.draft_message.is_none());
        assert!(!live.has_pending_tool_result_window());
        let evidence = live
            .messages
            .iter()
            .find(|message| message.message_id == draft_id)
            .unwrap();
        assert_eq!(evidence.content.content_text_only(), "late text");
        assert!(refact_core::chat_types::is_never_model_visible(evidence));
        assert!(evidence.tool_calls.is_none());
        drop(live);
        assert_eq!(
            peer.get_run_intent(&peer_access, &run)
                .await
                .unwrap()
                .unwrap()
                .state,
            IntentState::Acknowledged
        );
        assert_eq!(
            peer.get_goal_work(&peer_access, &key)
                .await
                .unwrap()
                .unwrap()
                .state["status"],
            "stopped"
        );
    }

    #[tokio::test]
    async fn durable_generation_sends_only_the_fenced_prompt() {
        use axum::{extract::State, routing::post, Json, Router};
        use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
        use refact_work_core::{CoordinationSettings, CoordinationStore, ProjectKey, WorkKey};
        use refact_work_core::store::records::now_ms;

        let workspace = tempfile::tempdir().unwrap();
        let settings = CoordinationSettings::default();
        let store = Arc::new(
            CoordinationStore::open(&workspace.path().join("work.sqlite"), &settings)
                .await
                .unwrap(),
        );
        let access = store.authorize(ProjectKey::new("generation-count"));
        let key = WorkKey::goal("generation-count");
        let controller = "durable-count-test";
        let goal = store
            .import_goal_work(
                &access,
                &key,
                controller,
                json!({
                    "source_paths": [workspace.path().join("goal.json")],
                }),
            )
            .await
            .unwrap();
        let leases = Arc::new(LeaseManager::new(store, access, "test-engine", &settings).unwrap());
        let (mut intent, authority) =
            LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, controller)
                .await
                .unwrap();
        intent.dispatched(now_ms()).await.unwrap();
        intent.acknowledged(now_ms()).await.unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        crate::privacy::publish_test_filename_inputs(&gcx);
        let app = AppState::from_gcx(gcx).await;
        let model = crate::caps::ChatModelRecord {
            base: BaseModelRecord {
                id: "test/claude".into(),
                name: "claude".into(),
                endpoint: format!("http://{address}/v1/messages"),
                wire_format: crate::llm::WireFormat::AnthropicMessages,
                tokenizer: refact_core::model_caps::ANTHROPIC_CLOUD_TOKENIZER.into(),
                api_key: "loopback-key".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let (seen, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let counted = Arc::new(tokio::sync::Notify::new());
        let router = Router::new()
            .route("/v1/messages", post(
                |State((seen, counted)): State<(tokio::sync::mpsc::UnboundedSender<(&'static str, String)>, Arc<tokio::sync::Notify>)>, Json(body): Json<serde_json::Value>| async move {
                    let body = body.to_string();
                    if body.contains("ordinary prompt") {
                        counted.notified().await;
                    }
                    seen.send(("prompt", body)).unwrap();
                    ([("content-type", "text/event-stream")], concat!(
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
                        "data: {\"type\":\"message_stop\"}\n\n",
                    ))
                },
            ))
            .route("/v1/messages/count_tokens", post(
                |State((seen, counted)): State<(tokio::sync::mpsc::UnboundedSender<(&'static str, String)>, Arc<tokio::sync::Notify>)>, Json(body): Json<serde_json::Value>| async move {
                    let body = body.to_string();
                    if body.contains("ordinary prompt") {
                        counted.notify_one();
                    }
                    seen.send(("count", body)).unwrap();
                    Json(json!({"input_tokens":42}))
                },
            ))
            .with_state((seen, counted));
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service()),
        ));
        for (chat, prompt, authority) in [
            (controller, "durable prompt", Some(authority)),
            ("ordinary-count-test", "ordinary prompt", None),
        ] {
            let mut live = ChatSession::new(chat.into());
            let (_, abort) = live.start_stream().unwrap();
            let cancellation = live.execution_cancellation.clone();
            let session = Arc::new(AMutex::new(live));
            app.chat
                .sessions
                .write()
                .await
                .insert(chat.into(), session.clone());
            let expected_launches = usize::from(authority.is_none());
            let proof = authority.map(|authority| {
                let live = session.try_lock().unwrap();
                Arc::new(crate::chat::goal_execution::GoalExecution::capture(
                    authority,
                    &session,
                    &live,
                ).unwrap())
            });
            let (result, launches) = super::super::cloud_token_count::INPUT_COUNT_LAUNCHES
                .scope(std::cell::Cell::new(0), async {
                    let result = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        run_streaming_generation(
                            app.clone(),
                            session.clone(),
                            LlmRequest::new(model.base.id.clone(), vec![make_user_msg(prompt)]),
                            &model,
                            abort,
                            cancellation,
                            None,
                            None,
                            None,
                            proof,
                            None,
                            None,
                        ),
                    )
                    .await
                    .unwrap();
                    let launches = super::super::cloud_token_count::INPUT_COUNT_LAUNCHES
                        .with(std::cell::Cell::get);
                    (result, launches)
                })
                .await;
            assert_eq!(
                launches, expected_launches,
                "token-count launches for {chat}"
            );
            assert!(
                matches!(result, Ok(GenerationResult::Completed)),
                "{:?}",
                result.err()
            );
            assert_eq!(
                session
                    .lock()
                    .await
                    .messages
                    .last()
                    .unwrap()
                    .content
                    .content_text_only(),
                "done"
            );
        }
        let requests: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok()).collect();
        assert_eq!(requests.len(), 3);
        assert!(!requests
            .iter()
            .any(|(kind, body)| *kind == "count" && body.contains("durable prompt")));
        assert_eq!(
            requests
                .iter()
                .filter(|(kind, body)| *kind == "count" && body.contains("ordinary prompt"))
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|(kind, body)| *kind == "prompt" && body.contains("durable prompt"))
                .count(),
            1
        );
        server.abort();
        let _ = server.await;
        intent.terminal(now_ms()).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn execution_fence_contention_pauses_without_a_retry_timer() {
        for (cancelled, replaced, claimed_elsewhere) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let (_temp, app, task_id, chat_id, session, _planner) =
                super::super::task_agent_monitor::tests::setup_monitor_case(
                    "doing",
                    SessionState::Generating,
                    std::time::Duration::ZERO,
                    vec![],
                )
                .await;
            if replaced {
                crate::tasks::storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
                    board.get_card_mut("T-1").unwrap().agent_chat_id =
                        Some("replacement-chat".into());
                    Ok(())
                })
                .await
                .unwrap();
            }
            if claimed_elsewhere {
                crate::tasks::storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
                    board.card_claims.insert(
                        "T-1".into(),
                        crate::tasks::types::CardClaim {
                            claimant_chat_id: "replacement-chat".into(),
                            idempotency_key: "replacement-claim".into(),
                            claimed_at: chrono::Utc::now().to_rfc3339(),
                            owner_epoch: None,
                            claim_revision: None,
                        },
                    );
                    Ok(())
                })
                .await
                .unwrap();
            }
            let (abort, notify) = {
                let live = session.lock().await;
                (live.abort_flag.clone(), live.execution_cancellation.clone())
            };
            abort.store(cancelled, Ordering::Relaxed);
            if cancelled {
                notify.cancel();
            }
            let model = crate::caps::ChatModelRecord::default();
            let outcome = FORCE_FENCE_HELD
                .scope(
                    true,
                    run_stream_attempt(
                        &app,
                        &session,
                        &LlmRequest::new("provider/model".into(), vec![]),
                        &model,
                        &abort,
                        &notify,
                        None,
                        &chat_id,
                        None,
                        None,
                        None,
                        None,
                    ),
                )
                .await;
            assert!(matches!(outcome, StreamAttemptOutcome::Paused));
            let live = session.lock().await;
            assert_eq!(live.runtime.state, SessionState::Paused);
            assert!(!super::super::task_agent_monitor::session_is_failure(&live));
            assert!(live.runtime.interruption.is_none());
            assert!(live.runtime.error.is_some());
            assert!(live.messages.iter().any(|message| message
                .content
                .content_text_only()
                .contains(if cancelled {
                    "abort or shutdown"
                } else {
                    "Session busy"
                })));
            drop(live);
            let board = crate::tasks::storage::load_board(app.gcx.clone(), &task_id)
                .await
                .unwrap();
            assert_eq!(board.get_card("T-1").unwrap().column, "doing");
            let live = session.lock().await;
            if !cancelled {
                assert!(live
                    .messages
                    .iter()
                    .any(|message| message.content.content_text_only().contains("Session busy")));
            }
        }
    }

    #[tokio::test]
    async fn nonactionable_stream_completions_retry_then_fail() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let session = Arc::new(AMutex::new(ChatSession::new("empty-completion".into())));
        let request = LlmRequest::new("provider/model".into(), vec![]);
        let fixtures = [
            ChoiceFinal {
                server_content_blocks: vec![json!({"type":"unhandled_openai_responses_event"})],
                ..Default::default()
            },
            ChoiceFinal {
                thinking_blocks: vec![json!({"type":"reasoning","encrypted_content":"opaque"})],
                ..Default::default()
            },
        ];
        for fixture in fixtures {
            for attempt in [1, 2] {
                let result = finish_stream_attempt(
                    &app,
                    &session,
                    &request,
                    "empty-completion",
                    &None,
                    "agent",
                    &None,
                    &None,
                    &None,
                    &None,
                    attempt,
                    2,
                    true,
                    &None,
                    0,
                    String::new(),
                    String::new(),
                    Ok(vec![fixture.clone()]),
                    false,
                    None,
                )
                .await;
                if attempt == 1 {
                    assert!(matches!(result, Ok(AttemptResult::Retry)));
                } else {
                    assert!(result
                        .err()
                        .unwrap()
                        .message
                        .starts_with("Empty assistant response"));
                }
                assert!(session.lock().await.messages.is_empty());
            }
        }
        assert!(!is_result_empty(&ChoiceFinal {
            content: "refusal or answer".into(),
            ..Default::default()
        }));
        assert!(!is_result_empty(&ChoiceFinal {
            tool_calls_raw: vec![json!({"id":"call","function":{"name":"cat","arguments":"{}"}})],
            ..Default::default()
        }));
        assert!(is_result_empty(&ChoiceFinal {
            tool_calls_raw: vec![json!({"bad":"call"})],
            ..Default::default()
        }));
        assert!(!is_result_empty(&ChoiceFinal {
            server_content_blocks: vec![
                json!({"type":"image_generation_call","payload":{"status":"completed","result":"image-bytes"}})
            ],
            ..Default::default()
        }));
        assert!(is_result_empty(&ChoiceFinal {
            server_content_blocks: vec![
                json!({"type":"image_generation_call","payload":{"status":"in_progress"}})
            ],
            ..Default::default()
        }));
    }

    #[tokio::test]
    async fn empty_response_after_partial_output_records_failure_without_retrying() {
        let mut app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        app.model.llm_stats_sender = Some(sender);
        let session = Arc::new(AMutex::new(ChatSession::new("reasoning-only".into())));
        let request = LlmRequest::new("provider/model".into(), vec![]);
        let fixture = ChoiceFinal {
            reasoning: "One reasoning summary".into(),
            finish_reason: Some("stop".into()),
            usage: Some(ChatUsage {
                prompt_tokens: 13,
                completion_tokens: 7,
                total_tokens: 20,
                ..Default::default()
            }),
            ..Default::default()
        };
        let result = finish_stream_attempt(
            &app,
            &session,
            &request,
            "reasoning-only",
            &None,
            "agent",
            &None,
            &None,
            &None,
            &None,
            1,
            2,
            true,
            &None,
            0,
            String::new(),
            String::new(),
            Ok(vec![fixture]),
            true,
            None,
        )
        .await;
        let error = result.err().expect("partial output must not be retried");
        assert!(error.partial_output_emitted);
        let event = receiver.try_recv().expect("empty response must be counted");
        assert!(!event.success);
        assert_eq!(event.chat_id, "reasoning-only");
        assert_eq!(event.error_message.as_deref(), Some("empty_response"));
        assert_eq!(event.finish_reason.as_deref(), Some("stop"));
        assert_eq!(event.retry_reason, None);
        assert_eq!(event.completion_tokens, 7);
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn cloud_input_only_usage_is_visible_but_cannot_trigger_compression() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let session = Arc::new(AMutex::new(ChatSession::new("usage-provenance".into())));
        let cloud_count = Some(crate::chat::cloud_token_count::CloudInputTokenCount {
            usage: crate::call_validation::ChatUsage {
                prompt_tokens: 50_000,
                total_tokens: 50_000,
                ..Default::default()
            },
            output_token_reserve: 256,
        });
        for completed_usage in [false, true] {
            let (id, _) = session.lock().await.start_stream().unwrap();
            let reply = ChoiceFinal {
                content: "Completed answer".into(),
                usage: completed_usage.then(|| crate::call_validation::ChatUsage {
                    prompt_tokens: 50_000,
                    completion_tokens: 10,
                    total_tokens: 50_010,
                    ..Default::default()
                }),
                finish_reason: Some("stop".into()),
                ..Default::default()
            };
            let AttemptResult::Success(result, event) = finish_stream_attempt(
                &app,
                &session,
                &LlmRequest::new("provider/model".into(), vec![]),
                "usage-provenance",
                &None,
                "agent",
                &None,
                &None,
                &None,
                &None,
                1,
                1,
                false,
                &cloud_count,
                0,
                String::new(),
                String::new(),
                Ok(vec![reply]),
                false,
                None,
            )
            .await
            .unwrap() else {
                panic!("expected a completed reply");
            };
            assert_eq!(event.prompt_tokens, 50_000);
            let mut session = session.lock().await;
            assert!(reconcile_stream_draft(
                &mut session,
                &Default::default(),
                result,
                None,
                false,
                Some(&id),
            ));
            assert_eq!(session.messages.last().unwrap().usage.as_ref().unwrap().prompt_tokens, 50_000);
            assert_eq!(session.fresh_provider_context_tokens(), completed_usage.then_some(50_010));
        }
    }

    #[tokio::test]
    async fn reasoning_length_stop_and_server_results_are_not_empty_retries() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let session = Arc::new(AMutex::new(ChatSession::new("nonempty".into())));
        for fixture in [
            ChoiceFinal {
                finish_reason: Some("length".into()),
                reasoning: "still thinking".into(),
                ..Default::default()
            },
            ChoiceFinal {
                server_content_blocks: vec![
                    json!({"type":"server_tool_use","id":"search"}),
                    json!({"type":"web_search_tool_result","tool_use_id":"search","content":[]}),
                ],
                ..Default::default()
            },
        ] {
            let result = finish_stream_attempt(
                &app,
                &session,
                &LlmRequest::new("provider/model".into(), vec![]),
                "nonempty",
                &None,
                "agent",
                &None,
                &None,
                &None,
                &None,
                1,
                1,
                false,
                &None,
                0,
                String::new(),
                String::new(),
                Ok(vec![fixture]),
                false,
                None,
            )
            .await;
            assert!(matches!(result, Ok(AttemptResult::Success(_, _))));
        }
    }

    #[tokio::test]
    async fn goal_turn_accounting_consumer_aggregates_tools_and_deduplicates_recovery() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut session = ChatSession::new("accounting".into());
        session.install_goal(
            "agent",
            "ship",
            true,
            refact_chat_api::GoalBudget::default(),
        );
        session.goal.as_mut().unwrap().snoozed_until_ms = Some(u64::MAX);
        let context = GenerationAttemptContext {
            thread: session.thread.clone(),
            chat_id: session.chat_id.clone(),
            chat_label: "accounting".into(),
            abort_flag: session.abort_flag.clone(),
            goal_execution: None,
            message_id: None,
        };
        let session = Arc::new(AMutex::new(session));
        for turn in 1..=2 {
            for step in 0..2 {
                {
                    let mut locked = session.lock().await;
                    let call_id = format!("call-{turn}-{step}");
                    let mut assistant = make_assistant_with_tool_call(&call_id, "cat");
                    assistant.usage = Some(ChatUsage {
                        total_tokens: 100,
                        completion_tokens: 10,
                        ..Default::default()
                    });
                    locked.messages.push(assistant);
                    locked.messages.push(make_tool_msg(&call_id, "result"));
                    if step == 0 {
                        locked
                            .messages
                            .push(ChatMessage::new("goal".into(), "anchored control".into()));
                    }
                }
                handle_tool_step_outcome(
                    &app,
                    &session,
                    &context,
                    ToolStepOutcome::Continue,
                    None,
                    Default::default(),
                )
                .await;
                assert_eq!(
                    session
                        .lock()
                        .await
                        .goal
                        .as_ref()
                        .unwrap()
                        .progress
                        .turns_used,
                    turn - 1
                );
            }
            session
                .lock()
                .await
                .messages
                .push(make_assistant_msg("done"));
            handle_tool_step_outcome(
                &app,
                &session,
                &context,
                ToolStepOutcome::NoToolCalls,
                None,
                Default::default(),
            )
            .await;
            {
                let locked = session.lock().await;
                assert_eq!(locked.goal.as_ref().unwrap().progress.turns_used, turn);
                assert_eq!(
                    locked.goal.as_ref().unwrap().progress.tokens_used,
                    u64::from(turn) * 200
                );
                assert_eq!(
                    locked
                        .goal_ledger
                        .iter()
                        .filter(|entry| matches!(
                            entry.op,
                            refact_chat_api::GoalLedgerOp::ProgressRecorded { .. }
                        ))
                        .count(),
                    turn as usize
                );
            }
            let restored = {
                let locked = session.lock().await;
                let mut restored = ChatSession::new("accounting-restored".into());
                restored.messages =
                    serde_json::from_value(serde_json::to_value(&locked.messages).unwrap())
                        .unwrap();
                restored.goal = locked.goal.clone();
                restored.goal_ledger = locked.goal_ledger.clone();
                Arc::new(AMutex::new(restored))
            };
            assert!(!maybe_record_goal_pursuit_progress(&app, restored)
                .await
                .unwrap());
            assert!(!maybe_record_goal_pursuit_progress(&app, session.clone())
                .await
                .unwrap());
            assert_eq!(
                session
                    .lock()
                    .await
                    .goal
                    .as_ref()
                    .unwrap()
                    .progress
                    .turns_used,
                turn
            );
        }
    }

    #[tokio::test]
    async fn private_reasoning_activity_reaches_session_without_display_or_stale_attempts() {
        for (stale, saturated) in [(false, false), (true, false), (false, true)] {
            let mut session = ChatSession::new("activity".into());
            session.start_stream().unwrap();
            session.last_stream_delta_at = None;
            let expected = session.draft_message.as_ref().map(|m| m.message_id.clone());
            let before = serde_json::to_value(&session.draft_message).unwrap();
            let version = session.trajectory_version;
            if stale {
                session.draft_message.as_mut().unwrap().message_id = "replacement".into();
            }
            let session = Arc::new(AMutex::new(session));
            let (mut collector, rx) = SessionCollector::channel();
            let activity = collector.activity_pending.clone();
            if saturated {
                for _ in 0..256 {
                    collector.on_usage(&ChatUsage::default());
                }
            }
            super::super::stream_core::process_activity_fixture(
                r#"{"type":"response.reasoning.delta","delta":"PRIVATE_SENTINEL"}"#,
                &mut collector,
            );
            drop(collector);
            spawn_stream_delta_emitter(
                rx,
                activity,
                session.clone(),
                None,
                "activity".into(),
                expected,
                None,
            )
            .await
            .unwrap();
            let session = session.lock().await;
            assert_eq!(session.last_stream_delta_at.is_some(), !stale);
            assert_eq!(session.trajectory_version, version);
            if !stale {
                assert_eq!(
                    serde_json::to_value(&session.draft_message).unwrap(),
                    before
                );
            }
            assert!(!serde_json::to_string(&session.messages)
                .unwrap()
                .contains("PRIVATE_SENTINEL"));
        }
    }

    fn make_user_msg(content: &str) -> ChatMessage {
        ChatMessage {
            role: "user".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            ..Default::default()
        }
    }

    fn make_event_msg(content: &str) -> ChatMessage {
        crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "test.generation",
            serde_json::json!({}),
            content.to_string(),
        )
    }

    fn make_assistant_msg(content: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            ..Default::default()
        }
    }

    fn make_reasoning_token_limit_msg() -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText(String::new()),
            finish_reason: Some("length".to_string()),
            reasoning_content: Some("still thinking".to_string()),
            ..Default::default()
        }
    }

    fn high_pressure_usage() -> ChatUsage {
        ChatUsage {
            prompt_tokens: 85_000,
            completion_tokens: 0,
            total_tokens: 85_000,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            metering_usd: None,
        }
    }

    fn make_high_pressure_length_stop() -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText(String::new()),
            finish_reason: Some("length".to_string()),
            reasoning_content: Some("still thinking".to_string()),
            usage: Some(high_pressure_usage()),
            ..Default::default()
        }
    }

    fn make_low_pressure_length_stop() -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText(String::new()),
            finish_reason: Some("length".to_string()),
            usage: Some(ChatUsage {
                prompt_tokens: 100,
                completion_tokens: 0,
                total_tokens: 100,
                cache_read_tokens: None,
                cache_creation_tokens: None,
                metering_usd: None,
            }),
            ..Default::default()
        }
    }

    fn make_assistant_with_tool_call(tool_call_id: &str, tool_name: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".to_string(),
            content: ChatContent::SimpleText("".to_string()),
            tool_calls: Some(vec![ChatToolCall {
                id: tool_call_id.to_string(),
                index: Some(0),
                function: ChatToolFunction {
                    name: tool_name.to_string(),
                    arguments: "{}".to_string(),
                },
                tool_type: "function".to_string(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        }
    }

    fn make_tool_msg(tool_call_id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".to_string(),
            tool_call_id: tool_call_id.to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            ..Default::default()
        }
    }

    fn make_context_file_msg() -> ChatMessage {
        ChatMessage {
            role: "context_file".to_string(),
            content: ChatContent::SimpleText("file content".to_string()),
            ..Default::default()
        }
    }

    fn context_limit_error(message: &str, partial_output_emitted: bool) -> LlmStreamError {
        LlmStreamError::new(message, partial_output_emitted)
    }

    fn claude_code_model() -> BaseModelRecord {
        BaseModelRecord {
            wire_format: crate::llm::WireFormat::AnthropicMessages,
            auth_token: "cc-oauth-token".to_string(),
            ..Default::default()
        }
    }

    fn shared_model_defaults() -> (ProviderDefaults, crate::caps::DefaultModels) {
        (
            ProviderDefaults {
                chat: ModelTypeDefaults {
                    temperature: Some(0.1),
                    ..Default::default()
                },
                task_planner_agent_model: ModelTypeDefaults {
                    temperature: Some(0.3),
                    ..Default::default()
                },
                ..Default::default()
            },
            crate::caps::DefaultModels {
                chat_default_model: "shared/model".to_string(),
                task_planner_agent_model: "shared/model".to_string(),
                ..Default::default()
            },
        )
    }

    fn final_context_limit_error_bound() -> usize {
        context_limit_final_error_message("").len()
            + crate::chat::diagnostics::SAFE_PROVIDER_ERROR_DIAGNOSTIC_MAX_CHARS
    }

    fn partial_output_error_bound() -> usize {
        PARTIAL_OUTPUT_STREAM_ERROR.len()
            + " Original error: ".len()
            + crate::chat::diagnostics::SAFE_PROVIDER_ERROR_DIAGNOSTIC_MAX_CHARS
    }

    fn assert_context_limit_secret_redacted(text: &str) {
        assert!(!text.contains("sk-test-secret"), "secret leaked: {text}");
        assert!(
            !text.contains("Authorization: Bearer sk-test-secret"),
            "raw authorization header leaked: {text}"
        );
        assert!(
            !text.contains("Bearer sk-test-secret"),
            "raw bearer token leaked: {text}"
        );
        assert!(
            text.contains("[REDACTED"),
            "redaction marker missing: {text}"
        );
    }

    #[test]
    fn context_limit_final_error_redacts_provider_secret() {
        let text = context_limit_final_error_message(
            "context_length_exceeded: Authorization: Bearer sk-test-secret",
        );

        assert!(text.starts_with("Context too large and context reconstruction failed"));
        assert!(text.contains("Explicitly rebuild"));
        assert!(text.contains("Original error:"));
        assert_context_limit_secret_redacted(&text);
        assert!(
            text.len() <= final_context_limit_error_bound(),
            "len={}",
            text.len()
        );
    }

    #[test]
    fn context_limit_final_error_windows_huge_provider_error() {
        let far_tail = "FAR_TAIL_MARKER";
        let error = format!(
            "context_length_exceeded: Authorization: Bearer sk-test-secret {} {}",
            "tail ".repeat(100_000),
            far_tail,
        );

        let text = context_limit_final_error_message(&error);

        assert_context_limit_secret_redacted(&text);
        assert!(text.contains(crate::chat::diagnostics::SAFE_PROVIDER_ERROR_DIAGNOSTIC_TRUNCATED));
        assert!(!text.contains(far_tail), "far-tail marker leaked: {text}");
        assert!(
            text.len() <= final_context_limit_error_bound(),
            "len={}",
            text.len()
        );
    }

    #[test]
    fn partial_output_stream_error_redacts_provider_secret() {
        let text = partial_output_stream_error_message(
            "provider failed: Authorization: Bearer sk-test-secret",
        );

        assert!(text.starts_with(PARTIAL_OUTPUT_STREAM_ERROR));
        assert_context_limit_secret_redacted(&text);
        assert!(
            text.len() <= partial_output_error_bound(),
            "len={}",
            text.len()
        );
    }

    #[test]
    fn partial_output_stream_error_windows_huge_provider_error() {
        let far_tail = "FAR_TAIL_MARKER";
        let error = format!(
            "provider failed: Authorization: Bearer sk-test-secret {} {}",
            "tail ".repeat(100_000),
            far_tail,
        );

        let text = partial_output_stream_error_message(&error);

        assert_context_limit_secret_redacted(&text);
        assert!(text.contains(crate::chat::diagnostics::SAFE_PROVIDER_ERROR_DIAGNOSTIC_TRUNCATED));
        assert!(!text.contains(far_tail), "far-tail marker leaked: {text}");
        assert!(
            text.len() <= partial_output_error_bound(),
            "len={}",
            text.len()
        );
    }

    #[test]
    fn wrapped_partial_output_context_limit_error_is_sanitized() {
        let wrapped = format!(
            "{} Original error: context_length_exceeded: Authorization: Bearer sk-test-secret",
            PARTIAL_OUTPUT_STREAM_ERROR,
        );
        let error = context_limit_error(&wrapped, true);

        let final_message = context_limit_final_error_message(&error.message);
        let wrapped_final = format!(
            "{} Original error: {}",
            PARTIAL_OUTPUT_STREAM_ERROR, final_message,
        );

        assert_context_limit_secret_redacted(&wrapped_final);
        assert!(
            wrapped_final.len()
                <= PARTIAL_OUTPUT_STREAM_ERROR.len() + 17 + final_context_limit_error_bound()
        );
    }

    fn identified(id: &str, mut message: ChatMessage) -> ChatMessage {
        message.message_id = id.to_string();
        message
    }

    fn marked_context_file(id: &str, marker: &str) -> ChatMessage {
        let mut message = ChatMessage::new("context_file".into(), format!("{marker} files"));
        message.message_id = id.to_string();
        message.tool_call_id = marker.to_string();
        message
    }

    /// A handed-off chat starts as a single reconstruction report whose payload begins
    /// with context files, exactly like the mode-transition destination.
    fn handed_off_session() -> ChatSession {
        use refact_core::active_context::{make_reconstruction_report, ReconstructionMetadata};
        let payload = vec![
            identified(
                "rebuilt-files",
                ChatMessage::new("context_file".into(), "rebuilt files".into()),
            ),
            identified(
                "rebuilt-memory",
                ChatMessage::new("context_file".into(), "rebuilt memory".into()),
            ),
            identified("previous", make_user_msg("## Previous Conversation")),
            identified("summary", make_user_msg("## Summary")),
        ];
        let mut session = ChatSession::new("handoff-destination".into());
        session.add_message(ChatMessage::new("system".into(), "archived prompt".into()));
        session.add_message(
            make_reconstruction_report(payload, ReconstructionMetadata::default()).unwrap(),
        );
        session
    }

    fn active_roles(session: &ChatSession) -> Vec<String> {
        refact_core::active_context::active_context(&session.messages)
            .unwrap()
            .messages
            .iter()
            .map(|m| m.role.clone())
            .collect()
    }

    #[test]
    fn preamble_lands_at_the_head_of_a_reconstructed_context() {
        let mut session = handed_off_session();
        let mut reply = ChatMessage::new("assistant".into(), "archived answer".into());
        reply.usage = Some(ChatUsage::default());
        session.messages.insert(
            1,
            identified("archived-user", make_user_msg("archived question")),
        );
        session
            .messages
            .insert(2, identified("archived-reply", reply));
        let archive = serde_json::to_value(&session.messages[..3]).unwrap();
        let report_id = session.messages[3].message_id.clone();
        let mut events = session.subscribe();
        let active = refact_core::active_context::active_context(&session.messages)
            .unwrap()
            .messages;
        let mut with_preamble = vec![ChatMessage::new("system".into(), "fresh prompt".into())];
        with_preamble.extend(active[..2].iter().cloned());
        with_preamble.push(marked_context_file(
            "project",
            crate::chat::system_context::PROJECT_CONTEXT_MARKER,
        ));
        with_preamble.push(marked_context_file("memories", "memories_context"));
        with_preamble.extend(active[2..].iter().cloned());

        assert_eq!(persist_preamble_messages(&mut session, &with_preamble), 3);
        assert_eq!(
            active_roles(&session),
            vec![
                "system",
                "context_file",
                "context_file",
                "context_file",
                "context_file",
                "user",
                "user"
            ]
        );
        let active = refact_core::active_context::active_context(&session.messages)
            .unwrap()
            .messages;
        assert_eq!(active[0].content.content_text_only(), "fresh prompt");
        assert_eq!(
            active[1].tool_call_id,
            crate::chat::system_context::PROJECT_CONTEXT_MARKER
        );
        assert_eq!(active[2].tool_call_id, "memories_context");
        assert_eq!(session.messages.len(), 4);
        assert_eq!(
            serde_json::to_value(&session.messages[..3]).unwrap(),
            archive
        );
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|m| m.role == "compression_report")
                .count(),
            1
        );
        let linearized =
            crate::chat::linearize::apply_summarization_linearize(session.messages.clone())
                .unwrap();
        assert!(crate::chat::history_limit::validate_chat_history(&linearized).is_ok());
        assert_eq!(
            crate::chat::trajectories::first_system_prompt(&linearized).as_deref(),
            Some("fresh prompt")
        );

        let mut updated_report = 0;
        while let Ok(event) = events.try_recv() {
            let event: serde_json::Value = serde_json::from_str(&event).unwrap();
            assert_ne!(event["type"], "message_added");
            if event["type"] == "message_updated" {
                assert_eq!(event["message_id"], report_id);
                updated_report += 1;
            }
        }
        assert_eq!(updated_report, 3);

        assert_eq!(persist_preamble_messages(&mut session, &with_preamble), 0);
    }

    #[test]
    fn reconstructed_preamble_cannot_rewrite_sent_provider_history() {
        let mut session = handed_off_session();
        let before = serde_json::to_value(&session.messages).unwrap();
        let mut with_preamble = vec![ChatMessage::new("system".into(), "fresh prompt".into())];
        with_preamble.extend(
            refact_core::active_context::active_context(&session.messages)
                .unwrap()
                .messages,
        );
        session.thread.sent_provider_history = Some(refact_chat_api::SentProviderHistory {
            route: "route".into(),
            len: 1,
            digest: "digest".into(),
            conversation_digest: None,
            terminal_without_tools: false,
            image_projection_start: None,
        });
        let checkpoint = session.thread.sent_provider_history.clone();

        assert_eq!(persist_preamble_messages(&mut session, &with_preamble), 0);
        assert!(session
            .insert_initial_context(0, with_preamble.remove(0))
            .is_err());
        assert_eq!(session.thread.sent_provider_history, checkpoint);
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
    }

    #[test]
    fn preamble_cannot_rewrite_checkpoint_free_active_replies() {
        for mut session in [handed_off_session(), ChatSession::new("legacy".into())] {
            session.add_message(make_user_msg("question"));
            session.add_message(ChatMessage::new("assistant".into(), "answer".into()));
            let before = serde_json::to_value(&session.messages).unwrap();
            assert!(session
                .insert_initial_context(0, ChatMessage::new("system".into(), "new prompt".into()),)
                .is_err());
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn resolved_new_chat_default_persists_through_checkpoint_writer() {
        let root = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.path().canonicalize().unwrap()];
        let mut session = ChatSession::new("resolved-default-snapshot".into());
        session.thread.context_tokens_cap = Some(100_000);
        session.add_message(make_user_msg("ready for first request"));
        let session = Arc::new(AMutex::new(session));
        let mut thread = session.lock().await.thread.clone();
        assert!(thread.auto_compression_cap_pending);
        assert!(resolve_session_compression_cap(
            &app,
            &session,
            &mut thread,
            128_000,
            CompressionCapOwner::Legacy,
            None,
        )
        .await
        .is_ok());
        assert_eq!(thread.auto_compression_cap, Some(80_000));
        assert!(!thread.auto_compression_cap_pending);
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let restored = crate::chat::trajectories::load_trajectory_for_chat(gcx, &thread.id)
            .await
            .unwrap();
        assert_eq!(restored.thread.auto_compression_cap, Some(80_000));
        assert!(!restored.thread.auto_compression_cap_pending);
        assert!(session.lock().await.draft_message.is_none());
    }

    #[test]
    fn test_tail_needs_assistant_ends_with_tool_from_client() {
        let messages = vec![
            make_user_msg("hello"),
            make_assistant_with_tool_call("call_123", "cat"),
            make_tool_msg("call_123", "file content"),
        ];
        assert!(tail_needs_assistant(&messages));
    }

    #[test]
    fn test_tail_needs_assistant_ends_with_tool_from_server() {
        let messages = vec![
            make_user_msg("hello"),
            make_assistant_with_tool_call("srvtoolu_123", "web_search"),
            make_tool_msg("srvtoolu_123", "search results"),
        ];
        assert!(!tail_needs_assistant(&messages));
    }

    #[test]
    fn length_stop_with_tool_calls_does_not_request_compression() {
        let mut message = make_high_pressure_length_stop();
        message.tool_calls = make_assistant_with_tool_call("call_123", "cat").tool_calls;
        let messages = vec![make_user_msg("continue"), message.clone()];

        assert!(!is_high_pressure_length_stop(
            &message,
            &messages,
            100_000,
            false,
            refact_core::provider_types::ImageTokenMode::Provider
        ));
    }

    #[test]
    fn test_tail_needs_assistant_multiple_tool_calls_mixed() {
        let messages = vec![
            make_user_msg("hello"),
            ChatMessage {
                role: "assistant".to_string(),
                content: ChatContent::SimpleText("".to_string()),
                tool_calls: Some(vec![
                    ChatToolCall {
                        id: "call_123".to_string(),
                        index: Some(0),
                        function: ChatToolFunction {
                            name: "cat".to_string(),
                            arguments: "{}".to_string(),
                        },
                        tool_type: "function".to_string(),
                        extra_content: None,
                        started_at_ms: None,
                        completed_at_ms: None,
                    },
                    ChatToolCall {
                        id: "srvtoolu_456".to_string(),
                        index: Some(1),
                        function: ChatToolFunction {
                            name: "web_search".to_string(),
                            arguments: "{}".to_string(),
                        },
                        tool_type: "function".to_string(),
                        extra_content: None,
                        started_at_ms: None,
                        completed_at_ms: None,
                    },
                ]),
                ..Default::default()
            },
            make_tool_msg("call_123", "file content"),
            make_tool_msg("srvtoolu_456", "search results"),
        ];
        assert!(tail_needs_assistant(&messages));
    }

    #[test]
    fn test_tail_needs_assistant_only_server_tools() {
        let messages = vec![
            make_user_msg("hello"),
            ChatMessage {
                role: "assistant".to_string(),
                content: ChatContent::SimpleText("".to_string()),
                tool_calls: Some(vec![
                    ChatToolCall {
                        id: "srvtoolu_123".to_string(),
                        index: Some(0),
                        function: ChatToolFunction {
                            name: "web_search".to_string(),
                            arguments: "{}".to_string(),
                        },
                        tool_type: "function".to_string(),
                        extra_content: None,
                        started_at_ms: None,
                        completed_at_ms: None,
                    },
                    ChatToolCall {
                        id: "srvtoolu_456".to_string(),
                        index: Some(1),
                        function: ChatToolFunction {
                            name: "web_search".to_string(),
                            arguments: "{}".to_string(),
                        },
                        tool_type: "function".to_string(),
                        extra_content: None,
                        started_at_ms: None,
                        completed_at_ms: None,
                    },
                ]),
                ..Default::default()
            },
            make_tool_msg("srvtoolu_123", "search results 1"),
            make_tool_msg("srvtoolu_456", "search results 2"),
        ];
        assert!(!tail_needs_assistant(&messages));
    }

    async fn automatic_enrichment_fixture(warm: bool) -> (AppState, Arc<AMutex<ChatSession>>) {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        crate::privacy::reload_privacy(app.gcx.clone()).await.unwrap();
        let mut live = ChatSession::new(Uuid::new_v4().to_string());
        live.thread.mode = "agent".into();
        live.thread.model = instant_settings::install_test_send_caps(&app).await;
        live.thread.auto_enrichment_enabled = Some(true);
        live.thread.include_project_info = false;
        if warm {
            live.add_message(ChatMessage::new("system".into(), "Existing preamble".into()));
        }
        live.add_message(make_user_msg("Find related workspace knowledge"));
        let id = live.chat_id.clone();
        let session = Arc::new(AMutex::new(live));
        app.chat.sessions.write().await.insert(id, session.clone());
        (app, session)
    }

    fn automatic_enrichment_card() -> ChatMessage {
        let mut message = ChatMessage::new("context_file".into(), "Private fixture card".into());
        message.tool_call_id = "knowledge_enrichment".into();
        message.extra.insert(
            "knowledge_enrichment".into(),
            json!({"identity": "test-enrichment-card"}),
        );
        message
    }

    async fn prepare_with_knowledge_result(
        app: &AppState,
        session: &Arc<AMutex<ChatSession>>,
        result: impl std::future::Future<Output = Option<ChatMessage>> + Send + 'static,
    ) -> Option<AutomaticEnrichment> {
        KNOWLEDGE_LOOKUP_RESULT.scope(
            std::cell::RefCell::new(Some(Box::pin(result))),
            prepare_session_preamble_and_knowledge(app.clone(), session.clone()),
        ).await.unwrap_or_else(|refusal| panic!("{}", refusal.reason))
    }

    async fn assert_ready_automatic_enrichment(warm: bool) {
        let (app, session) = automatic_enrichment_fixture(warm).await;
        let (before, prompt_id) = {
            let live = session.lock().await;
            (live.trajectory_version, live.messages.last().unwrap().message_id.clone())
        };
        let enrichment = prepare_with_knowledge_result(&app, &session, async {
            Some(automatic_enrichment_card())
        }).await.expect("the prompt is eligible for knowledge");
        {
            let live = session.lock().await;
            assert_eq!(live.messages[0].role, "system");
            assert_eq!(live.messages.last().unwrap().message_id, prompt_id);
            if !warm {
                assert_ne!(live.trajectory_version, before, "the cold preamble changed the frontier");
            }
            assert!(!live.has_enrichment_identity("test-enrichment-card"));
        }

        // No test yield or join here: foreground preparation must give the worker
        // an opportunity before the exact delivery boundary used by generation.
        assert!(drain_generation_deliveries(&app, &session, None, Some(enrichment)).await);
        let live = session.lock().await;
        let active = refact_core::active_context::active_context(&live.messages).unwrap().messages;
        let prompt_index = active.iter().position(|message| message.message_id == prompt_id).unwrap();
        assert_eq!(
            enrichment_identity_from_context(&active[prompt_index + 1]).as_deref(),
            Some("test-enrichment-card"),
        );
        assert!(live.has_enrichment_identity("test-enrichment-card"));
        assert!(live.pending_deliveries.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn warm_automatic_enrichment_ready_at_generation_boundary() {
        assert_ready_automatic_enrichment(true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cold_automatic_enrichment_ready_at_generation_boundary() {
        assert_ready_automatic_enrichment(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_automatic_enrichment_is_ui_only_and_suppression_is_one_shot() {
        let (app, session) = automatic_enrichment_fixture(true).await;
        session.lock().await.suppress_auto_enrichment_for_next_turn = true;
        let lookup_started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let suppressed = KNOWLEDGE_LOOKUP_STARTED.scope(lookup_started.clone(),
            prepare_with_knowledge_result(&app, &session, async { Some(automatic_enrichment_card()) }),
        ).await;
        assert_eq!(lookup_started.load(Ordering::Relaxed), 0);
        assert!(!session.lock().await.suppress_auto_enrichment_for_next_turn);
        // The next prompt is eligible even if the suppressed turn never generates.
        drop(suppressed);
        session.lock().await.add_message(make_user_msg("Next prompt can enrich"));
        let (finish, pending) = tokio::sync::oneshot::channel();
        let enrichment = prepare_with_knowledge_result(&app, &session, async move {
            pending.await.ok()
        }).await.expect("one-shot suppression does not affect the next prompt");
        {
            let mut live = session.lock().await;
            live.turn_depth = 1;
        }
        tokio::select! {
            biased;
            drained = drain_generation_deliveries(&app, &session, None, Some(enrichment)) => {
                assert!(drained);
            },
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                panic!("generation waited for a blocked lookup");
            }
        }
        {
            let live = session.lock().await;
            assert_eq!(live.messages.last().unwrap().role, "user");
            assert!(live.pending_deliveries.is_empty());
        }
        finish.send(automatic_enrichment_card()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let mut live = session.lock().await;
                live.turn_depth = 0;
                live.drain_instant_enrichment(&app);
                if live.messages.last().unwrap().content.content_text_only()
                    == InstantEnrichmentResult::Knowledge.ui_summary()
                {
                    let summary = live.messages.last().unwrap();
                    assert!(refact_chat_api::diagnostics::is_never_model_visible(summary));
                    assert!(!live.has_enrichment_identity("test-enrichment-card"));
                    assert!(live.pending_deliveries.is_empty());
                    assert!(live.delivery_wake_sources.is_empty());
                    break;
                }
                drop(live);
                tokio::task::yield_now().await;
            }
        }).await.expect("the blocked lookup eventually publishes a passive summary");
    }

    async fn publish_unrelated_caps(app: &AppState) {
        let mut caps = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
        let unrelated = crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: "test/unrelated".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        caps.chat_models
            .insert("test/unrelated".into(), Arc::new(unrelated));
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ready_enrichment_survives_unrelated_caps_publication() {
        let (app, session) = automatic_enrichment_fixture(true).await;
        let enrichment = prepare_with_knowledge_result(&app, &session, async {
            Some(automatic_enrichment_card())
        })
        .await
        .expect("the prompt is eligible for knowledge");
        publish_unrelated_caps(&app).await;
        assert!(drain_generation_deliveries(&app, &session, None, Some(enrichment)).await);
        assert!(session
            .lock()
            .await
            .has_enrichment_identity("test-enrichment-card"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn late_enrichment_notice_survives_unrelated_caps_publication() {
        let (app, session) = automatic_enrichment_fixture(true).await;
        let (finish, pending) = tokio::sync::oneshot::channel();
        let enrichment =
            prepare_with_knowledge_result(&app, &session, async move { pending.await.ok() })
                .await
                .expect("the prompt is eligible for knowledge");
        session.lock().await.turn_depth = 1;
        tokio::select! {
            biased;
            drained = drain_generation_deliveries(&app, &session, None, Some(enrichment)) => {
                assert!(drained);
            },
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                panic!("generation waited for a blocked lookup");
            }
        }
        assert_eq!(session.lock().await.messages.last().unwrap().role, "user");
        publish_unrelated_caps(&app).await;
        finish.send(automatic_enrichment_card()).unwrap();
        let summary = InstantEnrichmentResult::Knowledge.ui_summary();
        let notices = |live: &ChatSession| {
            live.messages
                .iter()
                .filter(|m| m.content.content_text_only() == summary)
                .count()
        };
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                {
                    let mut live = session.lock().await;
                    live.turn_depth = 0;
                    live.drain_instant_enrichment(&app);
                    if notices(&live) > 0 {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("an unrelated caps publication dropped the late notice");
        let mut live = session.lock().await;
        live.drain_instant_enrichment(&app);
        assert_eq!(notices(&live), 1);
    }

    /// Holds the workspace-roots mutex and a privacy reader with a writer queued behind it,
    /// so any blocking read of either waits until both are released after `hold`.
    fn hold_committed_locks(
        app: &AppState,
        hold: std::time::Duration,
    ) -> std::thread::JoinHandle<()> {
        let policy = app.gcx.privacy_policy_load.clone();
        let roots = app.gcx.documents_state.workspace_folders.clone();
        let (held, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _roots = roots.lock().unwrap();
            let reader = policy.read().unwrap();
            std::thread::scope(|scope| {
                scope.spawn(|| drop(policy.write().unwrap()));
                // Where readers may overtake a queued writer, stop waiting for it to queue.
                let queued_by = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while policy.try_read().is_ok() && std::time::Instant::now() < queued_by {
                    std::thread::yield_now();
                }
                held.send(()).unwrap();
                std::thread::sleep(hold);
                drop(reader);
            });
        });
        held_rx.recv().unwrap();
        holder
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn held_workspace_and_policy_locks_do_not_stall_the_turn_boundary() {
        let (app, session) = automatic_enrichment_fixture(true).await;
        let hold = std::time::Duration::from_secs(2);
        let holder = hold_committed_locks(&app, hold);
        let started = std::time::Instant::now();
        let enrichment = KNOWLEDGE_LOOKUP_RESULT
            .scope(
                std::cell::RefCell::new(Some(Box::pin(async {
                    Some(automatic_enrichment_card())
                }))),
                prepare_automatic_enrichment(&app, &session, None, false, None),
            )
            .await;
        let sent = drain_generation_deliveries(&app, &session, None, enrichment).await;
        let elapsed = started.elapsed();
        tokio::task::spawn_blocking(move || holder.join().unwrap())
            .await
            .unwrap();
        assert!(sent);
        assert!(
            elapsed < hold / 2,
            "the turn boundary waited {elapsed:?} for held locks"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn held_client_state_hub_lock_does_not_stall_the_turn_boundary() {
        let (app, session) = automatic_enrichment_fixture(true).await;
        let hold = std::time::Duration::from_secs(2);
        let hub = app.gcx.client_state.clone();
        let (held, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _state = hub.hold_state_for_test();
            held.send(()).unwrap();
            std::thread::sleep(hold);
        });
        held_rx.recv().unwrap();
        let started = std::time::Instant::now();
        let enrichment = KNOWLEDGE_LOOKUP_RESULT
            .scope(
                std::cell::RefCell::new(Some(Box::pin(async {
                    Some(automatic_enrichment_card())
                }))),
                prepare_automatic_enrichment(&app, &session, None, false, None),
            )
            .await;
        // The ready card's lookup finishes before the boundary looks at it: on several workers
        // nothing else orders the two.
        let knowledge = enrichment
            .as_ref()
            .and_then(|enrichment| enrichment.knowledge.as_ref())
            .expect("the prompt is eligible for knowledge");
        tokio::time::timeout(std::time::Duration::from_millis(500), async {
            while !knowledge.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the ready knowledge lookup never finished");
        let sent = drain_generation_deliveries(&app, &session, None, enrichment).await;
        let elapsed = started.elapsed();
        tokio::task::spawn_blocking(move || holder.join().unwrap())
            .await
            .unwrap();
        assert!(sent);
        assert!(
            elapsed < hold / 2,
            "the turn boundary waited {elapsed:?} for the client-state hub lock"
        );
        assert!(session
            .lock()
            .await
            .has_enrichment_identity("test-enrichment-card"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ready_result_whose_deadline_passes_during_validation_is_dropped() {
        let (app, session) = automatic_enrichment_fixture(true).await;
        let mut enrichment = prepare_with_knowledge_result(&app, &session, async {
            Some(automatic_enrichment_card())
        })
        .await
        .expect("the prompt is eligible for knowledge");
        let lifetime = std::time::Duration::from_millis(100);
        enrichment.expires = tokio::time::Instant::now() + lifetime;
        let slow: Arc<dyn Fn() + Send + Sync> = Arc::new(move || std::thread::sleep(2 * lifetime));
        let boundary = drain_generation_deliveries(&app, &session, None, Some(enrichment));
        assert!(
            instant_enrichment::VALIDATION_HOOK
                .scope(slow, boundary)
                .await
        );
        assert!(
            !session
                .lock()
                .await
                .has_enrichment_identity("test-enrichment-card"),
            "a result past its deadline was inserted"
        );
    }

    async fn install_destination_caps(
        gcx: &Arc<crate::global_context::GlobalContext>,
        default: &str,
    ) {
        let mut caps = crate::caps::CodeAssistantCaps::default();
        for id in ["x/default", "y/b"] {
            caps.chat_models.insert(
                id.into(),
                Arc::new(crate::caps::ChatModelRecord {
                    base: crate::caps::BaseModelRecord {
                        id: id.into(),
                        n_ctx: 200_000,
                        ..Default::default()
                    },
                    supports_tools: true,
                    supports_agent: true,
                    ..Default::default()
                }),
            );
        }
        caps.defaults.chat_default_model = default.into();
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        crate::global_context::tests::install_stamped_caps(gcx, Arc::new(caps), now).await;
    }

    /// A chat on the default model alias with a peer in its project, so its turn has a capsule.
    async fn work_capsule_fixture(
        model_override: Option<&str>,
    ) -> (AppState, tempfile::TempDir, Arc<AMutex<ChatSession>>) {
        let dir = tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        install_destination_caps(&gcx, "x/default").await;
        let app = AppState::from_gcx(gcx).await;
        crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
        let chat_id = format!("capsule-destination-{}", Uuid::new_v4());
        let mut caller = ChatSession::new(chat_id.clone());
        caller.thread.model = String::new();
        caller.thread.mode = "agent".into();
        caller.work_project_root = Some(dir.path().into());
        caller.active_command.model_override = model_override.map(str::to_owned);
        caller.add_message(make_user_msg("Coordinate with the peer"));
        let caller = Arc::new(AMutex::new(caller));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id, caller.clone());
        let mut peer = ChatSession::new(format!("capsule-destination-peer-{}", Uuid::new_v4()));
        peer.work_project_root = Some(dir.path().into());
        peer.thread.title = "Permitted peer".into();
        let peer_id = peer.chat_id.clone();
        app.chat
            .sessions
            .write()
            .await
            .insert(peer_id, Arc::new(AMutex::new(peer)));
        (app, dir, caller)
    }

    async fn sent_capsule(session: &Arc<AMutex<ChatSession>>) -> bool {
        session.lock().await.messages.iter().any(|message| {
            message
                .extra
                .contains_key(crate::coordination::capsule::CAPSULE_MARKER_KEY)
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(runtime_settings)]
    async fn work_capsule_cleared_for_another_destination_is_not_sent() {
        for (model_override, move_default, sent) in
            [(None, false, true), (Some("y/b"), true, false)]
        {
            let (app, _dir, session) = work_capsule_fixture(model_override).await;
            let done = Arc::new(tokio::sync::Notify::new());
            let enrichment = WORK_LOOKUP_DONE
                .scope(
                    done.clone(),
                    prepare_automatic_enrichment(&app, &session, None, true, None),
                )
                .await
                .expect("the turn has work-context input");
            // The lookup cleared its capsule while the default alias resolved to provider x.
            done.notified().await;
            if move_default {
                // The default now resolves to provider y, where the override lives.
                install_destination_caps(&app.gcx, "y/b").await;
            }
            assert!(drain_generation_deliveries(&app, &session, None, Some(enrichment)).await);
            assert_eq!(
                sent_capsule(&session).await,
                sent,
                "override {model_override:?}: a capsule cleared for x reached another destination"
            );
        }
    }

    #[tokio::test]
    async fn turn_release_shows_a_pinned_prompts_passive_result() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut live = ChatSession::new(Uuid::new_v4().to_string());
        live.thread.mode = "agent".into();
        live.thread.model = instant_settings::install_test_send_caps(&app).await;
        live.thread.auto_enrichment_enabled = Some(false);
        let mut pinned = live.thread.clone();
        pinned.auto_enrichment_enabled = Some(true);
        live.settings.get_mut().unwrap().turn_settings =
            Some(Arc::new(instant_settings::PinnedOrdinary::capture(&pinned)));
        live.add_message(make_user_msg("Find related workspace knowledge"));
        let session = Arc::new(AMutex::new(live));
        let mut turn = TurnDepthGuard::enter(app.clone(), session.clone())
            .await
            .expect("the chat has no runner");
        {
            let mut live = session.lock().await;
            let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
            live.add_message(ChatMessage::new("assistant".into(), "answered".into()));
            let deadline = tokio::time::Instant::now() + instant_enrichment::LOOKUP_LIFETIME;
            let result = InstantEnrichmentResult::Knowledge;
            assert!(
                !live.accept_instant_enrichment(&app, &ticket, deadline, result),
                "a running turn keeps the result queued"
            );
        }
        turn.release().await;
        let live = session.lock().await;
        assert_eq!(
            live.messages.last().unwrap().content.content_text_only(),
            InstantEnrichmentResult::Knowledge.ui_summary(),
            "ending the turn's pin discarded its prompt's passive result"
        );
    }

    #[tokio::test]
    async fn a_lookup_that_finishes_after_its_pinned_turn_still_shows_once() {
        for deny in [false, true] {
            let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
            let mut live = ChatSession::new(Uuid::new_v4().to_string());
            live.thread.mode = "agent".into();
            live.thread.model = instant_settings::install_test_send_caps(&app).await;
            live.thread.auto_enrichment_enabled = Some(false);
            let mut pinned = live.thread.clone();
            pinned.auto_enrichment_enabled = Some(true);
            live.settings.get_mut().unwrap().turn_settings =
                Some(Arc::new(instant_settings::PinnedOrdinary::capture(&pinned)));
            live.add_message(make_user_msg("Find related workspace knowledge"));
            let session = Arc::new(AMutex::new(live));
            let mut turn = TurnDepthGuard::enter(app.clone(), session.clone())
                .await
                .expect("the chat has no runner");
            let ticket = InstantEnrichmentTicket::capture(&app, &*session.lock().await).unwrap();
            let expires = tokio::time::Instant::now() + instant_enrichment::LOOKUP_LIFETIME;
            let (finish, found) = tokio::sync::oneshot::channel();
            let lookup = instant_enrichment::spawn_lookup(
                &app.gcx.enrichment_cache.lookups,
                expires,
                async move { found.await.ok() },
            )
            .expect("a lookup slot is free");
            let delivered = instant_enrichment::deliver_late(
                app.clone(),
                &session,
                ticket,
                lookup,
                expires,
                |_: &str| Some(InstantEnrichmentResult::Knowledge),
            );
            session
                .lock()
                .await
                .add_message(ChatMessage::new("assistant".into(), "answered".into()));
            // The turn ends and its pinned settings with it; then the lookup finishes.
            turn.release().await;
            if deny {
                tokio::fs::write(
                    app.gcx.config_dir.join("privacy.yaml"),
                    "blocked: [unclosed\n",
                )
                .await
                .unwrap();
                crate::privacy::reload_privacy(app.gcx.clone()).await.unwrap();
            }
            finish.send("found").unwrap();
            delivered.await.unwrap();
            let summary = InstantEnrichmentResult::Knowledge.ui_summary();
            let shown = session
                .lock()
                .await
                .messages
                .iter()
                .filter(|message| message.content.content_text_only() == summary)
                .count();
            assert_eq!(shown, usize::from(!deny), "policy denied: {deny}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enrichment_is_dropped_when_the_dispatch_destination_differs() {
        for (model_override, kept) in [("other/model", false), ("test/sibling", true)] {
            let (app, session) = automatic_enrichment_fixture(true).await;
            // The command's override is in place when the turn prepares its enrichment.
            session.lock().await.active_command.model_override = Some(model_override.into());
            let enrichment = prepare_with_knowledge_result(&app, &session, async {
                Some(automatic_enrichment_card())
            })
            .await
            .expect("the prompt is eligible for knowledge");
            assert!(drain_generation_deliveries(&app, &session, None, Some(enrichment)).await);
            let inserted = session
                .lock()
                .await
                .has_enrichment_identity("test-enrichment-card");
            assert_eq!(inserted, kept, "override {model_override}");
        }
    }

    #[tokio::test]
    async fn first_send_auto_enrichment_survives_versioned_disable_before_preparation() {
        use crate::chat::handlers::{handle_v1_chat_command, instant_settings};
        use axum::{
            extract::{Path, State},
            http::StatusCode,
        };

        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let model = instant_settings::install_test_send_caps(&app).await;
        let chat_id = uuid::Uuid::new_v4().to_string();
        let mut session = ChatSession::new(chat_id.clone());
        session.thread.model = model;
        session.thread.mode = "agent".into();
        assert!(is_agentic_mode_id(&session.thread.mode));
        session.thread.auto_enrichment_enabled = Some(true);
        session
            .queue_processor_running
            .store(true, Ordering::SeqCst);
        let session = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        let command = |body| {
            handle_v1_chat_command(
                State(app.clone()),
                Path(chat_id.clone()),
                serde_json::to_vec(&body).unwrap().into(),
            )
        };
        let prepare_send = |request_id: &'static str| {
            let (session, command) = (&session, &command);
            async move {
                assert_eq!(
                    command(serde_json::json!({
                "type":"user_message", "client_request_id":request_id,
                "content":"Implement the workspace enrichment regression"
                    }))
                    .await
                    .unwrap()
                    .status(),
                    StatusCode::ACCEPTED
                );
            let mut live = session.lock().await;
            let request = live.command_queue.pop_front().unwrap();
            assert_eq!(request.client_request_id, request_id);
            let settings = live.settings.get_mut().unwrap();
            settings.claim_queued(&request_id);
            let pin = settings.take_preparing(&request_id).unwrap();
                live.add_message(ChatMessage::new(
                    "user".into(),
                    format!("Prepare enrichment for {request_id}"),
                ));
            live.attach_send_dispatch(pin);
            }
        };
        prepare_send("first-send").await;
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        KNOWLEDGE_LOOKUP_STARTED
            .scope(started.clone(), async {
            let mut prepare = Box::pin(KNOWLEDGE_PREPARATION_GATE.scope(
                (entered.clone(), release.clone()), prepare_automatic_enrichment(&app, &session, None, false, None),
            ));
            assert!(futures::poll!(prepare.as_mut()).is_pending());
            entered.notified().await;
            let (revision, ticket, captured_turn) = {
                let live = session.lock().await;
                (
                    live.settings_revision(),
                    InstantEnrichmentTicket::capture(&app, &live).unwrap(),
                    capture_knowledge_input(&live).unwrap().0,
                )
            };
            assert_eq!(command(serde_json::json!({
                "type":"set_params_versioned", "client_request_id":"gui-first-send-flip",
                "mutation":{"expected_revision":revision, "mutation_id":uuid::Uuid::new_v4(),
                    "patch":{"auto_enrichment_enabled":false}}
            })).await.unwrap().status(), StatusCode::OK);
            {
                let live = session.lock().await;
                assert_eq!(live.thread.auto_enrichment_enabled, Some(false));
                assert!(ticket.is_current(&app, &live));
                    assert!(
                        enrichment_insertion_index(&live, &captured_turn, Some("fixture"))
                            .is_some()
                    );
            }
            release.notify_one();
            prepare.await;
                assert_eq!(
                    started.load(Ordering::Relaxed),
                    1,
                    "the first Send's lookup was suppressed"
                );

            prepare_send("next-send").await;
            prepare_automatic_enrichment(&app, &session, None, false, None).await;
            assert_eq!(started.load(Ordering::Relaxed), 1, "the later Send must not start another lookup");
        }).await;
    }

    #[tokio::test]
    async fn priority_question_response_yields_before_next_generation() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let session = Arc::new(AMutex::new(ChatSession::new("question-boundary".into())));
        {
            let mut locked = session.lock().await;
            locked.set_runtime_state(SessionState::ExecutingTools, None);
            locked.messages = vec![make_assistant_with_tool_call("work", "cat")];
            assert_eq!(
                locked.enqueue_command(crate::chat::types::CommandRequest {
                    native_approval_guard: None,
                    supervision_guard: None,
                    client_request_id: "answer".into(),
                    priority: true,
                    command: crate::chat::types::ChatCommand::AnswerQuestions {
                        tool_call_id: "question".into(),
                        answers: vec![],
                        asked_at_ms: None,
                    },
                }),
                crate::chat::types::EnqueueCommandOutcome::Accepted
            );
            assert!(!locked.abort_flag.load(Ordering::SeqCst));
            assert!(!locked.yield_to_queued_commands_at_boundary());
            locked.messages.push(make_tool_msg("work", "finished"));
        }
        assert!(matches!(
            start_generation_iteration(&app, &session, &app.gcx, None, false, None, None, None).await,
            GenerationAttemptStart::Stop
        ));
        let mut locked = session.lock().await;
        assert_eq!(locked.runtime.state, SessionState::Idle);
        assert_eq!(locked.command_queue[0].client_request_id, "answer");
        assert_eq!(locked.messages[1].content.content_text_only(), "finished");
        assert!(locked.draft_message.is_none());
        locked.command_queue.clear();
        assert!(!locked.yield_to_queued_commands_at_boundary());
        locked.set_runtime_state(SessionState::Generating, None);
        assert_eq!(
            locked.enqueue_command(crate::chat::types::CommandRequest {
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: "late-answer".into(),
                priority: true,
                command: crate::chat::types::ChatCommand::AnswerQuestions {
                    tool_call_id: "late-question".into(),
                    answers: vec![],
                    asked_at_ms: None,
                },
            }),
            crate::chat::types::EnqueueCommandOutcome::Accepted
        );
        assert!(locked.start_stream().is_none());
        assert_eq!(locked.runtime.state, SessionState::Idle);
        assert_eq!(locked.command_queue[0].client_request_id, "late-answer");
        assert!(locked.draft_message.is_none());
    }

    #[test]
    fn test_does_not_downgrade_tool_calls_finish_reason_when_tool_calls_exist() {
        let mut result = ChoiceFinal {
            finish_reason: Some("tool_calls".to_string()),
            tool_calls_raw: vec![json!({
                "type": "function",
                "id": "call_123",
                "function": {
                    "name": "shell",
                    "arguments": "{}"
                }
            })],
            ..Default::default()
        };

        maybe_downgrade_bogus_tool_calls_finish_reason(&mut result, "test");

        assert_eq!(result.finish_reason.as_deref(), Some("tool_calls"));
        assert!(!result.extra.contains_key("_tool_call_guard"));
    }

    #[test]
    fn delta_batch_preserves_text_order_and_flushes_control_events() {
        let batches = batch_stream_delta_ops(vec![
            DeltaOp::AppendContent {
                text: "hel".to_string(),
            },
            DeltaOp::AppendContent {
                text: "lo".to_string(),
            },
            DeltaOp::AppendReasoning {
                text: "think".to_string(),
            },
            DeltaOp::SetToolCalls {
                tool_calls: vec![json!({"id": "tool-1"})],
            },
            DeltaOp::AppendContent {
                text: "after".to_string(),
            },
        ]);

        assert_eq!(batches.len(), 3);
        assert!(matches!(
            batches[0].as_slice(),
            [
                DeltaOp::AppendContent { text },
                DeltaOp::AppendReasoning { text: reasoning },
            ] if text == "hello" && reasoning == "think"
        ));
        assert!(matches!(
            batches[1].as_slice(),
            [DeltaOp::SetToolCalls { .. }]
        ));
        assert!(matches!(
            batches[2].as_slice(),
            [DeltaOp::AppendContent { text }] if text == "after"
        ));
    }

    #[test]
    fn delta_batch_coalesces_adjacent_tool_snapshots_without_crossing_other_ops() {
        let tool_op = |n| DeltaOp::SetToolCalls {
            tool_calls: vec![json!({"arguments": "x".repeat(n)})],
        };
        let mut ops: Vec<_> = (1..=500).map(tool_op).collect();
        ops.push(DeltaOp::AppendContent {
            text: "boundary".into(),
        });
        ops.extend((501..=1000).map(tool_op));
        let batches = batch_stream_delta_ops(ops);
        assert_eq!(batches.len(), 3);
        assert!(
            matches!(&batches[0][..], [DeltaOp::SetToolCalls { tool_calls }] if tool_calls[0]["arguments"] == "x".repeat(500))
        );
        assert!(matches!(&batches[1][..], [DeltaOp::AppendContent { text }] if text == "boundary"));
        assert!(
            matches!(&batches[2][..], [DeltaOp::SetToolCalls { tool_calls }] if tool_calls[0]["arguments"] == "x".repeat(1000))
        );
    }

    #[test]
    fn delta_batch_caps_large_utf8_content_without_breaking_text() {
        let text = "😀".repeat((MAX_DELTA_TEXT_BYTES / 4) + 2);
        let batches = batch_stream_delta_ops(vec![DeltaOp::AppendContent {
            text: text.clone(),
        }]);
        let chunks = batches
            .into_iter()
            .flatten()
            .filter_map(|op| match op {
                DeltaOp::AppendContent {
                    text,
                } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert!(chunks.len() > 1);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.len() <= MAX_DELTA_TEXT_BYTES));
        assert_eq!(chunks.concat(), text);
    }

    fn length_stop_marker_msg() -> ChatMessage {
        length_stop_continue_instruction(LengthStopKind::PartialOutput)
    }

    #[test]
    fn length_stop_kind_classifies_empty_and_partial() {
        assert_eq!(
            length_stop_kind(&make_reasoning_token_limit_msg()),
            Some(LengthStopKind::EmptyOutput)
        );

        let mut partial = make_reasoning_token_limit_msg();
        partial.content = ChatContent::SimpleText("a long partial answer that was cut".repeat(4));
        assert_eq!(
            length_stop_kind(&partial),
            Some(LengthStopKind::PartialOutput)
        );

        let mut with_tools = make_reasoning_token_limit_msg();
        with_tools.tool_calls = make_assistant_with_tool_call("call_1", "cat").tool_calls;
        assert_eq!(length_stop_kind(&with_tools), None);

        let mut normal_finish = make_reasoning_token_limit_msg();
        normal_finish.finish_reason = Some("stop".to_string());
        assert_eq!(length_stop_kind(&normal_finish), None);

        let mut context_stop = make_reasoning_token_limit_msg();
        context_stop.finish_reason = Some("context_length_exceeded".to_string());
        assert_eq!(length_stop_kind(&context_stop), None);

        assert_eq!(length_stop_kind(&make_user_msg("hi")), None);
    }

    #[tokio::test]
    async fn empty_length_stop_low_pressure_retries_with_boost_and_marker() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut session = ChatSession::new("length-stop-retry".to_string());
        let mut stopped = make_low_pressure_length_stop();
        stopped.message_id = "empty-stop".into();
        session.messages = vec![make_user_msg("continue"), stopped];
        session.thread.sent_provider_history = Some(refact_chat_api::SentProviderHistory {
            route: "route".into(),
            len: 1,
            digest: "digest".into(),
            conversation_digest: None,
            terminal_without_tools: false,
            image_projection_start: None,
        });
        let before = serde_json::to_value(&session.messages).unwrap();
        let thread = session.thread.clone();
        let session_arc = Arc::new(AMutex::new(session));

        assert!(
            maybe_recover_after_length_stop(
                gcx,
                &session_arc,
                &thread,
                Some(100_000),
                refact_core::provider_types::ImageTokenMode::Provider,
            )
            .await
        );

        let session = session_arc.lock().await;
        assert_eq!(
            session.pending_max_new_tokens_boost,
            Some(LENGTH_STOP_BOOSTED_MAX_NEW_TOKENS)
        );
        assert_eq!(
            serde_json::to_value(&session.messages[..2]).unwrap(),
            before
        );
        assert_eq!(
            session.thread.sent_provider_history,
            thread.sent_provider_history
        );
        let markers = session
            .messages
            .iter()
            .filter(|message| {
                message.role == "cd_instruction"
                    && message.tool_call_id == LENGTH_STOP_CONTINUE_MARKER
            })
            .count();
        assert_eq!(markers, 1);
    }

    #[tokio::test]
    async fn length_stop_recovery_preserves_legacy_budget_history_but_suppresses_it_on_wire() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut session = ChatSession::new("length-stop-trailing-budget".to_string());
        session.messages = vec![make_user_msg("continue"), make_low_pressure_length_stop()];
        session.add_message(ChatMessage {
            role: "cd_instruction".to_string(),
            tool_call_id: "token_budget_info".to_string(),
            content: ChatContent::SimpleText("budget".to_string()),
            ..Default::default()
        });
        let stored_notice = serde_json::to_value(&session.messages[2]).unwrap();
        let thread = session.thread.clone();
        let session_arc = Arc::new(AMutex::new(session));

        assert!(
            maybe_recover_after_length_stop(
                gcx,
                &session_arc,
                &thread,
                Some(100_000),
                refact_core::provider_types::ImageTokenMode::Provider,
            )
            .await
        );

        let session = session_arc.lock().await;
        assert_eq!(
            serde_json::to_value(&session.messages[2]).unwrap(),
            stored_notice
        );
        assert_eq!(
            session.pending_max_new_tokens_boost,
            Some(LENGTH_STOP_BOOSTED_MAX_NEW_TOKENS)
        );
        let wire = crate::chat::linearize::apply_summarization_linearize(session.messages.clone())
            .unwrap();
        assert!(!wire
            .iter()
            .any(|message| message.tool_call_id == "token_budget_info"));
        assert_eq!(wire.len(), 3);
        assert_eq!(
            session
                .messages
                .last()
                .map(|message| message.tool_call_id.clone()),
            Some(LENGTH_STOP_CONTINUE_MARKER.to_string())
        );
    }

    #[tokio::test]
    async fn partial_length_stop_keeps_message_and_appends_continue_marker() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut session = ChatSession::new("length-stop-partial".to_string());
        let mut partial = make_low_pressure_length_stop();
        partial.content = ChatContent::SimpleText("partial answer cut mid-".repeat(8));
        let partial_text = partial.content.content_text_only();
        session.messages = vec![make_user_msg("continue"), partial];
        let thread = session.thread.clone();
        let session_arc = Arc::new(AMutex::new(session));

        assert!(
            maybe_recover_after_length_stop(
                gcx,
                &session_arc,
                &thread,
                Some(100_000),
                refact_core::provider_types::ImageTokenMode::Provider,
            )
            .await
        );

        let session = session_arc.lock().await;
        assert!(session
            .messages
            .iter()
            .any(|message| message.content.content_text_only() == partial_text));
        assert_eq!(
            session
                .messages
                .last()
                .map(|message| message.tool_call_id.clone()),
            Some(LENGTH_STOP_CONTINUE_MARKER.to_string())
        );
    }

    #[tokio::test]
    async fn length_stop_recovery_exhausts_after_max_attempts_with_visible_notice() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut session = ChatSession::new("length-stop-exhausted".to_string());
        session.messages = vec![make_user_msg("continue")];
        for _ in 0..MAX_LENGTH_STOP_RECOVERY_ATTEMPTS {
            session.messages.push(length_stop_marker_msg());
        }
        session.messages.push(make_low_pressure_length_stop());
        let thread = session.thread.clone();
        let session_arc = Arc::new(AMutex::new(session));

        assert!(
            !maybe_recover_after_length_stop(
                gcx,
                &session_arc,
                &thread,
                Some(100_000),
                refact_core::provider_types::ImageTokenMode::Provider,
            )
            .await
        );

        let session = session_arc.lock().await;
        let last = session.messages.last().unwrap();
        assert_eq!(last.role, "error");
        assert!(crate::chat::diagnostics::is_ui_only_message(last));
        assert!(last
            .content
            .content_text_only()
            .contains("output token limit"));
    }

    #[tokio::test]
    async fn partial_length_stop_with_user_max_tokens_is_not_retried() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut session = ChatSession::new("length-stop-user-cap".to_string());
        let mut partial = make_low_pressure_length_stop();
        partial.content = ChatContent::SimpleText("partial answer".repeat(8));
        session.messages = vec![make_user_msg("continue"), partial];
        session.thread.max_tokens = Some(512);
        let thread = session.thread.clone();
        let before_len = session.messages.len();
        let session_arc = Arc::new(AMutex::new(session));

        assert!(
            !maybe_recover_after_length_stop(
                gcx,
                &session_arc,
                &thread,
                Some(100_000),
                refact_core::provider_types::ImageTokenMode::Provider,
            )
            .await
        );

        let session = session_arc.lock().await;
        assert_eq!(session.messages.len(), before_len);
        assert!(session.pending_max_new_tokens_boost.is_none());
    }
}
