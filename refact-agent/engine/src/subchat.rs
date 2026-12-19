use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{Mutex as AMutex, mpsc};
use serde_json::{json, Value};
use tracing::{info, warn};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::caps::{resolve_chat_model, resolve_model};
use crate::tools::tools_description::ToolDesc;
use crate::tools::tools_list::get_available_tools;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{
    ChatContent, ChatMeta, SamplingParameters, ChatMessage, ChatUsage, ReasoningEffort,
    ChatModelType, SubchatParameters, ContextFile,
};
use crate::global_context::{GlobalContext, try_load_caps_quickly_if_not_present};
use crate::scratchpad_abstract::HasTokenizerAndEot;
use crate::chat::prepare::{prepare_chat_passthrough, ChatPrepareOptions, PrepareOutcome};
use crate::chat::internal_roles::{event, EventSubkind};
use crate::llm::params::CacheControl;
use crate::chat::stream_core::{
    run_subchat_llm_stream, GovernedRequest, RunnerHistory, StreamRunParams, ChoiceFinal,
    StreamCollector, LlmStreamError, clear_unbound_openai_codex_websocket_session,
};
use crate::chat::diagnostics::{make_ui_only_error_message, safe_provider_error_diagnostic};
use crate::chat::retry_policy::{classify_llm_error_for_retry, sleep_or_abort};
use refact_chat_api::diagnostics::{append_error_message_deduped, is_never_model_visible};
use refact_chat_api::internal_roles::ERROR_ROLE;
use crate::chat::tools::{execute_tools, ExecuteToolsOptions};
use crate::chat::types::{ChatSession, TaskMeta, ThreadParams};
use crate::worktrees::types::WorktreeMeta;
use crate::chat::trajectory_ops::sanitize_messages_for_new_thread;
use crate::stats::event::{canonicalize_mode_for_stats, split_model_provider, LlmCallEvent};
use crate::worktrees::service::{RunnerCheckoutCustody, WorktreeService};
use crate::worktrees::types::WorktreeReference;

pub(crate) mod background_budget;

const MAX_CONTEXT_LIMIT_COMPACT_ATTEMPTS: usize = 1;
pub const AUXILIARY_TEXT_STEPS: usize = 2;
const MAX_EMPTY_CHOICE_RETRIES: usize = 2;
const OUTPUT_LIMIT_ERROR_PREFIX: &str = "output limit reached with no visible content";
const EMPTY_CHOICE_ERROR_PREFIX: &str = "subchat produced no visible content";
const PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS: usize = 2_000;
const PARENT_COMPACTION_DIAGNOSTIC_REDACTION_LOOKAHEAD_CHARS: usize = 512;
const PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED: &str = "\n...[truncated]";
const PARTIAL_OUTPUT_STREAM_ERROR: &str =
    "Stream interrupted after partial output. Review it, then retry or continue manually.";
#[cfg(test)]
pub(crate) const GUARDED_REPORT_INSTRUCTION: &str = "Guarded file contents may be used to complete the task, but do not quote or reproduce them verbatim in the final report.";

fn partial_output_stream_error_message(original: &str) -> String {
    format!(
        "{} Original error: {}",
        PARTIAL_OUTPUT_STREAM_ERROR,
        safe_provider_error_diagnostic(original),
    )
}

/// A subchat failure that must not cause an enclosing workflow to send another prompt.
pub(crate) fn terminal_provider_delivery_failure(message: &str) -> bool {
    message == crate::chat::stream_core::DELIVERY_UNKNOWN
        || message.starts_with(PARTIAL_OUTPUT_STREAM_ERROR)
        || crate::chat::stream_core::terminal_reconstruction_refusal(message)
}

fn should_compact_context_limit_error(
    error: &str,
    attempts: usize,
    abort_flag: &Option<Arc<AtomicBool>>,
) -> bool {
    !error.starts_with(PARTIAL_OUTPUT_STREAM_ERROR)
        && classify_llm_error_for_retry(error).is_context_limit()
        && attempts < MAX_CONTEXT_LIMIT_COMPACT_ATTEMPTS
        && !is_aborted(abort_flag)
}

fn validate_refusal_reply(
    config: &SubchatConfig,
    messages: &[ChatMessage],
    terminal: bool,
) -> Result<(), String> {
    if config.tool_name != "refusal_followup" {
        return Ok(());
    }
    let message = messages
        .last()
        .ok_or("Refusal acknowledgement has no reply")?;
    let valid_reply = match message.tool_calls.as_deref().unwrap_or_default() {
        [] => matches!(&message.content, ChatContent::SimpleText(text) if !text.trim().is_empty()),
        calls => !terminal && calls.iter().all(|call| call.function.name == "python"),
    };
    if !matches!(config.tools, ToolsPolicy::None)
        || config.max_steps != AUXILIARY_TEXT_STEPS
        || config.stateful
        || message.role != "assistant"
        || !valid_reply
    {
        return Err("Refusal acknowledgement must end with a nonempty text reply and may only use pure Python before it".into());
    }
    Ok(())
}

fn subchat_retries_allowed(config: &SubchatConfig) -> bool {
    !matches!(
        config.tool_name.as_str(),
        "mode_transition" | "refusal_followup"
    ) && !matches!(config.tools, ToolsPolicy::Supervised { .. })
}

fn append_runner_deliveries(
    messages: &mut Vec<ChatMessage>,
    deliveries: Vec<refact_chat_api::PendingDelivery>,
) -> bool {
    let mut wake = false;
    for delivery in deliveries {
        if messages.iter().any(|message| {
            refact_core::chat_types::delivery_id_of_message(message) == Some(delivery.id.as_str())
        }) {
            continue;
        }
        wake |= delivery.wake;
        if delivery.push == refact_chat_api::PushMode::Preempt {
            messages.push(event(
                EventSubkind::CancellationNote,
                "runner",
                json!({"source": delivery.source, "delivery_id": delivery.id}),
                format!("The current response was interrupted by {}. Follow the delivered instructions below.", delivery.source),
            ));
        }
        messages.extend(crate::chat::delivery::delivery_tail(&delivery));
    }
    wake
}

pub(crate) async fn append_authorized_runner_batch(
    app: &AppState,
    agent_id: &str,
    chat_id: &str,
    lease: Option<&str>,
    session: Option<(&Arc<AMutex<ChatSession>>, &ChatSession)>,
    idle: bool,
    finish: bool,
    messages: &mut Vec<ChatMessage>,
) -> Result<bool, String> {
    let incarnation = match lease {
        Some(lease) => {
            let (owner, state) = session.ok_or("Runner session is no longer available")?;
            if state.closed
                || !state.runner_owned_by(Some(lease))
                || !app.chat.sessions.is_committed_owner(chat_id, owner)
            {
                return Err("Runner no longer owns the current session".into());
            }
            Some(state.delivery_save_id)
        }
        None => None,
    };
    crate::agents::delivery::apply_authorized_for_session(
        app,
        agent_id,
        idle,
        finish,
        incarnation,
        |deliveries| {
            let _owner = if incarnation.is_some() {
                let (owner, _) = session.ok_or("Runner session is no longer available")?;
                Some(
                    app.chat
                        .sessions
                        .owner_guard(chat_id)
                        .filter(|guard| guard.is_owner(owner))
                        .ok_or("Runner no longer owns the current session")?,
                )
            } else {
                None
            };
            Ok(append_runner_deliveries(messages, deliveries))
        },
    )
    .await
}

fn runner_tool_window_closed(messages: &[ChatMessage]) -> bool {
    crate::chat::delivery::pending_tool_call_ids(messages, 0).is_empty()
}

/// Collaboration context for background agents and thread forks, appended at
/// a model boundary whose tool window is closed: bounded notices (reactions,
/// work updates) and mail addressed to a fork participant. They are context
/// for the turn that is about to run, never a prompt or wake of their own.
async fn append_boundary_notices(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    messages: &mut Vec<ChatMessage>,
) {
    let (app, chat_id) = {
        let context = ccx.lock().await;
        (context.app.clone(), context.chat_id.clone())
    };
    let fork = crate::chat::collaboration::runner::is_fork(&chat_id);
    if (!fork && config.background_agent_id.is_none()) || !runner_tool_window_closed(messages) {
        return;
    }
    messages.extend(
        crate::chat::collaboration::notices::boundary_messages(&app, &chat_id, &config.model).await,
    );
    if fork {
        messages.extend(crate::chat::collaboration::runner::boundary_inbox(
            &app, &chat_id,
        ));
    }
}

async fn import_runner_local_deliveries(
    app: &AppState,
    agent_id: &str,
    chat_id: &str,
    lease: Option<&str>,
    messages: &[ChatMessage],
) {
    let projected = match refact_core::active_context::active_context(messages) {
        Ok(view) => view.messages,
        Err(error) => {
            warn!(%chat_id, %error, "Cannot import deliveries into unavailable active context");
            return;
        }
    };
    if !runner_tool_window_closed(&projected) {
        return;
    }
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    let Some(session) = session else {
        return;
    };
    // The chat's lock is held across each move (the agent's durable enqueue and
    // the removal of the chat's copy), so no cancellation or claim of the chat
    // comes between the two.
    let mut live = session.lock().await;
    if live.closed || lease.is_some_and(|lease| !live.runner_owned_by(Some(lease))) {
        return;
    }
    let deliveries = live.pending_deliveries.clone();
    #[cfg(any(test, feature = "test-support"))]
    crate::chat::test_gates::pass("runner_import", chat_id).await;
    for mut delivery in deliveries {
        // A tool job's envelope carries a reference, not its result: the runner
        // resolves it through the audited landing instead (see
        // `land_deferred_jobs_for_runner`); importing it would lose the result.
        if delivery.deferred_job.is_some() {
            continue;
        }
        if let Some(tool_id) = delivery.after_tool_call_id.as_deref() {
            let ready = projected.iter().enumerate().any(|(index, message)| {
                message.role == "assistant"
                    && message.tool_calls.as_ref().is_some_and(|calls| {
                        calls.iter().any(|call| {
                            (tool_id.is_empty() || call.id == tool_id)
                                && projected[index + 1..].iter().any(|result| {
                                    result.role == "tool" && result.tool_call_id == call.id
                                })
                        })
                    })
            });
            if !ready {
                continue;
            }
        }
        delivery.after_tool_call_id = None;
        let id = delivery.id.clone();
        match app.agents.enqueue_delivery(agent_id, delivery).await {
            // Queued, or known to the agent's queue already (moved before,
            // cancelled, delivered): the chat's copy is never input again.
            Ok(_) => {
                live.take_transferred_delivery(&id);
            }
            Err(error) => warn!(%agent_id, %id, %error, "Failed to import runner local delivery"),
        }
    }
}

pub(crate) async fn drain_background_agent_inbox(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    messages: &mut Vec<ChatMessage>,
) {
    if !runner_tool_window_closed(messages) {
        return;
    }
    let (app, agent_id, chat_id, model, runner_lease) = {
        let ccx = ccx.lock().await;
        (
            ccx.app.clone(),
            ccx.background_agent_id.clone(),
            ccx.chat_id.clone(),
            ccx.current_model.clone(),
            ccx.runner_delivery_lease.clone(),
        )
    };
    let Some(agent_id) = agent_id else {
        return;
    };
    import_runner_local_deliveries(&app, &agent_id, &chat_id, runner_lease.as_deref(), messages)
        .await;
    {
        let session_arc = app.chat.sessions.read().await.get(&chat_id).cloned();
        // Tool-job results that reached the chat while the runner owns it: the
        // audited landing hands them to the runner, which appends them here.
        if let (Some(lease), Some(owner)) = (runner_lease.as_deref(), session_arc.as_ref()) {
            let landed =
                crate::chat::tool_job_delivery::land_deferred_jobs_for_runner(&app, owner, lease)
                    .await;
            append_runner_deliveries(messages, landed);
        }
        let mut session = match session_arc.as_ref() {
            Some(session) => Some(session.lock().await),
            None => None,
        };
        // A yielded wait opens C only after every tool result has landed. Keep
        // the boundary through local tick import, and retain it on drain errors.
        let include_when_idle = session
            .as_ref()
            .is_some_and(|session| session.wait_delivery_boundary);
        match append_authorized_runner_batch(
            &app,
            &agent_id,
            &chat_id,
            runner_lease.as_deref(),
            session_arc.as_ref().zip(session.as_deref()),
            include_when_idle,
            false,
            messages,
        )
        .await
        {
            Ok(_) => {
                if let Some(session) = session.as_mut() {
                    session.wait_delivery_boundary = false;
                }
            }
            Err(error) => warn!(%agent_id, %error, "Failed to drain runner deliveries"),
        }
    }
    crate::agents::delivery::publish_runner_queue(&app, &agent_id).await;
    for message in app.agents.drain_inbox(&agent_id).await {
        let sender = match message.from.as_str() {
            "user" => "[message from user]".to_string(),
            "parent" => "[message from parent]".to_string(),
            from => format!("[notice from sibling {from}]"),
        };
        messages.push(event(
            EventSubkind::SystemNotice,
            crate::agents::push::NOTICE_INBOX,
            json!({ "from": message.from, "queued_at": message.queued_at }),
            format!("{sender}\n{}", message.text),
        ));
    }
    // Native steering notes are authorized again at consume time against the
    // chat and model that will actually see them. A note whose grant was
    // revoked, expired, re-epoched, or rebound while queued is dropped here;
    // nothing is ever composed from request text.
    for note in app.agents.drain_native_notes(&agent_id).await {
        match note.consume(&chat_id, &model) {
            Ok(text) => messages.push(event(
                EventSubkind::SystemNotice,
                crate::agents::push::NOTICE_NATIVE_NOTE,
                json!({
                    "from": "supervisor",
                    "control_id": note.control_id,
                    "note_id": note.note_id,
                    "queued_at": note.queued_at,
                }),
                format!("[steering note from supervisor]\n{text}"),
            )),
            Err(error) => warn!(
                "dropping queued native steering note {} for {}: {}",
                note.control_id, agent_id, error
            ),
        }
    }
}

/// Cooperative pause barrier at a model/tool boundary. Parks while the native
/// owner has a pause requested and returns `Ok(true)` when the wait ended by
/// cancellation, in which case the caller must not dispatch anything else.
/// The messages the caller already holds (the in-flight outcome) are never
/// touched. Agents without a live registry runtime never park.
pub async fn hold_native_pause(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
) -> bool {
    let (app, agent_id) = {
        let ccx = ccx.lock().await;
        (ccx.app.clone(), ccx.background_agent_id.clone())
    };
    let Some(agent_id) = agent_id else {
        return is_aborted(&config.abort_flag);
    };
    let Some(gate) = app.agents.pause_gate(&agent_id).await else {
        return is_aborted(&config.abort_flag);
    };
    gate.hold(config.abort_flag.as_deref()).await || is_aborted(&config.abort_flag)
}

async fn emit_parent_compaction_diagnostics(
    config: &SubchatConfig,
    error: &str,
    attempt: usize,
    compacted: bool,
) {
    let (Some(parent_tx), Some(tool_call_id)) = (
        config.parent_subchat_tx.as_ref(),
        config.parent_tool_call_id.as_deref(),
    ) else {
        return;
    };
    let status = parent_compaction_diagnostic_status(error, attempt, compacted);
    let msg = json!({
        "tool_call_id": tool_call_id,
        "subchat_id": status,
        "attached_files": []
    });
    let _ = parent_tx.lock().await.send(msg);
}

fn parent_compaction_diagnostic_status(error: &str, attempt: usize, compacted: bool) -> String {
    let prefix = if compacted {
        format!(
            "Context limit error handled by rebuilding active context (attempt {}):\n",
            attempt,
        )
    } else {
        format!(
            "Context limit error could not rebuild active context (attempt {}):\n",
            attempt,
        )
    };
    let remaining = PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS.saturating_sub(prefix.len());
    format!(
        "{}{}",
        prefix,
        redact_and_cap_parent_diagnostic(error, remaining)
    )
}

fn redact_and_cap_parent_diagnostic(error: &str, max_chars: usize) -> String {
    redact_and_cap_context_limit_diagnostic(error, max_chars)
}

fn safe_context_limit_error_for_log(error: &str) -> String {
    redact_and_cap_context_limit_diagnostic(error, PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS)
}

fn redact_and_cap_context_limit_diagnostic(error: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let (window, window_truncated) = bounded_context_limit_diagnostic_window(
        error,
        max_chars,
        PARENT_COMPACTION_DIAGNOSTIC_REDACTION_LOOKAHEAD_CHARS,
    );
    let mut redacted = redact_context_limit_diagnostic_sensitive(window)
        .trim()
        .to_string();
    if window_truncated || error.len() > max_chars {
        redacted = format!(
            "{}{}",
            redacted.trim_end(),
            PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED,
        );
    }
    cap_context_limit_diagnostic(&redacted, max_chars)
}

fn bounded_context_limit_diagnostic_window(
    error: &str,
    max_chars: usize,
    extra_scan_chars: usize,
) -> (&str, bool) {
    let scan_cap = max_chars.saturating_add(extra_scan_chars);
    let window = crate::llm::safe_truncate(error, scan_cap);
    (window, window.len() < error.len())
}

fn redact_context_limit_diagnostic_sensitive(text: &str) -> String {
    static SK_PLACEHOLDER: OnceLock<regex::Regex> = OnceLock::new();
    let redacted = refact_core::string_utils::redact_sensitive(text);
    SK_PLACEHOLDER
        .get_or_init(|| regex::Regex::new(r"sk-[A-Za-z0-9_-]{8,}").unwrap())
        .replace_all(&redacted, "[REDACTED_SK_TOKEN]")
        .into_owned()
}

fn cap_context_limit_diagnostic(redacted: &str, max_chars: usize) -> String {
    if redacted.len() <= max_chars {
        return redacted.to_string();
    }
    if max_chars <= PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED.len() {
        return crate::llm::safe_truncate(PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED, max_chars)
            .to_string();
    }
    let keep = max_chars - PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED.len();
    format!(
        "{}{}",
        crate::llm::safe_truncate(&redacted, keep).trim_end(),
        PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED,
    )
}

fn subchat_compaction_preamble(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    messages
        .iter()
        .take_while(|message| !crate::chat::prepare::is_preamble_conversation_start(message))
        .cloned()
        .collect()
}

fn prepend_compaction_preamble(
    preamble: &[ChatMessage],
    rebuilt: Vec<ChatMessage>,
) -> Vec<ChatMessage> {
    let markers: std::collections::HashSet<_> = preamble
        .iter()
        .filter(|message| message.role == "context_file")
        .map(|message| message.tool_call_id.as_str())
        .filter(|marker| !marker.is_empty())
        .collect();
    preamble
        .iter()
        .cloned()
        .map(|mut message| {
            if message.message_id.is_empty() {
                message.message_id = uuid::Uuid::new_v4().to_string();
            }
            message
        })
        .chain(rebuilt.into_iter().filter(|message| {
            message.role != "context_file" || !markers.contains(message.tool_call_id.as_str())
        }))
        .collect()
}

async fn apply_subchat_reactive_compaction(
    gcx: Arc<GlobalContext>,
    config: &SubchatConfig,
    messages: &mut Vec<ChatMessage>,
    error: &str,
    attempt: usize,
    preserve_last_message: bool,
) -> bool {
    if !subchat_retries_allowed(config)
        || refact_core::active_context::active_context(messages).is_err()
    {
        return false;
    }
    let compacted =
        rebuild_subchat_context(gcx, config, messages, "subchat_context_limit", 0).await;

    if !compacted && SUBCHAT_ERROR_CONTEXT.try_with(|_| ()).is_err() {
        let last = preserve_last_message.then(|| messages.pop()).flatten();
        append_error_message_deduped(messages, make_ui_only_error_message(error));
        messages.extend(last);
    }

    emit_parent_compaction_diagnostics(config, error, attempt, compacted).await;
    compacted
}

/// Reconstructs the active subchat context. The last `carried` messages are left out of the
/// summarized input and carried verbatim at the end of the rebuilt context.
async fn rebuild_subchat_context(
    gcx: Arc<GlobalContext>,
    config: &SubchatConfig,
    messages: &mut Vec<ChatMessage>,
    trigger: &str,
    carried: usize,
) -> bool {
    let mut input = match refact_core::active_context::active_context(messages) {
        Ok(view) => view.messages,
        Err(_) => return false,
    };
    if carried > 0 && carried >= input.len() {
        return false;
    }
    let carried: Vec<_> = input
        .split_off(input.len() - carried)
        .into_iter()
        .filter(|message| !refact_chat_api::diagnostics::is_ui_only_message(message))
        .map(|mut message| {
            if message.message_id.is_empty() {
                message.message_id = uuid::Uuid::new_v4().to_string();
            }
            message
        })
        .collect();
    let preamble = subchat_compaction_preamble(&input);
    let owner = config.trace_parent.trace_folder_owner();
    let outcome = match config.bound_scope.clone() {
        Some(mode_scope) => {
            Box::pin(crate::agentic::mode_transition::reconstruct_context(
                gcx,
                crate::agentic::mode_transition::ReconstructionRequest {
                    messages: &input,
                    mode_scope: Some(mode_scope),
                    target_mode: &config.mode,
                    target_mode_description: "Continue this subchat with rebuilt context",
                    parent_chat_id: owner.as_deref(),
                    model_override: Some(config.model.clone()),
                    chat_model: None,
                    abort_flag: config.abort_flag.clone(),
                    abort_token: config.abort_token.clone(),
                    hints: None,
                    preserve_goal_messages: true,
                    live_agents_scope: config.chat_id.as_deref(),
                },
            ))
            .await
        }
        None => Err(crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE.to_owned()),
    };
    let compacted = match outcome {
        Ok(outcome) => match refact_core::active_context::make_reconstruction_report(
            prepend_compaction_preamble(&preamble, outcome.messages)
                .into_iter()
                .chain(crate::chat::context_rebuild::result_references(&input))
                .chain(carried)
                .collect(),
            refact_core::active_context::ReconstructionMetadata {
                model: Some(outcome.model),
                trigger: Some(trigger.into()),
                from_mode: Some(config.mode.clone()),
                to_mode: Some(config.mode.clone()),
                ..Default::default()
            },
        ) {
            Ok(report) => {
                messages.push(report);
                true
            }
            Err(_) => false,
        },
        Err(failure) => {
            warn!(
                "Subchat context rebuild failed: {}",
                safe_provider_error_diagnostic(&failure)
            );
            false
        }
    };
    compacted
}

/// Context size of a reply's own request when its usage also bills discarded attempts.
const SUBCHAT_REQUEST_CONTEXT_TOKENS_KEY: &str = "subchat_request_context_tokens";

/// Context size of one reply's own request, excluding discarded attempts billed onto it.
fn reply_context_tokens(reply: &ChatMessage) -> Option<usize> {
    match reply.extra.get(SUBCHAT_REQUEST_CONTEXT_TOKENS_KEY) {
        Some(own) => usize::try_from(own.as_u64()?).ok(),
        None => crate::chat::context_rebuild::reported_context_tokens(reply),
    }
}

fn messages_since_compression(messages: &[ChatMessage]) -> &[ChatMessage] {
    let start = messages
        .iter()
        .rposition(|m| m.role == refact_core::active_context::COMPRESSION_REPORT_KEY)
        .map_or(0, |index| index + 1);
    &messages[start..]
}

/// Size of the next subchat request for the proactive gate: the provider-reported
/// input and output of the latest reply plus a local estimate of the messages
/// appended after it. None until a reply after the latest compression reports
/// usage, so each reply can trigger at most one proactive compaction.
fn subchat_context_tokens(messages: &[ChatMessage]) -> Option<usize> {
    let tail = messages_since_compression(messages);
    let anchor = tail.iter().rposition(|m| m.role == "assistant")?;
    let reported = reply_context_tokens(&tail[anchor])?;
    let appended: usize = tail[anchor + 1..]
        .iter()
        .map(|m| {
            crate::tokens::count_text_tokens_with_fallback(None, &m.content.content_text_only())
        })
        .sum();
    Some(reported.saturating_add(appended))
}

/// Number of trailing messages the child has not answered yet: everything after its
/// latest reply, or from that reply on while its tool calls are being answered, so a
/// call is never separated from its results.
fn subchat_unanswered_messages(messages: &[ChatMessage]) -> usize {
    let start = match messages.iter().rposition(|m| m.role == "assistant") {
        Some(reply)
            if messages[reply]
                .tool_calls
                .as_ref()
                .is_some_and(|c| !c.is_empty()) =>
        {
            reply
        }
        Some(reply) => reply + 1,
        None => 0,
    };
    messages.len() - start
}

/// Compaction is due above the cap. When the first reply after the latest
/// compaction was already above the cap, a rebuild could not get under it, so the
/// next one waits until the context has grown by half the cap instead of firing on
/// every reply; the reactive context-limit path still guards the window.
fn subchat_auto_compaction_due(
    thread: &ThreadParams,
    request_window: usize,
    messages: &[ChatMessage],
) -> bool {
    if !thread.auto_compact_enabled_effective() {
        return false;
    }
    let cap = thread.effective_auto_compression_cap(request_window);
    let Some(tokens) = subchat_context_tokens(messages) else {
        return false;
    };
    let compacted = messages.len() != messages_since_compression(messages).len();
    let floor = compacted
        .then(|| {
            messages_since_compression(messages)
                .iter()
                .find(|m| m.role == "assistant")
                .and_then(reply_context_tokens)
        })
        .flatten();
    tokens > cap && floor.is_none_or(|floor| floor <= cap || tokens >= floor + cap / 2)
}

/// Proactive counterpart of the reactive context-limit compaction: a stateful
/// subagent runner compacts once its next request would exceed the child's own
/// automatic compression cap, as the chat generation gate does for chats.
async fn maybe_auto_compact_subchat(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    messages: &mut Vec<ChatMessage>,
) -> Result<bool, String> {
    if !config.stateful || !subchat_retries_allowed(config) {
        return Ok(false);
    }
    let Some(owner) = subchat_history_session(ccx, config).await? else {
        return Ok(false);
    };
    let thread = owner.lock().await.thread.clone();
    // The same window the next request is prepared with.
    refresh_live_context_window(ccx, config).await;
    let (gcx, live_window) = {
        let context = ccx.lock().await;
        (context.global_context.clone(), context.n_ctx)
    };
    let window = crate::chat::prepare::effective_context_window(live_window, None);
    if !subchat_auto_compaction_due(&thread, window, messages) {
        return Ok(false);
    }
    let carried = subchat_unanswered_messages(messages);
    if !rebuild_subchat_context(gcx, config, messages, "subchat_auto_compression", carried).await {
        return Ok(false);
    }
    reset_compacted_runner_history(ccx, config, messages).await?;
    Ok(true)
}

fn get_context_files_from_messages(messages: &[ChatMessage]) -> Vec<String> {
    use std::collections::HashSet;
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for msg in messages {
        if msg.role == "context_file" {
            match &msg.content {
                ChatContent::ContextFiles(files) => {
                    for file in files {
                        if seen.insert(file.file_name.clone()) {
                            paths.push(file.file_name.clone());
                        }
                    }
                }
                ChatContent::SimpleText(text) => {
                    if let Ok(files) = serde_json::from_str::<Vec<ContextFile>>(text) {
                        for file in files {
                            if seen.insert(file.file_name.clone()) {
                                paths.push(file.file_name.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    paths
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum ToolsPolicy {
    All,
    None,
    Only(Vec<String>),
    /// Constructed only by the native authority-guarded spawn path.
    Supervised {
        tools: Vec<String>,
        budget: crate::chat::types::GoalBudget,
    },
}

impl ToolsPolicy {
    pub fn from_option(opt: Option<Vec<String>>) -> Self {
        match opt {
            None => ToolsPolicy::All,
            Some(v) if v.is_empty() => ToolsPolicy::None,
            Some(v) => ToolsPolicy::Only(v),
        }
    }

    fn to_subset_for_llm(&self) -> Option<Vec<String>> {
        match self {
            ToolsPolicy::All => None,
            ToolsPolicy::None => Some(vec![]),
            ToolsPolicy::Only(v) => Some(v.clone()),
            ToolsPolicy::Supervised {
                tools, ..
            } => Some(tools.clone()),
        }
    }

    pub fn allows_tool(&self, tool_name: &str) -> bool {
        match self {
            ToolsPolicy::All => true,
            ToolsPolicy::None => false,
            ToolsPolicy::Only(v) => v.iter().any(|t| t == tool_name),
            ToolsPolicy::Supervised {
                tools, ..
            } => tools.iter().any(|t| t == tool_name),
        }
    }
}

/// Install a single canonical system message. Auxiliary callers historically
/// supplied their task instructions as system messages; carry those forward
/// as separate context rather than making them part of the cacheable base.
fn install_auxiliary_base_prompt(messages: &mut Vec<ChatMessage>) {
    use crate::chat::prompts::{base_system_message, BASE_SYSTEM_PROMPT};

    let has_base = messages.first().is_some_and(|message| {
        message.role == "system"
            && matches!(&message.content, ChatContent::SimpleText(text) if text == BASE_SYSTEM_PROMPT)
    });
    for message in messages.iter_mut().skip(usize::from(has_base)) {
        if message.role == "system" {
            message.role = "cd_instruction".into();
        }
    }
    if !has_base {
        messages.insert(0, base_system_message());
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct WrapUpConfig {
    pub depth: usize,
    pub tokens_cnt: usize,
    pub prompt: String,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TraceParent {
    pub chat_id: Option<String>,
    pub root_chat_id: Option<String>,
}

impl TraceParent {
    pub fn unattributed() -> Self {
        Self::default()
    }

    pub fn from_parts(chat_id: Option<&str>, root_chat_id: Option<&str>) -> Self {
        let normalize = |value: Option<&str>| {
            value
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        Self {
            chat_id: normalize(chat_id),
            root_chat_id: normalize(root_chat_id),
        }
    }

    pub fn chat(chat_id: &str) -> Self {
        Self::from_parts(Some(chat_id), None)
    }

    pub fn rooted(chat_id: &str, root_chat_id: &str) -> Self {
        Self::from_parts(Some(chat_id), Some(root_chat_id))
    }

    pub fn trace_folder_owner(&self) -> Option<String> {
        self.root_chat_id.clone().or_else(|| self.chat_id.clone())
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SubchatConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_inherited_launch: Option<ThreadParams>,
    #[serde(skip)]
    pub runner_lease_token: Option<String>,
    #[serde(skip)]
    pub native_job_fence: Option<crate::supervision::authority::NativeJobFence>,
    pub tool_name: String,
    pub history_source_model: Option<String>,
    pub stateful: bool,
    pub autonomous_no_confirm: bool,
    pub auto_approve_editing_tools: bool,
    pub auto_approve_dangerous_commands: bool,
    pub chat_id: Option<String>,
    pub title: Option<String>,
    pub parent_id: Option<String>,
    pub link_type: Option<String>,
    pub root_chat_id: Option<String>,
    pub tools: ToolsPolicy,
    pub max_steps: usize,
    #[serde(default)]
    pub unlimited_configured_steps: bool,
    pub prepend_system_prompt: bool,
    pub wrap_up: Option<WrapUpConfig>,
    pub task_meta: Option<TaskMeta>,
    pub worktree: Option<WorktreeMeta>,
    pub model: String,
    pub mode: String,
    pub n_ctx: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub implicit_context_window: bool,
    pub max_new_tokens: usize,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub cache_control: CacheControl,
    pub parent_tool_call_id: Option<String>,
    #[serde(skip)]
    pub parent_subchat_tx: Option<Arc<AMutex<mpsc::UnboundedSender<Value>>>>,
    #[serde(skip)]
    pub abort_flag: Option<Arc<AtomicBool>>,
    #[serde(skip)]
    pub abort_token: Option<tokio_util::sync::CancellationToken>,
    pub soft_abort: bool,
    pub activity_stamp: Option<Arc<AtomicU64>>,
    pub background_agent_id: Option<String>,
    pub subchat_depth: usize,
    pub final_step_force_answer: bool,
    pub buddy_meta: Option<refact_buddy_core::types::BuddyThreadMeta>,
    #[serde(skip)]
    pub step_progress: Option<Arc<dyn Fn(SubchatProgress) + Send + Sync>>,
    pub trace_parent: TraceParent,
    /// Caller-owned project scope captured when this child was admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_scope: Option<crate::yaml_configs::mode_scope::ModeScope>,
}

impl SubchatConfig {
    pub fn ordinary_background_has_unlimited_steps(&self) -> bool {
        (self.unlimited_configured_steps
            || (self.stateful
                && self.background_agent_id.is_some()
                && self.parent_tool_call_id.is_some()
                && self.tool_name == "subagent"))
            && self.buddy_meta.is_none()
            && !matches!(self.tools, ToolsPolicy::Supervised { .. })
    }

    pub fn context_tokens_cap(&self) -> Option<usize> {
        self.parent_inherited_launch
            .as_ref()
            .map(|thread| thread.context_tokens_cap)
            .unwrap_or_else(|| (!self.implicit_context_window).then_some(self.n_ctx))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SubchatProgress {
    Step(usize),
    ToolStarted {
        name: String,
        arg_preview: Option<String>,
    },
    ToolsFinished,
    Usage {
        tokens_delta: u64,
        cost_delta: Option<f64>,
    },
}

struct SubchatProgressCollector {
    sender: Option<mpsc::UnboundedSender<Value>>,
    tool_call_id: Option<String>,
    activity_stamp: Option<Arc<AtomicU64>>,
    usage_sink: Option<Arc<StdMutex<ChatUsage>>>,
    thinking_tail: String,
    reasoning_tail: String,
    content_tail: String,
    last_sent: String,
    last_sent_at: std::time::Instant,
}

impl SubchatProgressCollector {
    fn new(
        sender: Option<mpsc::UnboundedSender<Value>>,
        tool_call_id: Option<String>,
        activity_stamp: Option<Arc<AtomicU64>>,
    ) -> Self {
        Self {
            sender,
            tool_call_id,
            activity_stamp,
            usage_sink: STREAM_USAGE.try_with(Arc::clone).ok(),
            thinking_tail: String::new(),
            reasoning_tail: String::new(),
            content_tail: String::new(),
            last_sent: String::new(),
            last_sent_at: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(60))
                .unwrap_or_else(std::time::Instant::now),
        }
    }

    fn append_tail(buf: &mut String, text: &str, max_chars: usize) {
        if text.is_empty() {
            return;
        }
        buf.push_str(text);
        if buf.len() > max_chars {
            let mut start = buf.len().saturating_sub(max_chars);
            while start < buf.len() && !buf.is_char_boundary(start) {
                start += 1;
            }
            buf.drain(..start);
        }
    }

    fn extract_thinking_preview(blocks: &[serde_json::Value]) -> Option<String> {
        for block in blocks.iter().rev() {
            let Some(obj) = block.as_object() else {
                continue;
            };
            for key in ["thinking", "text", "content"] {
                if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                    if !s.trim().is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
        }
        None
    }

    fn normalize_preview(text: &str) -> String {
        // Preserve newlines for markdown rendering, just normalize CRLF/CR.
        text.replace("\r\n", "\n").replace('\r', "\n")
    }

    fn maybe_send_update(&mut self) {
        let Some(sender) = self.sender.as_ref() else {
            return;
        };
        let Some(tool_call_id) = self.tool_call_id.as_ref() else {
            return;
        };

        let raw = if !self.thinking_tail.trim().is_empty() {
            &self.thinking_tail
        } else if !self.reasoning_tail.trim().is_empty() {
            &self.reasoning_tail
        } else {
            &self.content_tail
        };

        let mut progress = Self::normalize_preview(raw);
        if progress.is_empty() {
            return;
        }

        // UI renders markdown up to ~50k chars; keep progress within that.
        const MAX_CHARS: usize = 50_000;
        let truncated = crate::llm::safe_truncate(&progress, MAX_CHARS);
        if truncated.len() != progress.len() {
            progress = format!("{}…", truncated);
        }

        if self.last_sent == progress {
            return;
        }

        let now = std::time::Instant::now();
        if now.duration_since(self.last_sent_at) < std::time::Duration::from_millis(750)
            && !self.last_sent.is_empty()
        {
            return;
        }

        let msg = json!({
            "tool_call_id": tool_call_id,
            "subchat_id": progress,
        });
        let _ = sender.send(msg);

        self.last_sent = progress;
        self.last_sent_at = now;
    }
}

impl StreamCollector for SubchatProgressCollector {
    fn on_delta_ops(&mut self, _choice_idx: usize, ops: Vec<crate::chat::types::DeltaOp>) {
        stamp_activity(&self.activity_stamp);
        for op in ops {
            match op {
                crate::chat::types::DeltaOp::AppendReasoning {
                    text,
                } => {
                    if self.thinking_tail.trim().is_empty() {
                        Self::append_tail(&mut self.reasoning_tail, &text, 50_000);
                    }
                }
                crate::chat::types::DeltaOp::SetReasoning {
                    text,
                } => {
                    if self.thinking_tail.trim().is_empty() {
                        self.reasoning_tail.clear();
                        Self::append_tail(&mut self.reasoning_tail, &text, 50_000);
                    }
                }
                crate::chat::types::DeltaOp::AppendContent {
                    text,
                } => {
                    if self.thinking_tail.trim().is_empty() && self.reasoning_tail.trim().is_empty()
                    {
                        Self::append_tail(&mut self.content_tail, &text, 50_000);
                    }
                }
                crate::chat::types::DeltaOp::SetThinkingBlocks {
                    blocks,
                } => {
                    if let Some(preview) = Self::extract_thinking_preview(&blocks) {
                        self.thinking_tail = preview;
                    }
                }
                _ => {}
            }
        }

        self.maybe_send_update();
    }

    fn on_usage(&mut self, usage: &ChatUsage) {
        if let Some(sink) = &self.usage_sink {
            *sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = usage.clone();
        }
    }

    fn on_finish(&mut self, _choice_idx: usize, _finish_reason: Option<String>) {}
}

tokio::task_local! {
    static STREAM_USAGE: Arc<StdMutex<ChatUsage>>;
    static SUBCHAT_ERROR_CONTEXT: (SubchatConfig, SubchatProgressMessages, String);
}

/// Runs `fut` so that usage reported while `subchat_stream` streams lands in `sink`,
/// also when the stream is aborted before it completes.
pub async fn with_stream_usage<F: std::future::Future>(
    sink: Arc<StdMutex<ChatUsage>>,
    fut: F,
) -> F::Output {
    STREAM_USAGE.scope(sink, fut).await
}

pub struct SubchatResult {
    pub messages: Vec<ChatMessage>,
    /// Reserved for provider-local usage metadata returned by nested agent calls.
    pub metering: serde_json::Map<String, serde_json::Value>,
    /// Set when `config.stateful == true`, allows caller to reference the saved trajectory.
    /// Intentionally public API - callers may use it for trajectory linking.
    pub chat_id: Option<String>,
    pub aborted: bool,
}

pub(crate) fn prepare_subchat_messages(
    messages: Vec<ChatMessage>,
) -> Result<Vec<ChatMessage>, String> {
    refact_core::active_context::active_context(&messages)
        .map(|context| context.messages)
        .map_err(|e| e.to_string())
}

pub fn apply_launch_context_window(
    config: &mut SubchatConfig,
    model_n_ctx: usize,
    explicit_cap: Option<usize>,
    implicit: bool,
) -> Result<(), String> {
    match explicit_cap {
        Some(0) => return Err("context_tokens_cap must be > 0".into()),
        Some(cap) if model_n_ctx > 0 && cap > model_n_ctx => {
            return Err(format!(
                "context_tokens_cap ({cap}) exceeds model '{}' n_ctx ({model_n_ctx})",
                config.model
            ))
        }
        Some(cap) => {
            config.n_ctx = cap;
            config.implicit_context_window = false;
        }
        None if implicit => {
            if model_n_ctx == 0 {
                return Err(format!(
                    "model '{}' has no known context window",
                    config.model
                ));
            }
            config.n_ctx = model_n_ctx;
            config.implicit_context_window = true;
        }
        None => return Ok(()),
    }
    if config.n_ctx > 1 {
        config.max_new_tokens = config.max_new_tokens.min(config.n_ctx - 1);
    }
    Ok(())
}

fn scale_subchat_budget(value: usize, new_n_ctx: usize, old_n_ctx: usize) -> usize {
    if value == 0 || old_n_ctx == 0 || new_n_ctx >= old_n_ctx {
        return value;
    }

    (((value as u128) * (new_n_ctx as u128)) / (old_n_ctx as u128)) as usize
}

fn parse_subchat_cache_control(
    tool_name: &str,
    value: Option<&str>,
) -> Result<CacheControl, String> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(CacheControl::Ephemeral),
        Some(value) if value.eq_ignore_ascii_case("off") => Ok(CacheControl::Off),
        Some(value) if value.eq_ignore_ascii_case("ephemeral") => Ok(CacheControl::Ephemeral),
        Some(value) => Err(format!(
            "invalid cache_control '{}' for '{}', expected: off, ephemeral",
            value, tool_name
        )),
    }
}

fn normalize_subchat_params_for_model(
    tool_name: &str,
    params: &mut SubchatParameters,
    model_rec: &crate::caps::ChatModelRecord,
) {
    let requested_n_ctx = params.subchat_n_ctx;
    let requested_max_new_tokens = params.subchat_max_new_tokens;
    let requested_tokens_for_rag = params.subchat_tokens_for_rag;

    let model_n_ctx = crate::chat::prepare::effective_context_window(model_rec.base.n_ctx, None);
    if params.subchat_n_ctx > model_n_ctx {
        params.subchat_n_ctx = model_n_ctx;

        if requested_tokens_for_rag > 0 {
            params.subchat_max_new_tokens = scale_subchat_budget(
                requested_max_new_tokens,
                params.subchat_n_ctx,
                requested_n_ctx,
            )
            .max(1);
            params.subchat_tokens_for_rag = scale_subchat_budget(
                requested_tokens_for_rag,
                params.subchat_n_ctx,
                requested_n_ctx,
            );
        }

        info!(
            "normalized subchat '{}' budget for model '{}' from n_ctx={} to n_ctx={}, max_new_tokens={}, tokens_for_rag={}",
            tool_name,
            model_rec.base.id,
            requested_n_ctx,
            params.subchat_n_ctx,
            params.subchat_max_new_tokens,
            params.subchat_tokens_for_rag,
        );
    }

    let output_limit = model_rec
        .max_output_tokens
        .filter(|v| *v > 0)
        .unwrap_or(crate::chat::prepare::DEFAULT_OUTPUT_TOKENS);
    params.subchat_max_new_tokens = params
        .subchat_max_new_tokens
        .min(output_limit)
        .min((params.subchat_n_ctx / 2).max(1));

    let available_for_rag = params
        .subchat_n_ctx
        .saturating_sub(params.subchat_max_new_tokens)
        .saturating_sub(1);
    if params.subchat_tokens_for_rag > available_for_rag {
        params.subchat_tokens_for_rag = available_for_rag;
    }
}

pub async fn resolve_subchat_params(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
) -> Result<SubchatParameters, String> {
    let scope = crate::yaml_configs::mode_scope::ModeScope::for_new_chat(&gcx);
    resolve_subchat_params_in(gcx, tool_name, &scope).await
}

/// `resolve_subchat_params` for a subagent defined in `scope`, its caller's.
async fn resolve_subchat_params_in(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> Result<SubchatParameters, String> {
    let mut params = load_subchat_params_in(gcx.clone(), tool_name, scope).await?;
    if matches!(
        tool_name,
        "memory_enrichment_rewrite" | "memo_extraction" | "kg_enrich" | "kg_deprecate"
    ) {
        params.subchat_model =
            crate::knowledge::enrichment::project_memory_model(&gcx, scope.root())
                .await
                .ok_or_else(|| "No memory model configured; use local search".to_string())?;
    }
    let model = resolve_subchat_model_for_tool(gcx.clone(), tool_name, &params).await?;
    let caps = try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| format!("failed to load caps: {:?}", e))?;
    let model_rec = resolve_chat_model(caps, &model)?;
    normalize_subchat_params_for_model(tool_name, &mut params, &model_rec);

    Ok(params)
}

/// Subagent parameters as configured, before any model is resolved or normalized against, as a
/// new chat's scope defines them.
pub async fn load_subchat_params(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
) -> Result<SubchatParameters, String> {
    let scope = crate::yaml_configs::mode_scope::ModeScope::for_new_chat(&gcx);
    load_subchat_params_in(gcx, tool_name, &scope).await
}

/// Resolve the configured parameters for a subagent under an already-bound chat scope.
pub(crate) async fn load_subchat_params_in_scope(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> Result<SubchatParameters, String> {
    load_subchat_params_in(gcx, tool_name, scope).await
}

/// `load_subchat_params` for a subagent defined in `scope`. A turn's tool step never waits for a
/// registry rebuild: the committed definition governs.
async fn load_subchat_params_in(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> Result<SubchatParameters, String> {
    use crate::yaml_configs::mode_scope::committed_subagent_config;

    let subagent_config = committed_subagent_config(&gcx, scope, tool_name, None)
        .await
        .ok_or_else(|| {
            format!(
                "subchat params for '{}' not found in subagents registry",
                tool_name
            )
        })?;

    let subchat = &subagent_config.subchat;

    let model_type = match subchat.model_type.as_deref() {
        Some(mt) if mt.eq_ignore_ascii_case("light") => ChatModelType::Light,
        Some(mt) if mt.eq_ignore_ascii_case("thinking") => ChatModelType::Thinking,
        Some(mt) if mt.eq_ignore_ascii_case("default") => ChatModelType::Default,
        Some(mt) if mt.eq_ignore_ascii_case("buddy") => ChatModelType::Buddy,
        Some(mt) => {
            return Err(format!(
                "invalid model_type '{}' for '{}', expected: light, default, thinking, buddy",
                mt, tool_name
            ))
        }
        None => ChatModelType::Default,
    };

    let reasoning_effort = match subchat.reasoning_effort.as_deref() {
        Some(re) => match ReasoningEffort::from_str_opt(re) {
            Some(effort) => Some(effort),
            None => return Err(format!(
                "invalid reasoning_effort '{}' for '{}', expected: none, minimal, low, medium, high, xhigh, max",
                re, tool_name
            )),
        },
        None => None,
    };
    let cache_control = parse_subchat_cache_control(tool_name, subchat.cache_control.as_deref())?;

    let params = SubchatParameters {
        subchat_model_type: model_type,
        subchat_model: subchat.model.clone().unwrap_or_default(),
        subchat_n_ctx: subchat.n_ctx.unwrap_or(0),
        subchat_max_new_tokens: subchat.max_new_tokens.unwrap_or(0),
        subchat_temperature: subchat.temperature,
        subchat_tokens_for_rag: subchat.tokens_for_rag.unwrap_or(0),
        subchat_reasoning_effort: reasoning_effort,
        subchat_cache_control: cache_control,
    };

    if params.subchat_n_ctx == 0 {
        return Err(format!(
            "subchat_n_ctx must be > 0 for tool '{}'",
            tool_name
        ));
    }
    if params.subchat_max_new_tokens == 0 {
        return Err(format!(
            "subchat_max_new_tokens must be > 0 for tool '{}'",
            tool_name
        ));
    }

    Ok(params)
}

pub async fn resolve_subchat_model(
    gcx: Arc<GlobalContext>,
    params: &SubchatParameters,
) -> Result<String, String> {
    resolve_subchat_model_inner(gcx, params, None).await
}

async fn resolve_subchat_model_for_tool(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    params: &SubchatParameters,
) -> Result<String, String> {
    resolve_subchat_model_inner(gcx, params, Some(tool_name)).await
}

async fn resolve_subchat_model_inner(
    gcx: Arc<GlobalContext>,
    params: &SubchatParameters,
    tool_name: Option<&str>,
) -> Result<String, String> {
    let caps = try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| format!("failed to load caps: {:?}", e))?;

    if !params.subchat_model.is_empty() {
        let model_rec = resolve_chat_model(caps, &params.subchat_model).map_err(|e| {
            subchat_explicit_model_error(tool_name, &params.subchat_model, "is not available", &e)
        })?;
        if let Some(reason) = llm_endpoint_unusable_reason(&model_rec.base.endpoint) {
            return Err(subchat_explicit_model_error(
                tool_name,
                &params.subchat_model,
                "is misconfigured",
                &reason,
            ));
        }
        return Ok(model_rec.base.id.clone());
    }

    let model_id = match params.subchat_model_type {
        ChatModelType::Light => &caps.defaults.chat_light_model,
        ChatModelType::Default => &caps.defaults.chat_default_model,
        ChatModelType::Thinking => &caps.defaults.chat_thinking_model,
        ChatModelType::Buddy => &caps.defaults.chat_buddy_model,
    };
    let model_label = subchat_model_type_label(params.subchat_model_type);

    if model_id.trim().is_empty() {
        return Err(format!(
            "{} is not set up. Go to Default model settings and configure {}.",
            subchat_model_requirement_label(tool_name, params.subchat_model_type),
            model_label
        ));
    }

    let model_rec = resolve_model(&caps.chat_models, model_id).map_err(|e| {
        format!(
            "{} '{}' is not available: {}. Go to Default model settings and configure {}.",
            subchat_model_requirement_label(tool_name, params.subchat_model_type),
            model_id,
            e,
            model_label
        )
    })?;

    if let Some(reason) = llm_endpoint_unusable_reason(&model_rec.base.endpoint) {
        return Err(format!(
            "{} '{}' is misconfigured: {}. Go to Default model settings and configure {}.",
            subchat_model_requirement_label(tool_name, params.subchat_model_type),
            model_id,
            reason,
            model_label
        ));
    }

    Ok(model_rec.base.id.clone())
}

fn subchat_explicit_model_error(
    tool_name: Option<&str>,
    model: &str,
    state: &str,
    reason: &str,
) -> String {
    match tool_name {
        Some(tool_name) => format!(
            "Subagent '{}' is pinned to model '{}', but it {}: {}. Go to Default model settings and configure this model or update the subagent config.",
            tool_name, model, state, reason
        ),
        None => format!(
            "Subchat model '{}' {}: {}. Go to Default model settings and configure this model or update the subagent config.",
            model, state, reason
        ),
    }
}

fn subchat_model_requirement_label(tool_name: Option<&str>, model_type: ChatModelType) -> String {
    let model_label = subchat_model_type_label(model_type);
    match tool_name {
        Some(tool_name) => format!(
            "{} required by subagent '{}' (model_type: {})",
            model_label,
            tool_name,
            subchat_model_type_config_value(model_type)
        ),
        None => model_label.to_string(),
    }
}

fn subchat_model_type_config_value(model_type: ChatModelType) -> &'static str {
    match model_type {
        ChatModelType::Light => "light",
        ChatModelType::Default => "default",
        ChatModelType::Thinking => "thinking",
        ChatModelType::Buddy => "buddy",
    }
}

fn subchat_model_type_label(model_type: ChatModelType) -> &'static str {
    match model_type {
        ChatModelType::Light => "Light model",
        ChatModelType::Default => "Default model",
        ChatModelType::Thinking => "Thinking model",
        ChatModelType::Buddy => "Buddy model",
    }
}

fn llm_endpoint_unusable_reason(endpoint: &str) -> Option<String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Some("an empty LLM endpoint URL".to_string());
    }
    match url::Url::parse(endpoint) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => None,
        Ok(url) => Some(format!(
            "an unsupported LLM endpoint URL scheme '{}': {}",
            url.scheme(),
            endpoint
        )),
        Err(e) => Some(format!("an invalid LLM endpoint URL '{}': {}", endpoint, e)),
    }
}

pub async fn resolve_subchat_config(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    stateful: bool,
    chat_id: Option<String>,
    title: Option<String>,
    parent_id: Option<String>,
    link_type: Option<String>,
    root_chat_id: Option<String>,
    tools: Option<Vec<String>>,
    max_steps: usize,
    prepend_system_prompt: bool,
    wrap_up: Option<WrapUpConfig>,
    mode: String,
) -> Result<SubchatConfig, String> {
    resolve_subchat_config_with_parent_inner(
        gcx,
        tool_name,
        stateful,
        chat_id,
        title,
        parent_id,
        link_type,
        root_chat_id,
        tools,
        max_steps,
        prepend_system_prompt,
        wrap_up,
        mode,
        None,
        None,
        None,
        None,
        None,
        0,
        None,
    )
    .await
}

async fn parent_thread_worktree(gcx: Arc<GlobalContext>, parent_id: &str) -> Option<WorktreeMeta> {
    let sessions = { gcx.chat_sessions.clone() };
    let session_arc = {
        let sessions_read = sessions.read().await;
        sessions_read.get(parent_id).cloned()
    };
    if let Some(session_arc) = session_arc {
        return session_arc.lock().await.thread.worktree.clone();
    }

    crate::chat::trajectories::validate_trajectory_id(parent_id).ok()?;
    crate::chat::trajectories::load_trajectory_for_chat(gcx, parent_id)
        .await
        .and_then(|loaded| loaded.thread.worktree)
}

async fn resolve_subchat_worktree(
    gcx: Arc<GlobalContext>,
    parent_id: Option<&str>,
    parent_worktree: Option<WorktreeMeta>,
) -> Option<WorktreeMeta> {
    match parent_worktree {
        Some(parent_worktree) => Some(parent_worktree),
        None => match parent_id {
            Some(parent_id) => parent_thread_worktree(gcx, parent_id).await,
            None => None,
        },
    }
}

fn worktree_reference_for_thread(
    chat_id: &str,
    thread: &ThreadParams,
) -> Option<WorktreeReference> {
    let worktree = thread.worktree.as_ref()?;
    let task_meta = thread.task_meta.as_ref();
    Some(WorktreeReference {
        kind: worktree.kind.clone(),
        chat_id: Some(chat_id.to_string()),
        task_id: task_meta.map(|meta| meta.task_id.clone()),
        card_id: task_meta.and_then(|meta| meta.card_id.clone()),
        agent_id: task_meta.and_then(|meta| meta.agent_id.clone()),
    })
}

async fn register_stateful_subchat_worktree(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    thread: &ThreadParams,
    custody: RunnerCheckoutCustody,
) -> Result<(), String> {
    let Some(worktree) = thread.worktree.clone() else {
        return Ok(());
    };
    let Some(reference) = worktree_reference_for_thread(chat_id, thread) else {
        return Ok(());
    };

    let cache_dir = { gcx.cache_dir.clone() };
    let service =
        match WorktreeService::new_async(cache_dir, worktree.source_workspace_root.clone()).await {
            Ok(service) => service,
            Err(e) => {
                warn!(
                    "Failed to resolve worktree service while registering subchat '{}': {}",
                    chat_id, e
                );
                return Err(e);
            }
        };

    let (validated, deferred) = service
        .validate_worktree_meta_for_runner(&worktree, custody)
        .await?;
    if validated != worktree {
        return Err("Runner checkout identity changed; retain current scope".into());
    }
    if let Some(deferred) = deferred {
        // A rebase or bisect of the registered branch stopped half-way
        // detaches HEAD; that is the child's work in progress, so its progress
        // is kept and the branch assertion waits for completion.
        warn!(
            %chat_id,
            worktree_id = %worktree.id,
            "Runner progress saved during an in-progress git operation; branch check deferred to completion: {deferred}"
        );
    }
    match service.add_reference(&worktree.id, reference).await {
        Ok(view) if view.meta == worktree => Ok(()),
        Ok(_) => Err("Runner checkout identity changed while registering reference".into()),
        Err(e) => Err(e),
    }
}

pub async fn resolve_subchat_config_with_parent_in_scope(
    gcx: Arc<GlobalContext>,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
    tool_name: &str,
    stateful: bool,
    chat_id: Option<String>,
    title: Option<String>,
    parent_id: Option<String>,
    link_type: Option<String>,
    root_chat_id: Option<String>,
    tools: Option<Vec<String>>,
    max_steps: usize,
    prepend_system_prompt: bool,
    wrap_up: Option<WrapUpConfig>,
    mode: String,
    task_meta: Option<TaskMeta>,
    worktree: Option<WorktreeMeta>,
    parent_tool_call_id: Option<String>,
    parent_subchat_tx: Option<Arc<AMutex<mpsc::UnboundedSender<Value>>>>,
    abort_flag: Option<Arc<AtomicBool>>,
    subchat_depth: usize,
) -> Result<SubchatConfig, String> {
    resolve_subchat_config_with_parent_inner(
        gcx,
        tool_name,
        stateful,
        chat_id,
        title,
        parent_id,
        link_type,
        root_chat_id,
        tools,
        max_steps,
        prepend_system_prompt,
        wrap_up,
        mode,
        task_meta,
        worktree,
        parent_tool_call_id,
        parent_subchat_tx,
        abort_flag,
        subchat_depth,
        Some(scope.clone()),
    )
    .await
}

pub async fn resolve_subchat_config_with_parent(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    stateful: bool,
    chat_id: Option<String>,
    title: Option<String>,
    parent_id: Option<String>,
    link_type: Option<String>,
    root_chat_id: Option<String>,
    tools: Option<Vec<String>>,
    max_steps: usize,
    prepend_system_prompt: bool,
    wrap_up: Option<WrapUpConfig>,
    mode: String,
    task_meta: Option<TaskMeta>,
    worktree: Option<WorktreeMeta>,
    parent_tool_call_id: Option<String>,
    parent_subchat_tx: Option<Arc<AMutex<mpsc::UnboundedSender<Value>>>>,
    abort_flag: Option<Arc<AtomicBool>>,
    subchat_depth: usize,
) -> Result<SubchatConfig, String> {
    let max_depth = crate::runtime_settings::current()
        .coordination
        .max_subchat_depth;
    if max_steps == 0 {
        return Err("max_steps must be > 0".to_string());
    }
    if subchat_depth >= max_depth {
        return Err(format!("subchat depth limit ({max_depth}) exceeded"));
    }

    resolve_subchat_config_with_parent_inner(
        gcx,
        tool_name,
        stateful,
        chat_id,
        title,
        parent_id,
        link_type,
        root_chat_id,
        tools,
        max_steps,
        prepend_system_prompt,
        wrap_up,
        mode,
        task_meta,
        worktree,
        parent_tool_call_id,
        parent_subchat_tx,
        abort_flag,
        subchat_depth,
        None,
    )
    .await
}

async fn resolve_subchat_config_with_parent_inner(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    stateful: bool,
    chat_id: Option<String>,
    title: Option<String>,
    parent_id: Option<String>,
    link_type: Option<String>,
    root_chat_id: Option<String>,
    tools: Option<Vec<String>>,
    max_steps: usize,
    prepend_system_prompt: bool,
    wrap_up: Option<WrapUpConfig>,
    mode: String,
    task_meta: Option<TaskMeta>,
    worktree: Option<WorktreeMeta>,
    parent_tool_call_id: Option<String>,
    parent_subchat_tx: Option<Arc<AMutex<mpsc::UnboundedSender<Value>>>>,
    abort_flag: Option<Arc<AtomicBool>>,
    subchat_depth: usize,
    pinned_scope: Option<crate::yaml_configs::mode_scope::ModeScope>,
) -> Result<SubchatConfig, String> {
    // The subagent its caller is offered: as defined in the caller's scope.
    let callers = parent_id
        .as_deref()
        .into_iter()
        .chain(root_chat_id.as_deref());
    let scope = match pinned_scope {
        Some(scope) => scope,
        None => {
            crate::yaml_configs::mode_scope::mode_scope_of_chats(&gcx, callers, worktree.as_ref())
                .ok_or_else(|| crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE.to_string())?
        }
    };
    let mut params = resolve_subchat_params_in(gcx.clone(), tool_name, &scope).await?;
    let model = resolve_subchat_model_for_tool(gcx.clone(), tool_name, &params).await?;
    let cache_control = params.subchat_cache_control;
    let (autonomous_no_confirm, auto_approve_editing_tools, auto_approve_dangerous_commands) =
        resolve_subagent_confirmation_defaults(gcx.clone(), tool_name, &scope).await;

    let caps = try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| format!("failed to load caps: {:?}", e))?;

    let model_rec = resolve_chat_model(caps, &model)?;
    normalize_subchat_params_for_model(tool_name, &mut params, &model_rec);

    let bound_scope = scope;
    let worktree = resolve_subchat_worktree(gcx.clone(), parent_id.as_deref(), worktree).await;

    if let Some(requested_tools) = tools.as_ref().filter(|list| !list.is_empty()) {
        let known_names: std::collections::HashSet<String> = get_available_tools(gcx.clone())
            .await
            .into_iter()
            .map(|tool| tool.tool_description().name)
            .collect();
        let unknown: Vec<&String> = requested_tools
            .iter()
            .filter(|name| !known_names.contains(*name))
            .collect();
        if !unknown.is_empty() {
            warn!(
                "subchat '{}' requested tools not present in the registry (check config tool names): {:?}",
                tool_name, unknown,
            );
        }
    }

    let trace_parent = TraceParent::from_parts(parent_id.as_deref(), root_chat_id.as_deref());

    Ok(SubchatConfig {
        parent_inherited_launch: None,
        runner_lease_token: None,
        native_job_fence: None,
        unlimited_configured_steps: false,
        history_source_model: None,
        tool_name: tool_name.to_string(),
        stateful,
        autonomous_no_confirm,
        auto_approve_editing_tools,
        auto_approve_dangerous_commands,
        chat_id,
        title,
        parent_id,
        link_type,
        root_chat_id,
        tools: ToolsPolicy::from_option(tools),
        max_steps,
        prepend_system_prompt,
        wrap_up,
        task_meta,
        worktree,
        model,
        mode,
        n_ctx: params.subchat_n_ctx,
        implicit_context_window: false,
        max_new_tokens: params.subchat_max_new_tokens,
        temperature: params.subchat_temperature,
        reasoning_effort: params.subchat_reasoning_effort,
        cache_control,
        bound_scope: Some(bound_scope),
        parent_tool_call_id,
        parent_subchat_tx,
        abort_flag,
        abort_token: None,
        soft_abort: false,
        activity_stamp: None,
        background_agent_id: None,
        subchat_depth,
        final_step_force_answer: false,
        buddy_meta: None,
        step_progress: None,
        trace_parent,
    })
}

#[derive(Debug, Clone)]
pub struct ExplicitSubchatSpec {
    pub params: SubchatParameters,
    pub model: String,
    pub autonomous_no_confirm: bool,
}

pub async fn resolve_subchat_config_with_explicit_params(
    gcx: Arc<GlobalContext>,
    attribution_id: &str,
    spec: &ExplicitSubchatSpec,
    stateful: bool,
    chat_id: Option<String>,
    title: Option<String>,
    parent_id: Option<String>,
    link_type: Option<String>,
    root_chat_id: Option<String>,
    tools: Option<Vec<String>>,
    max_steps: usize,
    prepend_system_prompt: bool,
    mode: String,
    task_meta: Option<TaskMeta>,
    worktree: Option<WorktreeMeta>,
    parent_tool_call_id: Option<String>,
    parent_subchat_tx: Option<Arc<AMutex<mpsc::UnboundedSender<Value>>>>,
    abort_flag: Option<Arc<AtomicBool>>,
    subchat_depth: usize,
) -> Result<SubchatConfig, String> {
    let max_depth = crate::runtime_settings::current()
        .coordination
        .max_subchat_depth;
    if max_steps == 0 {
        return Err("max_steps must be > 0".to_string());
    }
    if subchat_depth >= max_depth {
        return Err(format!("subchat depth limit ({max_depth}) exceeded"));
    }
    if spec.model.trim().is_empty() {
        return Err(format!(
            "explicit subchat '{}' requires a resolved model id",
            attribution_id
        ));
    }
    if spec.params.subchat_n_ctx == 0 {
        return Err(format!(
            "subchat_n_ctx must be > 0 for '{}'",
            attribution_id
        ));
    }
    if spec.params.subchat_max_new_tokens == 0 {
        return Err(format!(
            "subchat_max_new_tokens must be > 0 for '{}'",
            attribution_id
        ));
    }

    let caps = try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| format!("failed to load caps: {:?}", e))?;
    let model_rec = resolve_chat_model(caps, &spec.model)?;
    if let Some(reason) = llm_endpoint_unusable_reason(&model_rec.base.endpoint) {
        return Err(format!(
            "model '{}' for '{}' is misconfigured: {}",
            spec.model, attribution_id, reason
        ));
    }
    let mut params = spec.params.clone();
    normalize_subchat_params_for_model(attribution_id, &mut params, &model_rec);

    let bound_scope = crate::yaml_configs::mode_scope::mode_scope_of_chats(
        &gcx,
        parent_id
            .as_deref()
            .into_iter()
            .chain(root_chat_id.as_deref()),
        worktree.as_ref(),
    )
    .ok_or_else(|| crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE.to_string())?;
    let worktree = resolve_subchat_worktree(gcx.clone(), parent_id.as_deref(), worktree).await;

    if let Some(requested_tools) = tools.as_ref().filter(|list| !list.is_empty()) {
        let known_names: std::collections::HashSet<String> = get_available_tools(gcx.clone())
            .await
            .into_iter()
            .map(|tool| tool.tool_description().name)
            .collect();
        let unknown: Vec<&String> = requested_tools
            .iter()
            .filter(|name| !known_names.contains(*name))
            .collect();
        if !unknown.is_empty() {
            warn!(
                "subchat '{}' requested tools not present in the registry (check config tool names): {:?}",
                attribution_id, unknown,
            );
        }
    }

    let trace_parent = TraceParent::from_parts(parent_id.as_deref(), root_chat_id.as_deref());

    Ok(SubchatConfig {
        parent_inherited_launch: None,
        runner_lease_token: None,
        native_job_fence: None,
        unlimited_configured_steps: false,
        history_source_model: None,
        tool_name: attribution_id.to_string(),
        stateful,
        autonomous_no_confirm: spec.autonomous_no_confirm,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
        chat_id,
        title,
        parent_id,
        link_type,
        root_chat_id,
        tools: ToolsPolicy::from_option(tools),
        max_steps,
        prepend_system_prompt,
        wrap_up: None,
        task_meta,
        worktree,
        model: model_rec.base.id.clone(),
        mode,
        n_ctx: params.subchat_n_ctx,
        implicit_context_window: false,
        max_new_tokens: params.subchat_max_new_tokens,
        temperature: params.subchat_temperature,
        reasoning_effort: params.subchat_reasoning_effort,
        cache_control: params.subchat_cache_control,
        parent_tool_call_id,
        parent_subchat_tx,
        abort_flag,
        abort_token: None,
        soft_abort: false,
        activity_stamp: None,
        background_agent_id: None,
        subchat_depth,
        final_step_force_answer: false,
        buddy_meta: None,
        step_progress: None,
        trace_parent,
        bound_scope: Some(bound_scope),
    })
}

pub async fn run_subchat_once_with_explicit_params(
    gcx: Arc<GlobalContext>,
    attribution_id: &str,
    spec: &ExplicitSubchatSpec,
    messages: Vec<ChatMessage>,
    parent_tool_call_id: String,
    parent_subchat_tx: Arc<AMutex<mpsc::UnboundedSender<Value>>>,
    parent_abort_flag: Arc<AtomicBool>,
    parent_depth: usize,
    parent_task_meta: Option<TaskMeta>,
    parent_worktree: Option<WorktreeMeta>,
    trace_parent: TraceParent,
) -> Result<SubchatResult, String> {
    let mut config = resolve_subchat_config_with_explicit_params(
        gcx.clone(),
        attribution_id,
        spec,
        false,
        None,
        None,
        None,
        None,
        None,
        Some(vec![]),
        AUXILIARY_TEXT_STEPS,
        false,
        "agent".to_string(),
        parent_task_meta,
        parent_worktree,
        Some(parent_tool_call_id),
        Some(parent_subchat_tx),
        Some(parent_abort_flag),
        parent_depth + 1,
    )
    .await?;
    config.trace_parent = trace_parent;

    run_subchat(gcx, messages, config).await
}

fn has_final_answer(messages: &[ChatMessage]) -> bool {
    messages
        .last()
        .filter(|m| m.role == "assistant")
        .map(|m| m.tool_calls.as_ref().map_or(true, |tc| tc.is_empty()))
        .unwrap_or(false)
}

fn stateful_thread_from_config(chat_id: &str, config: &SubchatConfig) -> ThreadParams {
    let tool_use = match &config.tools {
        ToolsPolicy::All => "agent".to_string(),
        ToolsPolicy::None => "none".to_string(),
        ToolsPolicy::Only(v) => v.join(","),
        ToolsPolicy::Supervised {
            tools, ..
        } => {
            if tools.is_empty() {
                "none".into()
            } else {
                tools.join(",")
            }
        }
    };
    let task_meta = task_meta_for_stateful_subchat(config);

    let mut thread = ThreadParams {
        id: chat_id.to_string(),
        title: config
            .title
            .clone()
            .unwrap_or_else(|| "Subchat".to_string()),
        model: config.model.clone(),
        mode: config.mode.clone(),
        tool_use,
        task_meta,
        worktree: config.worktree.clone(),
        parent_id: config.parent_id.clone(),
        link_type: config.link_type.clone(),
        root_chat_id: config.root_chat_id.clone(),
        autonomous_no_confirm: config.autonomous_no_confirm,
        auto_approve_editing_tools: config.auto_approve_editing_tools,
        auto_approve_dangerous_commands: config.auto_approve_dangerous_commands,
        buddy_meta: config.buddy_meta.clone(),
        context_tokens_cap: config.context_tokens_cap(),
        admission_scope: config
            .bound_scope
            .as_ref()
            .map(|scope| scope.to_admission()),
        ..Default::default()
    };
    if let Some(inherited) = &config.parent_inherited_launch {
        thread.temperature = inherited.temperature.clone();
        thread.frequency_penalty = inherited.frequency_penalty.clone();
        thread.max_tokens = inherited.max_tokens.clone();
        thread.boost_reasoning = inherited.boost_reasoning.clone();
        thread.reasoning_effort = inherited.reasoning_effort.clone();
        thread.thinking_budget = inherited.thinking_budget.clone();
        thread.parallel_tool_calls = inherited.parallel_tool_calls.clone();
        thread.context_tokens_cap = inherited.context_tokens_cap.clone();
        thread.recovery_policy = inherited.recovery_policy.clone();
        thread.include_project_info = inherited.include_project_info.clone();
        thread.auto_enrichment_enabled = inherited.auto_enrichment_enabled.clone();
        thread.allow_mcp_tools = inherited.allow_mcp_tools;
        thread.allow_skills_tools = inherited.allow_skills_tools;
        thread.auto_compact_enabled = inherited.auto_compact_enabled.clone();
        thread.auto_compression_cap = inherited.auto_compression_cap.clone();
        thread.auto_compression_cap_pending = inherited.auto_compression_cap_pending.clone();
        thread.tool_use = inherited.tool_use.clone();
    }
    // A pending cap resolves against the child's own request window, never the
    // parent's; an unknown model window falls back as it does for requests.
    thread.resolve_pending_compression_cap(Some(subchat_request_window(config)));
    thread
}

/// The launch request window, with an unknown model window replaced as requests do.
fn subchat_request_window(config: &SubchatConfig) -> usize {
    crate::chat::prepare::effective_context_window(config.n_ctx, None)
}

/// The proactive compression threshold a launched child thread starts with.
pub fn launch_auto_compression_cap(config: &SubchatConfig) -> Option<usize> {
    stateful_thread_from_config("", config).auto_compression_cap
}

/// `scope` is the subagent's caller's.
async fn resolve_subagent_confirmation_defaults(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> (bool, bool, bool) {
    crate::yaml_configs::mode_scope::committed_subagent_config(&gcx, scope, tool_name, None)
        .await
        .map(|config| {
            (
                config.subchat.autonomous_no_confirm.unwrap_or(false),
                config.subchat.auto_approve_editing_tools.unwrap_or(false),
                config
                    .subchat
                    .auto_approve_dangerous_commands
                    .unwrap_or(false),
            )
        })
        .unwrap_or_default()
}

fn is_subagentic_link_type(link_type: &str) -> bool {
    !matches!(link_type, "handoff" | "mode_transition" | "branch")
}

fn trace_thread_from_config(chat_id: &str, config: &SubchatConfig) -> ThreadParams {
    let mut thread = stateful_thread_from_config(chat_id, config);
    if !config.stateful {
        thread.link_type = Some(crate::chat::trajectories::internal_trace_link_type(
            &config.tool_name,
        ));
        thread.root_chat_id = config
            .trace_parent
            .trace_folder_owner()
            .or_else(|| thread.root_chat_id.clone())
            .or_else(|| config.parent_id.clone())
            .or_else(|| Some(crate::chat::trajectories::UNATTRIBUTED_TRACES_DIR.to_string()));
    }
    thread
}

/// Collaboration thread forks write no trajectory, trace, progress snapshot or
/// persistence topic on any path (success, failure, abort): their only durable
/// output is the answer the run publishes to the thread, with its captured
/// artifacts. Their stateless Python workspace keeps its scoped location.
fn is_collaboration_fork(config: &SubchatConfig) -> bool {
    config.tool_name == crate::chat::collaboration::runner::protocol::FORK_TOOL_NAME
        || config
            .chat_id
            .as_deref()
            .is_some_and(crate::chat::collaboration::runner::is_fork)
}

fn should_persist_subchat_trajectory(config: &SubchatConfig) -> bool {
    if is_collaboration_fork(config) {
        return false;
    }
    config.stateful || !matches!(config.tool_name.as_str(), "mode_transition" | "skill_fork")
}

fn text_only_helper(config: &SubchatConfig) -> bool {
    !config.stateful
        && matches!(
            config.tool_name.as_str(),
            "skill_fork" | "memory_analyst" | "memo_extraction" | "kg_enrich" | "kg_deprecate"
        )
        && matches!(config.tools, ToolsPolicy::None)
}

type SubchatProgressMessages = Arc<SubchatProgressState>;

struct SubchatProgressState {
    messages: StdMutex<Vec<ChatMessage>>,
    trace: StdMutex<Option<TracePublication>>,
}

struct TracePublication {
    latest: tokio::sync::watch::Sender<Option<(u64, Vec<ChatMessage>)>>,
    #[cfg(test)]
    status: tokio::sync::watch::Receiver<
        refact_runtime_api::event_bus::payload::ChatPersistencePayload,
    >,
}

fn new_subchat_progress(messages: Vec<ChatMessage>) -> SubchatProgressMessages {
    Arc::new(SubchatProgressState {
        messages: StdMutex::new(messages),
        trace: StdMutex::default(),
    })
}

fn publish_subchat_trace(
    app: &AppState,
    thread: &ThreadParams,
    progress: &SubchatProgressState,
    messages: &[ChatMessage],
) {
    use refact_runtime_api::event_bus::{
        Topic,
        payload::{ChatPersistenceFailure, ChatPersistencePayload, ChatPersistenceState},
    };
    use crate::event_bus_core::{chat_key, hub::Partition};
    let mut slot = progress.trace.lock().unwrap();
    let publication = slot.get_or_insert_with(|| {
        let (latest, mut snapshots) =
            tokio::sync::watch::channel::<Option<(u64, Vec<ChatMessage>)>>(None);
        let mut payload = ChatPersistencePayload {
            incarnation: Uuid::new_v4().simple().to_string(),
            live_version: 0,
            saved_version: None,
            pending_since: None,
            state: ChatPersistenceState::Pending,
        };
        #[cfg(test)]
        let (status_tx, status) = tokio::sync::watch::channel(payload.clone());
        let gcx = app.gcx.clone();
        let thread = thread.clone();
        let authority = crate::tasks::storage::TaskPublicationScope::capture();
        let worker: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
            Box::pin(async move {
                let key = chat_key(&gcx, Topic::ChatPersistence, &thread.id);
                while snapshots.changed().await.is_ok() {
                    let Some((version, messages)) = snapshots.borrow_and_update().clone() else {
                        continue;
                    };
                    payload.live_version = version;
                    payload
                        .pending_since
                        .get_or_insert(chrono::Utc::now().timestamp_millis().max(0) as u64);
                    payload.state = ChatPersistenceState::Pending;
                    #[cfg(test)]
                    status_tx.send_replace(payload.clone());
                    let _ = gcx.event_bus.publish(
                        Partition::Project,
                        key.clone(),
                        &payload,
                        Some(&payload),
                    );
                    let export = Box::pin(crate::chat::trajectories::save_trajectory_as_checked(
                        gcx.clone(),
                        &thread,
                        &messages,
                    ));
                    match authority.run(export).await {
                        Ok(()) => {
                            payload.saved_version = Some(version);
                            payload.pending_since = None;
                            payload.state = ChatPersistenceState::Saved;
                        }
                        Err(error) => {
                            warn!(%error, chat_id = %thread.id, "Subchat trace was not saved");
                            payload.state = ChatPersistenceState::Failed {
                                reason: ChatPersistenceFailure::StorageUnavailable,
                            };
                        }
                    }
                    #[cfg(test)]
                    status_tx.send_replace(payload.clone());
                    let _ = gcx.event_bus.publish(
                        Partition::Project,
                        key.clone(),
                        &payload,
                        Some(&payload),
                    );
                }
            });
        tokio::spawn(worker);
        TracePublication {
            latest,
            #[cfg(test)]
            status,
        }
    });
    let version = publication
        .latest
        .borrow()
        .as_ref()
        .map_or(1, |(version, _)| version + 1);
    publication
        .latest
        .send_replace(Some((version, messages.to_vec())));
}

#[cfg(test)]
async fn wait_subchat_trace(progress: &SubchatProgressState, saved: bool) {
    let (mut status, target) = {
        let trace = progress.trace.lock().unwrap();
        let trace = trace.as_ref().unwrap();
        let target = trace.latest.borrow().as_ref().unwrap().0;
        (trace.status.clone(), target)
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        status.wait_for(|status| {
            status.live_version >= target
                && if saved {
                    status
                        .saved_version
                        .is_some_and(|version| version >= target)
                } else {
                    matches!(
                        status.state,
                        refact_runtime_api::event_bus::payload::ChatPersistenceState::Failed { .. }
                    )
                }
        }),
    )
    .await
    .unwrap()
    .unwrap();
}

fn record_subchat_progress(progress: &SubchatProgressMessages, messages: &[ChatMessage]) {
    let mut slot = match progress.messages.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    *slot = messages.to_vec();
}

async fn runner_owned_session(
    app: &AppState,
    config: &SubchatConfig,
    chat_id: &str,
) -> Option<Arc<AMutex<crate::chat::types::ChatSession>>> {
    if !config.stateful {
        return None;
    }
    let session = app.chat.sessions.read().await.get(chat_id).cloned()?;
    let owned = {
        let session = session.lock().await;
        !session.closed && session.runner_owned_by(config.runner_lease_token.as_deref())
    };
    owned.then_some(session)
}

fn runner_custody_thread(
    app: &AppState,
    config: &SubchatConfig,
    thread: &ThreadParams,
) -> ThreadParams {
    let mut effective = thread.clone();
    let Some(agent_id) = config.background_agent_id.as_deref() else {
        return effective;
    };
    let Some(saved) = app.agent_executions.saved_config(agent_id) else {
        return effective;
    };
    let (Some(old), Some(new)) = (thread.task_meta.as_ref(), saved.task_meta.as_ref()) else {
        return effective;
    };
    let mut custody_only = old.clone();
    custody_only.planner_chat_id = new.planner_chat_id.clone();
    let Some(owner) = new
        .planner_chat_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    else {
        return effective;
    };
    if old.role != "agents"
        || old.agent_id.as_deref() != Some(agent_id)
        || custody_only != *new
        || saved.chat_id.as_deref() != Some(thread.id.as_str())
        || saved.background_agent_id.as_deref() != Some(agent_id)
        || saved.worktree != thread.worktree
        || saved.link_type != thread.link_type
        || saved.parent_id.as_deref() != Some(owner)
        || saved.root_chat_id.as_deref() != Some(owner)
        || saved.trace_parent != TraceParent::rooted(owner, owner)
    {
        return effective;
    }
    // Only custody fields come from the registry CAS. The exact live attachment
    // and runner lease/history checks remain mandatory at every use site.
    effective.task_meta = Some(new.clone());
    effective.parent_id = saved.parent_id;
    effective.root_chat_id = saved.root_chat_id;
    effective
}

#[cfg(test)]
tokio::task_local! {
    /// Parks a subchat as it starts preparing its request.
    static SUBCHAT_PREPARE_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[cfg(test)]
tokio::task_local! {
    static BEFORE_RUNNER_SAVE_COMMIT: std::cell::RefCell<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>;
    static RUNNER_SAVE_WAITING_FOR_SESSION: Arc<tokio::sync::Notify>;
}

async fn save_through_runner_session(
    app: &AppState,
    config: &SubchatConfig,
    thread: &ThreadParams,
    messages: &[ChatMessage],
    custody: RunnerCheckoutCustody,
) -> Option<Result<(), String>> {
    for attempt in 0..6 {
        let result = save_through_runner_session_once(app, config, thread, messages, custody).await;
        let busy = matches!(&result, Some(Err(error)) if matches!(error.as_str(),
            "Runner session registry busy; retain progress" | "Runner session busy; retain progress" | "Parent checkout transition in progress; retain source and retry"));
        if !busy || attempt == 5 || app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return result;
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(25 << attempt)) => {},
            _ = crate::background_tasks::wait_for_shutdown(app.gcx.clone()) => return result,
        }
    }
    unreachable!()
}

async fn save_through_runner_session_once(
    app: &AppState,
    config: &SubchatConfig,
    thread: &ThreadParams,
    messages: &[ChatMessage],
    custody: RunnerCheckoutCustody,
) -> Option<Result<(), String>> {
    if !config.stateful {
        return None;
    }
    let session = app.chat.sessions.read().await.get(&thread.id).cloned();
    let Some(session) = session else {
        return Some(Err(
            "Runner session is unavailable; refusing to save a stale checkout".into(),
        ));
    };
    let _transition = match crate::chat::worktree_lifecycle::try_transition_lock(&session) {
        Ok(transition) => transition,
        Err(error) => return Some(Err(error)),
    };
    let effective_thread = runner_custody_thread(app, config, thread);
    let thread = &effective_thread;
    let (version, source, requests, aborted, interrupted) = {
        let guarded = session.lock().await;
        if !guarded.runner_owned_by(config.runner_lease_token.as_deref())
            || !guarded.runner_history_unchanged()
        {
            return Some(Err("Runner no longer owns the current session".into()));
        }
        (
            guarded.trajectory_version,
            guarded.work_project_root.clone(),
            guarded.recent_request_ids.clone(),
            guarded.abort_flag.load(Ordering::Acquire),
            guarded.user_interrupt_flag.load(Ordering::Acquire),
        )
    };
    {
        let guarded = session.lock().await;
        let sessions = match app.chat.sessions.try_read() {
            Ok(sessions) => sessions,
            Err(_) => return Some(Err("Runner session registry busy; retain progress".into())),
        };
        if !sessions
            .get(&thread.id)
            .is_some_and(|current| Arc::ptr_eq(current, &session))
        {
            return Some(Err(
                "Runner session changed before reference authorization".into()
            ));
        }
        if let Err(error) = crate::chat::worktree_lifecycle::check_unchanged_attachment(
            &guarded,
            &runner_custody_thread(app, config, thread),
        ) {
            return Some(Err(error));
        }
    }
    if let Err(error) =
        register_stateful_subchat_worktree(app.gcx.clone(), &thread.id, thread, custody).await
    {
        return Some(Err(error));
    }
    #[cfg(test)]
    if let Some((entered, release)) = BEFORE_RUNNER_SAVE_COMMIT
        .try_with(|barrier| barrier.borrow_mut().take())
        .ok()
        .flatten()
    {
        entered.notify_one();
        release.notified().await;
    }
    {
        let mut live = match session.try_lock() {
            Ok(live) => live,
            Err(_) => {
                #[cfg(test)]
                let _ = RUNNER_SAVE_WAITING_FOR_SESSION.try_with(|notify| notify.notify_one());
                tokio::select! {
                    biased;
                    _ = app.gcx.shutdown.cancelled() => return Some(Err("Engine stopping; retain runner progress".into())),
                    live = tokio::time::timeout(std::time::Duration::from_secs(5), session.lock()) => match live {
                        Ok(live) => live,
                        Err(_) => return Some(Err("Timed out waiting to save retained runner progress".into())),
                    },
                }
            }
        };
        let sessions = match app.chat.sessions.try_read() {
            Ok(sessions) => sessions,
            Err(_) => return Some(Err("Runner session registry busy; retain progress".into())),
        };
        if !sessions
            .get(&thread.id)
            .is_some_and(|current| Arc::ptr_eq(current, &session))
        {
            return Some(Err("Runner session changed; refusing stale progress".into()));
        }
        let effective_thread = runner_custody_thread(app, config, thread);
        if let Err(error) =
            crate::chat::worktree_lifecycle::check_unchanged_attachment(&live, &effective_thread)
        {
            return Some(Err(error));
        }
        if !live.runner_owned_by(config.runner_lease_token.as_deref())
            || !live.runner_history_unchanged()
            || live.work_project_root != source
            || live.recent_request_ids != requests
            || live.abort_flag.load(Ordering::Acquire) != aborted
            || live.user_interrupt_flag.load(Ordering::Acquire) != interrupted
            || !live.command_queue.is_empty()
        {
            return Some(Err(
                "Runner no longer owns the current session; retain its history and checkout".into(),
            ));
        }
        if live.trajectory_version != version {
            return Some(Err("Runner session busy; retain progress".into()));
        }
        live.mirror_runner_messages(messages.to_vec());
        live.increment_version();
    }
    crate::chat::trajectories::maybe_save_trajectory_background(app.clone(), session);
    Some(Ok(()))
}

/// Saves the runner's progress. A checkout part-way through a git operation
/// (and so on a detached HEAD) is accepted here; see `RunnerCheckoutCustody`.
async fn save_subchat_trajectory(
    app: &AppState,
    config: &SubchatConfig,
    thread: &ThreadParams,
    messages: &[ChatMessage],
) -> Result<(), String> {
    save_subchat_trajectory_with(
        app,
        config,
        thread,
        messages,
        RunnerCheckoutCustody::Progress,
    )
    .await
}

/// The save that ends a stateful run. Finishing is where the checkout must be
/// back on its registered branch; an aborted run is not finished work, so it
/// keeps progress custody.
async fn save_ended_subchat_trajectory(
    app: &AppState,
    config: &SubchatConfig,
    chat_id: &str,
    messages: &[ChatMessage],
    aborted: bool,
) -> Result<(), String> {
    let thread = stateful_thread_from_config(chat_id, config);
    let custody = if aborted {
        RunnerCheckoutCustody::Progress
    } else {
        RunnerCheckoutCustody::Completion
    };
    save_subchat_trajectory_with(app, config, &thread, messages, custody).await
}

async fn save_subchat_trajectory_with(
    app: &AppState,
    config: &SubchatConfig,
    thread: &ThreadParams,
    messages: &[ChatMessage],
    custody: RunnerCheckoutCustody,
) -> Result<(), String> {
    save_through_runner_session(app, config, thread, messages, custody)
        .await
        .expect("stateful runner snapshot requires a live owner")
}

async fn refresh_live_context_window(ccx: &Arc<AMutex<AtCommandsContext>>, config: &SubchatConfig) {
    refresh_context_window_for_thread(ccx, config, None).await;
}

async fn refresh_context_window_for_thread(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    live_thread: Option<&ThreadParams>,
) {
    let (app, chat_id) = {
        let context = ccx.lock().await;
        (context.app.clone(), context.chat_id.clone())
    };
    let Some(session) = runner_owned_session(&app, config, &chat_id).await else {
        return;
    };
    let custody = {
        let session = session.lock().await;
        let thread =
            runner_custody_thread(&app, config, &stateful_thread_from_config(&chat_id, config));
        if session.runner_owned_by(config.runner_lease_token.as_deref())
            && session.runner_history_unchanged()
            && crate::chat::worktree_lifecycle::check_unchanged_attachment(&session, &thread)
                .is_ok()
        {
            Some((thread.task_meta, thread.root_chat_id))
        } else {
            None
        }
    };
    if let Some((meta, root)) = custody {
        let mut context = ccx.lock().await;
        context.task_meta = meta;
        if let Some(root) = root {
            context.root_chat_id = root;
        }
    }
    if matches!(config.tools, ToolsPolicy::Supervised { .. }) {
        return;
    }
    let (live_cap, live_model) = if let Some(thread) = live_thread {
        (thread.context_tokens_cap, thread.model.clone())
    } else {
        let session = session.lock().await;
        (
            session.thread.context_tokens_cap,
            if config.parent_inherited_launch.is_some() {
                session.thread.model.clone()
            } else {
                config.model.clone()
            },
        )
    };
    let model_n_ctx = match try_load_caps_quickly_if_not_present(app.gcx.clone(), 0).await {
        Ok(caps) => resolve_chat_model(caps, &live_model)
            .ok()
            .map(|model| model.base.n_ctx),
        Err(_) => None,
    };
    // A resolved model is normalized as request preparation does, so an unknown model
    // window uses the fallback rather than a raw or stale cap.
    let window = match (live_cap.filter(|cap| *cap > 0), model_n_ctx) {
        (_, Some(model)) => crate::chat::prepare::effective_context_window(model, live_cap),
        (Some(cap), None) => cap,
        (None, None) => return,
    };
    ccx.lock().await.n_ctx = window;
}

/// Acknowledges what the runner's history `messages` holds once the chat's
/// committed history is shown to hold it: the agent's queued mail is consumed,
/// and the chat's tool-job envelopes the runner landed are settled (removed, and
/// their jobs acknowledged). Proof is the committed snapshot itself, never its
/// version alone: what a newer snapshot lacks (an edit took it out before the
/// writer captured it) is not acknowledged. Before that commit, or when it fails
/// (a save failure, a backing conflict), nothing is acknowledged: the mail stays
/// claimable and each job keeps its result for whoever owns the chat next.
/// Returns whether everything held was acknowledged.
pub async fn acknowledge_saved_runner_deliveries(
    app: &AppState,
    agent_id: &str,
    chat_id: &str,
    messages: &[ChatMessage],
) -> bool {
    let held = |id: &str| {
        messages
            .iter()
            .any(|message| refact_core::chat_types::delivery_id_of_message(message) == Some(id))
    };
    let mail = app
        .agents
        .pending_deliveries(agent_id)
        .await
        .into_iter()
        .filter(|delivery| held(&delivery.id))
        .map(|delivery| delivery.id)
        .collect::<Vec<_>>();
    let session = app.chat.sessions.committed_session(chat_id);
    let envelopes = match session.as_ref() {
        Some(session) => session
            .lock()
            .await
            .pending_deliveries
            .iter()
            .filter(|pending| pending.deferred_job.is_some() && held(&pending.id))
            .cloned()
            .collect::<Vec<_>>(),
        None => Vec::new(),
    };
    let mut acknowledged = true;
    if !mail.is_empty() || !envelopes.is_empty() {
        let ids = mail
            .iter()
            .cloned()
            .chain(envelopes.iter().map(|envelope| envelope.id.clone()))
            .collect::<Vec<_>>();
        let committed = match session.as_ref() {
            Some(session) => {
                crate::chat::trajectories::committed_deliveries(app, session, &ids).await
            }
            None => Err("Runner chat is no longer open".to_string()),
        };
        match committed {
            Ok(durable) => {
                for id in mail.iter().filter(|id| durable.contains(*id)) {
                    if let Err(error) = app.agents.consume_delivery(agent_id, id).await {
                        warn!(%agent_id, %id, %error, "Failed to mark durable runner delivery consumed");
                        acknowledged = false;
                    }
                }
                let durable_envelopes = envelopes
                    .iter()
                    .filter(|envelope| durable.contains(&envelope.id))
                    .cloned()
                    .collect::<Vec<_>>();
                if let Some(session) = session.as_ref() {
                    crate::chat::tool_job_delivery::settle_runner_landed_envelopes(
                        app,
                        session,
                        &durable_envelopes,
                    )
                    .await;
                }
                if durable.len() < ids.len() {
                    warn!(%agent_id, %chat_id, "Runner deliveries the committed history lacks stay unacknowledged");
                    acknowledged = false;
                }
            }
            Err(error) => {
                warn!(%agent_id, %chat_id, %error, "Runner deliveries stay unacknowledged until their snapshot is saved");
                acknowledged = false;
            }
        }
    }
    crate::agents::delivery::publish_runner_queue(app, agent_id).await;
    acknowledged
}

async fn persist_subchat_progress(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    progress: &SubchatProgressMessages,
    messages: &[ChatMessage],
) -> Result<(), String> {
    record_subchat_progress(progress, messages);
    if messages.is_empty() || !should_persist_subchat_trajectory(config) {
        return Ok(());
    }

    let (gcx, chat_id) = {
        let cgcx = ccx.lock().await;
        (cgcx.global_context.clone(), cgcx.chat_id.clone())
    };

    let thread = trace_thread_from_config(&chat_id, config);
    let app = AppState::from_gcx(gcx.clone()).await;
    if !config.stateful {
        publish_subchat_trace(&app, &thread, progress, messages);
    }
    let accepted = if config.stateful {
        save_subchat_trajectory(&app, config, &thread, messages).await
    } else {
        Ok(())
    };
    match accepted {
        Ok(()) => {
            if let Some(agent_id) = config.background_agent_id.as_deref() {
                acknowledge_saved_runner_deliveries(&app, agent_id, &chat_id, messages).await;
            }
        }
        Err(error) => {
            return Err(format!(
                "Runner progress save refused; retained progress and delivery payloads: {error}"
            ))
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub async fn mirror_subchat_messages_into_session(
    app: &AppState,
    chat_id: &str,
    messages: &[ChatMessage],
) {
    let session_arc = {
        let sessions = app.chat.sessions.read().await;
        sessions.get(chat_id).cloned()
    };
    let Some(session_arc) = session_arc else {
        return;
    };
    let mut session = session_arc.lock().await;
    if session.closed {
        return;
    }
    if !session.is_runner_owned_subagent_view() && session.trajectory_dirty {
        return;
    }
    session.mirror_runner_messages(messages.to_vec());
}

fn take_subchat_progress(progress: &SubchatProgressMessages) -> Vec<ChatMessage> {
    match progress.messages.lock() {
        Ok(slot) => slot.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

async fn save_failed_subchat_trajectory(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    config: &SubchatConfig,
    progress: &SubchatProgressMessages,
    error: &str,
) {
    if !should_persist_subchat_trajectory(config) {
        return;
    }
    let mut messages = take_subchat_progress(progress);
    if messages.is_empty() {
        return;
    }

    let diagnostic = make_ui_only_error_message(error);
    if !is_abort_error(error)
        && !messages.last().is_some_and(|message| {
            message.role == ERROR_ROLE
                && (message.content.content_text_only() == diagnostic.content.content_text_only()
                    || (error.starts_with(OUTPUT_LIMIT_ERROR_PREFIX)
                        && message
                            .content
                            .content_text_only()
                            .starts_with(OUTPUT_LIMIT_ERROR_PREFIX)))
        })
    {
        append_error_message_deduped(&mut messages, diagnostic);
    }

    let thread = trace_thread_from_config(chat_id, config);
    let app = AppState::from_gcx(gcx).await;
    if !config.stateful {
        publish_subchat_trace(&app, &thread, progress, &messages);
        return;
    }
    if let Err(error) = save_subchat_trajectory(&app, config, &thread, &messages).await {
        warn!("Failed to save trajectory: {}", error);
    }
}

fn task_meta_for_stateful_subchat(config: &SubchatConfig) -> Option<TaskMeta> {
    let mut task_meta = config.task_meta.clone()?;
    if task_meta.role == "planner"
        && config
            .link_type
            .as_deref()
            .map(is_subagentic_link_type)
            .unwrap_or(false)
    {
        task_meta.role = "subchats".to_string();
    }
    Some(task_meta)
}

pub(crate) fn stable_subchat_chat_id(
    config: &SubchatConfig,
    fresh_id: impl FnOnce() -> String,
) -> String {
    if let Some(chat_id) = config
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|chat_id| !chat_id.is_empty())
    {
        return chat_id.to_string();
    }
    if let Some(agent_id) = config
        .background_agent_id
        .as_deref()
        .map(str::trim)
        .filter(|agent_id| !agent_id.is_empty())
    {
        return format!("subchat-{agent_id}");
    }
    fresh_id()
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::{SubchatConfig, ToolsPolicy, TraceParent};

    /// Claims `session` for a run of `config` (its lease identity and its agent),
    /// armed to hand the chat back on release as the run's own lease is.
    pub async fn claim_run_lease(
        app: &crate::app_state::AppState,
        session: &std::sync::Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
        chat_id: &str,
        config: &SubchatConfig,
    ) -> Result<super::RunnerLeaseGuard, String> {
        let mut guard = {
            let mut live = session.lock().await;
            super::RunnerLeaseGuard::claim(session, &mut live, config)?
        };
        let agent = super::run_hand_back_agent(app, config).await;
        guard.hand_off_on_drop(
            app,
            chat_id,
            agent
                .as_ref()
                .map(|(id, generation)| (id.as_str(), *generation)),
        );
        Ok(guard)
    }

    /// Lets the chat go as the run's own release does (`release_runner_chat`).
    pub async fn release_run_lease(
        app: &crate::app_state::AppState,
        chat_id: &str,
        config: &SubchatConfig,
        guard: super::RunnerLeaseGuard,
    ) {
        super::release_runner_chat(app, chat_id, config, &mut Some(guard)).await;
    }

    pub fn minimal_config(chat_id: &str, parent: &str) -> SubchatConfig {
        SubchatConfig {
            parent_inherited_launch: None,
            runner_lease_token: None,
            native_job_fence: None,
            unlimited_configured_steps: false,
            history_source_model: None,
            tool_name: "subagent".into(),
            stateful: true,
            autonomous_no_confirm: false,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            chat_id: Some(chat_id.into()),
            title: Some("child".into()),
            parent_id: Some(parent.into()),
            link_type: Some("subagent".into()),
            root_chat_id: Some(parent.into()),
            tools: ToolsPolicy::None,
            max_steps: 1,
            prepend_system_prompt: false,
            wrap_up: None,
            task_meta: None,
            worktree: None,
            model: "test/model".into(),
            mode: "agent".into(),
            n_ctx: 4096,
            implicit_context_window: false,
            max_new_tokens: 512,
            temperature: None,
            reasoning_effort: None,
            cache_control: crate::llm::params::CacheControl::Ephemeral,
            parent_tool_call_id: None,
            parent_subchat_tx: None,
            abort_flag: None,
            abort_token: None,
            soft_abort: false,
            background_agent_id: None,
            subchat_depth: 1,
            final_step_force_answer: false,
            buddy_meta: None,
            step_progress: None,
            activity_stamp: None,
            trace_parent: TraceParent::rooted(parent, parent),
            bound_scope: None,
        }
    }
}

pub fn prepare_child_history(messages: &[ChatMessage], config: &SubchatConfig) -> Vec<ChatMessage> {
    let mut selected = sanitize_messages_for_new_thread(messages);
    let same_model = config.history_source_model.as_deref() == Some(config.model.as_str());
    for (target, source) in selected.iter_mut().zip(
        messages
            .iter()
            .filter(|message| !is_never_model_visible(message)),
    ) {
        if let (Some(route), Some(agent), Some(chat)) = (
            source.extra.get("route"),
            config.background_agent_id.as_deref(),
            config.chat_id.as_deref(),
        ) {
            if source.role == "event"
                && source
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == crate::agents::push::NOTICE_SPAWN)
                && route["kind"] == "subagent_brief"
                && route["to"]["agent_id"] == agent
                && route["to"]["chat_id"] == chat
                && route["from"]["chat_id"].as_str() == config.parent_id.as_deref()
            {
                target.extra.insert("route".into(), route.clone());
            }
        }
        if same_model {
            target.thinking_blocks = source.thinking_blocks.clone();
            target.reasoning_content = source.reasoning_content.clone();
            target.server_content_blocks = source.server_content_blocks.clone();
        }
    }
    selected
}

fn prepare_subchat_run_history(
    messages: Vec<ChatMessage>,
    config: &SubchatConfig,
    resuming: bool,
) -> Vec<ChatMessage> {
    if resuming {
        messages
    } else {
        prepare_child_history(&messages, config)
    }
}

pub async fn run_subchat(
    gcx: Arc<GlobalContext>,
    messages: Vec<ChatMessage>,
    config: SubchatConfig,
) -> Result<SubchatResult, String> {
    run_subchat_with_lease(gcx, messages, config, None).await
}

pub fn run_subchat_with_lease(
    gcx: Arc<GlobalContext>,
    messages: Vec<ChatMessage>,
    config: SubchatConfig,
    runner_guard: Option<RunnerLeaseGuard>,
) -> futures::future::BoxFuture<'static, Result<SubchatResult, String>> {
    Box::pin(async move {
        run_subchat_with_lease_body(gcx, messages, config, runner_guard, ResultMode::Immediate)
            .await
            .map(|(result, _)| result)
    })
}

enum ResultMode<'a> {
    Immediate,
    Deferred,
    Correction(&'a mut BackgroundResultBoundary),
}

/// A correction borrows the previous answer's lease until it produces a replacement.
pub fn run_subchat_for_background_result(
    gcx: Arc<GlobalContext>,
    messages: Vec<ChatMessage>,
    mut config: SubchatConfig,
    runner_guard: Option<RunnerLeaseGuard>,
    correction: Option<&mut BackgroundResultBoundary>,
) -> futures::future::BoxFuture<'_, Result<(SubchatResult, Option<BackgroundResultBoundary>), String>>
{
    if let Some(previous) = &correction {
        config.runner_lease_token = Some(previous.lease.token.clone());
        config.prepend_system_prompt = false;
    } else if let Some(guard) = &runner_guard {
        config.runner_lease_token = Some(guard.token.clone());
    }
    Box::pin(run_subchat_with_lease_body(
        gcx,
        messages,
        config,
        runner_guard,
        correction.map_or(ResultMode::Deferred, ResultMode::Correction),
    ))
}

async fn run_subchat_with_lease_body(
    gcx: Arc<GlobalContext>,
    mut messages: Vec<ChatMessage>,
    config: SubchatConfig,
    runner_guard: Option<RunnerLeaseGuard>,
    result_mode: ResultMode<'_>,
) -> Result<(SubchatResult, Option<BackgroundResultBoundary>), String> {
    if let ToolsPolicy::Supervised {
        budget, ..
    } = &config.tools
    {
        for message in &mut messages {
            if let Some(goal) = message.extra.get_mut("goal").and_then(Value::as_object_mut) {
                let mut budget = budget.clone();
                budget.supervised = true;
                goal.insert(
                    "budget".into(),
                    serde_json::to_value(budget).map_err(|error| error.to_string())?,
                );
            }
        }
    }
    let scope = match background_budget::producer_for(&config.tool_name, config.buddy_meta.as_ref())
    {
        Some(producer) => {
            let root = config
                .worktree
                .as_ref()
                .map(|worktree| worktree.source_workspace_root.clone())
                .or_else(|| {
                    config
                        .bound_scope
                        .as_ref()?
                        .root()
                        .map(std::path::Path::to_owned)
                })
                .or_else(|| {
                    gcx.documents_state
                        .workspace_folders
                        .lock()
                        .unwrap()
                        .first()
                        .cloned()
                });
            let Some(root) = root else {
                return Err(format!(
                    "{}: no trusted workspace root for automatic producer {producer} (invalid request, not retried)",
                    background_budget::BUDGET_ERROR_PREFIX
                ));
            };
            Some(background_budget::BackgroundScope {
                producer,
                workspace_root: background_budget::canonical_root(root).await?,
            })
        }
        None => None,
    };
    background_budget::with_scope(
        scope,
        run_subchat_with_lease_scoped(gcx, messages, config, runner_guard, result_mode),
    )
    .await
}

/// Lets the chat go: releases this runner's lease on it, then hands back what
/// reached the chat while the runner held it, unless another claim of the chat
/// came since. Cancelled at any await, the guard's drop finishes both.
pub(crate) async fn release_runner_chat(
    app: &AppState,
    chat_id: &str,
    config: &SubchatConfig,
    runner_guard: &mut Option<RunnerLeaseGuard>,
) {
    let Some(mut guard) = runner_guard.take() else {
        return;
    };
    if guard.hand_off.is_none() {
        let agent = run_hand_back_agent(app, config).await;
        guard.hand_off_on_drop(
            app,
            chat_id,
            agent.as_ref().map(|(id, g)| (id.as_str(), *g)),
        );
    }
    guard.release_and_hand_back().await;
}

/// The agent a run of `config` hands its chat back to, with that run's
/// generation: the registry takes the chat's queue only while the agent is
/// still in it. An agent whose record is gone gets a generation no record has,
/// so nothing is handed to it.
async fn run_hand_back_agent(app: &AppState, config: &SubchatConfig) -> Option<(String, u64)> {
    let agent_id = config.background_agent_id.as_ref()?;
    let generation = app
        .agents
        .get_any(agent_id)
        .await
        .map(|record| record.run_generation)
        .unwrap_or(u64::MAX);
    Some((agent_id.clone(), generation))
}

async fn run_subchat_with_lease_scoped(
    gcx: Arc<GlobalContext>,
    messages: Vec<ChatMessage>,
    mut config: SubchatConfig,
    mut runner_guard: Option<RunnerLeaseGuard>,
    result_mode: ResultMode<'_>,
) -> Result<(SubchatResult, Option<BackgroundResultBoundary>), String> {
    let correcting = matches!(result_mode, ResultMode::Correction(_));
    let deferred = !matches!(result_mode, ResultMode::Immediate);
    if runner_guard.is_none() && !correcting {
        config.runner_lease_token = Some(Uuid::new_v4().simple().to_string());
        if config.abort_flag.is_none() {
            config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
        }
    }
    if !subchat_retries_allowed(&config) {
        config.wrap_up = None;
        config.final_step_force_answer = false;
    }
    info!(
        "run_subchat tool={} model={} stateful={}",
        config.tool_name, config.model, config.stateful
    );

    let chat_id = stable_subchat_chat_id(&config, || format!("subchat-{}", Uuid::new_v4()));

    let app = AppState::from_gcx(gcx.clone()).await;
    // However the run lets go of the chat, what reached it meanwhile is handed
    // back: by `release_runner_chat` on the way out, or by the lease's drop when
    // the run is cancelled, fails before that, or panics.
    if runner_guard
        .as_ref()
        .is_some_and(|guard| guard.hand_off.is_none())
    {
        let agent = run_hand_back_agent(&app, &config).await;
        if let Some(guard) = runner_guard.as_mut() {
            guard.hand_off_on_drop(
                &app,
                &chat_id,
                agent.as_ref().map(|(id, g)| (id.as_str(), *g)),
            );
        }
    }
    let mut messages = messages;
    let mut migrated = false;
    if let Some(guard) = runner_guard.as_ref().filter(|_| config.stateful) {
        let session = &guard.session;
        let legacy = session.lock().await.thread.model_contract_version
            < refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION;
        if legacy {
            // Resume installation already committed the continuation (including
            // pending input) under this lease. Migrate before projecting legacy history.
            crate::chat::context_rebuild::migrate_runner_model_contract_if_needed(
                gcx.clone(),
                session,
                &guard.token,
            )
            .await?;
            let mut live = session.lock().await;
            live.refresh_runner_history()?;
            messages = live.messages.clone();
            migrated = true;
        }
    }
    let active = refact_core::active_context::active_context(&messages)
        .map_err(|e| e.to_string())?
        .messages;
    let resuming = config.stateful
        && (correcting
            || migrated
            || agent_resume_boundary(&active, config.background_agent_id.as_deref()).is_some()
            || previous_agent_cap(&active, config.background_agent_id.as_deref()).is_some());
    let mut messages = if resuming {
        // A continuation is the same thread, not a clone for a new model.
        prepare_subchat_run_history(messages, &config, true)
    } else {
        prepare_subchat_messages(prepare_subchat_run_history(active, &config, false))?
    };
    if config.prepend_system_prompt {
        // Mix the admitted preamble before adding the shared base: a canonical
        // head inserted first would mask a missing preamble in the mixer.
        // Continuing forks keep that result in their own history; resuming
        // runners already have an accepted preamble and must not render it again.
        if !resuming {
            let thread = stateful_thread_from_config(&chat_id, &config);
            let meta = ChatMeta {
                chat_id: chat_id.clone(),
                chat_mode: config.mode.clone(),
                chat_remote: false,
                current_config_file: String::new(),
                context_tokens_cap: thread.context_tokens_cap,
                include_project_info: thread.include_project_info,
                request_attempt_id: Uuid::new_v4().to_string(),
                worktree: thread.worktree.clone(),
            };
            let mut context = crate::scratchpads::scratchpad_utils::HasRagResults::new();
            let scope = crate::yaml_configs::mode_scope::provider_scope_binding(&app.gcx, &thread)
                .ok()
                .flatten()
                .ok_or_else(|| crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE.to_string())?
                .resolve(&app.gcx);
            let (prepared, _) = crate::chat::prompts::prepend_the_right_system_prompt_and_maybe_more_initial_messages(
                app.clone(), messages, &meta, &thread.task_meta, &mut context,
                Default::default(), &config.mode, &config.model, Some(&scope),
            ).await?;
            messages = prepare_subchat_messages(prepared)?;
        }
        config.prepend_system_prompt = false;
    }
    install_auxiliary_base_prompt(&mut messages);
    let progress_messages = new_subchat_progress(messages.clone());
    if should_persist_subchat_trajectory(&config) && !resuming && !config.stateful {
        let thread = trace_thread_from_config(&chat_id, &config);
        publish_subchat_trace(&app, &thread, &progress_messages, &messages);
    }
    if config.stateful {
        let source = config
            .background_agent_id
            .as_deref()
            .and_then(|agent_id| app.agent_executions.saved_scope(agent_id));
        if runner_guard.is_none() && !correcting {
            runner_guard = install_stateful_subchat_session(
                &app,
                &chat_id,
                &config,
                &messages,
                source.as_deref(),
            )
            .await?;
            let agent = run_hand_back_agent(&app, &config).await;
            if let Some(guard) = runner_guard.as_mut() {
                guard.hand_off_on_drop(
                    &app,
                    &chat_id,
                    agent.as_ref().map(|(id, g)| (id.as_str(), *g)),
                );
            }
        }
        if !resuming {
            expand_subchat_artifacts(&app, &chat_id, &config, &mut messages).await;
            let thread = trace_thread_from_config(&chat_id, &config);
            save_subchat_trajectory(&app, &config, &thread, &messages).await?;
        }
    }
    if !config.stateful {
        expand_subchat_artifacts(&app, &chat_id, &config, &mut messages).await;
    }
    record_subchat_progress(&progress_messages, &messages);
    let ccx = Arc::new(AMutex::new(
        AtCommandsContext::new_with_abort(
            app.clone(),
            config.n_ctx,
            1,
            false,
            messages.clone(),
            chat_id.clone(),
            config.root_chat_id.clone(),
            config.model.clone(),
            config.task_meta.clone(),
            config.worktree.clone(),
            config.abort_flag.clone(),
        )
        .await,
    ));

    if let Some(token) = config.abort_token.clone() {
        ccx.lock().await.execution_cancellation = token;
    }
    ccx.lock().await.runner_delivery_lease = config
        .runner_lease_token
        .clone()
        .filter(|_| config.stateful);
    ccx.lock().await.subchat_depth = config.subchat_depth;
    ccx.lock().await.subchat_scope = config.bound_scope.clone();
    ccx.lock().await.background_agent_id = config.background_agent_id.clone();
    ccx.lock().await.activity_stamp = config.activity_stamp.clone();
    ccx.lock().await.child_tool_ceiling = Some(config.tools.clone());
    ccx.lock().await.native_job_fence = config.native_job_fence.clone();

    if let Some(ref parent_tx) = config.parent_subchat_tx {
        ccx.lock().await.subchat_tx = parent_tx.clone();
    }

    let mut _usage = ChatUsage::default();

    let trace = (!config.stateful).then(|| trace_thread_from_config(&chat_id, &config));
    let input_ids = deferred.then(|| {
        messages
            .iter()
            .map(|message| message.message_id.clone())
            .collect::<std::collections::HashSet<_>>()
    });
    let run = SUBCHAT_ERROR_CONTEXT.scope(
        (config.clone(), progress_messages.clone(), chat_id.clone()),
        async {
            let mut messages = messages;
            loop {
                let wrap_up = config
                    .wrap_up
                    .as_ref()
                    .filter(|_| !config.ordinary_background_has_unlimited_steps());
                let (mut completed, aborted) = if let Some(wrap_up) = wrap_up {
                    Box::pin(run_subchat_with_wrap_up(
                        ccx.clone(),
                        &config,
                        messages,
                        &config.tools,
                        wrap_up,
                        &mut _usage,
                        &progress_messages,
                    ))
                    .await?
                } else {
                    Box::pin(run_subchat_loop(
                        ccx.clone(),
                        &config,
                        messages,
                        &config.tools,
                        &mut _usage,
                        &progress_messages,
                    ))
                    .await?
                };
                if aborted {
                    break Ok((completed, true, None));
                }
                let final_answer = has_final_answer(&completed).then(|| completed.len() - 1);
                // Outside interruptible-wait boundaries, C becomes eligible after
                // forced finals and wrap-up. The registry closes acceptance atomically
                // with this drain so a successful enqueue cannot be stranded on exit.
                let wake = if let Some(agent_id) = config.background_agent_id.as_deref() {
                    import_runner_local_deliveries(
                        &app,
                        agent_id,
                        &chat_id,
                        config
                            .runner_lease_token
                            .as_deref()
                            .filter(|_| config.stateful),
                        &completed,
                    )
                    .await;
                    let session_arc = app.chat.sessions.committed_session(&chat_id);
                    let session = match session_arc.as_ref() {
                        Some(session) => Some(session.lock().await),
                        None => None,
                    };
                    let wake = append_authorized_runner_batch(
                        &app,
                        agent_id,
                        &chat_id,
                        config
                            .runner_lease_token
                            .as_deref()
                            .filter(|_| config.stateful),
                        session_arc.as_ref().zip(session.as_deref()),
                        true,
                        true,
                        &mut completed,
                    )
                    .await?;
                    drop(session);
                    crate::agents::delivery::publish_runner_queue(&app, agent_id).await;
                    wake
                } else {
                    false
                };
                if !deferred && !wake && !is_aborted(&config.abort_flag) {
                    if let (Some(index), Some(agent_id), Some(parent_id)) = (
                        final_answer,
                        config.background_agent_id.as_deref(),
                        config.parent_id.as_deref(),
                    ) {
                        let answer = &mut completed[index];
                        if !answer.content.content_text_only().trim().is_empty() {
                            if let Some(mut route) = crate::chat::alias::background_route(
                                &app,
                                "subagent_finished",
                                (Some(&chat_id), Some(agent_id)),
                                (Some(parent_id), None),
                            )
                            .await
                            {
                                route.status = Some("completed".into());
                                answer.extra.insert(
                                    "delivery_receipt".into(),
                                    route.receipt(json!({
                                        "kind":"subagent_finished", "outcome":"recorded",
                                    })),
                                );
                            }
                        }
                    }
                }
                persist_subchat_progress(&ccx, &config, &progress_messages, &completed).await?;
                if !wake {
                    // A non-waking delivery can follow the answer in the saved history.
                    // Keep the exact row from before that drain, never search backward
                    // for a prior answer when this turn produced none.
                    let answer = final_answer.and_then(|index| {
                        let answer = &completed[index];
                        input_ids
                            .as_ref()
                            .filter(|ids| {
                                !answer.message_id.is_empty()
                                    && !ids.contains(&answer.message_id)
                                    && !answer.content.content_text_only().trim().is_empty()
                            })
                            .map(|_| answer.clone())
                    });
                    break Ok((completed, is_aborted(&config.abort_flag), answer));
                }
                messages = completed;
            }
        },
    );
    let current_messages_result: Result<(Vec<ChatMessage>, bool, Option<ChatMessage>), String> =
        crate::chat::trajectories::SUBCHAT_TRACE_THREAD
            .scope(trace, run)
            .await;
    let (current_messages, aborted, answer) = match current_messages_result {
        Ok(outcome) => outcome,
        Err(e) => {
            save_failed_subchat_trajectory(gcx.clone(), &chat_id, &config, &progress_messages, &e)
                .await;
            finish_stateful_subchat_session(&app, &chat_id, &config).await;
            clear_unbound_openai_codex_websocket_session(&chat_id).await;
            release_runner_chat(&app, &chat_id, &config, &mut runner_guard).await;
            return Err(e);
        }
    };

    if config.stateful {
        if let Err(error) =
            save_ended_subchat_trajectory(&app, &config, &chat_id, &current_messages, aborted).await
        {
            finish_stateful_subchat_session(&app, &chat_id, &config).await;
            clear_unbound_openai_codex_websocket_session(&chat_id).await;
            release_runner_chat(&app, &chat_id, &config, &mut runner_guard).await;
            return Err(error);
        }
    } else if should_persist_subchat_trajectory(&config) {
        let thread = trace_thread_from_config(&chat_id, &config);
        publish_subchat_trace(&app, &thread, &progress_messages, &current_messages);
    }

    let metering = serde_json::Map::new();
    let boundary = match result_mode {
        ResultMode::Deferred if !aborted => {
            runner_guard.take().map(|lease| BackgroundResultBoundary {
                lease,
                answer,
            })
        }
        ResultMode::Correction(previous) if !aborted => {
            previous.answer = answer;
            None
        }
        _ => None,
    };
    if boundary.is_none() && !correcting {
        finish_stateful_subchat_session(&app, &chat_id, &config).await;
    }
    clear_unbound_openai_codex_websocket_session(&chat_id).await;
    release_runner_chat(&app, &chat_id, &config, &mut runner_guard).await;

    let result = SubchatResult {
        messages: current_messages,
        metering,
        chat_id: if config.stateful { Some(chat_id) } else { None },
        aborted,
    };
    Ok((result, boundary))
}

pub struct BackgroundResultBoundary {
    lease: RunnerLeaseGuard,
    answer: Option<ChatMessage>,
}

impl BackgroundResultBoundary {
    /// Publish only the row from this runner and only for its committed completion.
    pub async fn finish(
        mut self,
        app: &AppState,
        completed: Option<&crate::agents::types::BackgroundAgent>,
    ) {
        if let (Some(record), Some(answer), Some(hand_off)) = (
            completed,
            self.answer.as_ref(),
            self.lease.hand_off.as_ref(),
        ) {
            if record.status == crate::agents::types::BgAgentStatus::Completed
                && record.child_chat_id.as_deref() == Some(hand_off.chat_id.as_str())
                && hand_off.agent.as_ref().is_some_and(|(id, generation)| {
                    id == &record.agent_id && *generation == record.run_generation
                })
            {
                if let Err(error) = self.record_receipt(app, record, answer).await {
                    warn!(agent_id = %record.agent_id, %error, "Terminal background result receipt not recorded");
                }
            }
        }
        self.lease.release_and_hand_back().await;
    }

    async fn record_receipt(
        &self,
        app: &AppState,
        record: &crate::agents::types::BackgroundAgent,
        answer: &ChatMessage,
    ) -> Result<(), String> {
        let chat_id = record
            .child_chat_id
            .as_deref()
            .ok_or("Child chat unavailable")?;
        let mut route = crate::chat::alias::background_route(
            app,
            "subagent_finished",
            (Some(chat_id), Some(&record.agent_id)),
            (Some(&record.parent_chat_id), None),
        )
        .await
        .ok_or("Background result route unavailable")?;
        route.status = Some("completed".into());
        let receipt = route.receipt(json!({"kind": "subagent_finished", "outcome": "recorded"}));

        let session = &self.lease.session;
        let _transition = crate::chat::worktree_lifecycle::try_transition_lock(session)?;
        let mut live = session.lock().await;
        let _owner = app
            .chat
            .sessions
            .owner_guard(chat_id)
            .filter(|owner| owner.is_owner(session))
            .ok_or("Child chat owner changed")?;
        if live.closed
            || !live.runner_owned_by(Some(&self.lease.token))
            || !live.runner_history_unchanged()
        {
            return Err("Runner no longer owns the saved child history".into());
        }
        let mut matches = live
            .messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.message_id == answer.message_id);
        let (index, message) = matches.next().ok_or("Child result row no longer exists")?;
        if matches.next().is_some()
            || serde_json::to_value(message).map_err(|error| error.to_string())?
                != serde_json::to_value(answer).map_err(|error| error.to_string())?
            || message.extra.contains_key("delivery_receipt")
        {
            return Err("Child result row does not match the committed answer".into());
        }
        let mut messages = live.messages.clone();
        messages[index]
            .extra
            .insert("delivery_receipt".into(), receipt);
        live.mirror_runner_messages(messages);
        live.increment_version();
        drop(live);
        drop(_owner);
        crate::chat::trajectories::maybe_save_trajectory_background(app.clone(), session.clone());
        Ok(())
    }
}

pub struct RunnerLeaseGuard {
    session: Arc<AMutex<crate::chat::types::ChatSession>>,
    token: String,
    /// The chat's runner claim this lease is (`ChatSession::runner_epoch`): what
    /// it hands back, it hands back only while no later claim of the chat exists.
    epoch: u64,
    /// The lease was let go; what may remain is its hand-back.
    released: bool,
    /// Where the chat goes back once the lease is gone (`hand_off_on_drop`). It
    /// stays armed until the hand-back has run to its end, so a release cancelled
    /// at any await leaves the guard's drop to finish it.
    hand_off: Option<RunnerHandOff>,
}

/// A chat to hand back (`hand_off_released_runner_chat`) once its runner's
/// lease is gone.
#[derive(Clone)]
struct RunnerHandOff {
    app: AppState,
    chat_id: String,
    /// The chat's agent and the run generation of the run that held the chat.
    agent: Option<(String, u64)>,
}

impl RunnerHandOff {
    async fn run(&self, epoch: u64) {
        crate::chat::delivery::hand_off_released_runner_chat(
            &self.app,
            &self.chat_id,
            self.agent
                .as_ref()
                .map(|(agent_id, generation)| (agent_id.as_str(), *generation)),
            epoch,
        )
        .await;
    }

    /// Runs the hand-back on its own task. A guard dropped outside a runtime
    /// cannot: the chat's queue then waits for its next owner, or its next open.
    fn spawn(self, epoch: u64) {
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!(
                chat_id = %self.chat_id,
                "Dropped runner's chat not handed back: dropped outside a runtime"
            );
            return;
        }
        if let Err(error) = crate::agents::spawn_owners::track_spawn_owner(
            async move { self.run(epoch).await },
            true,
        ) {
            tracing::error!(%error, "Dropped runner's chat hand-back registration failed");
        }
    }
}

impl std::fmt::Debug for RunnerLeaseGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunnerLeaseGuard").finish_non_exhaustive()
    }
}

impl RunnerLeaseGuard {
    pub fn claim(
        session_arc: &Arc<AMutex<crate::chat::types::ChatSession>>,
        session: &mut crate::chat::types::ChatSession,
        config: &SubchatConfig,
    ) -> Result<Self, String> {
        let token = session.claim_runner(
            config
                .runner_lease_token
                .clone()
                .ok_or("Runner lease identity is missing")?,
            config
                .abort_flag
                .clone()
                .ok_or("Runner cancellation identity is missing")?,
        )?;
        Ok(Self {
            session: session_arc.clone(),
            token,
            epoch: session.runner_epoch(),
            released: false,
            hand_off: None,
        })
    }

    /// Hands the chat back, as `release_runner_chat` does, should this lease be
    /// dropped instead of released: a run cancelled mid-step, failing before its
    /// release, or panicking still lets the chat go with what reached it meanwhile.
    /// `agent` is the chat's agent with the run generation of the run that holds
    /// the chat (see `run_hand_back_agent`).
    pub fn hand_off_on_drop(&mut self, app: &AppState, chat_id: &str, agent: Option<(&str, u64)>) {
        self.hand_off = Some(RunnerHandOff {
            app: app.clone(),
            chat_id: chat_id.to_owned(),
            agent: agent.map(|(agent_id, generation)| (agent_id.to_owned(), generation)),
        });
    }

    /// Whether letting the lease go hands the chat back (`hand_off_on_drop`).
    pub fn hands_back(&self) -> bool {
        self.hand_off.is_some()
    }

    /// Lets the chat go without handing it back, for an owner that hands it back
    /// itself. Cancelled before the lease is let go, the guard's drop does both.
    pub async fn release(&mut self) {
        #[cfg(any(test, feature = "test-support"))]
        crate::chat::test_gates::pass("lease_release", &self.token).await;
        self.session.lock().await.release_runner(&self.token);
        self.released = true;
        self.hand_off = None;
    }

    /// Lets the chat go and hands it back (`hand_off_on_drop`). Cancelled at any
    /// await, the guard's drop finishes what is left: the lease, then the
    /// hand-back.
    pub async fn release_and_hand_back(&mut self) {
        #[cfg(any(test, feature = "test-support"))]
        crate::chat::test_gates::pass("lease_release", &self.token).await;
        self.session.lock().await.release_runner(&self.token);
        self.released = true;
        if let Some(hand_off) = self.hand_off.clone() {
            hand_off.run(self.epoch).await;
        }
        self.hand_off = None;
    }
}

/// A guard is normally let go by `release_and_hand_back`; dropped instead (its
/// run cancelled, failed early or panicked), it lets the lease go and hands the
/// chat back itself, on a task of the current runtime. Constraint: dropped
/// outside any runtime, it still lets the lease go (on a thread of its own if
/// the chat is busy), but cannot hand the chat back; its queue then waits for
/// the chat's next owner or open.
impl Drop for RunnerLeaseGuard {
    fn drop(&mut self) {
        let hand_off = self.hand_off.take();
        let epoch = self.epoch;
        if self.released {
            // Only the hand-back of a cancelled release is left.
            if let Some(hand_off) = hand_off {
                hand_off.spawn(epoch);
            }
            return;
        }
        if let Ok(mut session) = self.session.try_lock() {
            // Only a lease this guard still held hands anything back.
            let held = session.runner_owned_by(Some(&self.token));
            session.release_runner(&self.token);
            drop(session);
            if let Some(hand_off) = hand_off.filter(|_| held) {
                hand_off.spawn(epoch);
            }
            return;
        }
        let session = self.session.clone();
        let token = self.token.clone();
        if tokio::runtime::Handle::try_current().is_err() {
            if let Some(hand_off) = hand_off {
                tracing::warn!(
                    chat_id = %hand_off.chat_id,
                    "Dropped runner's chat not handed back: dropped outside a runtime"
                );
            }
            // No task to wait for the busy chat on: a thread of its own does.
            if let Err(error) = std::thread::Builder::new()
                .name("runner-lease-release".into())
                .spawn(move || session.blocking_lock().release_runner(&token))
            {
                tracing::error!(%error, "Runner lease release thread failed to start");
            }
            return;
        }
        if let Err(error) = crate::agents::spawn_owners::track_spawn_owner(
            async move {
                let held = {
                    let mut session = session.lock().await;
                    let held = session.runner_owned_by(Some(&token));
                    session.release_runner(&token);
                    held
                };
                if let Some(hand_off) = hand_off.filter(|_| held) {
                    hand_off.run(epoch).await;
                }
            },
            true,
        ) {
            tracing::error!(%error, "Runner lease cleanup registration failed");
        }
    }
}

pub async fn expand_subchat_artifacts(
    app: &AppState,
    chat_id: &str,
    config: &SubchatConfig,
    messages: &mut [ChatMessage],
) {
    let names = match &config.tools {
        ToolsPolicy::All => subchat_tool_catalog(app.gcx.clone())
            .await
            .into_iter()
            .map(|tool| tool.name)
            .collect(),
        ToolsPolicy::Only(names)
        | ToolsPolicy::Supervised {
            tools: names, ..
        } => names.iter().cloned().collect(),
        ToolsPolicy::None => Default::default(),
    };
    for message in messages
        .iter_mut()
        .filter(|message| matches!(message.role.as_str(), "system" | "cd_instruction"))
    {
        let text = message.content.content_text_only();
        if !text.contains(crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER) {
            continue;
        }
        let rendered = if config.stateful {
            crate::chat::prompts::expand_artifacts_instructions(
                app,
                crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER,
                chat_id,
                &names,
            )
            .await
        } else {
            let thread = trace_thread_from_config(chat_id, config);
            let trace = crate::chat::trajectories::snapshot_target_path(
                app.gcx.clone(),
                chat_id,
                thread.task_meta.as_ref(),
                thread.buddy_meta.is_some(),
                thread.root_chat_id.as_deref(),
                thread.link_type.as_deref(),
            )
            .await
            .ok();
            let workspace = trace.map(|path| {
                crate::python_tool::workspace::PythonWorkspace::from_trajectory(
                    &path,
                    chat_id,
                    app.paths.config_dir.join("python_state.key"),
                )
            });
            crate::chat::prompts::render_artifacts_instructions(
                crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER,
                chat_id,
                &names,
                workspace.as_ref(),
            )
        };
        crate::chat::prompts::replace_artifacts_in_content(&mut message.content, &rendered);
    }
}

/// The Python workspace a stateless subchat of `config` uses, resolved exactly
/// as its own Python tool resolved it (under the same trace thread).
pub(crate) async fn stateless_python_workspace(
    app: &AppState,
    config: &SubchatConfig,
) -> Result<crate::python_tool::workspace::PythonWorkspace, String> {
    if config.stateful {
        return Err("a stateful subchat owns a chat workspace".into());
    }
    let chat_id = config
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or("the subchat has no stable chat id")?
        .to_string();
    let thread = trace_thread_from_config(&chat_id, config);
    crate::chat::trajectories::SUBCHAT_TRACE_THREAD
        .scope(
            Some(thread),
            crate::python_tool::workspace::PythonWorkspace::for_chat(app, &chat_id),
        )
        .await
}

pub async fn install_stateful_subchat_session(
    app: &AppState,
    chat_id: &str,
    config: &SubchatConfig,
    messages: &[ChatMessage],
    accepted_source: Option<&std::path::Path>,
) -> Result<Option<RunnerLeaseGuard>, String> {
    let source = match accepted_source {
        Some(source) => Some(
            crate::coordination::roots::resolve_source_workspace_root(
                app.gcx.clone(),
                Some(source.to_str().ok_or("accepted project scope is invalid")?),
            )
            .await?,
        ),
        None => None,
    };
    if let (Some(source), Some(worktree)) = (&source, &config.worktree) {
        if dunce::canonicalize(&worktree.source_workspace_root)
            .ok()
            .as_ref()
            != Some(source)
        {
            return Err("child worktree does not match accepted project scope".into());
        }
    }
    let thread = stateful_thread_from_config(chat_id, config);
    let existing = app.chat.sessions.read().await.get(chat_id).cloned();
    let session_arc = match existing {
        Some(session) => session,
        None => {
            let mut session = crate::chat::types::ChatSession::new_with_trajectory(
                chat_id.to_string(),
                messages.to_vec(),
                thread.clone(),
                chrono::Utc::now().to_rfc3339(),
                None,
                Vec::new(),
                None,
            );
            session.work_project_root = source.clone();
            let session = Arc::new(AMutex::new(session));
            let _transition = crate::chat::worktree_lifecycle::try_transition_lock(&session)?;
            let mut sessions = app.chat.sessions.write().await;
            if sessions.contains_key(chat_id) {
                return Err("Child session appeared during setup; retain its current scope".into());
            }
            sessions.insert(chat_id.to_string(), session.clone());
            session
        }
    };
    let _transition = crate::chat::worktree_lifecycle::try_transition_lock(&session_arc)?;
    let saved_source = {
        let session = session_arc.lock().await;
        crate::coordination::scope::session_source_root(&session)
    };
    if let (Some(saved), Some(source)) = (&saved_source, &source) {
        if dunce::canonicalize(saved).ok().as_ref() != Some(source) {
            return Err("saved child session does not match accepted project scope".into());
        }
    }
    let sessions = app
        .chat
        .sessions
        .try_read()
        .map_err(|_| "Child session registry busy; retry setup")?;
    if !sessions
        .get(chat_id)
        .is_some_and(|current| Arc::ptr_eq(current, &session_arc))
    {
        return Err("Child session changed during setup".into());
    }
    let mut session = session_arc
        .try_lock()
        .map_err(|_| "Child session busy; retry setup")?;
    crate::chat::worktree_lifecycle::check_unchanged_attachment(&session, &thread)?;
    if crate::coordination::scope::session_source_root(&session) != saved_source {
        return Err("Child source scope changed during setup".into());
    }
    let guard = {
        let abort = config
            .abort_flag
            .clone()
            .ok_or("Runner cancellation identity is missing")?;
        let token = session.claim_runner(
            config
                .runner_lease_token
                .clone()
                .ok_or("Runner lease identity is missing")?,
            abort,
        )?;
        if let Some(source) = source {
            session.work_project_root = Some(source);
        }
        if config.background_agent_id.is_some() {
            session.set_runtime_state(crate::chat::types::SessionState::Generating, None);
        }
        Some(RunnerLeaseGuard {
            session: session_arc.clone(),
            token,
            epoch: session.runner_epoch(),
            released: false,
            hand_off: None,
        })
    };
    Ok(guard)
}

pub async fn finish_stateful_subchat_session(
    app: &AppState,
    chat_id: &str,
    config: &SubchatConfig,
) {
    if !config.stateful || config.background_agent_id.is_none() {
        return;
    }
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    if let Some(session) = session {
        let Ok(_transition) = crate::chat::worktree_lifecycle::try_transition_lock(&session) else {
            warn!("Runner completion deferred during checkout transition");
            return;
        };
        let Ok(sessions) = app.chat.sessions.try_read() else {
            return;
        };
        if !sessions
            .get(chat_id)
            .is_some_and(|current| Arc::ptr_eq(current, &session))
        {
            return;
        }
        let Ok(mut session) = session.try_lock() else {
            return;
        };
        let thread =
            runner_custody_thread(app, config, &stateful_thread_from_config(chat_id, config));
        if crate::chat::worktree_lifecycle::check_unchanged_attachment(&session, &thread).is_err()
            || !session.runner_owned_by(config.runner_lease_token.as_deref())
            || session.runtime.paused
            || !session.runtime.pause_reasons.is_empty()
        {
            return;
        }
        session.set_runtime_state(crate::chat::types::SessionState::Idle, None);
    }
}

pub async fn run_subchat_once(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    messages: Vec<ChatMessage>,
    trace_parent: TraceParent,
) -> Result<SubchatResult, String> {
    run_subchat_once_with_abort(gcx, tool_name, messages, None, trace_parent).await
}

pub async fn run_subchat_once_with_abort(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    messages: Vec<ChatMessage>,
    abort_flag: Option<Arc<AtomicBool>>,
    trace_parent: TraceParent,
) -> Result<SubchatResult, String> {
    use futures::FutureExt;
    run_subchat_once_with_abort_body(gcx, tool_name, messages, abort_flag, trace_parent)
        .boxed()
        .await
}

async fn run_subchat_once_with_abort_body(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    messages: Vec<ChatMessage>,
    abort_flag: Option<Arc<AtomicBool>>,
    trace_parent: TraceParent,
) -> Result<SubchatResult, String> {
    let mut config = resolve_subchat_config_with_parent(
        gcx.clone(),
        tool_name,
        false,
        None,
        None,
        None,
        None,
        None,
        Some(vec![]),
        AUXILIARY_TEXT_STEPS,
        false,
        None,
        "agent".to_string(),
        None,
        None,
        None,
        None,
        abort_flag,
        0,
    )
    .await?;
    config.trace_parent = trace_parent;

    run_subchat(gcx, messages, config).await
}

pub async fn run_subchat_once_with_parent(
    gcx: Arc<GlobalContext>,
    tool_name: &str,
    messages: Vec<ChatMessage>,
    parent_tool_call_id: String,
    parent_subchat_tx: Arc<AMutex<mpsc::UnboundedSender<Value>>>,
    parent_abort_flag: Arc<AtomicBool>,
    parent_depth: usize,
    parent_task_meta: Option<TaskMeta>,
    parent_worktree: Option<WorktreeMeta>,
    trace_parent: TraceParent,
) -> Result<SubchatResult, String> {
    let mut config = resolve_subchat_config_with_parent(
        gcx.clone(),
        tool_name,
        false,
        None,
        None,
        None,
        None,
        None,
        Some(vec![]),
        AUXILIARY_TEXT_STEPS,
        false,
        None,
        "agent".to_string(),
        parent_task_meta,
        parent_worktree,
        Some(parent_tool_call_id),
        Some(parent_subchat_tx),
        Some(parent_abort_flag),
        parent_depth + 1,
    )
    .await?;
    config.trace_parent = trace_parent;

    run_subchat(gcx, messages, config).await
}

#[cfg(test)]
mod progress_collector_tests {
    use super::SubchatProgressCollector;

    #[test]
    fn test_append_tail_unicode_no_panic() {
        let mut s = String::new();
        // Force truncation in the middle of multibyte chars.
        for _ in 0..50 {
            SubchatProgressCollector::append_tail(&mut s, "✅", 10);
        }
        assert!(s.is_char_boundary(s.len()));
    }

    #[test]
    fn tool_arg_preview_uses_first_safe_scalar_and_sanitizes_whitespace() {
        assert_eq!(
            super::tool_arg_preview(r#"{"token":"hidden","path":"a\n b"}"#),
            Some("a b".to_string())
        );
        assert_eq!(super::tool_arg_preview(r#"{"password":"hidden"}"#), None);
    }
}

#[cfg(test)]
mod convert_results_tests {
    use super::*;

    #[test]
    fn empty_results_error_instead_of_masking_failure() {
        let messages = vec![ChatMessage::new(
            "user".to_string(),
            "review this".to_string(),
        )];
        let result = convert_results_to_messages(vec![], messages);
        assert!(result.is_err());
    }

    #[test]
    fn empty_content_without_tool_calls_errors() {
        let messages = vec![ChatMessage::new(
            "user".to_string(),
            "review this".to_string(),
        )];
        let choice = ChoiceFinal {
            content: "  ".to_string(),
            finish_reason: Some("length".to_string()),
            ..Default::default()
        };
        let error = convert_results_to_messages(vec![choice], messages).unwrap_err();
        assert!(error.contains("no visible content"));
        assert!(error.contains("length"));
        assert!(error.starts_with(OUTPUT_LIMIT_ERROR_PREFIX));
        let normal = ChoiceFinal {
            finish_reason: Some("stop".into()),
            ..Default::default()
        };
        let error = convert_results_to_messages(vec![normal], Vec::new()).unwrap_err();
        assert!(error.starts_with(EMPTY_CHOICE_ERROR_PREFIX));
    }

    #[test]
    fn empty_choice_is_skipped_when_another_has_content() {
        let messages = vec![ChatMessage::new(
            "user".to_string(),
            "review this".to_string(),
        )];
        let empty = ChoiceFinal {
            content: String::new(),
            ..Default::default()
        };
        let full = ChoiceFinal {
            content: "all good".to_string(),
            ..Default::default()
        };
        let result = convert_results_to_messages(vec![empty, full], messages).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0][1].content.content_text_only(), "all good");
    }
}

fn is_abort_error(err: &str) -> bool {
    err.eq_ignore_ascii_case("aborted")
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn stamp_activity(stamp: &Option<Arc<AtomicU64>>) {
    if let Some(stamp) = stamp {
        stamp.store(epoch_ms(), Ordering::Relaxed);
    }
}

fn is_aborted(abort_flag: &Option<Arc<AtomicBool>>) -> bool {
    abort_flag
        .as_ref()
        .map(|f| f.load(Ordering::SeqCst))
        .unwrap_or(false)
}

fn final_step_wrap_up_message(max_steps: usize) -> ChatMessage {
    ChatMessage::new(
        "user".to_string(),
        format!(
            "⚠️ Step budget reached ({max_steps}/{max_steps}): no more tool calls are available. Stop investigating now and write your final response using everything you have gathered so far, following the exact final report / Status format defined in your system prompt. Do not call any tools. If something is still unverified, give your best partial findings and flag the gaps — never return an empty result."
        ),
    )
}

fn needs_forced_final_answer(
    final_step_force_answer: bool,
    aborted: bool,
    has_answer: bool,
) -> bool {
    final_step_force_answer && !aborted && !has_answer
}

/// Race only the uncommitted model draft, never tool execution. Dropping this
/// future discards partial output without setting the runner's permanent abort flag.
async fn wait_for_runner_preempt(app: &AppState, agent_id: &str) {
    let Some(notify) = app.agents.interrupt_notify(agent_id).await else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if app.agents.has_preempt(agent_id).await {
            return;
        }
        notified.await;
    }
}

#[cfg(test)]
tokio::task_local! {
    static AFTER_RUNNER_THREAD_SNAPSHOT: std::cell::RefCell<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>;
}

fn merge_retained_subchat_errors(messages: &mut Vec<ChatMessage>) {
    let _ = SUBCHAT_ERROR_CONTEXT.try_with(|(_, progress, _)| {
        let retained = match progress.messages.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        for error in retained.iter().filter(|message| message.role == ERROR_ROLE) {
            if let Some(existing) = messages
                .iter_mut()
                .find(|message| message.message_id == error.message_id)
            {
                *existing = error.clone();
            } else {
                messages.push(error.clone());
            }
        }
    });
}

// The runner owns its lease, but the dispatch checkpoint belongs to the chat.
// Non-durable tool loops own a private session for exactly the lifetime of the loop.
fn continuing_subchat(config: &SubchatConfig) -> bool {
    config.stateful
        || config.max_steps > 1
        || config.wrap_up.is_some()
        || config.final_step_force_answer
        || config.background_agent_id.is_some()
}

async fn subchat_history_session(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
) -> Result<Option<Arc<AMutex<ChatSession>>>, String> {
    if !continuing_subchat(config) {
        return Ok(None);
    }
    if config.stateful {
        let (app, chat_id) = {
            let context = ccx.lock().await;
            (context.app.clone(), context.chat_id.clone())
        };
        return runner_owned_session(&app, config, &chat_id)
            .await
            .map(Some)
            .ok_or_else(|| "Runner no longer owns the current session".into());
    }
    let mut context = ccx.lock().await;
    let chat_id = context.chat_id.clone();
    Ok(Some(
        context
            .local_subchat_history
            .get_or_insert_with(|| Arc::new(AMutex::new(ChatSession::new(chat_id))))
            .clone(),
    ))
}

async fn reset_compacted_runner_history(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    messages: &[ChatMessage],
) -> Result<(), String> {
    if let Some(owner) = subchat_history_session(ccx, config).await? {
        let mut live = owner.lock().await;
        if config.stateful && !live.runner_owned_by(config.runner_lease_token.as_deref()) {
            return Err("Runner no longer owns the current session".into());
        }
        // Publish the rebuild and reset together, not a checkpoint with the old trajectory.
        if config.stateful {
            live.mirror_runner_messages(messages.to_vec());
        }
        live.reset_sent_provider_history();
    }
    Ok(())
}

async fn runner_model_turn(
    ccx: Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    messages: &mut Vec<ChatMessage>,
    tools_subset: Option<Vec<String>>,
    prepend_system_prompt: bool,
) -> Result<Vec<Vec<ChatMessage>>, String> {
    runner_model_turn_with_phase(
        ccx,
        config,
        messages,
        tools_subset,
        prepend_system_prompt,
        false,
    )
    .await
}

async fn runner_model_turn_with_phase(
    ccx: Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    messages: &mut Vec<ChatMessage>,
    tools_subset: Option<Vec<String>>,
    prepend_system_prompt: bool,
    terminal_without_tools: bool,
) -> Result<Vec<Vec<ChatMessage>>, String> {
    let projected =
        refact_core::active_context::active_context(messages).map_err(|error| error.to_string())?;
    if !runner_tool_window_closed(&projected.messages) {
        return Err(
            "Cannot generate a runner draft before all tool calls have results".to_string(),
        );
    }
    let (app, agent_id, chat_id) = {
        let context = ccx.lock().await;
        (
            context.app.clone(),
            context.background_agent_id.clone(),
            context.chat_id.clone(),
        )
    };
    let mut pending_persistence = terminal_without_tools;
    loop {
        if hold_native_pause(&ccx, config).await {
            return Err("Aborted".to_string());
        }
        // Ordinary turns were mirrored by the outer loop. Terminal prompts
        // and preemption deliveries are appended inside this boundary and
        // must be mirrored before the send can advance the checkpoint.
        if pending_persistence && config.stateful {
            if let Ok(Some(progress)) = SUBCHAT_ERROR_CONTEXT
                .try_with(|(_, progress, owner)| (owner == &chat_id).then(|| progress.clone()))
            {
                persist_subchat_progress(&ccx, config, &progress, messages).await?;
            }
        }
        let history_session = subchat_history_session(&ccx, config).await?;
        let workflow_owner = history_session.as_ref().filter(|_| {
            config.stateful
                && config
                    .buddy_meta
                    .as_ref()
                    .and_then(|meta| meta.workflow_id.as_ref())
                    .is_some()
        });
        if let Some(owner) = workflow_owner {
            crate::ext::skill_activation::refresh_chat_skills(&app, owner).await;
            let supports_tools =
                crate::tools::tools_list::provider_model_supports_tools(&app, &config.model).await;
            let live = owner.lock().await;
            let active_history = refact_core::active_context::active_context(messages)
                .map_err(|error| error.to_string())?
                .messages;
            let index = (supports_tools
                && !terminal_without_tools
                && tools_subset
                    .as_ref()
                    .is_some_and(|names| names.iter().any(|name| name == "activate_skill")))
            .then_some(live.skill_model_index.as_str());
            let update = crate::ext::skill_activation::next_skill_update(
                &active_history,
                &live.active_skill_instances,
                index,
            );
            drop(live);
            if let Some(update) = update {
                messages.push(update);
                if let Ok(progress) =
                    SUBCHAT_ERROR_CONTEXT.try_with(|(_, progress, _)| progress.clone())
                {
                    persist_subchat_progress(&ccx, config, &progress, messages).await?;
                }
            }
        }
        let (live_thread, history) = if let Some(owner) = &history_session {
            let live = owner.lock().await;
            let thread = config
                .parent_inherited_launch
                .as_ref()
                .filter(|_| config.stateful)
                .map(|_| live.thread.clone());
            (
                thread,
                Some(RunnerHistory {
                    session: Arc::downgrade(owner),
                    lease: config
                        .runner_lease_token
                        .clone()
                        .filter(|_| config.stateful),
                    reset_generation: live.cache_guard_reset_generation,
                    terminal_without_tools,
                    attachment: config.stateful.then(|| Arc::new(live.thread.clone())),
                }),
            )
        } else if config.parent_inherited_launch.is_some() {
            let session = app
                .chat
                .sessions
                .read()
                .await
                .get(&chat_id)
                .cloned()
                .ok_or("child session unavailable")?;
            let thread = session.lock().await.thread.clone();
            (Some(thread), None)
        } else {
            (None, None)
        };
        let invocation_governance =
            capture_subchat_governance(&app, &chat_id, live_thread.as_ref()).await?;
        #[cfg(test)]
        if let Ok(Some((snapshot_taken, resume))) =
            AFTER_RUNNER_THREAD_SNAPSHOT.try_with(|gate| gate.borrow_mut().take())
        {
            snapshot_taken.notify_one();
            resume.notified().await;
        }
        refresh_context_window_for_thread(&ccx, config, live_thread.as_ref()).await;
        let _ = SUBCHAT_ERROR_CONTEXT.try_with(|(_, progress, _)| {
            let mut retained = match progress.messages.lock() {
                Ok(slot) => slot,
                Err(poisoned) => poisoned.into_inner(),
            };
            let common = retained
                .iter()
                .zip(messages.iter())
                .take_while(|(old, current)| {
                    !old.message_id.is_empty() && old.message_id == current.message_id
                })
                .count();
            retained.truncate(common);
            retained.extend(messages[common..].iter().cloned());
        });
        let projected = refact_core::active_context::active_context(messages)
            .map_err(|e| e.to_string())?
            .messages;
        let result = {
            let generation = subchat_single_internal(
                ccx.clone(),
                live_thread
                    .as_ref()
                    .map_or(config.model.as_str(), |thread| thread.model.as_str()),
                live_thread
                    .as_ref()
                    .map_or(config.mode.as_str(), |thread| thread.mode.as_str()),
                projected,
                tools_subset.clone(),
                if live_thread.is_some() {
                    None
                } else {
                    config.temperature
                },
                if live_thread.is_some() {
                    0
                } else {
                    config.max_new_tokens
                },
                if live_thread.is_some() {
                    None
                } else {
                    config.reasoning_effort.clone()
                },
                config.cache_control,
                prepend_system_prompt,
                None,
                subchat_retries_allowed(config),
                live_thread.as_ref(),
                history,
                invocation_governance.clone(),
                text_only_helper(config),
            );
            tokio::pin!(generation);
            if let Some(agent_id) = agent_id.as_deref() {
                tokio::select! {
                    biased;
                    _ = wait_for_runner_preempt(&app, agent_id) => None,
                    result = &mut generation => Some(result),
                }
            } else {
                Some(generation.await)
            }
        };
        if let Some(result) = result {
            merge_retained_subchat_errors(messages);
            return result.map(|choices| {
                choices
                    .into_iter()
                    .map(|choice| {
                        let mut raw = messages.clone();
                        let retained_errors = SUBCHAT_ERROR_CONTEXT.try_with(|_| ()).is_ok();
                        raw.extend(
                            choice
                                .into_iter()
                                .filter(|message| !retained_errors || message.role != ERROR_ROLE),
                        );
                        raw
                    })
                    .collect()
            });
        }
        // The cancelled generation has been dropped before touching its context.
        if let Some(owner) = &history_session {
            owner.lock().await.openai_codex_websocket = Default::default();
        } else {
            clear_unbound_openai_codex_websocket_session(&chat_id).await;
        }
        merge_retained_subchat_errors(messages);
        drain_background_agent_inbox(&ccx, messages).await;
        if let Some(agent_id) = agent_id.as_deref() {
            if app.agents.has_preempt(agent_id).await {
                // A concurrent new preemption can retry, but never busy-spin on
                // a failed durable drain: let the registry error reach the caller.
                let session = match history_session.as_ref() {
                    Some(session) => Some(session.lock().await),
                    None => None,
                };
                append_authorized_runner_batch(
                    &app,
                    agent_id,
                    &chat_id,
                    config
                        .runner_lease_token
                        .as_deref()
                        .filter(|_| config.stateful),
                    history_session.as_ref().zip(session.as_deref()),
                    false,
                    false,
                    messages,
                )
                .await?;
                drop(session);
                crate::agents::delivery::publish_runner_queue(&app, agent_id).await;
            }
        }
        if is_aborted(&config.abort_flag) {
            return Err("Aborted".to_string());
        }
        pending_persistence = true;
    }
}

fn agent_resume_boundary(messages: &[ChatMessage], agent_id: Option<&str>) -> Option<(usize, u64)> {
    let agent_id = agent_id?;
    messages.iter().rev().find_map(|message| {
        if message.role != "event" {
            return None;
        }
        let event = message.extra.get("event")?;
        if !matches!(
            event.get("source")?.as_str()?,
            crate::agents::push::NOTICE_RESUME | crate::agents::push::NOTICE_CONTINUED_TURN
        ) {
            return None;
        }
        let payload = event.get("payload")?;
        if payload.get("agent_id")?.as_str()? != agent_id {
            return None;
        }
        Some((
            usize::try_from(payload.get("steps_before")?.as_u64()?).ok()?,
            payload.get("run_generation")?.as_u64()?,
        ))
    })
}

pub fn previous_agent_cap(
    messages: &[ChatMessage],
    agent_id: Option<&str>,
) -> Option<crate::agents::types::CapStop> {
    let agent_id = agent_id?;
    messages.iter().rev().find_map(|message| {
        if message.role != "event" {
            return None;
        }
        let event = message.extra.get("event")?;
        if event.get("source").and_then(Value::as_str) != Some(crate::agents::push::NOTICE_CAP_STOP)
        {
            return None;
        }
        let payload = event.get("payload")?;
        if payload.get("agent_id").and_then(Value::as_str) != Some(agent_id) {
            return None;
        }
        serde_json::from_value(payload.get("cap_stop")?.clone()).ok()
    })
}

pub fn agent_step_cap(
    messages: &[ChatMessage],
    agent_id: Option<&str>,
    remaining: usize,
) -> crate::agents::types::CapStop {
    let previous = previous_agent_cap(messages, agent_id);
    let boundary = agent_resume_boundary(messages, agent_id);
    let steps_before = boundary.map_or_else(
        || previous.as_ref().map_or(0, |stop| stop.used),
        |(steps, _)| steps,
    );
    let total = steps_before.saturating_add(remaining);
    let goal_limit = crate::chat::goal_snapshot_from_messages(messages, None)
        .and_then(|goal| goal.budget.max_turns)
        .filter(|limit| *limit > 0);
    let goal_cap = goal_limit.is_some_and(|limit| total as u64 >= u64::from(limit));
    crate::agents::types::CapStop {
        key: if goal_cap {
            refact_work_core::CapKind::GoalTurns
        } else {
            refact_work_core::CapKind::Steps
        },
        scope: refact_work_core::CapScope::Child,
        limit: total,
        used: total,
        resumable: !goal_cap,
        run_generation: boundary.map_or_else(
            || {
                previous
                    .as_ref()
                    .map_or(1, |stop| stop.run_generation.saturating_add(1))
            },
            |(_, generation)| generation,
        ),
    }
}

#[cfg(test)]
mod cap_history_tests {
    use super::*;

    #[test]
    fn cap_accounting_selects_only_this_agents_bound_event() {
        let stop = crate::agents::types::CapStop {
            key: refact_work_core::CapKind::Steps,
            scope: refact_work_core::CapScope::Child,
            limit: 12,
            used: 12,
            resumable: true,
            run_generation: 1,
        };
        let message = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            crate::agents::push::NOTICE_CAP_STOP,
            serde_json::json!({"agent_id": "child", "cap_stop": stop}),
            "cap reached",
        );
        assert_eq!(
            previous_agent_cap(&[message.clone()], Some("child")),
            Some(stop)
        );
        assert!(previous_agent_cap(&[message.clone()], Some("parent")).is_none());
        assert!(previous_agent_cap(&[message.clone()], None).is_none());
        let mut historical_text = message;
        historical_text.role = "user".into();
        assert!(previous_agent_cap(&[historical_text], Some("child")).is_none());
        for source in [
            crate::agents::push::NOTICE_RESUME,
            crate::agents::push::NOTICE_CONTINUED_TURN,
        ] {
            let boundary = |agent: &str, steps: usize, generation: u64| {
                event(
                    EventSubkind::SystemNotice,
                    source,
                    json!({"agent_id": agent, "steps_before": steps, "run_generation": generation}),
                    "continue",
                )
            };
            let mut messages = vec![
                boundary("child", 2, 1),
                boundary("child", 5, 2),
                boundary("other", 99, 9),
            ];
            assert_eq!(
                agent_resume_boundary(&messages, Some("child")),
                Some((5, 2))
            );
            assert!(agent_resume_boundary(&messages, None).is_none());
            let step_stop = agent_step_cap(&messages, Some("child"), 1);
            assert_eq!(
                (step_stop.limit, step_stop.used, step_stop.run_generation),
                (6, 6, 2)
            );
            assert!(step_stop.parent_can_raise_steps());
            messages.push(crate::chat::internal_roles::goal(
                "agent",
                1,
                "finite",
                None,
                true,
                crate::chat::types::GoalBudget {
                    supervised: true,
                    max_turns: Some(6),
                    explicit: true,
                    ..Default::default()
                },
            ));
            let goal_stop = agent_step_cap(&messages, Some("child"), 1);
            assert_eq!(goal_stop.key, refact_work_core::CapKind::GoalTurns);
            assert!(!goal_stop.resumable);
            assert!(!goal_stop.parent_can_raise_steps());
        }
    }
}

async fn run_subchat_loop(
    ccx: Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    mut messages: Vec<ChatMessage>,
    tools_policy: &ToolsPolicy,
    usage: &mut ChatUsage,
    progress: &SubchatProgressMessages,
) -> Result<(Vec<ChatMessage>, bool), String> {
    let mut context_limit_compact_count = 0usize;
    let mut supervised_cost = 0.0_f64;
    let unlimited = config.ordinary_background_has_unlimited_steps();
    for step in 0usize.. {
        if !unlimited && step >= config.max_steps {
            break;
        }
        if is_aborted(&config.abort_flag) {
            if config.soft_abort {
                return Ok((messages, true));
            }
            return Err("Aborted".to_string());
        }
        // Model boundary: honour a native pause before any new dispatch.
        if hold_native_pause(&ccx, config).await {
            if config.soft_abort {
                return Ok((messages, true));
            }
            return Err("Aborted".to_string());
        }
        stamp_activity(&config.activity_stamp);
        emit_subchat_progress(config, SubchatProgress::Step(step + 1));
        drain_background_agent_inbox(&ccx, &mut messages).await;
        append_boundary_notices(&ccx, config, &mut messages).await;
        persist_subchat_progress(&ccx, config, progress, &messages).await?;
        if maybe_auto_compact_subchat(&ccx, config, &mut messages).await? {
            persist_subchat_progress(&ccx, config, progress, &messages).await?;
        }

        // Reserve the entire possible input/output envelope before a provider
        // call. Unknown pricing/usage fails closed; retries and wrap-up calls
        // are disabled for supervision, and budgets are never increased.
        let mut supervised_pricing = None;
        if let ToolsPolicy::Supervised {
            budget, ..
        } = tools_policy
        {
            let envelope = config.n_ctx.saturating_add(config.max_new_tokens) as u64;
            if budget.max_turns.is_none_or(|limit| step >= limit as usize)
                || budget.max_tokens.is_none_or(|limit| {
                    (usage.total_tokens as u64).saturating_add(envelope) > limit
                })
            {
                return Err("Aborted: supervised token/turn budget exhausted".into());
            }
            if let Some(cents) = budget.max_cost_cents {
                let gcx = ccx.lock().await.global_context.clone();
                let pricing = crate::providers::pricing::lookup_model_pricing(&gcx, &config.model)
                    .await
                    .ok_or("Aborted: supervised cost pricing unavailable")?;
                let reserve = ChatUsage {
                    prompt_tokens: config.n_ctx as _,
                    completion_tokens: config.max_new_tokens as _,
                    total_tokens: envelope as _,
                    ..Default::default()
                };
                let cost = crate::providers::pricing::compute_cost(&reserve, &pricing)
                    .ok_or("Aborted: supervised cost bound unavailable")?
                    .total_usd;
                if !cost.is_finite() || cost < 0.0 || supervised_cost + cost > cents as f64 / 100.0
                {
                    return Err("Aborted: supervised cost budget exhausted".into());
                }
                supervised_pricing = Some(pricing);
            }
        }

        // The reserved second model turn in an auxiliary Python lane answers,
        // rather than starting work that cannot receive a subsequent answer.
        let terminal_auxiliary = !config.stateful
            && config.background_agent_id.is_none()
            && matches!(tools_policy, ToolsPolicy::None)
            && config.max_steps == AUXILIARY_TEXT_STEPS
            && step + 1 == AUXILIARY_TEXT_STEPS;
        let results = loop {
            match runner_model_turn_with_phase(
                ccx.clone(),
                config,
                &mut messages,
                tools_policy.to_subset_for_llm(),
                config.prepend_system_prompt && step == 0,
                terminal_auxiliary,
            )
            .await
            {
                Ok(r) => break r,
                Err(ref err)
                    if subchat_retries_allowed(config)
                        && should_compact_context_limit_error(
                            err,
                            context_limit_compact_count,
                            &config.abort_flag,
                        ) =>
                {
                    let original_error = err.clone();
                    let log_error = safe_context_limit_error_for_log(&original_error);
                    context_limit_compact_count += 1;
                    warn!(
                        "Subchat context limit, rebuilding context attempt {}/{}: {}",
                        context_limit_compact_count, MAX_CONTEXT_LIMIT_COMPACT_ATTEMPTS, log_error,
                    );
                    let compacted = apply_subchat_reactive_compaction(
                        ccx.lock().await.global_context.clone(),
                        config,
                        &mut messages,
                        &original_error,
                        context_limit_compact_count,
                        false,
                    )
                    .await;
                    if !compacted {
                        return Err(original_error);
                    }
                    reset_compacted_runner_history(&ccx, config, &messages).await?;
                }
                Err(err) => {
                    if config.soft_abort && is_abort_error(&err) {
                        return Ok((messages, true));
                    }
                    return Err(err);
                }
            }
        };

        if let ToolsPolicy::Supervised {
            budget, ..
        } = tools_policy
        {
            let actual = results
                .first()
                .and_then(|messages| messages.last())
                .and_then(|m| m.usage.as_ref())
                .ok_or("Aborted: supervised provider usage unavailable")?;
            if let Some(pricing) = supervised_pricing.as_ref() {
                let cost = crate::providers::pricing::compute_cost(actual, pricing)
                    .ok_or("Aborted: supervised provider cost unavailable")?
                    .total_usd;
                if !cost.is_finite() || cost < 0.0 {
                    return Err("Aborted: invalid provider cost".into());
                }
                supervised_cost += cost;
            }
            if budget.max_tokens.is_none_or(|limit| {
                (usage.total_tokens as u64).saturating_add(actual.total_tokens as u64) > limit
            }) || budget
                .max_cost_cents
                .is_some_and(|limit| supervised_cost > limit as f64 / 100.0)
            {
                return Err("Aborted: supervised provider budget exhausted".into());
            }
        }
        update_usage_from_messages(usage, &results);
        let gcx = ccx.lock().await.global_context.clone();
        emit_usage_progress(&gcx, config, &results).await;
        messages = results.into_iter().next().unwrap_or(messages);
        validate_refusal_reply(config, &messages, terminal_auxiliary)?;
        if terminal_auxiliary && !has_final_answer(&messages) {
            return Err("Auxiliary step budget exhausted without a text reply".into());
        }
        persist_subchat_progress(&ccx, config, progress, &messages).await?;

        if has_final_answer(&messages) {
            break;
        }
        if text_only_helper(config) {
            return Err(format!(
                "Tool-free {} did not produce a final text answer",
                config.tool_name
            ));
        }

        // Tool boundary: the provider outcome above is retained; a pause
        // parks here and cancellation exits before any tool starts.
        if hold_native_pause(&ccx, config).await {
            if config.soft_abort {
                return Ok((messages, true));
            }
            return Err("Aborted".to_string());
        }
        refresh_live_context_window(&ccx, config).await;
        messages = execute_pending_tool_calls(
            ccx.clone(),
            &config.model,
            &config.mode,
            messages,
            tools_policy,
            step,
            if unlimited { 0 } else { config.max_steps },
            matches!(tools_policy, ToolsPolicy::None) && !config.stateful,
            config.parent_tool_call_id.clone(),
            config.autonomous_no_confirm,
            config.auto_approve_editing_tools,
            config.auto_approve_dangerous_commands,
            config.step_progress.clone(),
        )
        .await?;
        persist_subchat_progress(&ccx, config, progress, &messages).await?;

        if is_aborted(&config.abort_flag) {
            if config.soft_abort {
                return Ok((messages, true));
            }
            return Err("Aborted".to_string());
        }
    }

    if !unlimited
        && config.background_agent_id.is_some()
        && !has_final_answer(&messages)
        && !is_aborted(&config.abort_flag)
    {
        let stop = agent_step_cap(
            &messages,
            config.background_agent_id.as_deref(),
            config.max_steps,
        );
        let is_goal_cap = stop.key == refact_work_core::CapKind::GoalTurns;
        let error = stop.as_error().map_err(|error| error.to_string())?;
        messages.push(crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            crate::agents::push::NOTICE_CAP_STOP, serde_json::json!({"agent_id": config.background_agent_id, "cap_stop": stop}),
            if is_goal_cap {
                "Explicit goal turn budget reached; a step-cap override cannot widen the goal budget."
            } else {
                "Application-owned step limit reached; ordinary background children do not have a lifetime step cap."
            },
        ));
        persist_subchat_progress(&ccx, config, progress, &messages).await?;
        return Err(error);
    }

    if needs_forced_final_answer(
        !unlimited && config.final_step_force_answer && subchat_retries_allowed(config),
        is_aborted(&config.abort_flag),
        has_final_answer(&messages),
    ) {
        drain_background_agent_inbox(&ccx, &mut messages).await;
        messages = run_forced_final_answer_turn(
            ccx.clone(),
            config,
            messages,
            &mut context_limit_compact_count,
            usage,
        )
        .await?;
        persist_subchat_progress(&ccx, config, progress, &messages).await?;
    }

    Ok((messages, is_aborted(&config.abort_flag)))
}

async fn run_forced_final_answer_turn(
    ccx: Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    mut messages: Vec<ChatMessage>,
    context_limit_compact_count: &mut usize,
    usage: &mut ChatUsage,
) -> Result<Vec<ChatMessage>, String> {
    messages.push(final_step_wrap_up_message(config.max_steps));

    let results = loop {
        match runner_model_turn_with_phase(
            ccx.clone(),
            config,
            &mut messages,
            config.tools.to_subset_for_llm(),
            false,
            true,
        )
        .await
        {
            Ok(r) => break r,
            Err(ref err)
                if subchat_retries_allowed(config)
                    && should_compact_context_limit_error(
                        err,
                        *context_limit_compact_count,
                        &config.abort_flag,
                    ) =>
            {
                let original_error = err.clone();
                let log_error = safe_context_limit_error_for_log(&original_error);
                *context_limit_compact_count += 1;
                warn!(
                    "Subchat forced final answer context limit, rebuilding context attempt {}/{}: {}",
                    *context_limit_compact_count, MAX_CONTEXT_LIMIT_COMPACT_ATTEMPTS, log_error,
                );
                let compacted = apply_subchat_reactive_compaction(
                    ccx.lock().await.global_context.clone(),
                    config,
                    &mut messages,
                    &original_error,
                    *context_limit_compact_count,
                    true,
                )
                .await;
                if !compacted {
                    return Err(original_error);
                }
                reset_compacted_runner_history(&ccx, config, &messages).await?;
            }
            Err(err) => {
                if config.soft_abort && is_abort_error(&err) {
                    return Ok(messages);
                }
                return Err(err);
            }
        }
    };

    update_usage_from_messages(usage, &results);
    let gcx = ccx.lock().await.global_context.clone();
    emit_usage_progress(&gcx, config, &results).await;
    Ok(results.into_iter().next().unwrap_or(messages))
}

async fn run_subchat_with_wrap_up(
    ccx: Arc<AMutex<AtCommandsContext>>,
    config: &SubchatConfig,
    mut messages: Vec<ChatMessage>,
    tools_policy: &ToolsPolicy,
    wrap_up: &WrapUpConfig,
    usage: &mut ChatUsage,
    progress: &SubchatProgressMessages,
) -> Result<(Vec<ChatMessage>, bool), String> {
    let mut step_n = 0;
    let mut context_limit_compact_count = 0usize;

    loop {
        if hold_native_pause(&ccx, config).await {
            if config.soft_abort {
                return Ok((messages, true));
            }
            return Err("Aborted".to_string());
        }

        stamp_activity(&config.activity_stamp);
        emit_subchat_progress(config, SubchatProgress::Step(step_n + 1));
        drain_background_agent_inbox(&ccx, &mut messages).await;
        persist_subchat_progress(&ccx, config, progress, &messages).await?;

        if has_final_answer(&messages) {
            break;
        }

        let last_message = match messages.last() {
            Some(m) => m,
            None => break,
        };

        if last_message.role == "assistant"
            && last_message
                .tool_calls
                .as_ref()
                .map_or(false, |tc| !tc.is_empty())
        {
            if !config.ordinary_background_has_unlimited_steps() && step_n >= wrap_up.depth {
                break;
            }
            if let Some(msg_usage) = &last_message.usage {
                if !config.ordinary_background_has_unlimited_steps()
                    && msg_usage.prompt_tokens + msg_usage.completion_tokens > wrap_up.tokens_cnt
                {
                    break;
                }
            }
        }

        let results = loop {
            match runner_model_turn(
                ccx.clone(),
                config,
                &mut messages,
                tools_policy.to_subset_for_llm(),
                config.prepend_system_prompt && step_n == 0,
            )
            .await
            {
                Ok(r) => break r,
                Err(ref err)
                    if subchat_retries_allowed(config)
                        && should_compact_context_limit_error(
                            err,
                            context_limit_compact_count,
                            &config.abort_flag,
                        ) =>
                {
                    let original_error = err.clone();
                    let log_error = safe_context_limit_error_for_log(&original_error);
                    context_limit_compact_count += 1;
                    warn!(
                        "Subchat wrap-up context limit, rebuilding context attempt {}/{}: {}",
                        context_limit_compact_count, MAX_CONTEXT_LIMIT_COMPACT_ATTEMPTS, log_error,
                    );
                    let compacted = apply_subchat_reactive_compaction(
                        ccx.lock().await.global_context.clone(),
                        config,
                        &mut messages,
                        &original_error,
                        context_limit_compact_count,
                        false,
                    )
                    .await;
                    if !compacted {
                        return Err(original_error);
                    }
                    reset_compacted_runner_history(&ccx, config, &messages).await?;
                }
                Err(err) => {
                    if config.soft_abort && is_abort_error(&err) {
                        return Ok((messages, true));
                    }
                    return Err(err);
                }
            }
        };

        update_usage_from_messages(usage, &results);
        let gcx = ccx.lock().await.global_context.clone();
        emit_usage_progress(&gcx, config, &results).await;
        messages = results.into_iter().next().unwrap_or(messages);
        persist_subchat_progress(&ccx, config, progress, &messages).await?;
        refresh_live_context_window(&ccx, config).await;
        messages = execute_pending_tool_calls(
            ccx.clone(),
            &config.model,
            &config.mode,
            messages,
            tools_policy,
            step_n,
            config.max_steps,
            false,
            config.parent_tool_call_id.clone(),
            config.autonomous_no_confirm,
            config.auto_approve_editing_tools,
            config.auto_approve_dangerous_commands,
            config.step_progress.clone(),
        )
        .await?;
        persist_subchat_progress(&ccx, config, progress, &messages).await?;

        step_n += 1;

        if is_aborted(&config.abort_flag) {
            if config.soft_abort {
                return Ok((messages, true));
            }
            return Err("Aborted".to_string());
        }
    }

    if is_aborted(&config.abort_flag) {
        if config.soft_abort {
            return Ok((messages, true));
        }
        return Err("Aborted".to_string());
    }
    refresh_live_context_window(&ccx, config).await;
    messages = execute_pending_tool_calls(
        ccx.clone(),
        &config.model,
        &config.mode,
        messages,
        tools_policy,
        step_n,
        config.max_steps,
        false,
        config.parent_tool_call_id.clone(),
        config.autonomous_no_confirm,
        config.auto_approve_editing_tools,
        config.auto_approve_dangerous_commands,
        config.step_progress.clone(),
    )
    .await?;
    persist_subchat_progress(&ccx, config, progress, &messages).await?;

    messages.push(ChatMessage::new("user".to_string(), wrap_up.prompt.clone()));
    drain_background_agent_inbox(&ccx, &mut messages).await;
    record_subchat_progress(progress, &messages);

    let final_results = loop {
        match runner_model_turn_with_phase(
            ccx.clone(),
            config,
            &mut messages,
            config.tools.to_subset_for_llm(),
            false,
            true,
        )
        .await
        {
            Ok(r) => break r,
            Err(ref err)
                if subchat_retries_allowed(config)
                    && should_compact_context_limit_error(
                        err,
                        context_limit_compact_count,
                        &config.abort_flag,
                    ) =>
            {
                let original_error = err.clone();
                let log_error = safe_context_limit_error_for_log(&original_error);
                context_limit_compact_count += 1;
                warn!(
                    "Subchat wrap-up final context limit, rebuilding context attempt {}/{}: {}",
                    context_limit_compact_count, MAX_CONTEXT_LIMIT_COMPACT_ATTEMPTS, log_error,
                );
                let compacted = apply_subchat_reactive_compaction(
                    ccx.lock().await.global_context.clone(),
                    config,
                    &mut messages,
                    &original_error,
                    context_limit_compact_count,
                    true,
                )
                .await;
                if !compacted {
                    return Err(original_error);
                }
                reset_compacted_runner_history(&ccx, config, &messages).await?;
            }
            Err(err) => {
                if config.soft_abort && is_abort_error(&err) {
                    return Ok((messages, true));
                }
                return Err(err);
            }
        }
    };
    update_usage_from_messages(usage, &final_results);
    let gcx = ccx.lock().await.global_context.clone();
    emit_usage_progress(&gcx, config, &final_results).await;

    Ok((
        final_results.into_iter().next().unwrap_or_default(),
        is_aborted(&config.abort_flag),
    ))
}

fn truncate_args(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let boundary = s
        .char_indices()
        .take_while(|(i, _)| *i < max)
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    format!("{}…", &s[..boundary])
}

fn emit_subchat_progress(config: &SubchatConfig, progress: SubchatProgress) {
    if let Some(callback) = &config.step_progress {
        callback(progress);
    }
}

async fn emit_usage_progress(
    gcx: &Arc<GlobalContext>,
    config: &SubchatConfig,
    results: &[Vec<ChatMessage>],
) {
    let usage = results
        .first()
        .and_then(|messages| messages.last())
        .and_then(|message| message.usage.as_ref());
    let Some(usage) = usage else {
        return;
    };
    let tokens_delta = usage.total_tokens as u64;
    if tokens_delta > 0 {
        let cost_delta = match usage.metering_usd.as_ref() {
            Some(metering) => Some(metering.total_usd),
            None => crate::providers::pricing::lookup_model_pricing(gcx, &config.model)
                .await
                .and_then(|pricing| {
                    crate::providers::pricing::compute_cost(usage, &pricing)
                        .map(|metering| metering.total_usd)
                }),
        };
        emit_subchat_progress(
            config,
            SubchatProgress::Usage {
                tokens_delta,
                cost_delta,
            },
        );
    }
}

fn tool_arg_preview(arguments: &str) -> Option<String> {
    static SECRET_ARG_NAME: OnceLock<regex::Regex> = OnceLock::new();
    let value: Value = serde_json::from_str(arguments).ok()?;
    let object = value.as_object()?;
    for (key, value) in object {
        if SECRET_ARG_NAME
            .get_or_init(|| regex::Regex::new("(?i)key|token|secret|password").unwrap())
            .is_match(key)
        {
            continue;
        }
        let scalar = match value {
            Value::String(value) => value.clone(),
            Value::Number(value) => value.to_string(),
            Value::Bool(value) => value.to_string(),
            _ => continue,
        };
        let preview = scalar.split_whitespace().collect::<Vec<_>>().join(" ");
        if !preview.is_empty() {
            return Some(truncate_args(&preview, 40));
        }
    }
    None
}

pub async fn execute_pending_tool_calls(
    ccx: Arc<AMutex<AtCommandsContext>>,
    model_id: &str,
    mode_id: &str,
    mut messages: Vec<ChatMessage>,
    tools_policy: &ToolsPolicy,
    step_idx: usize,
    max_steps: usize,
    foreground_python_only: bool,
    tx_toolid_mb: Option<String>,
    autonomous_no_confirm: bool,
    auto_approve_editing_tools: bool,
    auto_approve_dangerous_commands: bool,
    step_progress: Option<Arc<dyn Fn(SubchatProgress) + Send + Sync>>,
) -> Result<Vec<ChatMessage>, String> {
    let (n_ctx, task_meta, worktree, chat_id, root_chat_id, app, agent_id, abort_flag) = {
        let cgcx = ccx.lock().await;
        (
            cgcx.n_ctx,
            cgcx.task_meta.clone(),
            cgcx.execution_scope_worktree(),
            cgcx.chat_id.clone(),
            cgcx.root_chat_id.clone(),
            cgcx.app.clone(),
            cgcx.background_agent_id.clone(),
            cgcx.abort_flag.clone(),
        )
    };
    let inline_tool_jobs = foreground_python_only || agent_id.is_none();
    let native_pause = if let Some(agent_id) = agent_id {
        app.agents.pause_gate(&agent_id).await
    } else {
        None
    };
    if matches!(tools_policy, ToolsPolicy::Supervised { .. }) && native_pause.is_none() {
        return Err(
            "supervised native tool dispatch missing background agent identity".to_string(),
        );
    }
    let last = match messages.last() {
        Some(m) => m,
        None => return Ok(messages),
    };
    let tool_calls = match &last.tool_calls {
        Some(tc) if !tc.is_empty() => tc.clone(),
        _ => return Ok(messages),
    };
    let mut thread = ThreadParams {
        id: chat_id.clone(),
        model: model_id.to_string(),
        mode: mode_id.to_string(),
        context_tokens_cap: Some(n_ctx),
        task_meta,
        worktree,
        root_chat_id: Some(root_chat_id),
        autonomous_no_confirm,
        auto_approve_editing_tools,
        auto_approve_dangerous_commands,
        ..Default::default()
    };
    if let Some(session) = app.chat.sessions.committed_session(&chat_id) {
        let session = session.lock().await;
        thread.parent_id = session.thread.parent_id.clone();
        thread.link_type = session.thread.link_type.clone();
        thread.allow_mcp_tools = session.thread.allow_mcp_tools;
        thread.allow_skills_tools = session.thread.allow_skills_tools;
        thread.admission_scope = session.thread.admission_scope.clone();
    }
    if let Some(scope) = ccx.lock().await.subchat_scope.as_ref() {
        thread.admission_scope = Some(scope.to_admission());
    }
    crate::chat::collaboration::runner::constrain_fork_thread(&app, &chat_id, &mut thread);
    let catalog =
        crate::tools::tools_list::chat_execution_catalog(&app, &thread, Some(model_id)).await;
    let tool_calls =
        crate::chat::tools::resolve_tool_call_aliases_with_catalog(tool_calls, catalog.as_ref());
    let supports_tools =
        crate::tools::tools_list::provider_model_supports_tools(&app, model_id).await;
    let (commands, saved_ceiling) =
        crate::tools::tools_list::provider_tool_ceiling(&app, &chat_id).await;
    let ceiling = saved_ceiling.as_ref().map_or_else(
        || tools_policy.clone(),
        |saved| crate::agents::tool_authority::intersect(tools_policy, saved),
    );
    let authority = (commands, Some(ceiling));
    let mut allowed = Vec::new();
    let mut denied_msgs = Vec::new();
    for call in &tool_calls {
        let python = call.function.name == "python";
        let denial = crate::chat::tools::provider_tool_declaration_denial(
            call,
            (!python).then_some(catalog.as_ref()),
            supports_tools,
        )
        .or_else(|| {
            (!crate::tools::tools_list::provider_tool_allowed(&authority, &call.function.name))
                .then(|| {
                    crate::chat::tools::provider_tool_denial(
                        call,
                        "tool_unavailable",
                        "not granted to this subchat",
                    )
                })
        });
        if let Some(denial) = denial {
            denied_msgs.push(crate::chat::tools::provider_tool_rejection_result(&denial));
        } else if python
            && ((foreground_python_only && crate::tools::tool_python::is_recovery_call(call))
                || (inline_tool_jobs
                    && call.function.parse_args().is_ok_and(|args| {
                        args.get("run_in_background").and_then(Value::as_bool) == Some(true)
                    })))
        {
            denied_msgs.push(ChatMessage {
                message_id: Uuid::new_v4().to_string(),
                role: "tool".into(),
                tool_call_id: call.id.clone(),
                tool_failed: Some(true),
                content: ChatContent::SimpleText(
                    "This subchat only supports foreground Python computation".into(),
                ),
                ..Default::default()
            });
        } else {
            if let Some(callback) = &step_progress {
                callback(SubchatProgress::ToolStarted {
                    name: call.function.name.clone(),
                    arg_preview: tool_arg_preview(&call.function.arguments),
                });
            }
            allowed.push(call.clone());
        }
    }

    let (confirmations, denials) = crate::chat::tools::check_tools_confirmation(
        app.clone(),
        &allowed,
        &messages,
        &thread,
        Some(&catalog),
        mode_id,
        Some(model_id),
        &authority.0,
        "subagent",
    )
    .await;
    let (confirmations, denials): (Vec<_>, Vec<_>) = if foreground_python_only {
        (
            Vec::new(),
            confirmations.into_iter().chain(denials).collect(),
        )
    } else {
        (confirmations, denials)
    };
    for denial in denials {
        allowed.retain(|call| call.id != denial.tool_call_id);
        denied_msgs.push(ChatMessage {
            role: "tool".into(),
            tool_call_id: denial.tool_call_id,
            tool_failed: Some(true),
            content: ChatContent::SimpleText(format!("Denied by policy: {}", denial.rule)),
            ..Default::default()
        });
    }
    for confirmation in confirmations {
        if let Some(call) = allowed
            .iter()
            .find(|call| call.id == confirmation.tool_call_id)
            .cloned()
        {
            // A thread fork routes approvals to its thread, never to a parent.
            let result = match crate::chat::collaboration::runner::thread_approval(
                &app,
                &ccx,
                &call,
                &confirmation.rule,
            )
            .await
            {
                Some(result) => result,
                None => {
                    crate::agents::approval::request(&app, &ccx, &call, &confirmation.rule).await
                }
            };
            if !matches!(result, Ok(true)) {
                allowed.retain(|candidate| candidate.id != call.id);
                denied_msgs.push(ChatMessage {
                    role: "tool".into(),
                    tool_call_id: call.id,
                    tool_failed: Some(true),
                    content: ChatContent::SimpleText(
                        result
                            .err()
                            .unwrap_or_else(|| "Command approval rejected or expired".into()),
                    ),
                    ..Default::default()
                });
            }
        }
    }

    if let Some(tx_toolid) = &tx_toolid_mb {
        let subchat_tx = ccx.lock().await.subchat_tx.clone();
        let context_files = get_context_files_from_messages(&messages);
        for tc in &allowed {
            let args_truncated = truncate_args(&tc.function.arguments, 200);
            let progress_msg = if max_steps == 0 {
                format!("{}: {}({})", step_idx + 1, tc.function.name, args_truncated)
            } else {
                format!(
                    "{}/{}: {}({})",
                    step_idx + 1,
                    max_steps,
                    tc.function.name,
                    args_truncated
                )
            };
            let tool_msg = json!({
                "tool_call_id": tx_toolid,
                "subchat_id": progress_msg,
                "attached_files": context_files
            });
            let _ = subchat_tx.lock().await.send(tool_msg);
        }
    }

    let (mut tool_results, _) = execute_tools(
        app,
        &allowed,
        &messages,
        &thread,
        &thread.mode,
        Some(&thread.model),
        ExecuteToolsOptions {
            native_pause,
            native_abort: Some(abort_flag.clone()),
            execution_context: Some(ccx.clone()),
            wait_until_terminal: inline_tool_jobs,
            ..Default::default()
        },
    )
    .await;

    if let Some(callback) = &step_progress {
        callback(SubchatProgress::ToolsFinished);
    }

    // A cancelled dispatch deliberately leaves unstarted calls without a
    // fabricated success result; the enclosing subchat observes the same
    // abort flag and exits rather than continuing this turn.
    let dispatch_aborted = abort_flag.load(Ordering::Relaxed);
    for tc in &tool_calls {
        let answered = denied_msgs
            .iter()
            .chain(tool_results.iter())
            .any(|m| matches!(m.role.as_str(), "tool" | "diff") && m.tool_call_id == tc.id);
        if !answered && !dispatch_aborted {
            tool_results.push(ChatMessage {
                message_id: Uuid::new_v4().to_string(),
                role: "tool".to_string(),
                tool_call_id: tc.id.clone(),
                tool_failed: Some(false),
                content: ChatContent::SimpleText("Tool executed with no output.".to_string()),
                ..Default::default()
            });
        }
    }

    messages.extend(denied_msgs);
    messages.extend(tool_results);
    drain_background_agent_inbox(&ccx, &mut messages).await;

    if let Some(tx_toolid) = &tx_toolid_mb {
        let subchat_tx = ccx.lock().await.subchat_tx.clone();
        let context_files = get_context_files_from_messages(&messages);
        if !context_files.is_empty() {
            let tool_msg = json!({
                "tool_call_id": tx_toolid,
                "subchat_id": "/tool:files",
                "attached_files": context_files
            });
            let _ = subchat_tx.lock().await.send(tool_msg);
        }
    }

    Ok(messages)
}

pub(crate) fn stable_stream_chat_id(
    context_chat_id: &str,
    fresh_id: impl FnOnce() -> String,
) -> String {
    let context_chat_id = context_chat_id.trim();
    if context_chat_id.is_empty() {
        fresh_id()
    } else {
        context_chat_id.to_string()
    }
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct SubchatModelFixture {
    responses: std::collections::VecDeque<Result<ChoiceFinal, String>>,
    requests: Vec<crate::llm::LlmRequest>,
    delay: Option<std::time::Duration>,
    gate: Option<Arc<tokio::sync::Semaphore>>,
    aborted_at: Vec<std::time::Instant>,
    completed: usize,
    in_flight: usize,
    max_in_flight: usize,
}

#[cfg(any(test, feature = "test-support"))]
fn model_fixtures(
) -> std::sync::MutexGuard<'static, std::collections::HashMap<String, SubchatModelFixture>> {
    SUBCHAT_MODEL_FIXTURES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(any(test, feature = "test-support"))]
fn insert_model_fixture(chat_id: &str, fixture: SubchatModelFixture) {
    model_fixtures().insert(chat_id.to_string(), fixture);
}

#[cfg(any(test, feature = "test-support"))]
fn take_model_fixture(chat_id: &str) -> Option<SubchatModelFixture> {
    model_fixtures().remove(chat_id)
}

/// What the fake provider observed: when it saw aborts, and how many responses it finished.
#[cfg(any(test, feature = "test-support"))]
pub fn model_fixture_outcomes(chat_id: &str) -> (Vec<std::time::Instant>, usize) {
    model_fixtures()
        .get(chat_id)
        .map(|fixture| (fixture.aborted_at.clone(), fixture.completed))
        .unwrap_or_default()
}

/// Requests the fake provider holds right now, and the most it held at once.
#[cfg(any(test, feature = "test-support"))]
pub fn model_fixture_concurrency(chat_id: &str) -> (usize, usize) {
    model_fixtures()
        .get(chat_id)
        .map(|fixture| (fixture.in_flight, fixture.max_in_flight))
        .unwrap_or_default()
}

#[cfg(any(test, feature = "test-support"))]
pub fn remove_model_fixture(chat_id: &str) {
    take_model_fixture(chat_id);
}

/// A delayed or gated fixture response behaves like a provider stream that runs on its own
/// (like the WebSocket thread): it reports the input usage first, then finishes after
/// `delay` or once the gate grants a permit, unless the request's abort flag is set first;
/// dropping the caller does not stop it.
#[cfg(any(test, feature = "test-support"))]
async fn fixture_stream<C: StreamCollector>(
    key: String,
    choices: Vec<ChoiceFinal>,
    delay: Option<std::time::Duration>,
    gate: Option<Arc<tokio::sync::Semaphore>>,
    abort_flag: Arc<AtomicBool>,
    collector: &mut C,
) -> Result<Vec<ChoiceFinal>, LlmStreamError> {
    if let Some(usage) = choices.first().and_then(|c| c.usage.as_ref()) {
        collector.on_usage(&ChatUsage {
            prompt_tokens: usage.prompt_tokens,
            ..Default::default()
        });
    }
    if let Some(fixture) = model_fixtures().get_mut(&key) {
        fixture.in_flight += 1;
        fixture.max_in_flight = fixture.max_in_flight.max(fixture.in_flight);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let deadline = delay.map(|delay| tokio::time::Instant::now() + delay);
        let aborted = loop {
            if abort_flag.load(Ordering::Acquire) {
                break true;
            }
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                break false;
            }
            if let Some(Ok(permit)) = gate.as_ref().map(|gate| gate.try_acquire()) {
                permit.forget();
                break false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        if let Some(fixture) = model_fixtures().get_mut(&key) {
            fixture.in_flight -= 1;
            if aborted {
                fixture.aborted_at.push(std::time::Instant::now());
            } else {
                fixture.completed += 1;
            }
        }
        let _ = tx.send(aborted);
    });
    match rx.await {
        Ok(false) => Ok(choices),
        _ => Err(LlmStreamError::from("aborted".to_string())),
    }
}

#[cfg(any(test, feature = "test-support"))]
static SUBCHAT_MODEL_FIXTURES: OnceLock<
    StdMutex<std::collections::HashMap<String, SubchatModelFixture>>,
> = OnceLock::new();

/// Test backend for `subchat_stream`: answers requests made under `chat_id` from `responses`.
#[cfg(any(test, feature = "test-support"))]
pub fn install_model_fixture(
    chat_id: &str,
    responses: Vec<ChoiceFinal>,
    delay: Option<std::time::Duration>,
) {
    install_model_fixture_replies(
        chat_id,
        responses.into_iter().map(Ok).collect(),
        delay,
        None,
    );
}

/// Like `install_model_fixture`; an `Err` reply is a provider error with that text, and a
/// `gate` holds every reply until the test adds a permit for it.
#[cfg(any(test, feature = "test-support"))]
pub fn install_model_fixture_replies(
    chat_id: &str,
    replies: Vec<Result<ChoiceFinal, String>>,
    delay: Option<std::time::Duration>,
    gate: Option<Arc<tokio::sync::Semaphore>>,
) {
    insert_model_fixture(
        chat_id,
        SubchatModelFixture {
            responses: replies.into(),
            delay,
            gate,
            ..Default::default()
        },
    );
}

#[cfg(any(test, feature = "test-support"))]
pub fn model_fixture_requests(chat_id: &str) -> Vec<crate::llm::LlmRequest> {
    model_fixtures()
        .get(chat_id)
        .map(|fixture| fixture.requests.clone())
        .unwrap_or_default()
}

type FixtureReply = (
    String,
    Result<ChoiceFinal, String>,
    Option<std::time::Duration>,
    Option<Arc<tokio::sync::Semaphore>>,
);

/// An unexpected request gets a provider error instead of a panic, so the shared map is
/// never poisoned for other tests.
#[cfg(any(test, feature = "test-support"))]
fn fixture_subchat_response(
    chat_id: &str,
    request: &crate::llm::LlmRequest,
) -> Option<FixtureReply> {
    let mut fixtures = model_fixtures();
    let key = if fixtures.contains_key(chat_id) {
        chat_id.to_string()
    } else {
        fixtures
            .keys()
            .find(|key| key.ends_with("-pyllm") && chat_id.starts_with(key.as_str()))?
            .clone()
    };
    let fixture = fixtures.get_mut(&key)?;
    fixture.requests.push(request.clone());
    let reply = fixture
        .responses
        .pop_front()
        .unwrap_or_else(|| Err(format!("model fixture {key} has no response left")));
    Some((key, reply, fixture.delay, fixture.gate.clone()))
}

fn recover_subchat_output_limit(
    request: &mut crate::llm::LlmRequest,
    model: &crate::caps::ChatModelRecord,
) {
    use crate::llm::ReasoningIntent;
    request.messages.retain(|message| {
        !(message.role == "cd_instruction" && message.tool_call_id == "length_stop_continue")
    });
    request
        .messages
        .push(crate::chat::length_stop_continue_instruction(
            crate::chat::LengthStopKind::EmptyOutput,
        ));
    let lower = match &request.reasoning {
        ReasoningIntent::Max => Some(ReasoningIntent::High),
        ReasoningIntent::XHigh => Some(ReasoningIntent::High),
        ReasoningIntent::High => Some(ReasoningIntent::Medium),
        ReasoningIntent::Medium => Some(ReasoningIntent::Low),
        ReasoningIntent::Low => Some(ReasoningIntent::Minimal),
        ReasoningIntent::Minimal => Some(ReasoningIntent::NoReasoning),
        ReasoningIntent::BudgetTokens(tokens) if model.supports_thinking_budget => {
            Some(ReasoningIntent::BudgetTokens((tokens / 2).max(1)))
        }
        _ => None,
    };
    if let Some(lower) = lower {
        let supported = matches!(lower, ReasoningIntent::BudgetTokens(_))
            || model
                .reasoning_effort_options
                .as_ref()
                .is_some_and(|options| {
                    lower.to_openai_effort().is_some_and(|effort| {
                        options.iter().any(|option| {
                            option == effort || (effort == "none" && option == "noreasoning")
                        })
                    })
                });
        if supported {
            request.reasoning = lower;
        }
    }
}

fn add_subchat_usage(total: &mut ChatUsage, usage: &ChatUsage) {
    total.prompt_tokens += usage.prompt_tokens;
    total.completion_tokens += usage.completion_tokens;
    total.total_tokens += usage.total_tokens;
    if let Some(value) = usage.cache_creation_tokens {
        *total.cache_creation_tokens.get_or_insert(0) += value;
    }
    if let Some(value) = usage.cache_read_tokens {
        *total.cache_read_tokens.get_or_insert(0) += value;
    }
    if let Some(metering) = &usage.metering_usd {
        total
            .metering_usd
            .get_or_insert_with(Default::default)
            .total_usd += metering.total_usd;
    }
}

async fn wait_for_subchat_readiness(
    app: &AppState,
    chat_id: &str,
    receipt: &crate::tool_jobs::JobReceipt,
    turn_nonce: &str,
    cancellation: &tokio_util::sync::CancellationToken,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err("Aborted".into()),
        _ = app.gcx.shutdown.cancelled() => Err("Aborted".into()),
        result = crate::wiring::features::wait_for_review_readiness(app, chat_id, receipt, turn_nonce) => result,
        _ = tokio::time::sleep_until(deadline) => Err("Review readiness wait timed out".into()),
    }
}

#[cfg(test)]
mod readiness_consumer_tests {
    use super::*;

    #[tokio::test]
    async fn child_readiness_observes_abort_and_shutdown_before_resume() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let receipt = crate::tool_jobs::JobReceipt {
            job_id: "child-preflight".into(),
            binding: crate::tool_jobs::JobBinding {
                scoped_authorization: None,
                scope_keys: Vec::new(),
                chat_id: "child".into(),
                tool_call_id: String::new(),
                tool_name: "review_readiness".into(),
                model: String::new(),
                turn_id: "original-attempt".into(),
            },
            status: crate::tool_jobs::JobStatus::Running,
            result_url: String::new(),
            cancel_url: String::new(),
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
        let abort = tokio_util::sync::CancellationToken::new();
        abort.cancel();
        assert_eq!(
            wait_for_subchat_readiness(
                &app,
                "child",
                &receipt,
                "original-attempt",
                &abort,
                deadline
            )
            .await,
            Err("Aborted".into())
        );
        let abort = tokio_util::sync::CancellationToken::new();
        app.gcx.shutdown.cancel();
        assert_eq!(
            wait_for_subchat_readiness(
                &app,
                "child",
                &receipt,
                "original-attempt",
                &abort,
                deadline
            )
            .await,
            Err("Aborted".into())
        );
    }
}

async fn record_subchat_attempt_error(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    messages: &mut Vec<ChatMessage>,
    error: &str,
) -> Result<(), String> {
    let diagnostic = make_ui_only_error_message(error);
    append_error_message_deduped(messages, diagnostic.clone());
    if let Ok((config, progress, owner_chat_id)) = SUBCHAT_ERROR_CONTEXT.try_with(Clone::clone) {
        let owns_context = {
            let context = ccx.lock().await;
            owner_chat_id == context.chat_id
                && config.background_agent_id == context.background_agent_id
        };
        if !owns_context {
            return Ok(());
        }
        let mut retained = take_subchat_progress(&progress);
        append_error_message_deduped(&mut retained, diagnostic);
        if let Err(error) = persist_subchat_progress(ccx, &config, &progress, &retained).await {
            warn!(%error, "Failed to persist subchat attempt diagnostic; retained in progress");
        }
    }
    Ok(())
}

pub async fn subchat_stream(
    ccx: Arc<AMutex<AtCommandsContext>>,
    model_id: &str,
    mode_id: &str,
    messages: Vec<ChatMessage>,
    tools: Vec<ToolDesc>,
    prepend_system_prompt: bool,
    temperature: Option<f32>,
    max_new_tokens: usize,
    reasoning_effort: Option<ReasoningEffort>,
    cache_control: CacheControl,
    only_deterministic_messages: bool,
    progress_tool_call_id: Option<&str>,
    allow_provider_retries: bool,
) -> Result<Vec<Vec<ChatMessage>>, String> {
    let (app, background_agent_id, context_chat_id) = {
        let context = ccx.lock().await;
        (
            context.app.clone(),
            context.background_agent_id.clone(),
            context.chat_id.clone(),
        )
    };
    let public_child = background_agent_id
        .as_deref()
        .and_then(|id| app.agent_executions.saved_config(id))
        .is_some_and(|config| config.parent_inherited_launch.is_some());
    let live_thread = if public_child {
        let session = {
            app.chat
                .sessions
                .read()
                .await
                .get(&context_chat_id)
                .cloned()
        }
        .ok_or("child session unavailable")?;
        let thread = session.lock().await.thread.clone();
        Some(thread)
    } else {
        None
    };

    subchat_stream_for_thread(
        ccx,
        model_id,
        mode_id,
        messages,
        tools,
        prepend_system_prompt,
        temperature,
        max_new_tokens,
        reasoning_effort,
        cache_control,
        if only_deterministic_messages {
            SubchatOutput::Deterministic
        } else {
            SubchatOutput::FullHistory
        },
        progress_tool_call_id,
        allow_provider_retries,
        live_thread.as_ref(),
        None,
        None,
        false,
    )
    .await
}

/// Capture the live invocation owner before asynchronous preparation. A detached request has
/// no mutable chat authority; its caller's model, mode, messages and pinned scope are owned values.
async fn capture_subchat_governance(
    app: &AppState,
    chat_id: &str,
    thread: Option<&ThreadParams>,
) -> Result<Option<GovernedRequest>, String> {
    let Some(owner) = app.chat.sessions.committed_session(chat_id) else {
        if thread.is_some() {
            return Err("Subchat prompt owner is no longer available".into());
        }
        return Ok(None);
    };
    let snapshot = {
        let live = owner.lock().await;
        if thread.is_some_and(|thread| {
            !crate::tools::tools_list::same_provider_thread(&live.thread, thread)
        }) {
            return Err("Subchat settings changed before request preparation".into());
        }
        crate::chat::ProviderGovernance::capture(&live)
    };
    Ok(Some(GovernedRequest {
        pin: snapshot.resolve(&app.gcx),
        owner: Arc::downgrade(&owner),
    }))
}

enum SubchatOutput {
    Deterministic,
    FullHistory,
    NewMessages,
}

fn background_run_meta(run: &ThreadParams) -> Option<crate::chat::types::BuddyThreadMeta> {
    crate::chat::companion::is_buddy_background_run(run)
        .then(|| run.buddy_meta.clone())
        .flatten()
}

fn hide_unbound_llm_helper(
    tools: &mut [ToolDesc],
    thread: &ThreadParams,
    ceiling: Option<&ToolsPolicy>,
) {
    if crate::python_tool::catalog_binding::llm_allowed(thread, ceiling) {
        return;
    }
    for tool in tools.iter_mut().filter(|tool| tool.name == "python") {
        tool.description = refact_python_catalog::without_llm_helper(&tool.description);
    }
}

async fn subchat_stream_for_thread(
    ccx: Arc<AMutex<AtCommandsContext>>,
    model_id: &str,
    mode_id: &str,
    mut messages: Vec<ChatMessage>,
    tools: Vec<ToolDesc>,
    prepend_system_prompt: bool,
    temperature: Option<f32>,
    max_new_tokens: usize,
    reasoning_effort: Option<ReasoningEffort>,
    cache_control: CacheControl,
    output: SubchatOutput,
    progress_tool_call_id: Option<&str>,
    allow_provider_retries: bool,
    live_thread: Option<&ThreadParams>,
    history: Option<RunnerHistory>,
    invocation_governance: Option<GovernedRequest>,
    tool_free_skill_fork: bool,
) -> Result<Vec<Vec<ChatMessage>>, String> {
    let (
        gcx,
        effective_n_ctx,
        abort_flag,
        abort_token,
        activity_stamp,
        task_meta,
        worktree,
        context_chat_id,
        context_root_id,
        turn_child_ceiling,
        context_app,
        execution_scope,
        bound_scope,
    ) = {
        let cgcx = ccx.lock().await;
        (
            cgcx.global_context.clone(),
            cgcx.n_ctx,
            cgcx.abort_flag.clone(),
            cgcx.execution_cancellation.clone(),
            cgcx.activity_stamp.clone(),
            cgcx.task_meta.clone(),
            cgcx.execution_scope_worktree(),
            cgcx.chat_id.clone(),
            cgcx.root_chat_id.clone(),
            cgcx.child_tool_ceiling.clone(),
            cgcx.app.clone(),
            cgcx.execution_scope.clone(),
            cgcx.subchat_scope.clone(),
        )
    };
    // The chat's current turn owns this subchat's settings notice. It is captured before the
    // subchat awaits anything else, so a stop or a new prompt during preparation drops it.
    let notice_owner =
        crate::chat::recovery::SettingsNoticeOwner::of_chat(&context_app, &context_chat_id).await;

    let reconstruction = crate::chat::stream_core::reconstruction_dispatch();
    let governance = match reconstruction
        .and_then(|dispatch| dispatch.governance)
        .or(invocation_governance)
    {
        Some(governance) => Some(governance),
        None => capture_subchat_governance(&context_app, &context_chat_id, live_thread).await?,
    };
    let prompt_scope = governance
        .as_ref()
        .map(|request| request.pin.scope().clone())
        .or(bound_scope)
        .unwrap_or_else(|| {
            crate::yaml_configs::mode_scope::ModeScope::for_detached_chat(&gcx, worktree.as_ref())
        });

    let caps = try_load_caps_quickly_if_not_present(gcx.clone(), 0)
        .await
        .map_err(|e| format!("no caps: {:?}", e))?;
    let model_rec = resolve_chat_model(caps.clone(), model_id)?;

    let tokenizer_arc = crate::tokens::cached_tokenizer(gcx.clone(), &model_rec.base).await?;
    let budget_tokenizer = tokenizer_arc.clone();
    let t = HasTokenizerAndEot::new(tokenizer_arc);

    let effective_n_ctx = live_thread
        .map(|thread| {
            thread.context_tokens_cap.filter(|cap| *cap > 0).unwrap_or(
                if model_rec.base.n_ctx > 0 {
                    model_rec.base.n_ctx
                } else {
                    effective_n_ctx
                },
            )
        })
        .unwrap_or(effective_n_ctx);
    let capped_n_ctx = if model_rec.base.n_ctx > 0 {
        effective_n_ctx.min(model_rec.base.n_ctx)
    } else {
        effective_n_ctx
    };

    let stream_chat_id = stable_stream_chat_id(&context_chat_id, || Uuid::new_v4().to_string());
    let stream_root_chat_id = Some(context_root_id).filter(|id| !id.trim().is_empty());

    let meta = ChatMeta {
        chat_id: stream_chat_id.clone(),
        chat_mode: mode_id.to_string(),
        chat_remote: false,
        current_config_file: String::new(),
        context_tokens_cap: Some(capped_n_ctx),
        include_project_info: live_thread
            .as_ref()
            .map_or(true, |thread| thread.include_project_info),
        request_attempt_id: Uuid::new_v4().to_string(),
        worktree: worktree.clone(),
    };

    let mut thread = live_thread.cloned().unwrap_or_else(|| ThreadParams {
        id: stream_chat_id,
        model: model_id.to_string(),
        mode: mode_id.to_string(),
        context_tokens_cap: Some(capped_n_ctx),
        task_meta,
        worktree,
        root_chat_id: stream_root_chat_id,
        ..Default::default()
    });
    if matches!(output, SubchatOutput::Deterministic) {
        return Ok(vec![messages]);
    }
    let app = context_app;
    if live_thread.is_none() && thread.admission_scope.is_none() {
        thread.admission_scope = Some(prompt_scope.to_admission());
    }
    if live_thread.is_none() && thread.buddy_meta.is_none() {
        let run = app
            .chat
            .sessions
            .read()
            .await
            .get(&context_chat_id)
            .cloned();
        if let Some(run) = run {
            thread.buddy_meta = background_run_meta(&run.lock().await.thread);
        }
    }
    if live_thread.is_none() {
        crate::chat::collaboration::runner::constrain_fork_thread(
            &app,
            &context_chat_id,
            &mut thread,
        );
    }
    let supports_tools = model_rec.supports_tools && !tool_free_skill_fork;
    crate::python_tool::require_provider_runtime_in_scope(
        &app,
        &thread,
        supports_tools,
        execution_scope,
    )
    .await?;
    use crate::tools::tools_list::{provider_tool_allowed, provider_tool_ceiling};
    let mut authority = provider_tool_ceiling(&app, &thread.id).await;
    if let Some(turn_ceiling) = turn_child_ceiling {
        authority.1 = Some(authority.1.as_ref().map_or_else(
            || turn_ceiling.clone(),
            |saved| crate::agents::tool_authority::intersect(&turn_ceiling, saved),
        ));
    }
    let turn_blocks_native_search = authority.1.as_ref().is_some_and(|ceiling| {
        !crate::agents::tool_authority::allows_dispatch(ceiling, "web_search")
    });
    let terminal_without_tools = history
        .as_ref()
        .is_some_and(|history| history.terminal_without_tools);
    let catalog =
        crate::tools::tools_list::chat_execution_catalog(&app, &thread, Some(model_id)).await;
    let mut tools: Vec<_> = catalog
        .index
        .tools
        .iter()
        .filter(|tool| {
            tool.name == "python"
                || (provider_tool_allowed(&authority, &tool.name)
                    && tools.iter().any(|requested| requested.name == tool.name))
        })
        .cloned()
        .collect();
    hide_unbound_llm_helper(&mut tools, &thread, authority.1.as_ref());
    let (mcp_lazy, _) =
        crate::tools::tools_list::code_mode_python_authority(&catalog.index, &authority);
    let mut wire_messages = messages.clone();
    install_auxiliary_base_prompt(&mut wire_messages);
    wire_messages
        .retain(|message| message.tool_call_id != crate::chat::prompts::TOOL_AVAILABILITY_MARKER);
    let tool_names = if supports_tools {
        crate::chat::prompts::effective_tool_availability_names(
            &app,
            &thread,
            &tools,
            mcp_lazy,
            &authority,
            &prompt_scope,
        )
        .await
    } else {
        Default::default()
    };
    wire_messages.insert(
        1,
        crate::chat::prompts::tool_availability_notice(&tool_names),
    );
    // Derive the workspace guidance from the registered child on this send,
    // never from its parent's previous prompt or from a persisted path.
    const CHILD_ARTIFACTS_CONTEXT: &str = "refact_child_artifacts_context";
    wire_messages.retain(|message| message.tool_call_id != CHILD_ARTIFACTS_CONTEXT);
    if live_thread.is_some() && thread.parent_id.is_some() && tool_names.contains("python") {
        let guidance = crate::chat::prompts::expand_artifacts_instructions(
            &app,
            crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER,
            &thread.id,
            &tool_names,
        )
        .await;
        wire_messages.insert(
            2,
            ChatMessage {
                role: "cd_instruction".into(),
                tool_call_id: CHILD_ARTIFACTS_CONTEXT.into(),
                content: ChatContent::SimpleText(guidance),
                ..Default::default()
            },
        );
    }

    let mut parameters = if live_thread.is_some() {
        crate::chat::prepare::sampling_parameters_for_thread(
            &caps.user_defaults,
            &caps.defaults,
            &thread,
            &model_rec.base.id,
        )
    } else {
        SamplingParameters {
            max_new_tokens,
            temperature,
            n: Some(1),
            reasoning_effort,
            ..Default::default()
        }
    };

    let options = ChatPrepareOptions {
        parallel_tool_calls: live_thread
            .as_ref()
            .and_then(|thread| thread.parallel_tool_calls),
        prepend_system_prompt,
        pinned_mode_scope: Some(prompt_scope),
        append_only_history: history.is_some(),
        allow_at_commands: false,
        allow_tool_prerun: false,
        supports_tools,
        tool_choice: (supports_tools && terminal_without_tools)
            .then_some(crate::chat::prepare::ToolChoice::None),
        cache_control,
        ..Default::default()
    };

    let retained_messages_count = messages.len();
    let messages_count = wire_messages.len();
    let tools_count = tools.len();
    let mode_for_stats = canonicalize_mode_for_stats(mode_id);

    let (
        stats_chat_id,
        stats_root_chat_id,
        stats_task_id,
        stats_task_role,
        stats_agent_id,
        stats_card_id,
    ) = {
        let cgcx = ccx.lock().await;
        let tm = cgcx.task_meta.as_ref();
        (
            cgcx.chat_id.clone(),
            cgcx.root_chat_id.clone(),
            tm.map(|t| t.task_id.clone()),
            tm.map(|t| t.role.clone()),
            tm.and_then(|t| t.agent_id.clone()),
            tm.and_then(|t| t.card_id.clone()),
        )
    };

    // Stateless helper chats ordinarily have no Review binding and are immediately
    // Ready. A bound child waits in its own worker, then retries this exact attempt;
    // a new nonce would resubmit preflight forever instead of consuming its batch.
    let execution = app.agent_executions.get(&meta.chat_id);
    let readiness_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
    #[cfg(test)]
    if let Ok((entered, release)) = SUBCHAT_PREPARE_GATE.try_with(Clone::clone) {
        entered.notify_one();
        release.notified().await;
    }
    let (prepared, _operation) = loop {
        if abort_flag.load(Ordering::Acquire) || app.runtime.shutdown_flag.load(Ordering::Acquire) {
            return Err("Aborted".into());
        }
        let operation = if let Some(execution) = &execution {
            Some(
                execution
                    .begin_operation()
                    .await
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        match prepare_chat_passthrough(
            gcx.clone(),
            ccx.clone(),
            &t,
            wire_messages.clone(),
            &thread,
            model_id,
            mode_id,
            tools.clone(),
            &meta,
            &mut parameters,
            &options,
        )
        .await?
        {
            PrepareOutcome::Ready(prepared) => break (prepared, operation),
            PrepareOutcome::Pending {
                receipt,
                turn_nonce,
            } => {
                drop(operation);
                wait_for_subchat_readiness(
                    &app,
                    &meta.chat_id,
                    &receipt,
                    &turn_nonce,
                    &abort_token,
                    readiness_deadline,
                )
                .await?;
            }
        }
    };

    let t1 = std::time::Instant::now();
    let mut llm_request = prepared.llm_request;
    if terminal_without_tools && model_rec.base.wire_format == crate::llm::WireFormat::OllamaNative
    {
        // Ollama has no equivalent to an explicit `tool_choice: none`.
        llm_request.tools = None;
    }
    llm_request
        .messages
        .retain(|message| !is_never_model_visible(message));
    let original_reasoning = llm_request.reasoning.clone();
    let mut semantic_retries = 0usize;
    let mut discarded_usage = ChatUsage::default();

    let progress_sender: Option<mpsc::UnboundedSender<Value>> = if progress_tool_call_id.is_some() {
        let subchat_tx_arc = ccx.lock().await.subchat_tx.clone();
        let x = Some(subchat_tx_arc.lock().await.clone());
        x
    } else {
        None
    };
    let progress_tool_call_id = progress_tool_call_id.map(|s| s.to_string());

    let chat_session = app.chat.sessions.read().await.get(&stats_chat_id).cloned();
    if llm_request.native_web_search_enabled {
        if turn_blocks_native_search {
            return Err("This child tool ceiling blocks provider-hosted web search".into());
        }
        if let Some(session) = &chat_session {
            if !session.lock().await.skill_allows_tool("web_search") {
                return Err("An active skill blocks provider-hosted web search; the original request was not changed or sent.".into());
            }
        }
    }
    let (session_root, session_overrides) = match &chat_session {
        Some(session) => {
            let session = session.lock().await;
            (
                crate::coordination::scope::session_source_root(&session),
                session.thread.recovery_policy.clone(),
            )
        }
        None => (None, None),
    };
    // The chat's trusted project first; the first workspace root only for unbound helpers.
    let policy_root = thread
        .worktree
        .as_ref()
        .map(|worktree| worktree.source_workspace_root.clone())
        .or(session_root)
        .or_else(|| {
            gcx.documents_state
                .workspace_folders
                .lock()
                .unwrap()
                .first()
                .cloned()
        });
    let ((mut policy, _), notice) =
        crate::runtime_settings::turn_recovery_policy(policy_root.as_deref()).await?;
    let overrides = match live_thread {
        Some(_) => thread.recovery_policy.clone(),
        None => session_overrides,
    };
    if let Some(overrides) = &overrides {
        policy = overrides.resolve(policy)?;
    }
    let complete = overrides
        .as_ref()
        .is_some_and(crate::chat::recovery::sets_every_field);
    if let Some(notice) = notice.filter(|_| !complete) {
        let owner = notice_owner;
        crate::chat::recovery::notify_settings_fallback(&app, &stats_chat_id, owner, notice).await;
    }
    background_budget::apply_recovery_policy(&mut policy, allow_provider_retries);
    let recovery_budget = Arc::new(refact_core::recovery::RecoveryBudget::new(policy));
    let mut attempt = 0usize;
    let mut last_retry_reason: Option<String> = None;
    let results = loop {
        attempt += 1;
        let params = StreamRunParams {
            llm_request: llm_request.clone(),
            model_rec: model_rec.base.clone(),
            chat_id: Some(stats_chat_id.clone()),
            allow_websocket: true,
            abort_flag: Some(abort_flag.clone()),
            abort_token: Some(abort_token.clone()),
            supports_tools: model_rec.supports_tools,
            supports_reasoning: model_rec.has_reasoning_support(),
            reasoning_type: model_rec.reasoning_type_string(),
            supports_temperature: model_rec.supports_temperature,
            recovery_budget: Some(recovery_budget.clone()),
            goal_run: None,
        };

        let mut collector = SubchatProgressCollector::new(
            progress_sender.clone(),
            progress_tool_call_id.clone(),
            activity_stamp.clone(),
        );

        let call_ts_start = chrono::Utc::now().to_rfc3339();
        let call_start = std::time::Instant::now();
        let sends_before_attempt = recovery_budget.sends_used();
        let budget_reservation = match background_budget::current_scope() {
            Some(scope) => {
                let input = background_budget::estimate_request_input_tokens(
                    &budget_tokenizer,
                    &llm_request,
                );
                let envelope = background_budget::check_envelope(
                    input,
                    llm_request.params.max_tokens.max(max_new_tokens),
                    capped_n_ctx,
                )?;
                Some(background_budget::reserve(&scope, envelope).await?)
            }
            None => None,
        };
        let stream_result = async {
            let app = AppState::from_gcx(gcx.clone()).await;
            let result = run_subchat_llm_stream(
                app,
                params,
                &mut collector,
                history.clone(),
                governance.clone(),
            )
            .await;
            result.and_then(|o| match o {
                crate::chat::stream_core::LlmStreamOutcome::Choices(c) => Ok(c),
                crate::chat::stream_core::LlmStreamOutcome::PausedForCacheGuard => {
                    Err(crate::chat::stream_core::LlmStreamError::new(
                        "subchat generation paused by cache guard; retry",
                        false,
                    ))
                }
            })
        };
        #[cfg(any(test, feature = "test-support"))]
        let fixture_result = fixture_subchat_response(&stats_chat_id, &llm_request);
        #[cfg(not(any(test, feature = "test-support")))]
        let fixture_result: Option<FixtureReply> = None;
        let mut attempt_result = match fixture_result {
            #[cfg(any(test, feature = "test-support"))]
            Some((key, Ok(choice), delay, gate)) if delay.is_some() || gate.is_some() => {
                drop(stream_result);
                fixture_stream(
                    key,
                    vec![choice],
                    delay,
                    gate,
                    abort_flag.clone(),
                    &mut collector,
                )
                .await
            }
            Some((_, reply, _, _)) => {
                drop(stream_result);
                reply
                    .map(|choice| vec![choice])
                    .map_err(LlmStreamError::from)
            }
            None => stream_result.await,
        };
        let duration_ms = call_start.elapsed().as_millis() as u64;
        let call_ts_end = chrono::Utc::now().to_rfc3339();
        if let Some(reservation) = budget_reservation {
            let actual = attempt_result
                .as_ref()
                .ok()
                .and_then(|choices| choices.first())
                .and_then(|choice| choice.usage.clone());
            let extra_sends = recovery_budget
                .sends_used()
                .saturating_sub(sends_before_attempt)
                .saturating_sub(1) as u64;
            background_budget::settle(reservation, actual, extra_sends).await;
        }

        let (provider, model_short) = split_model_provider(model_id);
        let mut monitor_error: Option<String> = None;

        match &mut attempt_result {
            Err(error) => {
                recovery_budget.start_recovery();
                let can_retry = allow_provider_retries
                    && recovery_budget.policy().mode
                        == refact_core::recovery::RecoveryMode::Transient
                    && recovery_budget.check().is_ok()
                    && recovery_budget.sends_used() <= recovery_budget.policy().max_retries;
                let retry_decision = error.retry_decision();
                let retry_reason = retry_decision
                    .is_retryable_transient()
                    .then(|| retry_decision.reason().to_string());
                let should_retry = can_retry
                    && error.permits_automatic_retry()
                    && retry_decision.is_retryable_transient()
                    && recovery_budget.sends_used() > sends_before_attempt
                    && !abort_flag.load(Ordering::SeqCst);
                if error.partial_output_emitted && !abort_flag.load(Ordering::SeqCst) {
                    let original = error.message.clone();
                    let safe_error = partial_output_stream_error_message(&original);
                    warn!("{}", safe_error);
                    error.message = safe_error;
                    monitor_error = Some(error.message.clone());
                }
                let event = LlmCallEvent {
                    id: uuid::Uuid::new_v4().to_string(),
                    ts_start: call_ts_start,
                    ts_end: call_ts_end,
                    duration_ms,
                    chat_id: stats_chat_id.clone(),
                    root_chat_id: Some(stats_root_chat_id.clone()),
                    mode: mode_for_stats.clone(),
                    task_id: stats_task_id.clone(),
                    task_role: stats_task_role.clone(),
                    agent_id: stats_agent_id.clone(),
                    card_id: stats_card_id.clone(),
                    model_id: model_id.to_string(),
                    provider,
                    model: model_short,
                    messages_count,
                    tools_count,
                    max_tokens: max_new_tokens,
                    temperature,
                    success: false,
                    error_message: Some(error.message.chars().take(200).collect()),
                    finish_reason: None,
                    attempt_n: attempt,
                    retry_reason: retry_reason.clone(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cache_read_tokens: None,
                    cache_creation_tokens: None,
                    total_tokens: 0,
                    cost_usd: None,
                };
                if let Some(sender) = &*gcx.llm_stats_sender.lock().unwrap() {
                    if sender.try_send(event).is_err() {
                        tracing::warn!("stats: channel full, dropping LLM call event");
                    }
                }

                if !is_abort_error(&error.message) {
                    record_subchat_attempt_error(&ccx, &mut messages, &error.message).await?;
                }
                if should_retry {
                    let delay = std::time::Duration::from_millis(
                        crate::chat::recovery::automatic_retry_delay_ms(
                            recovery_budget.policy(),
                            recovery_budget.retries_used(),
                            &error,
                        ),
                    )
                    .min(recovery_budget.deadline_remaining());
                    let retry_reason_for_log = retry_reason.as_deref().unwrap_or("retryable_error");
                    last_retry_reason = Some(retry_reason_for_log.to_string());
                    warn!(
                        "Retrying subchat generation after retryable LLM error in {}s (attempt {}/{}, reason={})",
                        delay.as_secs(),
                        attempt,
                        recovery_budget.policy().max_retries + 1,
                        retry_reason_for_log,
                    );
                    let cancelled = tokio::select! {
                        biased;
                        _ = gcx.shutdown.cancelled() => true,
                        cancelled = sleep_or_abort(delay, &abort_token) => cancelled,
                    };
                    if cancelled {
                        break Err(LlmStreamError::from("aborted".to_string()));
                    }
                    if let Err(reason) = recovery_budget.check() {
                        break Err(LlmStreamError::from(reason));
                    }
                    continue;
                }
            }
            Ok(ref results_ok) => {
                let usage = results_ok.first().and_then(|r| r.usage.as_ref());
                let event = LlmCallEvent {
                    id: uuid::Uuid::new_v4().to_string(),
                    ts_start: call_ts_start,
                    ts_end: call_ts_end,
                    duration_ms,
                    chat_id: stats_chat_id.clone(),
                    root_chat_id: Some(stats_root_chat_id.clone()),
                    mode: mode_for_stats.clone(),
                    task_id: stats_task_id.clone(),
                    task_role: stats_task_role.clone(),
                    agent_id: stats_agent_id.clone(),
                    card_id: stats_card_id.clone(),
                    model_id: model_id.to_string(),
                    provider,
                    model: model_short,
                    messages_count,
                    tools_count,
                    max_tokens: max_new_tokens,
                    temperature,
                    success: true,
                    error_message: None,
                    finish_reason: results_ok.first().and_then(|r| r.finish_reason.clone()),
                    attempt_n: attempt,
                    retry_reason: last_retry_reason.clone(),
                    prompt_tokens: usage.map(|u| u.prompt_tokens).unwrap_or(0),
                    completion_tokens: usage.map(|u| u.completion_tokens).unwrap_or(0),
                    cache_read_tokens: usage.and_then(|u| u.cache_read_tokens),
                    cache_creation_tokens: usage.and_then(|u| u.cache_creation_tokens),
                    total_tokens: usage.map(|u| u.total_tokens).unwrap_or(0),
                    cost_usd: usage
                        .and_then(|u| u.metering_usd.as_ref())
                        .map(|m| m.total_usd),
                };
                if let Some(sender) = &*gcx.llm_stats_sender.lock().unwrap() {
                    if sender.try_send(event).is_err() {
                        tracing::warn!("stats: channel full, dropping LLM call event");
                    }
                }
            }
        }

        if let Some(error_message) = monitor_error {
            if let Some(task_meta) = thread.task_meta.clone() {
                crate::chat::task_agent_monitor::handle_agent_streaming_error(
                    AppState::from_gcx(gcx.clone()).await,
                    &task_meta,
                    &error_message,
                )
                .await;
            }
        }

        if let Ok(choices) = &attempt_result {
            if let Err(error) = convert_results_to_messages(choices.clone(), Vec::new()) {
                record_subchat_attempt_error(&ccx, &mut messages, &error).await?;
                let output_limit = error.starts_with(OUTPUT_LIMIT_ERROR_PREFIX);
                if output_limit || error.starts_with(EMPTY_CHOICE_ERROR_PREFIX) {
                    if let Some(usage) = choices.first().and_then(|choice| choice.usage.as_ref()) {
                        add_subchat_usage(&mut discarded_usage, usage);
                    }
                    if allow_provider_retries
                        && background_budget::current_scope().is_none()
                        && semantic_retries < MAX_EMPTY_CHOICE_RETRIES
                        && !abort_flag.load(Ordering::Relaxed)
                    {
                        semantic_retries += 1;
                        if output_limit {
                            llm_request.reasoning = original_reasoning.clone();
                            recover_subchat_output_limit(&mut llm_request, &model_rec);
                        }
                        continue;
                    }
                    if output_limit {
                        return Err(format!("{OUTPUT_LIMIT_ERROR_PREFIX} after {semantic_retries} recovery attempts ({} tokens used)", discarded_usage.total_tokens));
                    }
                    return Err(error);
                }
            }
        }
        if let Ok(choices) = &mut attempt_result {
            if let Some(choice) = choices.first_mut() {
                merge_discarded_attempt_usage(choice, &discarded_usage);
            }
        }
        break attempt_result;
    }?;

    info!(
        "stream generation took {:?}ms",
        t1.elapsed().as_millis() as i32
    );

    let history = if matches!(output, SubchatOutput::NewMessages) {
        messages.split_off(retained_messages_count)
    } else {
        messages
    };
    convert_results_to_messages(results, history)
}

/// The reply's usage bills every attempt, so a reply that followed discarded
/// attempts also records the context size of its own request for the proactive gate.
fn merge_discarded_attempt_usage(choice: &mut ChoiceFinal, discarded: &ChatUsage) {
    if discarded.total_tokens == 0 && discarded.prompt_tokens == 0 {
        return;
    }
    let own = ChatMessage {
        role: "assistant".into(),
        usage: choice.usage.clone(),
        ..Default::default()
    };
    choice.extra.insert(
        SUBCHAT_REQUEST_CONTEXT_TOKENS_KEY.into(),
        json!(crate::chat::context_rebuild::reported_context_tokens(&own)),
    );
    add_subchat_usage(choice.usage.get_or_insert_with(Default::default), discarded);
}

fn convert_results_to_messages(
    results: Vec<ChoiceFinal>,
    original_messages: Vec<ChatMessage>,
) -> Result<Vec<Vec<ChatMessage>>, String> {
    if results.is_empty() {
        return Err("subchat model returned no output (empty choices)".to_string());
    }

    let mut all_choices = vec![];
    let mut skipped_empty_finish_reason: Option<String> = None;
    let mut output_limit = false;
    for result in results {
        let tool_calls: Option<Vec<_>> = if result.tool_calls_raw.is_empty() {
            None
        } else {
            let parsed: Vec<_> = result
                .tool_calls_raw
                .iter()
                .filter_map(|tc| {
                    crate::chat::stream_core::normalize_tool_call_with_finish(
                        tc,
                        result.finish_reason.as_deref(),
                    )
                })
                .collect();
            if parsed.is_empty() {
                None
            } else {
                Some(parsed)
            }
        };

        if tool_calls.is_none() && result.content.trim().is_empty() {
            output_limit |= result
                .finish_reason
                .as_deref()
                .and_then(crate::chat::normalize_stop_reason)
                == Some(crate::chat::NormalizedStopReason::ProviderLengthStop);
            skipped_empty_finish_reason = Some(
                result
                    .finish_reason
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
            );
            continue;
        }

        let msg = ChatMessage {
            message_id: uuid::Uuid::new_v4().to_string(),
            role: "assistant".to_string(),
            content: ChatContent::SimpleText(result.content),
            tool_calls,
            reasoning_content: if result.reasoning.is_empty() {
                None
            } else {
                Some(result.reasoning)
            },
            thinking_blocks: if result.thinking_blocks.is_empty() {
                None
            } else {
                Some(result.thinking_blocks)
            },
            citations: result.citations,
            finish_reason: result.finish_reason,
            usage: result.usage,
            extra: result.extra,
            ..Default::default()
        };

        let mut extended = original_messages.clone();
        extended.push(msg);
        all_choices.push(extended);
    }

    if all_choices.is_empty() {
        return Err(format!(
            "{} (finish_reason: {})",
            if output_limit {
                OUTPUT_LIMIT_ERROR_PREFIX
            } else {
                EMPTY_CHOICE_ERROR_PREFIX
            },
            skipped_empty_finish_reason.unwrap_or_else(|| "unknown".to_string())
        ));
    }

    Ok(all_choices)
}

fn update_usage_from_messages(usage: &mut ChatUsage, messages: &[Vec<ChatMessage>]) {
    if let Some(message_0) = messages.first() {
        if let Some(last_message) = message_0.last() {
            if let Some(u) = last_message.usage.as_ref() {
                usage.total_tokens += u.total_tokens;
                usage.completion_tokens += u.completion_tokens;
                usage.prompt_tokens += u.prompt_tokens;
                if let Some(cache_creation) = u.cache_creation_tokens {
                    *usage.cache_creation_tokens.get_or_insert(0) += cache_creation;
                }
                if let Some(cache_read) = u.cache_read_tokens {
                    *usage.cache_read_tokens.get_or_insert(0) += cache_read;
                }
            }
        }
    }
}

pub(crate) async fn subchat_tool_catalog(gcx: Arc<GlobalContext>) -> Vec<ToolDesc> {
    get_available_tools(gcx)
        .await
        .into_iter()
        .map(|tool| tool.tool_description())
        .collect()
}

async fn subchat_single_internal(
    ccx: Arc<AMutex<AtCommandsContext>>,
    model_id: &str,
    mode_id: &str,
    messages: Vec<ChatMessage>,
    tools_subset: Option<Vec<String>>,
    temperature: Option<f32>,
    max_new_tokens: usize,
    reasoning_effort: Option<ReasoningEffort>,
    cache_control: CacheControl,
    prepend_system_prompt: bool,
    progress_tool_call_id: Option<&str>,
    allow_provider_retries: bool,
    live_thread: Option<&ThreadParams>,
    history: Option<RunnerHistory>,
    invocation_governance: Option<GovernedRequest>,
    tool_free_skill_fork: bool,
) -> Result<Vec<Vec<ChatMessage>>, String> {
    let gcx = {
        let cgcx = ccx.lock().await;
        cgcx.global_context.clone()
    };

    let tools: Vec<ToolDesc> = if tools_subset
        .as_ref()
        .is_some_and(|subset| subset.is_empty())
    {
        vec![]
    } else {
        let (app, chat_id, scope) = {
            let context = ccx.lock().await;
            (
                context.app.clone(),
                context.chat_id.clone(),
                context.subchat_scope.clone(),
            )
        };
        let mut tools_turned_on_by_cmdline = match scope.as_ref() {
            Some(scope) => {
                crate::tools::tools_list::get_available_tools_in_scope(gcx.clone(), scope)
                    .await
                    .into_iter()
                    .map(|tool| tool.tool_description())
                    .collect()
            }
            None => subchat_tool_catalog(gcx.clone()).await,
        };
        let has_parent = crate::tools::tools_list::chat_has_parent_agent(&app, &chat_id).await;
        crate::tools::tools_list::filter_chat_tools(&mut tools_turned_on_by_cmdline, has_parent);
        if let Ok(policy) = crate::tools::tools_list::tool_access_policy(gcx.clone()).await {
            let provider = crate::tools::tools_list::provider_of_model(model_id);
            tools_turned_on_by_cmdline.retain(|desc| {
                policy.tool_access.providers.is_empty()
                    || crate::tools::tools_list::mcp_tool_allowed(&policy, provider, desc)
            });
        } else {
            tools_turned_on_by_cmdline.retain(|desc| !crate::tools::tools_list::is_mcp_tool(desc));
        }

        match tools_subset.as_ref() {
            Some(subset) => tools_turned_on_by_cmdline
                .into_iter()
                .filter(|tool| subset.contains(&tool.name))
                .collect(),
            None => tools_turned_on_by_cmdline,
        }
    };

    subchat_stream_for_thread(
        ccx.clone(),
        model_id,
        mode_id,
        messages,
        tools,
        prepend_system_prompt,
        temperature,
        max_new_tokens,
        reasoning_effort,
        cache_control,
        SubchatOutput::NewMessages,
        progress_tool_call_id,
        allow_provider_retries,
        live_thread,
        history,
        invocation_governance,
        tool_free_skill_fork,
    )
    .await
}
#[cfg(test)]
pub(crate) mod lazy_mcp_fixture {
    use super::*;

    struct LazyMcpFixtureTool(ToolDesc);

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for LazyMcpFixtureTool {
        async fn tool_execute(
            &mut self,
            _: Arc<tokio::sync::Mutex<crate::at_commands::at_commands::AtCommandsContext>>,
            _: &String,
            _: &std::collections::HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            unreachable!()
        }
        fn tool_description(&self) -> ToolDesc {
            self.0.clone()
        }
    }

    pub(crate) fn install(app: &mut AppState, include_shell: bool) {
        use crate::tools::tools_description::Tool;
        app.tool_registry = Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                app.gcx.clone(),
                Arc::new(move || {
                    let python = crate::tools::tool_python::ToolPython::default();
                    let mut cat = python.tool_description();
                    cat.name = "cat".into();
                    let mut tools: Vec<Box<dyn Tool + Send>> =
                        vec![Box::new(LazyMcpFixtureTool(cat))];
                    if include_shell {
                        let mut shell = python.tool_description();
                        shell.name = "shell".into();
                        tools.push(Box::new(LazyMcpFixtureTool(shell)));
                    }
                    for n in 0..16 {
                        let mut desc = python.tool_description();
                        desc.name = format!("mcp_fixture_{n}");
                        desc.source.source_type = refact_tool_api::ToolSourceType::Integration;
                        tools.push(Box::new(LazyMcpFixtureTool(desc)));
                    }
                    tools.push(Box::new(python));
                    tools
                }),
            ),
        );
    }
}

#[cfg(test)]
#[path = "subchat_handback_tests.rs"]
mod handback_tests;

#[cfg(test)]
mod subchat_tests {
    #[tokio::test]
    async fn continuing_runner_keeps_request_preamble_out_of_history() {
        let ccx = abort_test_ccx().await;
        let (chat_id, gcx) = {
            let mut ctx = ccx.lock().await;
            ctx.chat_id = "runner-request-preamble-history".into();
            (ctx.chat_id.clone(), ctx.global_context.clone())
        };
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 4096,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        install_caps(gcx, caps).await;
        let mut fixture = super::SubchatModelFixture::default();
        for reply in ["first reply", "second reply"] {
            fixture.responses.push_back(Ok(super::ChoiceFinal {
                content: reply.into(),
                finish_reason: Some("stop".into()),
                ..Default::default()
            }));
        }
        super::insert_model_fixture(&chat_id, fixture);
        let spawn = super::event(
            super::EventSubkind::SystemNotice,
            crate::agents::push::NOTICE_SPAWN,
            serde_json::json!({ "config_name": "fixture" }),
            "start synthetic child task",
        );
        let base = crate::chat::prompts::base_system_message();
        let mut messages = vec![base.clone(), spawn.clone()];
        let mut config = test_subchat_config();
        config.max_steps = 2;
        for reply in ["first reply", "second reply"] {
            let mut choices =
                super::runner_model_turn(ccx.clone(), &config, &mut messages, Some(vec![]), false)
                    .await
                    .unwrap();
            messages = choices.pop().unwrap();
            let active = refact_core::active_context::active_context(&messages).unwrap();
            assert_eq!(active.messages[0].message_id, base.message_id);
            assert_eq!(active.messages[1].message_id, spawn.message_id);
            assert!(active.messages[2..].iter().all(|m| m.role == "assistant"));
            assert_eq!(
                active.messages.last().unwrap().content.content_text_only(),
                reply
            );
        }
        assert_eq!(messages.len(), 4);
        let fixture = super::take_model_fixture(&chat_id).unwrap();
        assert_eq!(fixture.requests.len(), 2);
        assert!(fixture
            .requests
            .iter()
            .all(|request| request.append_only_history));
    }

    #[tokio::test]
    async fn continuing_runner_wire_history_survives_reload_and_refuses_drift() {
        use axum::{extract::State, routing::post, Json, Router};
        use crate::chat::trajectories::{load_trajectory_for_chat, save_trajectory_snapshot};
        use crate::chat::types::ChatSession;
        use refact_chat_history::trajectory_snapshot::TrajectorySnapshot;
        use serde_json::{json, Value};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route(
            "/chatgpt.com/backend-api/codex/responses",
            post(|State(tx): State<tokio::sync::mpsc::UnboundedSender<Value>>, Json(body): Json<Value>| async move {
                tx.send(body).unwrap();
                ([ ("content-type", "text/event-stream") ], concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_fixture\",\"status\":\"completed\",\"output\":[]}}\n\n",
                ))
            }),
        ).with_state(tx);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service()),
        );
        let model = "openai_codex/local-runner-fixture";
        for (durable, legacy) in [(true, false), (true, true), (false, false)] {
            let ccx = abort_test_ccx().await;
            let (gcx, app, id) = {
                let mut ccx = ccx.lock().await;
                ccx.chat_id = format!("subchat-wire-{}", uuid::Uuid::new_v4());
                ccx.n_ctx = 32768;
                (
                    ccx.global_context.clone(),
                    ccx.app.clone(),
                    ccx.chat_id.clone(),
                )
            };
            let workspace = tempfile::tempdir().unwrap();
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.path().into()];
            let mut caps = CodeAssistantCaps::default();
            caps.chat_models.insert(
                model.into(),
                Arc::new(ChatModelRecord {
                    base: BaseModelRecord {
                        id: model.into(),
                        name: "fixture".into(),
                        tokenizer: "fake".into(),
                        // The continuing runner declares the shared provider schema even
                        // with no callable workflow tools; leave room for that prefix.
                        n_ctx: 32768,
                        endpoint: format!(
                            "http://{address}/chatgpt.com/backend-api/codex/responses"
                        ),
                        wire_format: crate::llm::WireFormat::OpenaiResponses,
                        ..Default::default()
                    },
                    supports_tools: true,
                    ..Default::default()
                }),
            );
            install_caps(gcx.clone(), caps).await;
            let mut config = test_subchat_config();
            config.model = model.into();
            config.stateful = durable;
            config.max_steps = 2;
            let mut messages = vec![
                ChatMessage::new("system".into(), "stable runner instructions".into()),
                ChatMessage::new("user".into(), "start synthetic task".into()),
            ];
            if durable {
                let mut session = ChatSession::new(id.clone());
                session.thread.model = model.into();
                session.thread.admission_scope = Some(
                    crate::yaml_configs::mode_scope::ModeScope::for_new_chat(&gcx).to_admission(),
                );
                session.thread.codex_developer_instructions = !legacy;
                session.mirror_runner_messages(messages.clone());
                config.runner_lease_token = Some(
                    session
                        .claim_runner("first-lease".into(), Arc::new(AtomicBool::new(false)))
                        .unwrap(),
                );
                app.chat
                    .sessions
                    .write()
                    .await
                    .insert(id.clone(), Arc::new(tokio::sync::Mutex::new(session)));
            }
            super::runner_model_turn(ccx.clone(), &config, &mut messages, Some(vec![]), false)
                .await
                .unwrap();
            let first = rx.try_recv().unwrap();
            assert_eq!(
                first["input"][0]["role"],
                if legacy { "user" } else { "developer" }
            );
            if legacy {
                assert_eq!(
                    first["instructions"],
                    crate::chat::prompts::BASE_SYSTEM_PROMPT
                );
            } else {
                assert_eq!(
                    first["input"][0]["content"][0]["text"],
                    crate::chat::prompts::BASE_SYSTEM_PROMPT
                );
            }
            assert!(first["input"]
                .to_string()
                .contains("stable runner instructions"));
            let owner = super::subchat_history_session(&ccx, &config)
                .await
                .unwrap()
                .unwrap();
            let first_thread = owner.lock().await.thread.clone();
            assert!(first_thread.sent_provider_history.is_some());
            if durable {
                save_trajectory_snapshot(
                    gcx.clone(),
                    TrajectorySnapshot::from_thread_parts(
                        id.clone(),
                        &first_thread,
                        messages.clone(),
                        "2026-05-29T00:00:00Z".into(),
                        1,
                    ),
                )
                .await
                .unwrap();
                let loaded = load_trajectory_for_chat(gcx.clone(), &id).await.unwrap();
                assert_eq!(
                    loaded.thread.sent_provider_history,
                    first_thread.sent_provider_history
                );
                assert_eq!(loaded.thread.codex_developer_instructions, !legacy);
                messages = loaded.messages;
                let mut session = ChatSession::new(id.clone());
                session.thread = loaded.thread;
                session.mirror_runner_messages(messages.clone());
                config.runner_lease_token = Some(
                    session
                        .claim_runner("reloaded-lease".into(), Arc::new(AtomicBool::new(false)))
                        .unwrap(),
                );
                app.chat
                    .sessions
                    .write()
                    .await
                    .insert(id.clone(), Arc::new(tokio::sync::Mutex::new(session)));
            }
            let assistant: ChatMessage = serde_json::from_value(json!({
                "role": "assistant", "content": "", "tool_calls": [{
                    "id": "call_fixture", "type": "function", "function": {"name": "cat", "arguments": "{}"}
                }]
            })).unwrap();
            messages.push(assistant);
            assert!(!super::runner_tool_window_closed(&messages));
            let mut output = ChatMessage::new("tool".into(), "synthetic result".into());
            output.tool_call_id = "call_fixture".into();
            messages.push(output);
            let late = super::event(
                super::EventSubkind::SystemNotice,
                "fixture",
                json!({}),
                "late synthetic notice",
            );
            assert!(super::runner_tool_window_closed(&messages));
            messages.push(late);
            super::runner_model_turn(ccx.clone(), &config, &mut messages, Some(vec![]), false)
                .await
                .unwrap();
            let second = rx.try_recv().unwrap();
            assert_eq!(first["instructions"], second["instructions"]);
            let items = second["input"].as_array().unwrap();
            assert!(items.starts_with(first["input"].as_array().unwrap()));
            assert_eq!(items[items.len() - 2]["type"], "function_call_output");
            assert!(items
                .last()
                .unwrap()
                .to_string()
                .contains("late synthetic notice"));

            // A derived one-shot request using the same context ID must not advance the guard.
            let owner = super::subchat_history_session(&ccx, &config)
                .await
                .unwrap()
                .unwrap();
            let checkpoint = owner.lock().await.thread.sent_provider_history.clone();
            super::subchat_stream(
                ccx.clone(),
                model,
                "agent",
                vec![ChatMessage::new("user".into(), "one shot".into())],
                vec![],
                false,
                None,
                256,
                None,
                CacheControl::Off,
                false,
                None,
                false,
            )
            .await
            .unwrap();
            rx.try_recv().unwrap();
            assert_eq!(owner.lock().await.thread.sent_provider_history, checkpoint);

            messages[1].content = ChatContent::SimpleText("edited accepted input".into());
            super::runner_model_turn(ccx.clone(), &config, &mut messages, Some(vec![]), false)
                .await
                .unwrap();
            let edited = rx.try_recv().expect("changed input reached the provider");
            assert_eq!(edited["instructions"], first["instructions"]);
            assert!(edited["input"]
                .to_string()
                .contains("edited accepted input"));
            assert_ne!(owner.lock().await.thread.sent_provider_history, checkpoint);
            // Reset deliberately starts a new wire prefix using the modern developer head.
            owner.lock().await.reset_sent_provider_history();
            super::runner_model_turn(ccx, &config, &mut messages, Some(vec![]), false)
                .await
                .unwrap();
            let reset = rx.try_recv().unwrap();
            assert_eq!(reset["input"][0]["role"], "developer");
            assert_eq!(
                reset["input"][0]["content"][0]["text"],
                crate::chat::prompts::BASE_SYSTEM_PROMPT
            );
            assert!(reset["input"].to_string().contains("edited accepted input"));
        }
        server.abort();
    }

    #[tokio::test]
    async fn auxiliary_wire_keeps_base_and_schemas_fixed_across_host_grants() {
        use axum::{extract::State, routing::post, Json, Router};
        use serde_json::Value;
        let gcx = make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let root = tempfile::tempdir().unwrap();
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.path().into()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &gcx,
            root.path(),
        )
        .await;
        let mut app = app;
        super::lazy_mcp_fixture::install(&mut app, false);
        let lazy = app
            .tool_registry
            .acquire_tool_catalog("agent", None, None)
            .await;
        assert_eq!(lazy.index.mcp_total_count, 16);
        assert!(lazy.index.mcp_lazy_mode);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route("/v1/chat/completions", post(
            |State(tx): State<tokio::sync::mpsc::UnboundedSender<Value>>, Json(body): Json<Value>| async move {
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
        let model = "test/code-mode-child";
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    name: model.into(),
                    tokenizer: "fake".into(),
                    n_ctx: 32_000,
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
        let id = "restricted-code-mode-child";
        let session =
            crate::chat::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, id)
                .await
                .unwrap();
        for (subset, force_final) in [
            (Some(vec!["cat"]), false),
            (Some(vec!["cat", "python"]), false),
            (Some(vec![]), false),
            (Some(vec![]), true),
            (None, false),
            (Some(vec!["python", "mcp_fixture_0"]), false),
        ] {
            let thread = {
                let mut locked = session.lock().await;
                locked.thread.model = model.into();
                locked.thread.mode = "agent".into();
                locked.thread.admission_scope = Some(
                    crate::yaml_configs::mode_scope::ModeScope::for_new_chat(&gcx).to_admission(),
                );
                locked.thread.include_project_info = false;
                locked.thread.clone()
            };
            let messages = vec![
                ChatMessage::new(
                    "system".into(),
                    crate::chat::prompt_snippets::python_tool_instructions(
                        &["cat".into(), "shell".into()].into_iter().collect(),
                        false,
                        false,
                    ),
                ),
                ChatMessage::new("user".into(), "Finish the task".into()),
            ];
            let mut ccx = crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                32_000,
                1,
                false,
                messages.clone(),
                id.into(),
                None,
                model.into(),
                None,
                None,
            )
            .await;
            let requested = subset
                .as_ref()
                .map(|names| names.iter().map(|name| (*name).to_owned()).collect());
            ccx.child_tool_ceiling = Some(ToolsPolicy::from_option(requested.clone()));
            let ccx = Arc::new(tokio::sync::Mutex::new(ccx));
            if force_final {
                let mut config = test_subchat_config();
                config.model = model.into();
                config.mode = "agent".into();
                config.final_step_force_answer = true;
                config.parent_inherited_launch = Some(thread);
                super::run_forced_final_answer_turn(
                    ccx,
                    &config,
                    messages,
                    &mut 0,
                    &mut Default::default(),
                )
                .await
                .unwrap();
            } else {
                super::subchat_single_internal(
                    ccx,
                    model,
                    "agent",
                    messages,
                    requested,
                    None,
                    256,
                    None,
                    CacheControl::Off,
                    false,
                    None,
                    false,
                    Some(&thread),
                    None,
                    None,
                    false,
                )
                .await
                .unwrap();
            }
            let body = rx.try_recv().unwrap();
            assert_eq!(
                body["tools"],
                serde_json::json!(crate::tools::tools_list::provider_tool_specs(true))
            );
            let messages = body["messages"].as_array().unwrap();
            let system: Vec<_> = messages
                .iter()
                .filter(|message| message["role"] == "system")
                .collect();
            assert_eq!(system.len(), 1);
            assert_eq!(
                system[0]["content"],
                crate::chat::prompts::BASE_SYSTEM_PROMPT
            );
            let visible_text = messages
                .iter()
                .flat_map(|message| {
                    let content = &message["content"];
                    content.as_str().into_iter().chain(
                        content
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|part| part["text"].as_str()),
                    )
                })
                .collect::<Vec<_>>();
            let availability = visible_text
                .iter()
                .rfind(|text| text.contains("## Tool availability"))
                .unwrap_or_else(|| {
                    panic!(
                        "missing availability for {subset:?}, terminal={force_final}: {messages:?}"
                    )
                });
            if force_final {
                assert_eq!(body["tool_choice"], "none");
                assert!(
                    availability.contains("python"),
                    "keep the startup inventory stable"
                );
                assert!(visible_text
                    .iter()
                    .any(|text| text.contains("Do not call any tools.")));
                assert_eq!(
                    visible_text
                        .iter()
                        .filter(|text| text.contains("## Tool availability"))
                        .count(),
                    1
                );
            } else if let Some(subset) = subset {
                assert!(availability.contains("python"), "{availability}");
                assert_eq!(availability.contains("cat"), subset.contains(&"cat"));
                assert!(!availability.contains("shell") && !availability.contains("engine"));
                assert!(visible_text
                    .iter()
                    .any(|text| text.contains("Finish the task")));
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn subchat_catalog_keeps_tools_outside_mode() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let tools = super::subchat_tool_catalog(gcx.clone()).await;
        assert!(
            !crate::tools::tools_list::get_tools_for_mode(gcx, "agent", Some("claude"))
                .await
                .iter()
                .any(|tool| tool.tool_description().name == "design_system")
        );
        let subset = ["design_system"];
        let supplied = tools
            .into_iter()
            .filter(|tool| subset.contains(&tool.name.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(supplied.len(), 1);
        assert_eq!(supplied[0].name, "design_system");
    }

    use super::{
        apply_subchat_reactive_compaction, emit_parent_compaction_diagnostics,
        parent_compaction_diagnostic_status, parent_thread_worktree, parse_subchat_cache_control,
        partial_output_stream_error_message, prepare_subchat_messages,
        resolve_subagent_confirmation_defaults, resolve_subchat_model, resolve_subchat_params,
        resolve_subchat_worktree, safe_context_limit_error_for_log,
        should_compact_context_limit_error, should_persist_subchat_trajectory,
        stateful_thread_from_config, subchat_retries_allowed, trace_thread_from_config,
        save_failed_subchat_trajectory, new_subchat_progress, wait_subchat_trace, SubchatConfig,
        SubchatProgress, ToolsPolicy, TraceParent, GUARDED_REPORT_INSTRUCTION,
        PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS,
        PARENT_COMPACTION_DIAGNOSTIC_REDACTION_LOOKAHEAD_CHARS,
        PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED, PARTIAL_OUTPUT_STREAM_ERROR,
    };
    use super::{needs_forced_final_answer, ERROR_ROLE};
    use crate::app_state::AppState;
    use crate::chat::diagnostics::{
        SAFE_PROVIDER_ERROR_DIAGNOSTIC_MAX_CHARS, SAFE_PROVIDER_ERROR_DIAGNOSTIC_TRUNCATED,
    };

    use crate::chat::trajectories::save_trajectory_as;
    use crate::call_validation::{
        ChatContent, ChatMessage, ChatModelType, ReasoningEffort, SubchatParameters,
    };
    use crate::chat::types::{TaskMeta, ThreadParams};
    use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
    use crate::global_context::tests::make_test_gcx;
    use crate::llm::params::CacheControl;
    use crate::worktrees::types::WorktreeMeta;
    use crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all;
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn chat_model_record(id: &str, n_ctx: usize, endpoint: &str) -> Arc<ChatModelRecord> {
        Arc::new(ChatModelRecord {
            base: BaseModelRecord {
                id: id.to_string(),
                name: id.to_string(),
                n_ctx,
                endpoint: endpoint.to_string(),
                ..Default::default()
            },
            max_output_tokens: Some(128_000),
            ..Default::default()
        })
    }

    fn run_git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(root: &Path) {
        run_git(root, &["init"]);
        run_git(root, &["checkout", "-b", "main"]);
        run_git(root, &["config", "core.autocrlf", "false"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        fs::write(root.join("file.txt"), "hello\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "initial"]);
    }

    #[tokio::test]
    async fn runner_preempt_wait_observes_queued_a_without_aborting_runner() {
        let ccx = abort_test_ccx().await;
        let app = ccx.lock().await.app.clone();
        let request = crate::agents::types::CreateAgentRequest {
            parent_chat_id: "parent".into(),
            parent_root_chat_id: None,
            parent_tool_call_id: None,
            kind: crate::agents::types::BgAgentKind::Subagent,
            config_name: "subagent".into(),
            title: "delivery test".into(),
            prompt: "test".into(),
            target_files: vec![],
            model: "test".into(),
            model_type: None,
            goal_summary: None,
            plan_present: false,
            worktree_id: None,
            worktree_branch: None,
        };
        let (agent, _, _) = app.agents.create(request).await.unwrap();
        ccx.lock().await.background_agent_id = Some(agent.agent_id.clone());
        for push in [
            refact_chat_api::PushMode::WhenIdle,
            refact_chat_api::PushMode::Append,
            refact_chat_api::PushMode::Preempt,
        ] {
            app.agents
                .enqueue_delivery(
                    &agent.agent_id,
                    refact_chat_api::PendingDelivery::new(
                        vec![ChatMessage::new("user".into(), push.as_str().into())],
                        push,
                        "test",
                        true,
                    ),
                )
                .await
                .unwrap();
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::wait_for_runner_preempt(&app, &agent.agent_id),
        )
        .await
        .unwrap();
        assert!(!ccx
            .lock()
            .await
            .abort_flag
            .load(std::sync::atomic::Ordering::SeqCst));
        let mut messages = vec![];
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        let pending = app.agents.pending_deliveries(&agent.agent_id).await;
        assert_eq!(pending.len(), 3); // Claimed A/B remain durable until trajectory ack.
        assert_eq!(pending[0].push, refact_chat_api::PushMode::WhenIdle);
        assert!(!app.agents.has_preempt(&agent.agent_id).await);
        assert_eq!(messages.len(), 3);
        let mut config = test_subchat_config();
        config.stateful = true;
        config.background_agent_id = Some(agent.agent_id.clone());
        let progress = new_subchat_progress(Vec::new());
        let gcx = ccx.lock().await.global_context.clone();
        assert_eq!(
            crate::chat::trajectories::get_trajectories_dir(gcx.clone())
                .await
                .unwrap_err(),
            "No workspace folder found"
        );
        let error = super::persist_subchat_progress(&ccx, &config, &progress, &messages)
            .await
            .unwrap_err();
        assert!(error
            .starts_with("Runner progress save refused; retained progress and delivery payloads:"));
        assert_eq!(
            serde_json::to_value(&*progress.messages.lock().unwrap()).unwrap(),
            serde_json::to_value(&messages).unwrap()
        );
        assert_eq!(
            app.agents.pending_deliveries(&agent.agent_id).await.len(),
            3
        );
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let chat_id = ccx.lock().await.chat_id.clone();
        config.runner_lease_token = Some("preempt-delivery-runner".into());
        config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
        let mut session = crate::chat::types::ChatSession::new(chat_id.clone());
        session
            .claim_runner(
                config.runner_lease_token.clone().unwrap(),
                config.abort_flag.clone().unwrap(),
            )
            .unwrap();
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), Arc::new(tokio::sync::Mutex::new(session)));
        super::persist_subchat_progress(&ccx, &config, &progress, &messages)
            .await
            .unwrap();
        let pending = app.agents.pending_deliveries(&agent.agent_id).await;
        assert_eq!(
            pending.len(),
            1,
            "accepted live progress acknowledges A/B only"
        );
        assert_eq!(pending[0].push, refact_chat_api::PushMode::WhenIdle);
        let (gcx, chat_id) = {
            let context = ccx.lock().await;
            (context.global_context.clone(), context.chat_id.clone())
        };
        let session = app.chat.sessions.read().await[&chat_id].clone();
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let saved = crate::chat::trajectories::load_trajectory_for_chat(gcx, &chat_id)
            .await
            .unwrap();
        assert_eq!(saved.messages.len(), messages.len());
    }

    #[tokio::test]
    async fn runner_wait_boundary_releases_idle_after_all_results_and_local_ticks() {
        use refact_chat_api::{PendingDelivery, PushMode};
        let ccx = abort_test_ccx().await;
        let (app, chat_id) = {
            let ccx = ccx.lock().await;
            (ccx.app.clone(), ccx.chat_id.clone())
        };
        let (agent, _, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "subagent".into(),
                title: "wait boundary test".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "test".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        ccx.lock().await.background_agent_id = Some(agent.agent_id.clone());
        let delivery = PendingDelivery::with_id(
            "runner-idle",
            vec![ChatMessage::new("user".into(), "continue".into())],
            PushMode::WhenIdle,
            "parent",
            true,
        );
        app.agents
            .enqueue_delivery(&agent.agent_id, delivery.clone())
            .await
            .unwrap();
        let mut session = crate::chat::types::ChatSession::new(chat_id.clone());
        session.set_runner_pending_deliveries(vec![delivery]);
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id, session.clone());
        let mut messages = vec![];
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert!(messages.is_empty(), "ordinary runner boundaries retain C");

        let assistant: ChatMessage = serde_json::from_value(serde_json::json!({
            "role": "assistant", "content": "", "tool_calls": [
                {"id":"sleep", "type":"function", "function":{"name":"wait", "arguments":"{\"target\":{\"kind\":\"duration\",\"duration_ms\":30000},\"description\":\"Wait briefly\"}"}},
                {"id":"other", "type":"function", "function":{"name":"wait", "arguments":"{\"target\":{\"kind\":\"duration\",\"duration_ms\":30000},\"description\":\"Wait briefly\"}"}}
            ]
        }))
        .unwrap();
        messages.push(assistant);
        {
            let mut session = session.lock().await;
            session.messages = messages.clone();
            session.turn_depth = 1;
            session.interruptible_waits = 1;
            session.interrupt_wait_for_delivery();
            assert!(session.wait_delivery_boundary);
            assert!(!session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
            session.interruptible_waits = 0;
            session
                .queue_post_tool_delivery(PendingDelivery::with_id(
                    "local-tick",
                    vec![ChatMessage::new("event".into(), "tick".into())],
                    PushMode::WhenIdle,
                    "sleep",
                    false,
                ))
                .unwrap();
        }
        for id in ["sleep", "other"] {
            super::drain_background_agent_inbox(&ccx, &mut messages).await;
            assert!(session.lock().await.wait_delivery_boundary);
            assert!(!messages.iter().any(|message| message.role == "user"));
            messages.push(ChatMessage {
                role: "tool".into(),
                tool_call_id: id.into(),
                content: ChatContent::SimpleText("yielded".into()),
                ..Default::default()
            });
        }
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert!(!session.lock().await.wait_delivery_boundary);
        assert!(session.lock().await.pending_deliveries.is_empty());
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[3].extra["delivery"]["id"], "runner-idle");
        assert_eq!(messages[4].extra["delivery"]["id"], "local-tick");
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert_eq!(
            messages.len(),
            5,
            "claimed deliveries must not be duplicated"
        );
        app.agents
            .enqueue_delivery(
                &agent.agent_id,
                PendingDelivery::with_id(
                    "later-idle",
                    vec![ChatMessage::new("user".into(), "later".into())],
                    PushMode::WhenIdle,
                    "parent",
                    true,
                ),
            )
            .await
            .unwrap();
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert_eq!(messages.len(), 5, "wait boundary is consumed once");

        session.lock().await.wait_delivery_boundary = true;
        ccx.lock().await.background_agent_id = Some("missing-agent".into());
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert!(
            session.lock().await.wait_delivery_boundary,
            "failed drains retain the boundary"
        );
    }

    #[tokio::test]
    async fn runner_local_sleep_deliveries_follow_result_and_survive_ack() {
        use refact_chat_api::{PendingDelivery, PushMode};
        let ccx = abort_test_ccx().await;
        let app = ccx.lock().await.app.clone();
        let request = crate::agents::types::CreateAgentRequest {
            parent_chat_id: "parent".into(),
            parent_root_chat_id: None,
            parent_tool_call_id: None,
            kind: crate::agents::types::BgAgentKind::Subagent,
            config_name: "subagent".into(),
            title: "delivery test".into(),
            prompt: "test".into(),
            target_files: vec![],
            model: "test".into(),
            model_type: None,
            goal_summary: None,
            plan_present: false,
            worktree_id: None,
            worktree_branch: None,
        };
        let (agent, _, _) = app.agents.create(request).await.unwrap();
        ccx.lock().await.background_agent_id = Some(agent.agent_id.clone());
        let chat_id = ccx.lock().await.chat_id.clone();
        let mut assistant: ChatMessage = serde_json::from_value(serde_json::json!({
            "role": "assistant", "content": "", "tool_calls": [
                {"id":"sleep", "type":"function", "function":{"name":"wait", "arguments":"{\"target\":{\"kind\":\"duration\",\"duration_ms\":30000},\"description\":\"Wait briefly\"}"}}
            ]
        }))
        .unwrap();
        assistant.message_id = "runner-sleep-message-0".into();
        assistant.tool_calls.as_mut().unwrap()[0].index = Some(0);
        let mut messages = vec![assistant.clone()];
        let mut session = crate::chat::types::ChatSession::new(chat_id.clone());
        session.messages = messages.clone();
        let mut config = test_subchat_config();
        config.stateful = true;
        config.background_agent_id = Some(agent.agent_id.clone());
        config.runner_lease_token = Some("sleep-delivery-runner".into());
        config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
        session
            .claim_runner(
                config.runner_lease_token.clone().unwrap(),
                config.abort_flag.clone().unwrap(),
            )
            .unwrap();
        session.turn_depth = 1;
        let mut originals = Vec::new();
        for push in [PushMode::Preempt, PushMode::Append, PushMode::WhenIdle] {
            let delivery = PendingDelivery::with_id(
                push.as_str(),
                vec![ChatMessage::new("event".into(), "sleep tick".into())],
                push,
                "sleep",
                false,
            );
            assert_eq!(
                session.queue_post_tool_delivery(delivery).unwrap(),
                refact_chat_api::DeliveryOutcome::Queued
            );
            if push == PushMode::Append {
                session
                    .pending_deliveries
                    .back_mut()
                    .unwrap()
                    .after_tool_call_id = Some(String::new());
            }
            originals.push(session.pending_deliveries.back().unwrap().clone());
        }
        let serialized = serde_json::to_value(session.pending_deliveries_for_snapshot()).unwrap();
        session.pending_deliveries.clear();
        session.restore_pending_deliveries(serde_json::from_value(serialized).unwrap());
        session.set_runner_pending_deliveries(vec![PendingDelivery::with_id(
            "mirror-only",
            vec![ChatMessage::new("event".into(), "not input".into())],
            PushMode::Append,
            "display",
            false,
        )]);
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert_eq!(messages.len(), 1);
        assert!(!app.agents.has_preempt(&agent.agent_id).await);
        assert_eq!(session.lock().await.pending_deliveries.len(), 3);
        messages.push(ChatMessage {
            role: "tool".into(),
            tool_call_id: "sleep".into(),
            content: ChatContent::SimpleText("slept".into()),
            ..Default::default()
        });
        super::import_runner_local_deliveries(&app, "missing-agent", &chat_id, None, &messages)
            .await;
        assert_eq!(session.lock().await.pending_deliveries.len(), 3);
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert!(session.lock().await.pending_deliveries.is_empty());
        assert_eq!(messages[0].role, "assistant");
        assert_eq!(messages[1].role, "tool");
        assert_eq!(messages.len(), 5);
        assert_eq!(
            messages[3].extra["delivery"]["id"],
            PushMode::Preempt.as_str()
        );
        assert_eq!(
            messages[4].extra["delivery"]["id"],
            PushMode::Append.as_str()
        );
        assert_eq!(
            app.agents.pending_deliveries(&agent.agent_id).await.len(),
            3
        );
        session
            .lock()
            .await
            .pending_deliveries
            .extend(originals.clone());
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert_eq!(messages.len(), 5);
        let workspace = tempfile::tempdir().unwrap();
        let gcx = ccx.lock().await.global_context.clone();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let progress = new_subchat_progress(Vec::new());
        for (index, message) in messages.iter_mut().enumerate() {
            if message.message_id.is_empty() {
                message.message_id = format!("runner-sleep-message-{index}");
            }
            if let Some(calls) = message.tool_calls.as_mut() {
                for (call_index, call) in calls.iter_mut().enumerate() {
                    call.index = Some(call_index);
                }
            }
        }
        super::persist_subchat_progress(&ccx, &config, &progress, &messages)
            .await
            .unwrap();
        assert_eq!(
            app.agents.pending_deliveries(&agent.agent_id).await.len(),
            1
        );
        session.lock().await.pending_deliveries.extend(originals);
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert_eq!(messages.len(), 5);
        messages.push(ChatMessage::new("assistant".into(), "final".into()));
        let deliveries = app
            .agents
            .finish_delivery_turn(&agent.agent_id)
            .await
            .unwrap();
        assert!(!super::append_runner_deliveries(&mut messages, deliveries));
        assert_eq!(messages[5].content.content_text_only(), "final");
        assert_eq!(
            messages[6].extra["delivery"]["id"],
            PushMode::WhenIdle.as_str()
        );
        for (index, message) in messages.iter_mut().enumerate() {
            if message.message_id.is_empty() {
                message.message_id = format!("runner-sleep-message-{index}");
            }
            if let Some(calls) = message.tool_calls.as_mut() {
                for (call_index, call) in calls.iter_mut().enumerate() {
                    call.index = Some(call_index);
                }
            }
        }
        super::persist_subchat_progress(&ccx, &config, &progress, &messages)
            .await
            .unwrap();
        assert!(app
            .agents
            .pending_deliveries(&agent.agent_id)
            .await
            .is_empty());
        let gcx = ccx.lock().await.global_context.clone();
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let saved = crate::chat::trajectories::load_trajectory_for_chat(gcx, &chat_id)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(saved.messages).unwrap(),
            serde_json::to_value(messages).unwrap()
        );
    }

    #[test]
    fn runner_delivery_preserves_prefix_and_puts_cancellation_before_preempt() {
        let original = ChatMessage::new("assistant".into(), "completed answer".into());
        let mut messages = vec![original.clone()];
        let delivery = refact_chat_api::PendingDelivery::with_id(
            "urgent",
            vec![ChatMessage::new("user".into(), "new instruction".into())],
            refact_chat_api::PushMode::Preempt,
            "user",
            true,
        );
        assert!(super::append_runner_deliveries(
            &mut messages,
            vec![delivery]
        ));
        assert_eq!(
            serde_json::to_value(&messages[0]).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        assert_eq!(messages[1].extra["event"]["source"], "runner");
        assert_eq!(messages[1].extra["event"]["subkind"], "cancellation_note");
        assert_eq!(messages[1].extra["event"]["payload"]["source"], "user");
        assert_eq!(messages[2].extra["delivery"]["id"], "urgent");
        assert!(!super::has_final_answer(&messages));
    }

    #[test]
    fn runner_idle_delivery_wakes_only_when_requested() {
        for wake in [false, true] {
            let mut messages = vec![ChatMessage::new("assistant".into(), "done".into())];
            let delivery = refact_chat_api::PendingDelivery::with_id(
                "idle",
                vec![ChatMessage::new("event".into(), "notice".into())],
                refact_chat_api::PushMode::WhenIdle,
                "test",
                wake,
            );
            assert_eq!(
                super::append_runner_deliveries(&mut messages, vec![delivery]),
                wake
            );
            assert_eq!(messages.len(), 2);
            assert!(!super::has_final_answer(&messages));
        }
    }

    #[test]
    fn runner_boundary_requires_every_parallel_tool_result() {
        let mut assistant = ChatMessage::new("assistant".into(), String::new());
        assistant.tool_calls = Some(vec![
            serde_json::from_value(serde_json::json!({"id":"one", "type":"function", "function":{"name":"cat", "arguments":"{}"}})).unwrap(),
            serde_json::from_value(serde_json::json!({"id":"two", "type":"function", "function":{"name":"cat", "arguments":"{}"}})).unwrap(),
        ]);
        let mut messages = vec![assistant];
        assert!(!super::runner_tool_window_closed(&messages));
        for id in ["one", "two"] {
            let mut result = ChatMessage::new("tool".into(), "result".into());
            result.tool_call_id = id.into();
            messages.push(result);
            assert_eq!(super::runner_tool_window_closed(&messages), id == "two");
        }
    }

    #[test]
    fn runner_boundary_accepts_diff_results_for_edit_tools() {
        let mut assistant = ChatMessage::new("assistant".into(), String::new());
        assistant.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id":"edit", "type":"function", "function":{"name":"update_textdoc", "arguments":"{}"}
        }))
        .unwrap()]);
        let mut diff = ChatMessage::new("diff".into(), "[]".into());
        diff.tool_call_id = "edit".into();
        let messages = vec![assistant, diff];
        assert!(super::runner_tool_window_closed(&messages));
    }

    #[test]
    fn needs_forced_final_answer_gating() {
        assert!(needs_forced_final_answer(true, false, false));
        assert!(!needs_forced_final_answer(false, false, false));
        assert!(!needs_forced_final_answer(true, true, false));
        assert!(!needs_forced_final_answer(true, false, true));
    }

    fn test_subchat_config() -> SubchatConfig {
        SubchatConfig {
            parent_inherited_launch: None,
            runner_lease_token: None,
            native_job_fence: None,
            unlimited_configured_steps: false,
            history_source_model: None,
            tool_name: "subagent".to_string(),
            stateful: false,
            autonomous_no_confirm: false,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            chat_id: None,
            title: None,
            parent_id: None,
            link_type: None,
            root_chat_id: None,
            tools: ToolsPolicy::None,
            max_steps: 1,
            prepend_system_prompt: false,
            wrap_up: None,
            task_meta: None,
            worktree: None,
            model: "model".to_string(),
            mode: "agent".to_string(),
            n_ctx: 4096,
            implicit_context_window: false,
            max_new_tokens: 512,
            temperature: None,
            reasoning_effort: None,
            cache_control: crate::llm::params::CacheControl::Ephemeral,
            parent_tool_call_id: None,
            parent_subchat_tx: None,
            abort_flag: None,
            abort_token: None,
            soft_abort: false,
            activity_stamp: None,
            background_agent_id: None,
            subchat_depth: 1,
            final_step_force_answer: false,
            buddy_meta: None,
            step_progress: None,
            trace_parent: TraceParent::unattributed(),
            bound_scope: None,
        }
    }

    #[test]
    fn ordinary_step_budget_does_not_apply_to_buddy_or_one_shot_helpers() {
        let mut config = test_subchat_config();
        assert!(!config.ordinary_background_has_unlimited_steps());
        config.stateful = true;
        config.background_agent_id = Some("child".into());
        config.parent_tool_call_id = Some("launch-call".into());
        assert!(config.ordinary_background_has_unlimited_steps());
        config.parent_tool_call_id = None;
        assert!(
            !config.ordinary_background_has_unlimited_steps(),
            "application-owned Buddy launches stay bounded"
        );
        config.parent_tool_call_id = Some("launch-call".into());
        config.tools = ToolsPolicy::Supervised {
            tools: vec![],
            budget: Default::default(),
        };
        assert!(!config.ordinary_background_has_unlimited_steps());
    }

    #[test]
    fn completed_child_history_preserves_signatures_only_for_the_same_model() {
        let mut message = ChatMessage::new("assistant".into(), "completed answer".into());
        message.thinking_blocks = Some(vec![
            serde_json::json!({"type":"thinking", "thinking":"reasoning", "signature":"opaque-unaltered"}),
        ]);
        message.extra.insert(
            "launch_context_source".into(),
            serde_json::json!({"type":"completed_prefix","digest":"original"}),
        );
        let mut config = test_subchat_config();
        config.history_source_model = Some(config.model.clone());
        let same = super::prepare_child_history(&[message.clone()], &config);
        assert_eq!(same[0].thinking_blocks, message.thinking_blocks);
        let mut diagnostic = super::make_ui_only_error_message("historical failure");
        diagnostic
            .extra
            .insert("repeat_count".into(), serde_json::json!(3));
        let retained = super::prepare_subchat_run_history(
            vec![diagnostic.clone(), message.clone()],
            &config,
            true,
        );
        assert_eq!(
            serde_json::to_value(&retained[0]).unwrap(),
            serde_json::to_value(&diagnostic).unwrap()
        );

        let with_error = super::prepare_child_history(&[diagnostic, message.clone()], &config);
        assert_eq!(with_error.len(), 1);
        assert_eq!(with_error[0].thinking_blocks, message.thinking_blocks);
        config.model = "different/model".into();
        let changed = super::prepare_child_history(&[message.clone()], &config);
        assert!(changed[0].thinking_blocks.is_none());
        assert_eq!(
            changed[0].extra["launch_context_source"],
            message.extra["launch_context_source"]
        );
    }

    #[test]
    fn resumed_history_preserves_provider_fields_and_error_artifacts() {
        let mut assistant = ChatMessage::new("assistant".into(), "answer".into());
        assistant.thinking_blocks = Some(vec![
            serde_json::json!({"type":"thinking","signature":"old"}),
        ]);
        assistant.reasoning_content = Some("old reasoning".into());
        assistant.server_content_blocks = vec![serde_json::json!({"type":"text","text":"old"})];
        assistant.usage = Some(Default::default());
        assistant.finish_reason = Some("stop".into());
        assistant
            .extra
            .insert("provider_state".into(), serde_json::json!("old"));
        let diagnostic = super::make_ui_only_error_message("retained failure");
        let config = test_subchat_config();
        let resumed = super::prepare_subchat_run_history(
            vec![assistant.clone(), diagnostic.clone()],
            &config,
            true,
        );
        assert_eq!(resumed.len(), 2);
        assert_eq!(
            serde_json::to_value(&resumed[0]).unwrap(),
            serde_json::to_value(&assistant).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&resumed[1]).unwrap(),
            serde_json::to_value(&diagnostic).unwrap()
        );
    }

    #[tokio::test]
    async fn preempted_retry_preserves_retained_attempt_error() {
        let ccx = abort_test_ccx().await;
        let (app, gcx, chat_id) = {
            let c = ccx.lock().await;
            (c.app.clone(), c.global_context.clone(), c.chat_id.clone())
        };
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 4096,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                Arc::new(caps),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await;
        }
        let (agent, _, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "subagent".into(),
                title: "preempt retry".into(),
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
        ccx.lock().await.background_agent_id = Some(agent.agent_id.clone());
        let mut config = test_subchat_config();
        config.chat_id = Some(chat_id.clone());
        config.background_agent_id = Some(agent.agent_id.clone());
        let progress = new_subchat_progress(vec![ChatMessage::new("user".into(), "work".into())]);
        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        super::install_model_fixture_replies(
            &chat_id,
            vec![
                Ok(super::ChoiceFinal {
                    finish_reason: Some("length".into()),
                    ..Default::default()
                }),
                Ok(super::ChoiceFinal {
                    content: "discarded draft".into(),
                    ..Default::default()
                }),
                Ok(super::ChoiceFinal {
                    content: "done".into(),
                    ..Default::default()
                }),
            ],
            None,
            Some(gate.clone()),
        );
        let retained = progress.clone();
        let preempt = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if super::take_subchat_progress(&retained)
                        .iter()
                        .any(|m| m.role == ERROR_ROLE)
                        && super::model_fixture_requests(&chat_id).len() == 2
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            app.agents
                .enqueue_delivery(
                    &agent.agent_id,
                    refact_chat_api::PendingDelivery::new(
                        vec![ChatMessage::new("user".into(), "interrupt".into())],
                        refact_chat_api::PushMode::Preempt,
                        "test",
                        true,
                    ),
                )
                .await
                .unwrap();
            gate.add_permits(2);
        };
        let run = super::SUBCHAT_ERROR_CONTEXT.scope(
            (
                config.clone(),
                progress.clone(),
                config
                    .chat_id
                    .clone()
                    .unwrap_or_else(|| "subchat-error-attempts".into()),
            ),
            async {
                let mut messages = vec![ChatMessage::new("user".into(), "work".into())];
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    super::runner_model_turn(ccx, &config, &mut messages, None, false),
                )
                .await
                .unwrap()
                .unwrap()
            },
        );
        let (choices, ()) = tokio::join!(run, preempt);
        let fixture = super::take_model_fixture(&chat_id).unwrap();
        assert_eq!(fixture.requests.len(), 3);
        let messages = &choices[0];
        let error_index = messages
            .iter()
            .position(|m| m.role == ERROR_ROLE)
            .expect("preempt lost recorded attempt error");
        let interrupt_index = messages
            .iter()
            .position(|m| m.content.content_text_only() == "interrupt")
            .unwrap();
        assert!(error_index < interrupt_index);
        assert_eq!(messages.last().unwrap().content.content_text_only(), "done");
    }

    #[tokio::test]
    async fn unrelated_subchat_failure_does_not_mutate_runner_progress() {
        let ccx = abort_test_ccx().await;
        let mut config = test_subchat_config();
        config.chat_id = Some("parent-runner".into());
        config.stateful = true;
        let original = vec![ChatMessage::new("user".into(), "parent work".into())];
        let progress = new_subchat_progress(original.clone());
        let mut helper_messages = vec![];
        super::SUBCHAT_ERROR_CONTEXT
            .scope(
                (
                    config.clone(),
                    progress.clone(),
                    config.chat_id.clone().unwrap(),
                ),
                async {
                    super::record_subchat_attempt_error(
                        &ccx,
                        &mut helper_messages,
                        "helper failed",
                    )
                    .await
                    .unwrap();
                },
            )
            .await;
        assert_eq!(helper_messages.len(), 1);
        assert_eq!(
            serde_json::to_value(super::take_subchat_progress(&progress)).unwrap(),
            serde_json::to_value(original).unwrap()
        );
    }

    #[tokio::test]
    async fn attempt_save_failure_retains_diagnostic_without_masking_provider_error() {
        let ccx = abort_test_ccx().await;
        let mut config = test_subchat_config();
        config.chat_id = Some(ccx.lock().await.chat_id.clone());
        config.stateful = true;
        let progress = new_subchat_progress(vec![]);
        let mut messages = vec![];
        super::SUBCHAT_ERROR_CONTEXT
            .scope(
                (
                    config.clone(),
                    progress.clone(),
                    config.chat_id.clone().unwrap(),
                ),
                async {
                    let result = super::record_subchat_attempt_error(
                        &ccx,
                        &mut messages,
                        "maximum context length exceeded",
                    )
                    .await;
                    assert!(
                        result.is_ok(),
                        "persistence must not replace provider error: {result:?}"
                    );
                },
            )
            .await;
        assert_eq!(
            super::take_subchat_progress(&progress)[0]
                .content
                .content_text_only(),
            "maximum context length exceeded"
        );
    }

    #[tokio::test]
    async fn detached_trace_uses_the_accepted_task_source_after_workspace_reorder() {
        let (gcx, _root, source) = crate::tasks::test_fixtures::setup_repo_task().await;
        let (_foreign_gcx, _foreign_root, foreign) =
            crate::tasks::test_fixtures::setup_repo_task().await;
        let binding =
            crate::tasks::storage::TaskDirectoryBinding::capture(gcx.clone(), &source, "task-1")
                .await
                .unwrap();
        let app = AppState::from_gcx(gcx.clone()).await;
        let chat = format!("detached-task-trace-{}", uuid::Uuid::new_v4().simple());
        let mut config = test_subchat_config();
        config.task_meta = Some(crate::chat::types::TaskMeta {
            task_id: "task-1".into(),
            role: "subchats".into(),
            agent_id: None,
            card_id: None,
            planner_chat_id: None,
        });
        let thread = trace_thread_from_config(&chat, &config);
        let progress = new_subchat_progress(Vec::new());
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![foreign.clone(), source.clone()];
        binding
            .scope(async {
                super::publish_subchat_trace(
                    &app,
                    &thread,
                    &progress,
                    &[ChatMessage::new("user".into(), "scoped trace".into())],
                );
            })
            .await;
        wait_subchat_trace(&progress, true).await;
        let relative = std::path::Path::new(".refact/tasks/task-1/trajectories/subchats")
            .join(format!("{chat}.json"));
        assert!(source.join(&relative).is_file());
        assert!(!foreign.join(&relative).exists());
    }

    #[tokio::test]
    async fn failed_trajectory_abort_does_not_create_error_message() {
        let ccx = abort_test_ccx().await;
        let gcx = ccx.lock().await.global_context.clone();
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let progress = new_subchat_progress(vec![ChatMessage::new("user".into(), "work".into())]);
        let config = test_subchat_config();
        super::save_failed_subchat_trajectory(
            gcx.clone(),
            "aborted-no-error",
            &config,
            &progress,
            "Aborted",
        )
        .await;
        wait_subchat_trace(&progress, true).await;
        let saved = crate::chat::trajectories::load_trajectory_for_chat(gcx, "aborted-no-error")
            .await
            .unwrap();
        assert_eq!(saved.messages.len(), 1);
        assert_eq!(saved.messages[0].role, "user");
    }

    async fn abort_test_ccx(
    ) -> Arc<tokio::sync::Mutex<crate::at_commands::at_commands::AtCommandsContext>> {
        let gcx = make_test_gcx().await;
        Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new(
                gcx,
                4096,
                1,
                false,
                vec![],
                "subchat-abort-test".to_string(),
                None,
                "model".to_string(),
                None,
                None,
            )
            .await,
        ))
    }

    #[tokio::test]
    async fn stateful_child_installs_its_accepted_admission_scope() {
        let gcx = make_test_gcx().await;
        let workspace = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(workspace.path()).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let chat_id = "stateful-accepted-admission";
        let mut config = super::test_support::minimal_config(chat_id, "parent");
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Project(
            project.clone(),
        ));
        config.runner_lease_token = Some("stateful-admission-test".into());
        config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
        let mut lease = super::install_stateful_subchat_session(&app, chat_id, &config, &[], None)
            .await
            .unwrap()
            .unwrap();
        let thread = lease.session.lock().await.thread.clone();
        assert_eq!(
            thread.admission_scope,
            Some(refact_chat_api::AdmissionScope::Project {
                root: project
            })
        );
        assert!(
            super::capture_subchat_governance(&app, chat_id, Some(&thread))
                .await
                .unwrap()
                .is_some()
        );
        lease.release().await;
    }

    #[tokio::test]
    async fn pure_auxiliary_rejects_host_and_ungranted_native_tools_before_progress() {
        let ccx = abort_test_ccx().await;
        let mut assistant = ChatMessage::new("assistant".into(), "".into());
        assistant.tool_calls = Some(
            ["shell", "worktree_create"]
                .into_iter()
                .map(|name| {
                    serde_json::from_value(serde_json::json!({
                "id": name, "type": "function", "function": {"name": name, "arguments": "{}"}
            })).unwrap()
                })
                .collect(),
        );
        let (progress, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let result = super::execute_pending_tool_calls(
            ccx,
            "model",
            "agent",
            vec![assistant],
            &ToolsPolicy::None,
            0,
            super::AUXILIARY_TEXT_STEPS,
            true,
            None,
            false,
            false,
            false,
            Some(Arc::new(move |event| {
                let _ = progress.send(event);
            })),
        )
        .await
        .unwrap();
        let results: Vec<_> = result
            .iter()
            .filter(|message| message.role == "tool")
            .collect();
        assert_eq!(results.len(), 2);
        for (name, error) in [
            ("shell", "tool_does_not_exist"),
            ("worktree_create", "tool_unavailable"),
        ] {
            let result = results
                .iter()
                .find(|message| message.tool_call_id == name)
                .unwrap();
            assert_eq!(result.tool_failed, Some(true));
            assert_eq!(result.extra["error_kind"], error);
        }
        while let Ok(event) = progress_rx.try_recv() {
            assert!(!matches!(event, SubchatProgress::ToolStarted { .. }));
        }
    }

    #[tokio::test]
    async fn claude_code_prefixed_calls_are_checked_under_their_internal_names() {
        let ccx = abort_test_ccx().await;
        let mut assistant = ChatMessage::new("assistant".into(), "".into());
        assistant.tool_calls = Some(
            [
                (
                    "t_python",
                    r#"{"code":"print(1)","run_in_background":true}"#,
                ),
                ("t_worktree_create", "{}"),
                ("t_merge_worktree", "{}"),
                ("t_shell", "{}"),
            ]
            .into_iter()
            .map(|(name, arguments)| {
                serde_json::from_value(serde_json::json!({
                    "id": name, "type": "function", "function": {"name": name, "arguments": arguments}
                }))
                .unwrap()
            })
            .collect(),
        );
        let result = super::execute_pending_tool_calls(
            ccx,
            "model",
            "agent",
            vec![assistant],
            &ToolsPolicy::None,
            0,
            super::AUXILIARY_TEXT_STEPS,
            true,
            None,
            false,
            false,
            false,
            None,
        )
        .await
        .unwrap();
        let results: Vec<_> = result
            .iter()
            .filter(|message| message.role == "tool")
            .collect();
        assert_eq!(results.len(), 4);
        let python = results
            .iter()
            .find(|message| message.tool_call_id == "t_python")
            .unwrap();
        assert_eq!(python.tool_failed, Some(true));
        assert_eq!(
            python.content.content_text_only(),
            "This subchat only supports foreground Python computation"
        );
        for (id, internal, error) in [
            ("t_worktree_create", "worktree_create", "tool_unavailable"),
            ("t_merge_worktree", "worktree_merge", "tool_unavailable"),
            ("t_shell", "shell", "tool_does_not_exist"),
        ] {
            let result = results
                .iter()
                .find(|message| message.tool_call_id == id)
                .unwrap();
            assert_eq!(result.tool_failed, Some(true), "{id}");
            assert_eq!(result.extra["error_kind"], error, "{id}");
            let text = result.content.content_text_only();
            assert!(
                text.contains(&format!("\"tool\":\"{internal}\"")),
                "{id}: {text}"
            );
        }
    }

    #[test]
    fn maxed_subagent_budgets_clamp_to_the_selected_model() {
        let maxed = || SubchatParameters {
            subchat_model_type: ChatModelType::Buddy,
            subchat_model: String::new(),
            subchat_n_ctx: 2_000_000,
            subchat_max_new_tokens: 128_000,
            subchat_temperature: None,
            subchat_tokens_for_rag: 0,
            subchat_reasoning_effort: None,
            subchat_cache_control: CacheControl::Ephemeral,
        };
        let model = |n_ctx: usize, max_output_tokens: Option<usize>| ChatModelRecord {
            base: BaseModelRecord {
                id: "model".into(),
                n_ctx,
                ..Default::default()
            },
            max_output_tokens,
            ..Default::default()
        };
        let mut known = maxed();
        super::normalize_subchat_params_for_model(
            "workflow",
            &mut known,
            &model(800_000, Some(32_000)),
        );
        assert_eq!(
            (known.subchat_n_ctx, known.subchat_max_new_tokens),
            (800_000, 32_000)
        );
        let mut undeclared = maxed();
        super::normalize_subchat_params_for_model(
            "workflow",
            &mut undeclared,
            &model(200_000, None),
        );
        assert_eq!(
            (undeclared.subchat_n_ctx, undeclared.subchat_max_new_tokens),
            (200_000, crate::chat::prepare::DEFAULT_OUTPUT_TOKENS)
        );
        let mut small = SubchatParameters {
            subchat_n_ctx: 24_000,
            subchat_max_new_tokens: 800,
            ..maxed()
        };
        super::normalize_subchat_params_for_model("workflow", &mut small, &model(200_000, None));
        assert_eq!(
            (small.subchat_n_ctx, small.subchat_max_new_tokens),
            (24_000, 800)
        );
        for (n_ctx, declared, expected) in [
            (32_768, None, (32_768, 16_384)),
            (128_000, Some(128_000), (128_000, 64_000)),
        ] {
            let mut tight = maxed();
            super::normalize_subchat_params_for_model(
                "workflow",
                &mut tight,
                &model(n_ctx, declared),
            );
            assert_eq!(
                (tight.subchat_n_ctx, tight.subchat_max_new_tokens),
                expected,
                "{n_ctx} {declared:?}"
            );
        }
        let mut unknown = maxed();
        super::normalize_subchat_params_for_model("workflow", &mut unknown, &model(0, None));
        let default_n_ctx = crate::chat::config::tokens().default_n_ctx;
        assert_eq!(unknown.subchat_n_ctx, default_n_ctx);
        assert_eq!(
            unknown.subchat_max_new_tokens,
            crate::chat::prepare::DEFAULT_OUTPUT_TOKENS.min(default_n_ctx / 2)
        );
    }

    #[test]
    fn workflow_runs_describe_python_without_llm() {
        use crate::tools::tools_description::Tool;
        let workflow = ThreadParams {
            buddy_meta: Some(crate::chat::types::BuddyThreadMeta {
                is_buddy_chat: true,
                buddy_chat_kind: "system".into(),
                workflow_id: Some("buddy_daily_digest".into()),
                source_chat_id: None,
                source_project: Some("/repo".into()),
                source_created_at: None,
            }),
            ..Default::default()
        };
        let companion = ThreadParams {
            buddy_meta: workflow.buddy_meta.clone().map(|meta| {
                crate::chat::types::BuddyThreadMeta {
                    buddy_chat_kind: "companion".into(),
                    workflow_id: None,
                    source_chat_id: Some("source".into()),
                    ..meta
                }
            }),
            ..Default::default()
        };
        assert_eq!(super::background_run_meta(&workflow), workflow.buddy_meta);
        assert_eq!(super::background_run_meta(&companion), None);
        assert_eq!(super::background_run_meta(&ThreadParams::default()), None);

        let described = |thread: &ThreadParams| {
            let mut python = crate::tools::tool_python::ToolPython::default().tool_description();
            python.description =
                crate::python_tool::catalog_binding::catalog_with_llm(&[], false, 50_000, true)
                    .description;
            let mut tools = vec![python];
            super::hide_unbound_llm_helper(&mut tools, thread, None);
            tools.remove(0).description
        };
        assert!(described(&ThreadParams::default()).contains("async def llm("));
        assert!(!described(&workflow).contains("async def llm("));
    }

    #[tokio::test]
    async fn tool_subchat_without_agent_identity_keeps_python_in_the_foreground() {
        let ccx = abort_test_ccx().await;
        assert!(ccx.lock().await.background_agent_id.is_none());
        let mut assistant = ChatMessage::new("assistant".into(), "".into());
        assistant.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id": "background-python", "type": "function",
            "function": {"name": "python", "arguments": r#"{"code":"print(1)","run_in_background":true}"#}
        }))
        .unwrap()]);
        let result = super::execute_pending_tool_calls(
            ccx,
            "model",
            "agent",
            vec![assistant],
            &ToolsPolicy::Only(vec!["cat".into(), "buddy_runtime_event".into()]),
            0,
            4,
            false,
            None,
            true,
            false,
            false,
            None,
        )
        .await
        .unwrap();
        let python = result
            .iter()
            .find(|message| message.role == "tool" && message.tool_call_id == "background-python")
            .unwrap();
        assert_eq!(python.tool_failed, Some(true));
        assert_eq!(
            python.content.content_text_only(),
            "This subchat only supports foreground Python computation"
        );
    }

    #[tokio::test]
    async fn only_foreground_python_subchats_refuse_python_recovery() {
        for (foreground_python_only, refused) in [(true, true), (false, false)] {
            let ccx = abort_test_ccx().await;
            let mut assistant = ChatMessage::new("assistant".into(), "".into());
            assistant.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
                "id": "restart", "type": "function",
                "function": {"name": "python", "arguments": r#"{"action":"hard_restart"}"#}
            }))
            .unwrap()]);
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                super::execute_pending_tool_calls(
                    ccx,
                    "model",
                    "agent",
                    vec![assistant],
                    &ToolsPolicy::Only(vec!["cat".into()]),
                    0,
                    4,
                    foreground_python_only,
                    None,
                    true,
                    false,
                    false,
                    None,
                ),
            )
            .await
            .expect("python recovery dispatch finished")
            .unwrap();
            let python = result
                .iter()
                .find(|message| message.role == "tool" && message.tool_call_id == "restart")
                .unwrap();
            assert_eq!(
                python.content.content_text_only()
                    == "This subchat only supports foreground Python computation",
                refused,
                "{foreground_python_only}"
            );
        }
    }

    #[tokio::test]
    async fn runner_acknowledges_mail_and_job_results_only_after_their_snapshot_commits() {
        let chat = "runner-commit-fence";
        let (_temp, app, session, receipt) =
            crate::chat::tool_job_delivery::tests::policy_race_fixture(chat).await;
        // A background child whose run holds the chat; its job's result waits in
        // the chat's queue and the parent's mail in the agent's queue.
        let (agent, _, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "commit-fence-parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "subagent".into(),
                title: "commit fence".into(),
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
            .mark_running(&agent.agent_id, chat.into())
            .await
            .unwrap();
        let mut config = super::test_support::minimal_config(chat, "commit-fence-parent");
        config.parent_id = None;
        config.root_chat_id = None;
        config.link_type = None;
        config.model = "model".into();
        config.tools = ToolsPolicy::Only(vec!["cat".into()]);
        config.background_agent_id = Some(agent.agent_id.clone());
        config.abort_flag = Some(Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let lease = session
            .lock()
            .await
            .claim_runner(
                "commit-fence-runner".into(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .unwrap();
        config.runner_lease_token = Some(lease.clone());
        app.agent_executions
            .remember_config(&agent.agent_id, config.clone());
        let mail = refact_chat_api::PendingDelivery::new(
            vec![ChatMessage::new("user".into(), "Mail for the run.".into())],
            refact_chat_api::PushMode::Append,
            "test",
            true,
        );
        let mail_id = mail.id.clone();
        crate::agents::delivery::deliver_to_agent(app.clone(), &agent.agent_id, mail)
            .await
            .unwrap();
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                1,
                false,
                vec![],
                chat.into(),
                None,
                "model".into(),
                None,
                None,
            )
            .await,
        ));
        {
            let mut ccx = ccx.lock().await;
            ccx.background_agent_id = Some(agent.agent_id.clone());
            ccx.runner_delivery_lease = Some(lease.clone());
        }
        let count = |messages: &[ChatMessage], text: &str| {
            messages
                .iter()
                .filter(|message| message.content.content_text_only().contains(text))
                .count()
        };
        let mut messages = session.lock().await.messages.clone();
        let progress = new_subchat_progress(messages.clone());

        // The runner's boundary appends both; its save is cut off before the
        // snapshot holding them is committed.
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert_eq!(count(&messages, "Mail for the run."), 1);
        assert_eq!(count(&messages, "native race result"), 1);
        crate::chat::trajectories::FAIL_SAVED_SNAPSHOT_WAIT
            .scope(
                "killed between the append and the commit".into(),
                super::persist_subchat_progress(&ccx, &config, &progress, &messages),
            )
            .await
            .unwrap();
        // The reopened stores still hold both for the chat's next owner.
        let reopened = refact_agents_core::registry::BackgroundAgentRegistry::new(
            app.gcx.cache_dir.join(".refact").join("background_agents"),
        )
        .await
        .unwrap();
        let record = reopened.get_any(&agent.agent_id).await.unwrap();
        assert!(record
            .pending_deliveries
            .iter()
            .chain(&record.followups)
            .any(|pending| pending.id == mail_id));
        assert!(session
            .lock()
            .await
            .pending_deliveries
            .iter()
            .any(|pending| pending.deferred_job.is_some()));
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());

        // The next boundary lands nothing twice; its committed save
        // acknowledges both, once.
        super::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert_eq!(count(&messages, "Mail for the run."), 1);
        assert_eq!(count(&messages, "native race result"), 1);
        super::persist_subchat_progress(&ccx, &config, &progress, &messages)
            .await
            .unwrap();
        assert!(!app
            .agents
            .pending_deliveries(&agent.agent_id)
            .await
            .iter()
            .any(|pending| pending.id == mail_id));
        assert!(session
            .lock()
            .await
            .pending_deliveries
            .iter()
            .all(|pending| pending.deferred_job.is_none()));
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .is_none());
        session.lock().await.release_runner(&lease);
    }

    #[tokio::test]
    async fn a_released_runner_hands_its_chat_queue_back_and_wakes_its_turn() {
        runner_hands_its_chat_queue_back("released-runner-wake", false).await;
    }

    #[tokio::test]
    async fn a_cancelled_runner_hands_its_chat_queue_back_and_wakes_its_turn() {
        runner_hands_its_chat_queue_back("cancelled-runner-wake", true).await;
    }

    /// A user's message accepted while a stateful runner of no background agent
    /// owns its chat waits in the chat's queue, and gets its turn once the runner
    /// lets the chat go: when its run ends, or when the run is cancelled mid-step
    /// and its lease is dropped with it.
    async fn runner_hands_its_chat_queue_back(chat_id: &str, cancel: bool) {
        let ccx = abort_test_ccx().await;
        let workspace = tempfile::tempdir().unwrap();
        let gcx = ccx.lock().await.global_context.clone();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 32_768,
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
        let app = ccx.lock().await.app.clone();
        // A stateful runner of no background agent: a tool's own chat.
        let mut config = test_subchat_config();
        config.stateful = true;
        config.n_ctx = 32_768;
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::for_new_chat(
            &gcx,
        ));
        config.chat_id = Some(chat_id.into());
        config.title = Some("Released".into());
        config.max_steps = 2;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        super::install_model_fixture_replies(
            chat_id,
            vec![Ok(super::ChoiceFinal {
                content: "done".into(),
                finish_reason: Some("stop".into()),
                usage: Some(crate::call_validation::ChatUsage {
                    total_tokens: 1,
                    completion_tokens: 1,
                    ..Default::default()
                }),
                ..Default::default()
            })],
            None,
            Some(gate.clone()),
        );
        let run = tokio::spawn(super::run_subchat_with_lease(
            gcx.clone(),
            vec![ChatMessage::new("user".into(), "work".into())],
            config,
            None,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while super::model_fixture_requests(chat_id).is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the runner reached its model call");
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get(chat_id)
            .cloned()
            .unwrap();
        assert!(session.lock().await.has_runner_lease());
        // A user's message is accepted while the runner owns the chat: it waits
        // in the chat's queue.
        let outcome = crate::chat::delivery::deliver_to_chat(
            app.clone(),
            chat_id,
            refact_chat_api::PendingDelivery::new(
                vec![ChatMessage::new(
                    "user".into(),
                    "Answer this after the run.".into(),
                )],
                refact_chat_api::PushMode::Append,
                "user",
                true,
            ),
        )
        .await
        .unwrap();
        assert_eq!(outcome, refact_chat_api::DeliveryOutcome::Queued);
        if cancel {
            // Cancelled mid-step: the run's lease is dropped with it.
            run.abort();
            let ended = tokio::time::timeout(std::time::Duration::from_secs(30), run)
                .await
                .expect("the run was dropped");
            assert!(matches!(ended, Err(error) if error.is_cancelled()));
        } else {
            gate.add_permits(1);
            tokio::time::timeout(std::time::Duration::from_secs(30), run)
                .await
                .expect("the run ended")
                .unwrap()
                .unwrap();
        }
        super::remove_model_fixture(chat_id);
        // Released, the chat takes its queue as an idle chat does, and the
        // delivery's wake starts its turn.
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                {
                    let live = session.lock().await;
                    let landed = live.messages.iter().any(|message| {
                        message.content.content_text_only() == "Answer this after the run."
                    });
                    if landed
                        && live.pending_deliveries.is_empty()
                        && live.delivery_wake_sources.is_empty()
                    {
                        return;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the released chat landed the delivery and its turn took the wake");
    }

    #[tokio::test]
    async fn a_goal_wait_settled_under_an_executing_runner_reaches_it_once_and_keeps_its_custody() {
        let ccx = abort_test_ccx().await;
        let workspace = tempfile::tempdir().unwrap();
        let chat_id = "runner-owned-goal-wait";
        let gcx = ccx.lock().await.global_context.clone();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        ccx.lock().await.chat_id = chat_id.into();
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 32_768,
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
        let app = ccx.lock().await.app.clone();
        // A background child whose goal waits on a build while its run executes.
        let (agent, _, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "goal-wait-parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "subagent".into(),
                title: "goal wait".into(),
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
            .mark_running(&agent.agent_id, chat_id.into())
            .await
            .unwrap();
        let mut config = test_subchat_config();
        config.stateful = true;
        config.n_ctx = 32_768;
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::for_new_chat(
            &gcx,
        ));
        config.background_agent_id = Some(agent.agent_id.clone());
        config.chat_id = Some(chat_id.into());
        config.title = Some("Goal wait".into());
        config.max_steps = 4;
        let subject = crate::chat::types::GoalWaitSubject::Process {
            process_id: "late-build".into(),
        };
        let mut session = crate::chat::types::ChatSession::new(chat_id.into());
        session.thread = super::stateful_thread_from_config(chat_id, &config);
        session.install_goal("agent", "ship it", true, Default::default());
        assert!(
            session.goal_begin_wait(crate::chat::types::GoalWait::new(subject.clone(), None), 1)
        );
        config.runner_lease_token = Some(
            session
                .claim_runner(
                    "goal-wait-runner".into(),
                    Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )
                .unwrap(),
        );
        let mut initial = session.messages.clone();
        initial.push(ChatMessage::new("user".into(), "work".into()));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), Arc::new(tokio::sync::Mutex::new(session)));
        {
            let mut ccx = ccx.lock().await;
            ccx.background_agent_id = Some(agent.agent_id.clone());
            ccx.runner_delivery_lease = config.runner_lease_token.clone();
        }
        let usage = || crate::call_validation::ChatUsage {
            total_tokens: 1,
            completion_tokens: 1,
            ..Default::default()
        };
        let call = |turn: usize| {
            Ok(super::ChoiceFinal {
                tool_calls_raw: vec![
                    serde_json::json!({"id":format!("call-{turn}"),"type":"function","function":{"name":"cat","arguments":"{}"}}),
                ],
                finish_reason: Some("stop".into()),
                usage: Some(usage()),
                ..Default::default()
            })
        };
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        super::install_model_fixture_replies(
            chat_id,
            vec![
                call(0),
                call(1),
                Ok(super::ChoiceFinal {
                    content: "done".into(),
                    finish_reason: Some("stop".into()),
                    usage: Some(usage()),
                    ..Default::default()
                }),
            ],
            None,
            Some(gate.clone()),
        );
        let run = {
            let (ccx, config) = (ccx.clone(), config.clone());
            tokio::spawn(async move {
                let mut usage = crate::call_validation::ChatUsage::default();
                let progress = new_subchat_progress(Vec::new());
                super::run_subchat_loop(
                    ccx,
                    &config,
                    initial,
                    &ToolsPolicy::None,
                    &mut usage,
                    &progress,
                )
                .await
            })
        };
        gate.add_permits(1);
        // The runner took its first step and waits for its second reply.
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while super::model_fixture_requests(chat_id).len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the runner reached its second model call");
        // The build the goal waits on finishes now.
        assert!(
            crate::chat::goal_wait::settle_goal_wait(
                app.clone(),
                chat_id,
                &subject,
                crate::chat::types::GoalWaitResume::Settled,
            )
            .await
        );
        gate.add_permits(2);
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), run)
            .await
            .expect("the run ended")
            .unwrap();
        let requests = super::model_fixture_requests(chat_id);
        super::remove_model_fixture(chat_id);
        let (messages, aborted) =
            result.expect("an engine update under the runner does not break its custody");
        assert!(!aborted);
        let settled = |messages: &[ChatMessage]| {
            messages
                .iter()
                .filter(|message| {
                    message
                        .content
                        .content_text_only()
                        .contains("Goal pursuit resumed")
                })
                .count()
        };
        assert_eq!(requests.len(), 3);
        assert_eq!(settled(&requests[2].messages), 1);
        assert_eq!(settled(&messages), 1);
        assert_eq!(messages.last().unwrap().content.content_text_only(), "done");
    }

    #[tokio::test]
    async fn ordinary_background_runner_continues_past_its_legacy_step_metadata() {
        verify_unlimited_runner(false).await;
    }

    #[tokio::test]
    async fn configured_runner_continues_past_its_legacy_step_metadata() {
        verify_unlimited_runner(true).await;
    }

    async fn verify_unlimited_runner(configured: bool) {
        let ccx = abort_test_ccx().await;
        let context_window = 32_768;
        let workspace = tempfile::tempdir().unwrap();
        let chat_id = if configured {
            "configured-unlimited-loop"
        } else {
            "ordinary-unlimited-loop"
        };
        let gcx = ccx.lock().await.global_context.clone();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        ccx.lock().await.chat_id = chat_id.into();
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: context_window,
                    ..Default::default()
                },
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await;
        }
        let mut config = test_subchat_config();
        config.stateful = true;
        config.n_ctx = context_window;
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::for_new_chat(
            &gcx,
        ));
        config.unlimited_configured_steps = configured;
        if configured {
            config.tool_name = "configured_regression".into();
        }
        config.background_agent_id = Some("ordinary-child".into());
        config.parent_tool_call_id = Some("launch-call".into());
        config.chat_id = Some(chat_id.into());
        config.title = Some("Unlimited regression".into());
        config.max_steps = 1;
        let app = ccx.lock().await.app.clone();
        let mut session = crate::chat::types::ChatSession::new(chat_id.into());
        session.thread = super::stateful_thread_from_config(chat_id, &config);
        config.runner_lease_token = Some(
            session
                .claim_runner(
                    "regression-runner".into(),
                    Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )
                .unwrap(),
        );
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), Arc::new(tokio::sync::Mutex::new(session)));
        let mut fixture = super::SubchatModelFixture::default();
        for turn in 0..3 {
            fixture.responses.push_back(Ok(super::ChoiceFinal {
                content: if turn == 2 { "done".into() } else { String::new() },
                tool_calls_raw: if turn == 2 { vec![] } else { vec![serde_json::json!({"id":format!("call-{turn}"),"type":"function","function":{"name":"cat","arguments":"{}"}})] },
                finish_reason: Some("stop".into()),
                usage: Some(crate::call_validation::ChatUsage { total_tokens: 1, completion_tokens: 1, ..Default::default() }),
                ..Default::default()
            }));
        }
        super::insert_model_fixture(chat_id, fixture);
        let mut usage = crate::call_validation::ChatUsage::default();
        let progress = new_subchat_progress(Vec::new());
        let result = super::run_subchat_loop(
            ccx,
            &config,
            vec![ChatMessage::new("user".into(), "work".into())],
            &ToolsPolicy::None,
            &mut usage,
            &progress,
        )
        .await;
        let fixture = super::take_model_fixture(&chat_id).expect("fixture installed");
        let (messages, aborted) = result.unwrap();
        assert!(!aborted);
        assert_eq!(fixture.requests.len(), 3);
        assert_eq!(messages.last().unwrap().content.content_text_only(), "done");
        assert!(!messages.iter().any(|message| message
            .extra
            .get("event")
            .and_then(|event| event.get("source"))
            .and_then(serde_json::Value::as_str)
            == Some(crate::agents::push::NOTICE_CAP_STOP)));
    }

    #[tokio::test]
    async fn stateful_runner_compacts_proactively_only_above_the_child_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // An unknown model window compacts at the default share of the request
        // fallback, not of the raw 1M cap, as request preparation budgets it.
        for (reported, compacts, model_window) in [
            (70_000usize, true, 100_000usize),
            (50_000, false, 100_000),
            (25_000, true, 0),
        ] {
            let ccx = abort_test_ccx().await;
            let chat_id = format!("proactive-subchat-{reported}");
            let gcx = ccx.lock().await.global_context.clone();
            ccx.lock().await.chat_id = chat_id.clone();
            let workspace = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(workspace.path()).unwrap();
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            crate::yaml_configs::customization_registry::tests::commit_project_registry(
                &gcx, &root,
            )
            .await;
            *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let rebuilds = Arc::new(AtomicU64::new(0));
            let server = {
                let rebuilds = rebuilds.clone();
                tokio::spawn(async move {
                    loop {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        rebuilds.fetch_add(1, Ordering::SeqCst);
                        let mut request = Vec::new();
                        let mut chunk = [0; 4096];
                        loop {
                            let n = socket.read(&mut chunk).await.unwrap();
                            assert_ne!(n, 0);
                            request.extend_from_slice(&chunk[..n]);
                            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                                let headers = std::str::from_utf8(&request[..end]).unwrap();
                                let length = headers
                                    .lines()
                                    .find_map(|line| {
                                        let (name, value) = line.split_once(':')?;
                                        name.eq_ignore_ascii_case("content-length")
                                            .then(|| value.trim().parse::<usize>().unwrap())
                                    })
                                    .unwrap();
                                if request.len() >= end + 4 + length {
                                    break;
                                }
                            }
                        }
                        let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":"<summary>Earlier work reviewed.</summary><handoff_message>Finish the task.</handoff_message>"},"finish_reason":null}]});
                        let body = format!("data: {delta}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
                        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
                    }
                })
            };
            let mut caps = CodeAssistantCaps::default();
            caps.chat_models.insert(
                "model".into(),
                Arc::new(ChatModelRecord {
                    base: BaseModelRecord {
                        id: "model".into(),
                        tokenizer: "fake".into(),
                        n_ctx: model_window,
                        endpoint: format!("http://{address}/v1/chat/completions"),
                        ..Default::default()
                    },
                    supports_tools: true,
                    supports_agent: true,
                    ..Default::default()
                }),
            );
            install_caps(gcx.clone(), caps).await;
            let mut config = test_subchat_config();
            config.stateful = true;
            config.n_ctx = model_window;
            config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Project(root));
            config.background_agent_id = Some("proactive-child".into());
            config.parent_tool_call_id = Some("launch-call".into());
            config.chat_id = Some(chat_id.clone());
            config.max_steps = 1;
            let app = ccx.lock().await.app.clone();
            let mut session = crate::chat::types::ChatSession::new(chat_id.clone());
            session.thread = super::stateful_thread_from_config(&chat_id, &config);
            if model_window > 0 {
                assert_eq!(session.thread.auto_compression_cap, Some(60_000));
            } else {
                session.thread.auto_compression_cap = None;
                session.thread.auto_compression_cap_pending = false;
                session.thread.context_tokens_cap = Some(1_000_000);
            }
            config.runner_lease_token = Some(
                session
                    .claim_runner("proactive-runner".into(), Arc::new(AtomicBool::new(false)))
                    .unwrap(),
            );
            app.chat
                .sessions
                .write()
                .await
                .insert(chat_id.clone(), Arc::new(tokio::sync::Mutex::new(session)));
            let mut fixture = super::SubchatModelFixture::default();
            fixture.responses.push_back(Ok(super::ChoiceFinal {
                content: "done".into(),
                finish_reason: Some("stop".into()),
                usage: Some(crate::call_validation::ChatUsage {
                    total_tokens: 1,
                    completion_tokens: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }));
            super::insert_model_fixture(&chat_id, fixture);
            let mut earlier = ChatMessage::new("assistant".into(), "Reviewed the parser.".into());
            earlier.usage = Some(crate::call_validation::ChatUsage {
                prompt_tokens: reported,
                completion_tokens: 0,
                total_tokens: reported,
                ..Default::default()
            });
            let mut usage = crate::call_validation::ChatUsage::default();
            let progress = new_subchat_progress(Vec::new());
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                super::run_subchat_loop(
                    ccx,
                    &config,
                    vec![
                        ChatMessage::new("user".into(), "Inspect the parser".into()),
                        earlier,
                        ChatMessage::new("user".into(), "Continue".into()),
                    ],
                    &ToolsPolicy::None,
                    &mut usage,
                    &progress,
                ),
            )
            .await
            .expect("runner timeout");
            server.abort();
            let fixture = super::take_model_fixture(&chat_id).expect("fixture installed");
            let (messages, aborted) = result.unwrap();
            assert!(!aborted);
            assert_eq!(fixture.requests.len(), 1, "{reported}");
            assert_eq!(messages.last().unwrap().content.content_text_only(), "done");
            let sent: Vec<_> = fixture.requests[0]
                .messages
                .iter()
                .map(|m| (m.role.clone(), m.content.content_text_only()))
                .collect();
            assert_eq!(
                sent.last(),
                Some(&("user".to_string(), "Continue".to_string())),
                "{reported}: the child's next request ends with its unanswered input"
            );
            assert_eq!(
                sent.iter().any(|(_, text)| text == "Reviewed the parser."),
                !compacts,
                "{reported}: compaction replaces the answered history in the next request"
            );
            let triggers: Vec<_> = messages
                .iter()
                .filter(|m| m.role == refact_core::active_context::COMPRESSION_REPORT_KEY)
                .map(|m| serde_json::to_string(&m.extra).unwrap())
                .collect();
            if compacts {
                assert_eq!(triggers.len(), 1, "{reported}");
                assert_eq!(
                    messages[messages.len() - 2].role,
                    refact_core::active_context::COMPRESSION_REPORT_KEY,
                    "the reply follows the report directly"
                );
                let active = refact_core::active_context::active_context(&messages)
                    .unwrap()
                    .messages;
                let carried = &active[active.len() - 2];
                assert_eq!(
                    (
                        carried.role.as_str(),
                        carried.content.content_text_only().as_str()
                    ),
                    ("user", "Continue"),
                    "unanswered input is carried verbatim inside the rebuilt context"
                );
                assert!(
                    triggers[0].contains("subchat_auto_compression"),
                    "{}",
                    triggers[0]
                );
                assert_eq!(rebuilds.load(Ordering::SeqCst), 1);
            } else {
                assert!(triggers.is_empty(), "{reported}: {triggers:?}");
                assert_eq!(rebuilds.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[tokio::test]
    async fn runner_window_refresh_normalizes_unknown_model_windows() {
        let ccx = abort_test_ccx().await;
        let chat_id = "unknown-window-refresh".to_string();
        let gcx = ccx.lock().await.global_context.clone();
        ccx.lock().await.chat_id = chat_id.clone();
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models
            .insert("model".into(), chat_model_record("model", 0, ""));
        install_caps(gcx.clone(), caps).await;
        let fallback = crate::chat::config::tokens().default_n_ctx;
        let mut config = test_subchat_config();
        config.stateful = true;
        config.chat_id = Some(chat_id.clone());
        let app = ccx.lock().await.app.clone();
        let mut session = crate::chat::types::ChatSession::new(chat_id.clone());
        session.thread = super::stateful_thread_from_config(&chat_id, &config);
        config.runner_lease_token = Some(
            session
                .claim_runner("window-runner".into(), Arc::new(AtomicBool::new(false)))
                .unwrap(),
        );
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        for (live_cap, expected) in [
            (None, fallback),
            (Some(1_000_000), fallback),
            (Some(10_000), 10_000),
        ] {
            session.lock().await.thread.context_tokens_cap = live_cap;
            ccx.lock().await.n_ctx = 7_777;
            super::refresh_live_context_window(&ccx, &config).await;
            assert_eq!(ccx.lock().await.n_ctx, expected, "{live_cap:?}");
        }
    }

    #[tokio::test]
    async fn public_runner_requests_use_live_persisted_settings_not_launch_snapshot() {
        let ccx = abort_test_ccx().await;
        let chat_id = "public-live-sampling";
        let (app, gcx) = {
            let mut context = ccx.lock().await;
            context.chat_id = chat_id.into();
            context.background_agent_id = Some("public-live-agent".into());
            (context.app.clone(), context.global_context.clone())
        };
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 32_768,
                    ..Default::default()
                },
                supports_tools: true,
                supports_temperature: true,
                supports_parallel_tools: true,
                reasoning_effort_options: Some(vec!["minimal".into(), "high".into()]),
                ..Default::default()
            }),
        );
        install_caps(gcx.clone(), caps).await;
        let mut config = test_subchat_config();
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::for_new_chat(
            &gcx,
        ));
        config.chat_id = Some(chat_id.into());
        config.background_agent_id = Some("public-live-agent".into());
        config.parent_inherited_launch = Some(ThreadParams {
            temperature: Some(0.1),
            max_tokens: Some(100),
            ..Default::default()
        });
        app.agent_executions
            .remember_config("public-live-agent", config.clone());
        let session = Arc::new(tokio::sync::Mutex::new(
            crate::chat::types::ChatSession::new(chat_id.into()),
        ));
        {
            let mut session = session.lock().await;
            session.work_project_root = Some(dunce::canonicalize(workspace.path()).unwrap());
            session.thread = stateful_thread_from_config(chat_id, &config);
            session.thread.temperature = Some(0.8);
            session.thread.frequency_penalty = Some(-0.25);
            session.thread.max_tokens = Some(700);
            session.thread.reasoning_effort = Some("minimal".into());
            session.thread.parallel_tool_calls = Some(true);
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let mut fixture = super::SubchatModelFixture::default();
        for _ in 0..2 {
            fixture.responses.push_back(Ok(super::ChoiceFinal {
                content: "done".into(),
                finish_reason: Some("stop".into()),
                ..Default::default()
            }));
        }
        super::insert_model_fixture(chat_id, fixture);
        for max_tokens in [700, 900] {
            session.lock().await.thread.max_tokens = Some(max_tokens);
            super::subchat_stream(
                ccx.clone(),
                "model",
                "agent",
                vec![
                    ChatMessage::new("system".into(), "PARENT".into()),
                    ChatMessage::new("user".into(), "task".into()),
                ],
                vec![],
                false,
                Some(0.1),
                100,
                None,
                CacheControl::Ephemeral,
                false,
                None,
                true,
            )
            .await
            .unwrap();
        }
        let fixture = super::take_model_fixture(chat_id).unwrap();
        assert_eq!(fixture.requests.len(), 2);
        for (request, limit) in fixture.requests.iter().zip([700, 900]) {
            assert_eq!(request.params.temperature, Some(0.8));
            assert_eq!(request.params.frequency_penalty, Some(-0.25));
            assert_eq!(request.params.max_tokens, limit);
            assert_eq!(request.reasoning.to_openai_effort(), Some("minimal"));
        }
    }

    #[tokio::test]
    async fn public_runner_request_keeps_one_live_snapshot_across_param_changes() {
        let ccx = abort_test_ccx().await;
        let chat_id = "public-live-snapshot";
        let (app, gcx) = {
            let mut context = ccx.lock().await;
            context.chat_id = chat_id.into();
            context.background_agent_id = Some("public-snapshot-agent".into());
            (context.app.clone(), context.global_context.clone())
        };
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 4096,
                    ..Default::default()
                },
                supports_tools: true,
                supports_temperature: true,
                supports_parallel_tools: true,
                reasoning_effort_options: Some(vec!["minimal".into(), "high".into()]),
                ..Default::default()
            }),
        );
        for (id, n_ctx) in [("new-model", 65_536), ("later-model", 131_072)] {
            let mut model = (*caps.chat_models["model"]).clone();
            model.base.id = id.into();
            model.base.n_ctx = n_ctx;
            caps.chat_models.insert(id.into(), Arc::new(model));
        }
        install_caps(gcx.clone(), caps).await;
        let mut config = test_subchat_config();
        config.stateful = true;
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::for_new_chat(
            &gcx,
        ));
        config.runner_lease_token = Some("snapshot-runner".into());
        config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
        config.chat_id = Some(chat_id.into());
        config.background_agent_id = Some("public-snapshot-agent".into());
        config.parent_inherited_launch = Some(ThreadParams {
            temperature: Some(0.1),
            max_tokens: Some(100),
            ..Default::default()
        });
        app.agent_executions
            .remember_config("public-snapshot-agent", config.clone());
        let session = Arc::new(tokio::sync::Mutex::new(
            crate::chat::types::ChatSession::new(chat_id.into()),
        ));
        {
            let mut session = session.lock().await;
            session.work_project_root = Some(dunce::canonicalize(workspace.path()).unwrap());
            session.thread = stateful_thread_from_config(chat_id, &config);
            session
                .claim_runner(
                    config.runner_lease_token.clone().unwrap(),
                    config.abort_flag.clone().unwrap(),
                )
                .unwrap();
            session.thread.model = "new-model".into();
            session.thread.context_tokens_cap = Some(32_768);
            session.thread.temperature = Some(0.8);
            session.thread.frequency_penalty = Some(-0.25);
            session.thread.max_tokens = Some(700);
            session.thread.reasoning_effort = Some("minimal".into());
            session.thread.parallel_tool_calls = Some(true);
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let mut fixture = super::SubchatModelFixture::default();
        for _ in 0..2 {
            fixture.responses.push_back(Ok(super::ChoiceFinal {
                content: "done".into(),
                finish_reason: Some("stop".into()),
                ..Default::default()
            }));
        }
        super::insert_model_fixture(chat_id, fixture);
        let mut messages = vec![
            ChatMessage::new("system".into(), "PARENT".into()),
            ChatMessage::new("user".into(), "task".into()),
        ];
        super::runner_model_turn(ccx.clone(), &config, &mut messages, Some(vec![]), false)
            .await
            .unwrap();
        let snapshot_taken = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        super::AFTER_RUNNER_THREAD_SNAPSHOT
            .scope(
                std::cell::RefCell::new(Some((snapshot_taken.clone(), resume.clone()))),
                async {
                    let turn = super::runner_model_turn(
                        ccx.clone(),
                        &config,
                        &mut messages,
                        Some(vec![]),
                        false,
                    );
                    let change = async {
                        snapshot_taken.notified().await;
                        let mut session = session.lock().await;
                        session.thread.model = "later-model".into();
                        session.thread.temperature = Some(0.2);
                        session.thread.max_tokens = Some(900);
                        session.thread.context_tokens_cap = Some(16_384);
                        session.thread.parallel_tool_calls = Some(false);
                        session.thread.recovery_policy =
                            Some(refact_core::recovery::RecoveryPolicyOverrides {
                                total_timeout_ms: Some(0),
                                ..Default::default()
                            });
                        resume.notify_one();
                    };
                    let (result, ()) = tokio::join!(turn, change);
                    result.unwrap();
                },
            )
            .await;
        assert_eq!(ccx.lock().await.n_ctx, 32_768);
        let fixture = super::take_model_fixture(chat_id).unwrap();
        assert_eq!(fixture.requests.len(), 2);
        for request in &fixture.requests {
            assert_eq!(request.model_id, "new-model");
            assert!(request.parallel_tool_calls);
            assert_eq!(request.params.temperature, Some(0.8));
            assert_eq!(request.params.frequency_penalty, Some(-0.25));
            assert_eq!(request.params.max_tokens, 700);
            assert_eq!(request.reasoning.to_openai_effort(), Some("minimal"));
        }
    }

    #[tokio::test]
    async fn subchat_attempt_errors_are_durable_and_bare_errors_never_reach_provider() {
        let ccx = abort_test_ccx().await;
        ccx.lock().await.chat_id = "subchat-error-attempts".into();
        let workspace = tempfile::tempdir().unwrap();
        let (gcx, chat_id) = {
            let context = ccx.lock().await;
            (context.global_context.clone(), context.chat_id.clone())
        };
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let mut config = test_subchat_config();
        config.stateful = false;
        config.chat_id = Some(chat_id.clone());
        let original = vec![ChatMessage::new("user".into(), "work".into())];
        let progress = new_subchat_progress(original.clone());
        let mut messages = original;
        super::SUBCHAT_ERROR_CONTEXT
            .scope(
                (
                    config.clone(),
                    progress.clone(),
                    config
                        .chat_id
                        .clone()
                        .unwrap_or_else(|| "subchat-error-attempts".into()),
                ),
                async {
                    super::record_subchat_attempt_error(&ccx, &mut messages, "first failure")
                        .await
                        .unwrap();
                    super::record_subchat_attempt_error(&ccx, &mut messages, "first failure")
                        .await
                        .unwrap();
                    super::record_subchat_attempt_error(&ccx, &mut messages, "final failure")
                        .await
                        .unwrap();
                },
            )
            .await;
        save_failed_subchat_trajectory(gcx.clone(), &chat_id, &config, &progress, "final failure")
            .await;
        wait_subchat_trace(&progress, true).await;
        let saved = crate::chat::trajectories::load_trajectory_for_chat(gcx, &chat_id)
            .await
            .unwrap();
        let errors = saved
            .messages
            .iter()
            .filter(|message| message.role == ERROR_ROLE)
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 2);
        assert_eq!(
            errors[0].extra.get("repeat_count"),
            Some(&serde_json::json!(2))
        );
        assert_eq!(errors[1].content.content_text_only(), "final failure");
        let app = ccx.lock().await.app.clone();
        *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 4096,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await;
        }
        super::install_model_fixture(
            &chat_id,
            vec![super::ChoiceFinal {
                content: "done".into(),
                ..Default::default()
            }],
            None,
        );
        messages.push(ChatMessage::new("error".into(), "bare diagnostic".into()));
        super::subchat_stream(
            ccx.clone(),
            "model",
            "agent",
            messages,
            vec![],
            false,
            None,
            128,
            None,
            crate::llm::params::CacheControl::Off,
            false,
            None,
            false,
        )
        .await
        .unwrap();
        let fixture = super::take_model_fixture(&chat_id).unwrap();
        assert_eq!(fixture.requests.len(), 1);
        assert!(fixture.requests[0]
            .messages
            .iter()
            .all(|message| message.role != ERROR_ROLE));
        super::install_model_fixture_replies(
            &chat_id,
            vec![Err("invalid API key".into())],
            None,
            None,
        );
        let failed = super::SUBCHAT_ERROR_CONTEXT
            .scope(
                (
                    config.clone(),
                    progress.clone(),
                    config
                        .chat_id
                        .clone()
                        .unwrap_or_else(|| "subchat-error-attempts".into()),
                ),
                super::subchat_stream(
                    ccx,
                    "model",
                    "agent",
                    super::take_subchat_progress(&progress),
                    vec![],
                    false,
                    None,
                    128,
                    None,
                    crate::llm::params::CacheControl::Off,
                    false,
                    None,
                    false,
                ),
            )
            .await;
        assert!(failed.is_err());
        assert_eq!(
            super::take_subchat_progress(&progress).last().unwrap().role,
            "error"
        );
        assert!(super::take_subchat_progress(&progress)
            .last()
            .unwrap()
            .content
            .content_text_only()
            .contains("invalid API key"));
        super::take_model_fixture(&chat_id);
    }

    #[tokio::test]
    async fn runner_output_limit_recovery_changes_requests_and_resets_each_turn() {
        let ccx = abort_test_ccx().await;
        ccx.lock().await.chat_id = "subchat-output-limit-recovery".into();
        let (app, gcx, chat_id) = {
            let context = ccx.lock().await;
            (
                context.app.clone(),
                context.global_context.clone(),
                context.chat_id.clone(),
            )
        };
        let mut max_request = crate::llm::LlmRequest::new("model".into(), vec![]);
        max_request.reasoning = crate::llm::ReasoningIntent::Max;
        let max_model = crate::caps::ChatModelRecord {
            reasoning_effort_options: Some(vec!["xhigh".into(), "high".into()]),
            ..Default::default()
        };
        super::recover_subchat_output_limit(&mut max_request, &max_model);
        assert_eq!(max_request.reasoning.to_openai_effort(), Some("high"));
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 4096,
                    ..Default::default()
                },
                reasoning_effort_options: Some(vec!["low".into(), "medium".into(), "high".into()]),
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await;
        }
        let mut config = test_subchat_config();
        config.max_steps = 3;
        config.reasoning_effort = Some(crate::call_validation::ReasoningEffort::High);
        let mut fixture = super::SubchatModelFixture::default();
        for turn in 0..3 {
            for _ in 0..2 {
                fixture.responses.push_back(Ok(super::ChoiceFinal {
                    finish_reason: Some("max_tokens".into()),
                    usage: Some(crate::call_validation::ChatUsage {
                        total_tokens: 10,
                        completion_tokens: 10,
                        ..Default::default()
                    }),
                    ..Default::default()
                }));
            }
            fixture.responses.push_back(Ok(super::ChoiceFinal {
                content: if turn == 2 { "done".into() } else { String::new() },
                tool_calls_raw: if turn == 2 { vec![] } else { vec![serde_json::json!({"id":format!("call-{turn}"),"type":"function","function":{"name":"cat","arguments":"{}"}})] },
                finish_reason: Some("stop".into()),
                usage: Some(crate::call_validation::ChatUsage { total_tokens: 1, completion_tokens: 1, ..Default::default() }),
                ..Default::default()
            }));
        }
        super::insert_model_fixture(&chat_id, fixture);
        let mut usage = crate::call_validation::ChatUsage::default();
        let progress = new_subchat_progress(Vec::new());
        let result = super::run_subchat_loop(
            ccx,
            &config,
            vec![ChatMessage::new("user".into(), "work".into())],
            &ToolsPolicy::None,
            &mut usage,
            &progress,
        )
        .await;
        let fixture = super::take_model_fixture(&chat_id).expect("fixture installed");
        let (messages, aborted) = result.unwrap();
        wait_subchat_trace(&progress, false).await;
        assert!(!aborted);
        assert_eq!(messages.last().unwrap().content.content_text_only(), "done");
        assert!(messages.iter().all(|message| {
            message.tool_call_id != crate::chat::prompts::TOOL_AVAILABILITY_MARKER
        }));
        let errors = messages
            .iter()
            .filter(|message| message.role == ERROR_ROLE)
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 3);
        assert!(errors
            .iter()
            .all(|message| message.extra.get("repeat_count") == Some(&serde_json::json!(2))));
        assert!(fixture.requests.iter().all(|request| request
            .messages
            .iter()
            .all(|message| message.role != ERROR_ROLE)));
        assert_eq!(
            usage.total_tokens, 63,
            "discarded output-limit usage must be retained"
        );
        assert_eq!(
            fixture.requests.len(),
            9,
            "every turn needs a fresh recovery allowance"
        );
        for turn in 0..3 {
            let original = &fixture.requests[turn * 3];
            let retry = &fixture.requests[turn * 3 + 1];
            assert_eq!(original.reasoning, crate::llm::ReasoningIntent::High);
            assert_eq!(retry.reasoning, crate::llm::ReasoningIntent::Medium);
            assert_eq!(
                retry
                    .messages
                    .iter()
                    .filter(|message| message.role == "cd_instruction"
                        && message.tool_call_id == "length_stop_continue")
                    .count(),
                1
            );
            assert!(retry
                .messages
                .last()
                .unwrap()
                .content
                .content_text_only()
                .contains("smaller calls"));
        }
        assert!(!messages
            .iter()
            .any(|message| message.tool_call_id == "length_stop_continue"));
    }

    fn aborted_config(soft_abort: bool) -> SubchatConfig {
        let mut config = test_subchat_config();
        config.abort_flag = Some(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        config.soft_abort = soft_abort;
        config
    }

    #[test]
    fn abort_error_detection_matches_stream_and_loop_variants() {
        assert!(super::is_abort_error("Aborted"));
        assert!(super::is_abort_error("aborted"));
        assert!(!super::is_abort_error("aborted by user"));
        assert!(!super::is_abort_error("context length exceeded"));
    }

    #[tokio::test]
    async fn soft_abort_returns_accumulated_messages_with_aborted_flag() {
        let ccx = abort_test_ccx().await;
        let config = aborted_config(true);
        let messages = vec![ChatMessage::new("user".to_string(), "hi".to_string())];
        let mut usage = crate::call_validation::ChatUsage::default();
        let progress = new_subchat_progress(Vec::new());
        let result = super::run_subchat_loop(
            ccx,
            &config,
            messages,
            &ToolsPolicy::None,
            &mut usage,
            &progress,
        )
        .await;
        let (out, aborted) = result.expect("soft abort must return Ok");
        assert!(aborted);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, "user");
        assert_eq!(out[0].content.content_text_only(), "hi");
    }

    #[tokio::test]
    async fn hard_abort_still_returns_aborted_error() {
        let ccx = abort_test_ccx().await;
        let config = aborted_config(false);
        let messages = vec![ChatMessage::new("user".to_string(), "hi".to_string())];
        let mut usage = crate::call_validation::ChatUsage::default();
        let progress = new_subchat_progress(Vec::new());
        let result = super::run_subchat_loop(
            ccx,
            &config,
            messages,
            &ToolsPolicy::None,
            &mut usage,
            &progress,
        )
        .await;
        assert_eq!(result.err(), Some("Aborted".to_string()));
    }

    #[tokio::test]
    async fn wrap_up_soft_abort_returns_accumulated_messages() {
        let ccx = abort_test_ccx().await;
        let config = aborted_config(true);
        let wrap_up = super::WrapUpConfig {
            depth: 1,
            tokens_cnt: 1000,
            prompt: "wrap up".to_string(),
        };
        let messages = vec![ChatMessage::new("user".to_string(), "hi".to_string())];
        let mut usage = crate::call_validation::ChatUsage::default();
        let progress = new_subchat_progress(Vec::new());
        let result = super::run_subchat_with_wrap_up(
            ccx,
            &config,
            messages,
            &ToolsPolicy::None,
            &wrap_up,
            &mut usage,
            &progress,
        )
        .await;
        let (out, aborted) = result.expect("soft abort must return Ok");
        assert!(aborted);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content.content_text_only(), "hi");
    }

    #[tokio::test]
    async fn wrap_up_hard_abort_still_returns_aborted_error() {
        let ccx = abort_test_ccx().await;
        let config = aborted_config(false);
        let wrap_up = super::WrapUpConfig {
            depth: 1,
            tokens_cnt: 1000,
            prompt: "wrap up".to_string(),
        };
        let messages = vec![ChatMessage::new("user".to_string(), "hi".to_string())];
        let mut usage = crate::call_validation::ChatUsage::default();
        let progress = new_subchat_progress(Vec::new());
        let result = super::run_subchat_with_wrap_up(
            ccx,
            &config,
            messages,
            &ToolsPolicy::None,
            &wrap_up,
            &mut usage,
            &progress,
        )
        .await;
        assert_eq!(result.err(), Some("Aborted".to_string()));
    }

    /// Real registry runtime bound to a loop context: the loop parks on the
    /// agent's own pause gate and observes the agent's own abort flag.
    async fn paused_agent_loop(
        app: &crate::app_state::AppState,
        tools_policy: ToolsPolicy,
    ) -> (
        String,
        Arc<crate::agents::registry::PauseGate>,
        tokio::sync::mpsc::UnboundedReceiver<SubchatProgress>,
        tokio::task::JoinHandle<Result<(Vec<ChatMessage>, bool), String>>,
    ) {
        let (record, abort_flag, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "paused".into(),
                prompt: "prompt".into(),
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
        let gate = app.agents.pause_gate(&record.agent_id).await.unwrap();
        app.agents.request_pause(&record.agent_id).await.unwrap();
        let mut ccx = crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            app.clone(),
            4096,
            1,
            false,
            vec![],
            format!("subchat-{}", record.agent_id),
            None,
            "model".to_string(),
            None,
            None,
        )
        .await;
        ccx.background_agent_id = Some(record.agent_id.clone());
        let ccx = Arc::new(tokio::sync::Mutex::new(ccx));
        let (progress_tx, progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut config = test_subchat_config();
        config.abort_flag = Some(abort_flag);
        config.background_agent_id = Some(record.agent_id.clone());
        config.max_steps = 3;
        config.tools = tools_policy.clone();
        config.step_progress = Some(Arc::new(move |update| {
            let _ = progress_tx.send(update);
        }));
        let task = tokio::spawn(async move {
            let mut usage = crate::call_validation::ChatUsage::default();
            let progress = new_subchat_progress(Vec::new());
            super::run_subchat_loop(
                ccx,
                &config,
                vec![ChatMessage::new("user".to_string(), "hi".to_string())],
                &tools_policy,
                &mut usage,
                &progress,
            )
            .await
        });
        (record.agent_id, gate, progress_rx, task)
    }

    #[tokio::test]
    async fn paused_loop_parks_before_any_dispatch_and_cancel_wakes_it_without_effect() {
        let app = crate::app_state::AppState::from_gcx(make_test_gcx().await).await;
        let (agent_id, gate, mut progress, task) = paused_agent_loop(&app, ToolsPolicy::None).await;
        gate.quiesced().await;
        let status = app.agents.pause_status(&agent_id).await.unwrap();
        assert!(status.requested && status.quiescent);
        assert!(!status.running_tool_cancelable);
        assert!(
            progress.try_recv().is_err(),
            "no step may start while parked"
        );
        app.agents
            .cancel("parent", &agent_id, Some("owner cancel".into()))
            .await
            .unwrap();
        assert_eq!(task.await.unwrap().err(), Some("Aborted".to_string()));
        assert!(
            progress.try_recv().is_err(),
            "cancel must not release a dispatch"
        );
        assert!(app.agents.pause_status(&agent_id).await.is_none());
    }

    #[tokio::test]
    async fn resume_wakes_parked_loop_and_next_boundary_is_reached() {
        let app = crate::app_state::AppState::from_gcx(make_test_gcx().await).await;
        // A zero-turn supervised budget makes the first post-barrier check
        // fail closed deterministically, proving the loop moved past the gate
        // without needing a provider.
        let policy = ToolsPolicy::Supervised {
            tools: vec![],
            budget: crate::chat::types::GoalBudget {
                max_turns: Some(0),
                max_tokens: Some(1),
                explicit: true,
                ..Default::default()
            },
        };
        let (agent_id, gate, mut progress, task) = paused_agent_loop(&app, policy).await;
        gate.quiesced().await;
        assert!(progress.try_recv().is_err());
        let status = app.agents.release_pause(&agent_id).await.unwrap();
        assert!(!status.requested);
        assert_eq!(progress.recv().await, Some(SubchatProgress::Step(1)));
        assert_eq!(
            task.await.unwrap().err(),
            Some("Aborted: supervised token/turn budget exhausted".to_string())
        );
        assert!(!gate.is_quiescent());
    }

    #[tokio::test]
    async fn subchat_confirmation_defaults_follow_yaml_settings() {
        let gcx = make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        global_configs_try_create_all(&config_dir).await.unwrap();
        crate::yaml_configs::customization_registry::get_project_registry_for_root(
            gcx.clone(),
            None,
            false,
        )
        .await
        .unwrap();
        let scope = crate::yaml_configs::mode_scope::ModeScope::for_new_chat(&gcx);

        assert_eq!(
            resolve_subagent_confirmation_defaults(gcx.clone(), "subagent", &scope).await,
            (true, true, true)
        );
        assert_eq!(
            resolve_subagent_confirmation_defaults(gcx.clone(), "title_generation", &scope).await,
            (false, false, false)
        );

        fs::write(
            config_dir.join("subagents/subagent.yaml"),
            "schema_version: 7\nid: subagent\nsubchat:\n  autonomous_no_confirm: false\n  auto_approve_editing_tools: false\n  auto_approve_dangerous_commands: false\n",
        )
        .unwrap();
        crate::yaml_configs::customization_registry::invalidate_all_registry_caches(gcx.clone())
            .await;
        // A launch never waits for the reload: it reads the committed definition, which the
        // background load replaces with the saved one.
        let _ = resolve_subagent_confirmation_defaults(gcx.clone(), "subagent", &scope).await;
        gcx.committed_registries.settle().await;

        assert_eq!(
            resolve_subagent_confirmation_defaults(gcx.clone(), "subagent", &scope).await,
            (false, false, false)
        );
    }

    #[test]
    fn context_reconstruction_is_the_only_ephemeral_subchat_trajectory() {
        let mut config = test_subchat_config();
        assert!(should_persist_subchat_trajectory(&config));

        config.tool_name = "title_generation".to_string();
        assert!(should_persist_subchat_trajectory(&config));

        config.tool_name = "mode_transition".to_string();
        assert!(!should_persist_subchat_trajectory(&config));

        config.stateful = true;
        assert!(should_persist_subchat_trajectory(&config));

        // A collaboration fork never writes a trace, by tool name or by chat id.
        config.stateful = false;
        config.tool_name = crate::chat::collaboration::runner::protocol::FORK_TOOL_NAME.into();
        assert!(!should_persist_subchat_trajectory(&config));
        config.tool_name = "title_generation".to_string();
        config.chat_id = Some("collab-run_abc-p0-t1".into());
        assert!(!should_persist_subchat_trajectory(&config));
        config.chat_id = Some("collab-notes".into());
        assert!(should_persist_subchat_trajectory(&config));
    }

    #[tokio::test]
    async fn final_and_failed_subchat_snapshots_use_required_durable_commits() {
        let workspace = tempfile::tempdir().unwrap();
        let gcx = make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let chat_id = "subchat-required-final-failed";
        let config = test_subchat_config();
        let thread = trace_thread_from_config(chat_id, &config);
        let final_messages = vec![ChatMessage::new(
            "assistant".to_string(),
            "final".to_string(),
        )];

        save_trajectory_as(gcx.clone(), &thread, &final_messages).await;
        let final_saved = crate::chat::trajectories::load_trajectory_for_chat(gcx.clone(), chat_id)
            .await
            .expect("final subchat snapshot should be durable");
        assert_eq!(final_saved.messages[0].content.content_text_only(), "final");

        let progress = new_subchat_progress(final_messages);
        save_failed_subchat_trajectory(gcx.clone(), chat_id, &config, &progress, "failed").await;
        wait_subchat_trace(&progress, true).await;
        let failed_saved = crate::chat::trajectories::load_trajectory_for_chat(gcx, chat_id)
            .await
            .expect("failed subchat snapshot should be durable");
        assert!(failed_saved
            .messages
            .iter()
            .any(|message| message.role == ERROR_ROLE
                && message.content.content_text_only() == "failed"));
    }

    #[test]
    fn refusal_reply_accepts_only_python_before_terminal_text_and_never_retries() {
        let mut config = test_subchat_config();
        config.tool_name = "refusal_followup".into();
        config.max_steps = super::AUXILIARY_TEXT_STEPS;
        let mut reply = ChatMessage::new(
            "assistant".into(),
            "I will not run that. We could inspect the documentation instead.".into(),
        );
        assert!(super::validate_refusal_reply(&config, std::slice::from_ref(&reply), true).is_ok());
        let call = |name| {
            serde_json::from_value(serde_json::json!({
                "id":name, "type":"function", "function":{"name":name, "arguments":"{}"}
            }))
            .unwrap()
        };
        reply.tool_calls = Some(vec![call("python")]);
        assert!(
            super::validate_refusal_reply(&config, std::slice::from_ref(&reply), false).is_ok()
        );
        assert!(
            super::validate_refusal_reply(&config, std::slice::from_ref(&reply), true).is_err()
        );
        reply
            .tool_calls
            .as_mut()
            .unwrap()
            .push(call("worktree_create"));
        assert!(super::validate_refusal_reply(&config, &[reply], false).is_err());
        assert!(!subchat_retries_allowed(&config));
    }

    #[test]
    fn context_reconstruction_never_retries_provider_calls() {
        let mut config = test_subchat_config();
        assert!(subchat_retries_allowed(&config));

        config.tool_name = "mode_transition".to_string();
        assert!(!subchat_retries_allowed(&config));
    }

    fn sample_worktree() -> (tempfile::TempDir, WorktreeMeta) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktree");
        let source = temp.path().join("source");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&source).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let source = fs::canonicalize(source).unwrap();
        (
            temp,
            WorktreeMeta {
                id: "wt-subchat".to_string(),
                kind: "task_agent".to_string(),
                root,
                source_workspace_root: source.clone(),
                repo_root: source,
                branch: Some("feature".to_string()),
                base_branch: Some("main".to_string()),
                base_commit: Some("base".to_string()),
                task_id: Some("task-1".to_string()),
                card_id: Some("card-1".to_string()),
                agent_id: Some("agent-1".to_string()),
                enforce: true,
            },
        )
    }

    async fn install_caps(gcx: Arc<crate::global_context::GlobalContext>, caps: CodeAssistantCaps) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .saturating_add(60);
        crate::global_context::tests::install_stamped_caps(&gcx, Arc::new(caps), now).await;
    }

    #[test]
    fn subchat_projects_archived_history() {
        let archived = ChatMessage::new("user".into(), "archived request".into());
        let mut current = ChatMessage::new("user".into(), "public current request".into());
        current.message_id = "public-current-request".into();
        let report = refact_core::active_context::make_reconstruction_report(
            vec![current],
            Default::default(),
        )
        .unwrap();
        let prepared = prepare_subchat_messages(vec![archived, report]).unwrap();
        assert_eq!(prepared.len(), 1);
        assert_eq!(
            prepared[0].content.content_text_only(),
            "public current request"
        );
    }

    #[test]
    fn subchat_context_limit_compaction_gate_rejects_wrapped_partial_output_error() {
        let abort = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let error = format!(
            "{} Original error: context_length_exceeded",
            PARTIAL_OUTPUT_STREAM_ERROR,
        );

        assert!(!should_compact_context_limit_error(
            &error,
            0,
            &Some(abort.clone())
        ));
        assert!(should_compact_context_limit_error(
            "maximum context length exceeded",
            0,
            &Some(abort)
        ));
    }

    #[test]
    fn subchat_context_limit_compaction_gate_respects_abort() {
        let abort = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));

        assert!(!should_compact_context_limit_error(
            "context_length_exceeded",
            0,
            &Some(abort),
        ));
    }

    #[test]
    fn partial_output_stream_error_message_redacts_provider_secret() {
        let output = partial_output_stream_error_message(
            "provider failed: Authorization: Bearer sk-test-secret",
        );

        assert!(output.contains(PARTIAL_OUTPUT_STREAM_ERROR));
        assert!(!output.contains("sk-test-secret"));
        assert!(!output.contains("Authorization: Bearer sk-test-secret"));
        assert!(output.contains("[REDACTED"));
    }

    #[test]
    fn partial_output_stream_error_message_bounds_huge_provider_error() {
        let far_tail = "FAR_TAIL_MARKER";
        let input = format!(
            "provider failed: Authorization: Bearer sk-test-secret {} {}",
            "x".repeat(200_000),
            far_tail,
        );

        let output = partial_output_stream_error_message(&input);
        let max_len = PARTIAL_OUTPUT_STREAM_ERROR.len()
            + " Original error: ".len()
            + SAFE_PROVIDER_ERROR_DIAGNOSTIC_MAX_CHARS;

        assert!(output.len() <= max_len);
        assert!(output.contains(SAFE_PROVIDER_ERROR_DIAGNOSTIC_TRUNCATED));
        assert!(!output.contains("sk-test-secret"));
        assert!(!output.contains("Authorization: Bearer sk-test-secret"));
        assert!(output.contains("[REDACTED"));
        assert!(!output.contains(far_tail));
    }

    #[test]
    fn compaction_keeps_exact_preamble_and_drops_rebuilt_marker_duplicates() {
        let system = ChatMessage::new("system".into(), "  inherited\nverbatim  ".into());
        let guard = ChatMessage::new("system".into(), GUARDED_REPORT_INSTRUCTION.into());
        let mut file = ChatMessage::new("context_file".into(), "original project context".into());
        file.tool_call_id = "project_context".into();
        let input = vec![
            guard,
            system,
            file.clone(),
            ChatMessage::new("user".into(), "task".into()),
        ];
        let preamble = super::subchat_compaction_preamble(&input);
        assert_eq!(
            serde_json::to_value(&preamble).unwrap(),
            serde_json::to_value(&input[..3]).unwrap()
        );
        let mut duplicate = file;
        duplicate.content = ChatContent::SimpleText("rebuilt duplicate".into());
        let mut rebuilt_file = ChatMessage::new("context_file".into(), "new context".into());
        rebuilt_file.tool_call_id = "other".into();
        let result = super::prepend_compaction_preamble(
            &preamble,
            vec![
                duplicate,
                rebuilt_file,
                ChatMessage::new("user".into(), "continue".into()),
            ],
        );
        for (copy, original) in result[..3].iter().zip(&preamble) {
            assert!(!copy.message_id.is_empty());
            let mut expected = original.clone();
            expected.message_id = copy.message_id.clone();
            assert_eq!(
                serde_json::to_value(copy).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
        assert_eq!(result.len(), 5);
        assert_eq!(result[0].role, "system");
        assert_eq!(
            result[1].content.content_text_only(),
            "  inherited\nverbatim  "
        );
        assert!(refact_chat_history::history_limit::validate_chat_history(&result).is_ok());
    }

    #[test]
    fn compaction_keeps_unmarked_rebuilt_files_alongside_unmarked_preamble() {
        let preamble = vec![ChatMessage::new(
            "context_file".into(),
            "launch file".into(),
        )];
        let rebuilt = vec![ChatMessage::new(
            "context_file".into(),
            "reread file".into(),
        )];
        let result = super::prepend_compaction_preamble(&preamble, rebuilt);
        assert_eq!(result.len(), 2);
        assert_eq!(result[1].content.content_text_only(), "reread file");
    }

    #[tokio::test]
    async fn subchat_reactive_compaction_assigns_ids_to_verbatim_preamble() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let gcx = make_test_gcx().await;
        let workspace = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &root)
            .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&chunk[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&request[..end]).unwrap();
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":"<summary>Continue the task.</summary><handoff_message>Finish the task.</handoff_message>"},"finish_reason":null}]});
            let body = format!("data: {delta}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
        });
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 200_000,
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    ..Default::default()
                },
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        install_caps(gcx.clone(), caps).await;
        let mut config = test_subchat_config();
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Project(root));
        config.n_ctx = 200_000;
        let system = ChatMessage::new("system".into(), "  ORIGINAL SYSTEM\n".into());
        assert!(system.message_id.is_empty());
        let mut messages = vec![
            system.clone(),
            ChatMessage::new("user".into(), "Finish the task".into()),
        ];
        let compacted = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            apply_subchat_reactive_compaction(
                gcx,
                &config,
                &mut messages,
                "context_length_exceeded",
                1,
                false,
            ),
        )
        .await;
        server.abort();
        assert!(compacted.expect("compaction timeout"));
        let active = refact_core::active_context::active_context(&messages)
            .unwrap()
            .messages;
        assert_eq!(active[0].role, "system");
        assert!(!active[0].message_id.is_empty());
        let mut expected = system;
        expected.message_id = active[0].message_id.clone();
        assert_eq!(
            serde_json::to_value(&active[0]).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    #[tokio::test]
    async fn subchat_reactive_compaction_unavailable_model_has_no_fallback_and_preserves_archive() {
        let gcx = make_test_gcx().await;
        install_caps(gcx.clone(), CodeAssistantCaps::default()).await;
        let mut config = test_subchat_config();
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Global);
        let mut messages = vec![
            ChatMessage::new("user".to_string(), "first".to_string()),
            ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText("x".repeat(500)),
                tool_call_id: "tc1".to_string(),
                ..Default::default()
            },
            ChatMessage::new("user".to_string(), "wrap up".to_string()),
        ];

        let original = serde_json::to_value(&messages).unwrap();
        let compacted = apply_subchat_reactive_compaction(
            gcx,
            &config,
            &mut messages,
            "context_length_exceeded",
            1,
            true,
        )
        .await;

        assert!(!compacted);
        assert_eq!(messages.len(), 4);
        let diagnostic = messages.remove(2);
        assert_eq!(diagnostic.role, "error");
        assert!(crate::chat::diagnostics::is_ui_only_message(&diagnostic));
        assert!(diagnostic
            .content
            .content_text_only()
            .contains("context_length_exceeded"));
        assert_eq!(serde_json::to_value(&messages).unwrap(), original);
        assert_eq!(
            messages.last().unwrap().content.content_text_only(),
            "wrap up"
        );
        assert!(!messages
            .iter()
            .any(|message| message.role
                == refact_chat_history::trajectory_ops::COMPRESSION_REPORT_ROLE));
        assert!(!messages
            .iter()
            .any(refact_core::active_context::is_legacy_summary));
        assert!(!messages.iter().any(|message| {
            message
                .content
                .content_text_only()
                .contains("Previous non-user subchat activity was summarized")
        }));
    }

    #[tokio::test]
    async fn subchat_reactive_compaction_emits_parent_diagnostics() {
        let gcx = make_test_gcx().await;
        install_caps(gcx.clone(), CodeAssistantCaps::default()).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut config = test_subchat_config();
        config.bound_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Global);
        config.parent_tool_call_id = Some("call_1".to_string());
        config.parent_subchat_tx = Some(std::sync::Arc::new(tokio::sync::Mutex::new(tx)));
        let mut messages = vec![
            ChatMessage::new("user".to_string(), "first".to_string()),
            ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText("x".repeat(500)),
                tool_call_id: "tc1".to_string(),
                ..Default::default()
            },
            ChatMessage::new("user".to_string(), "second".to_string()),
        ];

        let original = serde_json::to_value(&messages).unwrap();
        let error = "context_length_exceeded: Authorization: Bearer sk-test-secret";
        let compacted =
            apply_subchat_reactive_compaction(gcx, &config, &mut messages, error, 1, false).await;

        assert!(!compacted);
        assert_eq!(messages.len(), 4);
        let diagnostic = messages.pop().unwrap();
        assert_eq!(diagnostic.role, "error");
        assert!(crate::chat::diagnostics::is_ui_only_message(&diagnostic));
        let diagnostic_json = serde_json::to_string(&diagnostic).unwrap();
        assert!(!diagnostic_json.contains("sk-test-secret"));
        assert!(diagnostic_json.contains("[REDACTED"));
        assert_eq!(serde_json::to_value(&messages).unwrap(), original);
        let first = rx.try_recv().unwrap();
        assert_eq!(
            first.get("tool_call_id").and_then(|v| v.as_str()),
            Some("call_1")
        );
        let status = first.get("subchat_id").and_then(|v| v.as_str()).unwrap();
        assert!(status.contains("could not rebuild active context (attempt 1)"));
        assert!(status.contains("context_length_exceeded"));
        assert!(!status.contains("sk-test-secret"));
        assert!(status.contains("[REDACTED"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn subchat_parent_compaction_diagnostic_redacts_provider_secret() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut config = test_subchat_config();
        config.parent_tool_call_id = Some("call_1".to_string());
        config.parent_subchat_tx = Some(std::sync::Arc::new(tokio::sync::Mutex::new(tx)));
        let error = "context_length_exceeded: Authorization: Bearer sk-test-secret request failed";

        emit_parent_compaction_diagnostics(&config, error, 1, true).await;

        let first = rx.try_recv().unwrap();
        let status = first.get("subchat_id").and_then(|v| v.as_str()).unwrap();
        assert!(status.contains("handled by rebuilding active context"));
        assert!(status.contains("attempt 1"));
        assert!(!status.contains("sk-test-secret"));
        assert!(!status.contains("Authorization: Bearer sk-test-secret"));
        assert!(status.contains("[REDACTED"));
    }

    #[test]
    fn subchat_context_limit_log_error_redacts_provider_secret() {
        let error = "context_length_exceeded: Authorization: Bearer sk-test-secret";

        let log_error = safe_context_limit_error_for_log(error);

        assert!(!log_error.contains("sk-test-secret"));
        assert!(!log_error.contains("Authorization: Bearer sk-test-secret"));
        assert!(log_error.contains("[REDACTED"));
        assert!(log_error.len() <= PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS);
    }

    #[test]
    fn subchat_parent_compaction_diagnostic_caps_long_provider_error() {
        let error = format!("context_length_exceeded: {}", "x".repeat(4_000));

        let status = parent_compaction_diagnostic_status(&error, 9, false);

        assert!(status.contains("could not rebuild active context"));
        assert!(status.contains("attempt 9"));
        assert!(status.len() <= PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS);
        assert!(status.ends_with(PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED));
    }

    #[test]
    fn subchat_parent_compaction_diagnostic_windows_huge_provider_error() {
        let far_tail = "FAR_TAIL_MARKER";
        let error = format!(
            "context_length_exceeded: Authorization: Bearer sk-test-secret {} {}",
            "x".repeat(200_000),
            far_tail,
        );

        let status = parent_compaction_diagnostic_status(&error, 1, true);

        assert!(status.len() <= PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS);
        assert!(status.ends_with(PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED));
        assert!(!status.contains("sk-test-secret"));
        assert!(!status.contains("Authorization: Bearer sk-test-secret"));
        assert!(status.contains("[REDACTED"));
        assert!(!status.contains(far_tail));
    }

    #[test]
    fn subchat_context_limit_log_error_redacts_secret_near_lookahead_boundary() {
        let prefix_len = PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS.saturating_sub(80);
        let error = format!(
            "context_length_exceeded: {} Authorization: Bearer sk-boundarysecretvalue {}",
            "x".repeat(prefix_len),
            "y".repeat(PARENT_COMPACTION_DIAGNOSTIC_REDACTION_LOOKAHEAD_CHARS * 2),
        );

        let log_error = safe_context_limit_error_for_log(&error);

        assert!(log_error.len() <= PARENT_COMPACTION_DIAGNOSTIC_MAX_CHARS);
        assert!(log_error.ends_with(PARENT_COMPACTION_DIAGNOSTIC_TRUNCATED));
        assert!(!log_error.contains("sk-boundarysecretvalue"));
        assert!(!log_error.contains("Authorization: Bearer sk-boundarysecretvalue"));
        assert!(log_error.contains("[REDACTED"));
    }

    #[test]
    fn parent_inherited_settings_persist_without_legacy_window_normalization() {
        let mut config = super::test_support::minimal_config("public-child", "root");
        let inherited = ThreadParams {
            temperature: Some(0.45),
            frequency_penalty: Some(-0.2),
            max_tokens: Some(3210),
            reasoning_effort: Some("minimal".into()),
            boost_reasoning: Some(true),
            thinking_budget: Some(678),
            parallel_tool_calls: Some(true),
            context_tokens_cap: Some(2_000_000),
            auto_compression_cap: Some(3333),
            auto_compression_cap_pending: true,
            include_project_info: false,
            auto_enrichment_enabled: Some(false),
            allow_mcp_tools: false,
            allow_skills_tools: false,
            auto_compact_enabled: Some(false),
            tool_use: "cat".into(),
            ..Default::default()
        };
        config.parent_inherited_launch = Some(inherited.clone());
        config.n_ctx = 100_000;
        let thread = stateful_thread_from_config("public-child", &config);
        let expected = serde_json::to_value(inherited).unwrap();
        let actual = serde_json::to_value(thread).unwrap();
        for field in [
            "temperature",
            "frequency_penalty",
            "max_tokens",
            "reasoning_effort",
            "boost_reasoning",
            "thinking_budget",
            "parallel_tool_calls",
            "context_tokens_cap",
            "auto_compression_cap",
            "include_project_info",
            "auto_enrichment_enabled",
            "allow_mcp_tools",
            "allow_skills_tools",
            "auto_compact_enabled",
            "tool_use",
        ] {
            assert_eq!(actual[field], expected[field], "{field}");
        }
        assert_eq!(
            actual["auto_compression_cap_pending"],
            serde_json::json!(false)
        );
        assert_eq!(config.context_tokens_cap(), Some(2_000_000));
    }

    fn replied(prompt_tokens: usize, completion_tokens: usize) -> ChatMessage {
        let mut reply = ChatMessage::new("assistant".into(), "working".into());
        reply.usage = Some(refact_core::chat_types::ChatUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
            ..Default::default()
        });
        reply
    }

    #[test]
    fn subchat_auto_compaction_fires_above_the_child_cap_once_per_reply() {
        let user = ChatMessage::new("user".into(), "Finish the task".into());
        let tool_output = ChatMessage::new("tool".into(), "x".repeat(10_500));
        let unset = ThreadParams {
            auto_compression_cap: None,
            auto_compression_cap_pending: false,
            ..Default::default()
        };
        let below = vec![user.clone(), replied(58_000, 1_000)];
        assert_eq!(super::subchat_context_tokens(&below), Some(59_000));
        assert!(!super::subchat_auto_compaction_due(&unset, 100_000, &below));

        let mut grown = below.clone();
        grown.push(tool_output.clone());
        let grown_tokens = super::subchat_context_tokens(&grown).unwrap();
        assert!(grown_tokens > 60_000, "{grown_tokens}");
        assert!(super::subchat_auto_compaction_due(&unset, 100_000, &grown));
        assert!(
            !super::subchat_auto_compaction_due(&unset, 200_000, &grown),
            "the share applies to the child's own window"
        );

        let explicit = ThreadParams {
            auto_compression_cap: Some(30_000),
            ..unset.clone()
        };
        let mid = vec![user.clone(), replied(30_500, 0)];
        assert!(super::subchat_auto_compaction_due(&explicit, 100_000, &mid));
        assert!(!super::subchat_auto_compaction_due(&unset, 100_000, &mid));
        let disabled = ThreadParams {
            auto_compact_enabled: Some(false),
            ..explicit.clone()
        };
        assert!(!super::subchat_auto_compaction_due(
            &disabled, 100_000, &mid
        ));

        let mut retried = super::ChoiceFinal {
            usage: Some(refact_core::chat_types::ChatUsage {
                prompt_tokens: 35_000,
                completion_tokens: 500,
                total_tokens: 35_500,
                ..Default::default()
            }),
            ..Default::default()
        };
        super::merge_discarded_attempt_usage(
            &mut retried,
            &refact_core::chat_types::ChatUsage {
                prompt_tokens: 35_000,
                total_tokens: 35_000,
                ..Default::default()
            },
        );
        assert_eq!(retried.usage.as_ref().unwrap().prompt_tokens, 70_000);
        let mut retried_reply = replied(70_000, 500);
        retried_reply.extra = retried.extra.clone();
        let retried_context = vec![user.clone(), retried_reply];
        assert_eq!(
            super::subchat_context_tokens(&retried_context),
            Some(35_500)
        );
        assert!(
            !super::subchat_auto_compaction_due(&unset, 100_000, &retried_context),
            "discarded attempts are billed but not counted as context"
        );
        let mut single = super::ChoiceFinal::default();
        super::merge_discarded_attempt_usage(&mut single, &Default::default());
        assert!(single.extra.is_empty());

        let mut retried_first = grown.clone();
        retried_first.push(ChatMessage::new(
            refact_core::active_context::COMPRESSION_REPORT_KEY.into(),
            "rebuilt".into(),
        ));
        let mut first_after = replied(70_500, 0);
        first_after.extra = retried.extra.clone();
        retried_first.push(first_after);
        retried_first.push(replied(61_000, 0));
        assert!(
            super::subchat_auto_compaction_due(&unset, 100_000, &retried_first),
            "the growth floor measures the first reply's own request, not billed retries"
        );

        let mut compacted = grown.clone();
        compacted.push(ChatMessage::new(
            refact_core::active_context::COMPRESSION_REPORT_KEY.into(),
            "rebuilt".into(),
        ));
        assert_eq!(super::subchat_context_tokens(&compacted), None);
        assert!(!super::subchat_auto_compaction_due(
            &unset, 100_000, &compacted
        ));
        let mut effective = compacted.clone();
        effective.push(replied(40_000, 0));
        effective.push(replied(61_000, 0));
        assert!(super::subchat_auto_compaction_due(
            &unset, 100_000, &effective
        ));
        compacted.push(replied(70_000, 0));
        assert!(
            !super::subchat_auto_compaction_due(&unset, 100_000, &compacted),
            "a rebuild that stayed above the cap does not repeat on the next reply"
        );
        compacted.push(replied(85_000, 0));
        assert!(!super::subchat_auto_compaction_due(
            &unset, 100_000, &compacted
        ));
        compacted.push(replied(100_000, 0));
        assert!(
            super::subchat_auto_compaction_due(&unset, 100_000, &compacted),
            "it repeats once the context grew by half the cap"
        );

        let no_usage = vec![
            user.clone(),
            ChatMessage::new("assistant".into(), "done".into()),
            tool_output.clone(),
        ];
        assert_eq!(super::subchat_context_tokens(&no_usage), None);

        assert_eq!(super::subchat_unanswered_messages(&below), 0);
        assert_eq!(super::subchat_unanswered_messages(&grown), 1);
        let mut calling = replied(10, 0);
        calling.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id": "call-1", "type": "function", "function": {"name": "cat", "arguments": "{}"}
        }))
        .unwrap()]);
        let mut answered = tool_output;
        answered.tool_call_id = "call-1".into();
        assert_eq!(
            super::subchat_unanswered_messages(&[user, calling, answered]),
            2,
            "a call is carried with its results"
        );
    }

    #[test]
    fn parent_inherited_child_resolves_default_cap_against_its_own_window() {
        let mut config = super::test_support::minimal_config("public-child", "root");
        config.parent_inherited_launch = Some(ThreadParams {
            context_tokens_cap: Some(2_000_000),
            ..Default::default()
        });
        config.n_ctx = 100_000;
        let thread = stateful_thread_from_config("public-child", &config);
        assert_eq!(thread.auto_compression_cap, Some(60_000));
        assert!(!thread.auto_compression_cap_pending);
        assert_eq!(super::launch_auto_compression_cap(&config), Some(60_000));

        config.parent_inherited_launch = Some(ThreadParams {
            context_tokens_cap: Some(50_000),
            ..Default::default()
        });
        let thread = stateful_thread_from_config("public-child", &config);
        assert_eq!(thread.auto_compression_cap, Some(30_000));

        config.parent_inherited_launch = Some(ThreadParams {
            context_tokens_cap: Some(1_000_000),
            ..Default::default()
        });
        config.n_ctx = 0;
        let fallback = crate::chat::config::tokens().default_n_ctx;
        let thread = stateful_thread_from_config("public-child", &config);
        assert_eq!(
            thread.auto_compression_cap,
            refact_chat_api::default_auto_compression_cap(Some(fallback), None),
            "an unknown model window resolves like requests, not against the raw inherited cap"
        );
        assert!(!thread.auto_compression_cap_pending);
    }

    #[tokio::test]
    async fn tool_config_subagent_artifacts_match_persisted_stateless_trace() {
        let gcx = make_test_gcx().await;
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let child = "configured-stateless-artifacts";
        let mut config = super::test_support::minimal_config(child, "artifact-root");
        config.stateful = false;
        config.tools = ToolsPolicy::Only(vec!["create_textdoc".into()]);
        let mut messages = vec![ChatMessage::new(
            "system".into(),
            crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER.into(),
        )];
        let thread = trace_thread_from_config(child, &config);
        crate::chat::trajectories::save_trajectory_as_checked(gcx, &thread, &messages)
            .await
            .unwrap();
        messages[0].content = ChatContent::Multimodal(vec![
            crate::call_validation::MultimodalElement {
                m_type: "text".into(),
                m_content: crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER.into(),
            },
            crate::call_validation::MultimodalElement {
                m_type: "image".into(),
                m_content: "image-bytes".into(),
            },
        ]);
        super::expand_subchat_artifacts(&app, child, &config, &mut messages).await;
        let ChatContent::Multimodal(parts) = &messages[0].content else {
            panic!("lost multimodal system")
        };
        assert_eq!(parts[1].m_content, "image-bytes");
        assert_eq!(parts[1].m_type, "image");
        let artifacts = crate::python_tool::workspace::PythonWorkspace::for_chat(&app, child)
            .await
            .unwrap()
            .artifacts_dir();
        let rendered = messages[0].content.content_text_only();
        assert!(rendered.contains(&artifacts.display().to_string()));
        assert!(rendered.contains("refact://artifact/configured-stateless-artifacts/"));
        assert!(!artifacts.exists());
        assert!(!workspace
            .path()
            .join(".refact/trajectories")
            .join(child)
            .exists());
    }

    #[tokio::test]
    async fn demoted_workflow_prompt_expands_artifacts_marker() {
        let gcx = make_test_gcx().await;
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let child = "buddy-demoted-artifacts";
        let mut config = super::test_support::minimal_config(child, "artifact-root");
        config.stateful = false;
        config.tools = ToolsPolicy::Only(vec!["cat".into(), "buddy_runtime_event".into()]);
        let mut messages = vec![
            ChatMessage::new(
                "system".into(),
                format!(
                    "{}\n\nYou review model usage evidence.",
                    crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER
                ),
            ),
            ChatMessage::new(
                "user".into(),
                format!(
                    "Evidence quotes {}",
                    crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER
                ),
            ),
        ];
        let thread = trace_thread_from_config(child, &config);
        crate::chat::trajectories::save_trajectory_as_checked(app.gcx.clone(), &thread, &messages)
            .await
            .unwrap();
        let original = messages.clone();
        super::install_auxiliary_base_prompt(&mut messages);
        assert_eq!(messages[1].role, "cd_instruction");
        super::expand_subchat_artifacts(&app, child, &config, &mut messages).await;
        assert_eq!(
            messages[0].content.content_text_only(),
            crate::chat::prompts::BASE_SYSTEM_PROMPT
        );
        let workflow = messages[1].content.content_text_only();
        assert!(!workflow.contains(crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER));
        assert!(workflow.contains(&format!("refact://artifact/{child}/")));
        assert!(workflow.ends_with("You review model usage evidence."));
        assert_eq!(
            messages[2].content.content_text_only(),
            original[1].content.content_text_only()
        );

        config.stateful = true;
        let mut stateful = original;
        super::install_auxiliary_base_prompt(&mut stateful);
        super::expand_subchat_artifacts(&app, child, &config, &mut stateful).await;
        let workflow = stateful[1].content.content_text_only();
        assert!(!workflow.contains(crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER));
        assert!(workflow.ends_with("You review model usage evidence."));
        assert!(stateful[2]
            .content
            .content_text_only()
            .ends_with(crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER));
    }

    #[tokio::test]
    async fn tool_config_subagent_spawn_autonomous_artifacts_expand_after_registered_identity() {
        let gcx = make_test_gcx().await;
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        for child in [
            "configured-artifact-child",
            "spawn-artifact-child",
            "buddy-autonomous-artifacts",
        ] {
            let mut config = super::test_support::minimal_config(child, "artifact-root");
            config.root_chat_id = Some("artifact-root".into());
            config.runner_lease_token = Some(format!("runner-{child}"));
            config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
            config.tools = ToolsPolicy::Only(vec!["create_textdoc".into()]);
            if child.starts_with("buddy") {
                config.buddy_meta = Some(refact_buddy_core::types::BuddyThreadMeta {
                    is_buddy_chat: true,
                    buddy_chat_kind: "system".into(),
                    workflow_id: Some("buddy_daily_digest".into()),
                    source_chat_id: None,
                    source_project: None,
                    source_created_at: None,
                });
            }
            let mut messages = vec![ChatMessage::new(
                "system".into(),
                crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER.into(),
            )];
            let _guard =
                super::install_stateful_subchat_session(&app, child, &config, &messages, None)
                    .await
                    .unwrap();
            super::expand_subchat_artifacts(&app, child, &config, &mut messages).await;
            let artifacts = crate::python_tool::workspace::PythonWorkspace::for_chat(&app, child)
                .await
                .unwrap()
                .artifacts_dir();
            let rendered = messages[0].content.content_text_only();
            assert!(rendered.contains(&artifacts.display().to_string()));
            assert!(rendered.contains(&format!("refact://artifact/{child}/")));
            assert!(!rendered.contains(crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER));
            assert!(!artifacts.exists());
            assert!(!workspace
                .path()
                .join(".refact/trajectories")
                .join(child)
                .exists());
            let session = app.chat.sessions.read().await.get(child).cloned().unwrap();
            {
                let session = session.lock().await;
                assert!(session.runner_history_unchanged());
                assert_eq!(
                    session.messages[0].content.content_text_only(),
                    crate::chat::prompts::ARTIFACTS_INSTRUCTIONS_MARKER
                );
            }
            super::save_subchat_trajectory(
                &app,
                &config,
                &stateful_thread_from_config(child, &config),
                &messages,
            )
            .await
            .unwrap();
            let session = session.lock().await;
            assert!(session.runner_history_unchanged());
            assert_eq!(session.messages[0].content.content_text_only(), rendered);
        }
    }

    #[tokio::test]
    async fn legacy_subagent_context_cap_is_explicit_only_and_follows_live_session() {
        let gcx = make_test_gcx().await;
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            "test/1m".into(),
            chat_model_record("test/1m", 1_000_000, "https://example.com/v1"),
        );
        caps.chat_models.insert(
            "test/200k".into(),
            chat_model_record("test/200k", 200_000, "https://example.com/v1"),
        );
        install_caps(gcx.clone(), caps).await;
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let launched = |cap| {
            let mut config = super::test_support::minimal_config("child", "parent");
            config.runner_lease_token = Some("context-window-runner".into());
            config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
            config.model = "test/1m".into();
            config.n_ctx = 200_000;
            config.max_new_tokens = 16_000;
            super::apply_launch_context_window(&mut config, 1_000_000, cap, true).map(|_| config)
        };

        let implicit = launched(None).unwrap();
        let thread = stateful_thread_from_config("child", &implicit);
        assert_eq!(implicit.n_ctx, 1_000_000);
        assert_eq!(thread.context_tokens_cap, None);
        assert_eq!(thread.auto_compression_cap, Some(600_000));
        let saved: SubchatConfig =
            serde_json::from_value(serde_json::to_value(&implicit).unwrap()).unwrap();
        assert_eq!(saved.context_tokens_cap(), None);

        let explicit = launched(Some(300_000)).unwrap();
        let thread = stateful_thread_from_config("child", &explicit);
        assert_eq!(thread.context_tokens_cap, Some(300_000));
        assert_eq!(thread.auto_compression_cap, Some(180_000));
        let mut legacy = serde_json::to_value(&explicit).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("implicit_context_window");
        let legacy: SubchatConfig = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.context_tokens_cap(), Some(300_000));

        assert!(launched(Some(1_000_001)).err().unwrap().contains("exceeds"));
        assert!(launched(Some(0)).is_err());

        let messages = vec![ChatMessage::new("user".into(), "task".into())];
        let _runner_guard =
            super::install_stateful_subchat_session(&app, "child", &explicit, &messages, None)
                .await
                .unwrap();
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get("child")
            .cloned()
            .unwrap();
        session
            .lock()
            .await
            .set_runtime_state(crate::chat::types::SessionState::Generating, None);
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                200_000,
                1,
                false,
                vec![],
                "child".into(),
                None,
                "test/1m".into(),
                None,
                None,
            )
            .await,
        ));
        super::refresh_live_context_window(&ccx, &explicit).await;
        assert_eq!(ccx.lock().await.n_ctx, 300_000);
        session.lock().await.thread.context_tokens_cap = Some(2_000_000);
        super::refresh_live_context_window(&ccx, &explicit).await;
        assert_eq!(ccx.lock().await.n_ctx, 1_000_000);
        session.lock().await.thread.context_tokens_cap = None;
        ccx.lock().await.n_ctx = 200_000;
        let mut supervised = explicit.clone();
        supervised.tools = ToolsPolicy::Supervised {
            tools: vec![],
            budget: Default::default(),
        };
        super::refresh_live_context_window(&ccx, &supervised).await;
        assert_eq!(ccx.lock().await.n_ctx, 200_000);
        super::refresh_live_context_window(&ccx, &explicit).await;
        assert_eq!(ccx.lock().await.n_ctx, 1_000_000);

        let progress = new_subchat_progress(messages.clone());
        super::save_failed_subchat_trajectory(
            app.gcx.clone(),
            "child",
            &explicit,
            &progress,
            "provider failed",
        )
        .await;
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let saved = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), "child")
            .await
            .unwrap();
        assert_eq!(saved.thread.context_tokens_cap, None);
        assert!(saved.messages.iter().any(|message| message
            .content
            .content_text_only()
            .contains("provider failed")));
    }

    #[tokio::test(start_paused = true)]
    async fn runner_save_waits_for_session_contention_without_losing_progress() {
        let app = AppState::from_gcx(make_test_gcx().await).await;
        let mut config = super::test_support::minimal_config("busy-child", "parent");
        config.runner_lease_token = Some("owner".into());
        config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
        let messages = vec![ChatMessage::new("user".into(), "retained".into())];
        let _guard =
            super::install_stateful_subchat_session(&app, "busy-child", &config, &messages, None)
                .await
                .unwrap()
                .unwrap();
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get("busy-child")
            .unwrap()
            .clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let waiting = Arc::new(tokio::sync::Notify::new());
        let save = {
            let app = app.clone();
            let entered = entered.clone();
            let release = release.clone();
            let waiting = waiting.clone();
            tokio::spawn(async move {
                let mut messages = messages;
                messages.push(ChatMessage::new(
                    "assistant".into(),
                    "completed work".into(),
                ));
                let thread = stateful_thread_from_config("busy-child", &config);
                super::BEFORE_RUNNER_SAVE_COMMIT
                    .scope(
                        std::cell::RefCell::new(Some((entered, release))),
                        super::RUNNER_SAVE_WAITING_FOR_SESSION.scope(
                            waiting,
                            super::save_subchat_trajectory(&app, &config, &thread, &messages),
                        ),
                    )
                    .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("runner never reached the checkpoint commit");
        let held = session.lock().await;
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), waiting.notified())
            .await
            .expect("runner did not wait for the busy session");
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert!(!save.is_finished());
        assert_eq!(held.messages.len(), 1);
        assert!(held.runner_owned_by(Some("owner")));
        drop(held);
        save.await.unwrap().unwrap();
        let session = session.lock().await;
        assert!(session.runner_owned_by(Some("owner")));
        assert_eq!(session.messages[0].content.content_text_only(), "retained");
        assert_eq!(
            session.messages[1].content.content_text_only(),
            "completed work"
        );
    }

    #[tokio::test]
    async fn nonbackground_runner_lease_fences_stale_save_and_releases_on_drop() {
        let app = AppState::from_gcx(make_test_gcx().await).await;
        let mut config = super::test_support::minimal_config("leased-child", "parent");
        config.runner_lease_token = Some("old-owner".into());
        config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
        let messages = vec![ChatMessage::new("user".into(), "retained".into())];
        let guard =
            super::install_stateful_subchat_session(&app, "leased-child", &config, &messages, None)
                .await
                .unwrap()
                .unwrap();
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get("leased-child")
            .unwrap()
            .clone();
        assert!(session.lock().await.is_runner_owned_subagent_view());
        assert!(super::install_stateful_subchat_session(
            &app,
            "leased-child",
            &config,
            &messages,
            None
        )
        .await
        .is_err());
        {
            let mut session = session.lock().await;
            session.release_runner("old-owner");
            session
                .claim_runner("new-owner".into(), config.abort_flag.clone().unwrap())
                .unwrap();
            session.set_runtime_state(crate::chat::types::SessionState::Generating, None);
        }
        drop(guard);
        let thread = stateful_thread_from_config("leased-child", &config);
        assert!(super::save_subchat_trajectory(
            &app,
            &config,
            &thread,
            &[ChatMessage::new("user".into(), "stale".into())]
        )
        .await
        .is_err());
        let mut session = session.lock().await;
        assert!(session.runner_owned_by(Some("new-owner")));
        assert_eq!(session.messages[0].content.content_text_only(), "retained");
        session.release_runner("new-owner");
        assert_eq!(
            session.runtime.state,
            crate::chat::types::SessionState::Idle
        );
    }

    #[test]
    fn subchat_worktree_stateful_thread_from_config_carries_scope() {
        let (_temp, worktree) = sample_worktree();
        let task_meta = TaskMeta {
            task_id: "task-1".to_string(),
            role: "agents".to_string(),
            agent_id: Some("agent-1".to_string()),
            card_id: Some("card-1".to_string()),
            planner_chat_id: Some("planner-task-1-1".to_string()),
        };
        let config = SubchatConfig {
            parent_inherited_launch: None,
            runner_lease_token: None,
            native_job_fence: None,
            unlimited_configured_steps: false,
            history_source_model: None,
            tool_name: "subagent".to_string(),
            stateful: true,
            autonomous_no_confirm: false,
            auto_approve_editing_tools: true,
            auto_approve_dangerous_commands: true,
            chat_id: None,
            title: Some("Subchat".to_string()),
            parent_id: Some("parent".to_string()),
            link_type: Some("subagent".to_string()),
            root_chat_id: Some("root".to_string()),
            tools: ToolsPolicy::Only(vec!["cat".to_string()]),
            max_steps: 3,
            prepend_system_prompt: false,
            wrap_up: None,
            task_meta: Some(task_meta.clone()),
            worktree: Some(worktree.clone()),
            model: "model".to_string(),
            mode: "agent".to_string(),
            n_ctx: 4096,
            implicit_context_window: false,
            max_new_tokens: 512,
            temperature: None,
            reasoning_effort: Some(ReasoningEffort::Low),
            cache_control: crate::llm::params::CacheControl::Ephemeral,
            parent_tool_call_id: None,
            parent_subchat_tx: None,
            abort_flag: None,
            abort_token: None,
            soft_abort: false,
            activity_stamp: None,
            background_agent_id: None,
            subchat_depth: 1,
            final_step_force_answer: false,
            buddy_meta: None,
            step_progress: None,
            trace_parent: TraceParent::unattributed(),
            bound_scope: None,
        };

        let thread = stateful_thread_from_config("subchat-1", &config);

        assert_eq!(thread.id, "subchat-1");
        assert_eq!(thread.context_tokens_cap, Some(4096));
        assert_eq!(thread.auto_compression_cap, Some(2457));
        assert!(!thread.auto_compression_cap_pending);
        assert_eq!(thread.auto_compression_cap, Some(2457));
        assert!(!thread.auto_compression_cap_pending);
        assert_eq!(thread.task_meta, Some(task_meta));
        assert_eq!(thread.worktree, Some(worktree));
        assert_eq!(thread.tool_use, "cat");
        assert_eq!(thread.parent_id.as_deref(), Some("parent"));
        assert_eq!(thread.root_chat_id.as_deref(), Some("root"));
        assert!(thread.auto_approve_editing_tools);
        assert!(thread.auto_approve_dangerous_commands);
    }

    #[test]
    fn stateful_thread_from_config_preserves_disabled_approval_flags() {
        let config = test_subchat_config();

        let thread = stateful_thread_from_config("subchat-1", &config);

        assert!(!thread.auto_approve_editing_tools);
        assert!(!thread.auto_approve_dangerous_commands);
    }

    #[test]
    fn stateful_subchat_from_planner_uses_hidden_task_role() {
        let task_meta = TaskMeta {
            task_id: "task-1".to_string(),
            role: "planner".to_string(),
            agent_id: None,
            card_id: None,
            planner_chat_id: Some("planner-task-1-1".to_string()),
        };
        let config = SubchatConfig {
            parent_inherited_launch: None,
            runner_lease_token: None,
            native_job_fence: None,
            unlimited_configured_steps: false,
            history_source_model: None,
            tool_name: "subagent".to_string(),
            stateful: true,
            autonomous_no_confirm: false,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            chat_id: None,
            title: Some("Subagent: Gathering Files".to_string()),
            parent_id: Some("planner-task-1-1".to_string()),
            link_type: Some("gather_files".to_string()),
            root_chat_id: Some("planner-task-1-1".to_string()),
            tools: ToolsPolicy::Only(vec!["cat".to_string(), "tree".to_string()]),
            max_steps: 3,
            prepend_system_prompt: false,
            wrap_up: None,
            task_meta: Some(task_meta),
            worktree: None,
            model: "model".to_string(),
            mode: "agent".to_string(),
            n_ctx: 4096,
            implicit_context_window: false,
            max_new_tokens: 512,
            temperature: None,
            reasoning_effort: None,
            cache_control: crate::llm::params::CacheControl::Ephemeral,
            parent_tool_call_id: None,
            parent_subchat_tx: None,
            abort_flag: None,
            abort_token: None,
            soft_abort: false,
            activity_stamp: None,
            background_agent_id: None,
            subchat_depth: 1,
            final_step_force_answer: false,
            buddy_meta: None,
            step_progress: None,
            trace_parent: TraceParent::unattributed(),
            bound_scope: None,
        };

        let thread = stateful_thread_from_config("subchat-1", &config);

        assert_eq!(
            thread.task_meta.as_ref().map(|m| m.role.as_str()),
            Some("subchats")
        );
        assert_eq!(
            thread.task_meta.as_ref().map(|m| m.task_id.as_str()),
            Some("task-1")
        );
        assert_eq!(thread.parent_id.as_deref(), Some("planner-task-1-1"));
        assert_eq!(thread.link_type.as_deref(), Some("gather_files"));
        assert_eq!(thread.root_chat_id.as_deref(), Some("planner-task-1-1"));
    }

    #[tokio::test]
    async fn subchat_worktree_config_inherits_scope_from_parent_session() {
        let gcx = make_test_gcx().await;
        let (_temp, worktree) = sample_worktree();
        let parent_chat_id = "parent-session-chat".to_string();
        let sessions = gcx.chat_sessions.clone();
        {
            let mut sessions_write = sessions.write().await;
            let mut parent_session = crate::chat::types::ChatSession::new(parent_chat_id.clone());
            parent_session.thread.worktree = Some(worktree.clone());
            sessions_write.insert(
                parent_chat_id.clone(),
                Arc::new(tokio::sync::Mutex::new(parent_session)),
            );
        }

        let resolved = resolve_subchat_worktree(gcx, Some(&parent_chat_id), None).await;

        assert_eq!(resolved, Some(worktree));
    }

    #[tokio::test]
    async fn subchat_worktree_config_prefers_current_parent_scope_over_parent_session() {
        let gcx = make_test_gcx().await;
        let (_stored_temp, stored_worktree) = sample_worktree();
        let (_current_temp, mut current_worktree) = sample_worktree();
        current_worktree.id = "wt-current-parent-scope".to_string();
        let parent_chat_id = "parent-explicit-chat".to_string();
        let sessions = gcx.chat_sessions.clone();
        {
            let mut sessions_write = sessions.write().await;
            let mut parent_session = crate::chat::types::ChatSession::new(parent_chat_id.clone());
            parent_session.thread.worktree = Some(stored_worktree);
            sessions_write.insert(
                parent_chat_id.clone(),
                Arc::new(tokio::sync::Mutex::new(parent_session)),
            );
        }

        let resolved =
            resolve_subchat_worktree(gcx, Some(&parent_chat_id), Some(current_worktree.clone()))
                .await;

        assert_eq!(resolved, Some(current_worktree));
    }

    #[tokio::test]
    async fn subchat_worktree_config_does_not_invent_scope_when_parent_has_none() {
        let gcx = make_test_gcx().await;
        let parent_chat_id = "parent-without-worktree".to_string();
        let sessions = gcx.chat_sessions.clone();
        {
            let mut sessions_write = sessions.write().await;
            sessions_write.insert(
                parent_chat_id.clone(),
                Arc::new(tokio::sync::Mutex::new(
                    crate::chat::types::ChatSession::new(parent_chat_id.clone()),
                )),
            );
        }

        let resolved = resolve_subchat_worktree(gcx, Some(&parent_chat_id), None).await;

        assert_eq!(resolved, None);
    }

    #[tokio::test]
    async fn subchat_worktree_lookup_falls_back_to_parent_trajectory() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        }
        let service = crate::worktrees::service::WorktreeService::new(cache, source).unwrap();
        let created = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                branch: Some("refact/chat/subchat-parent".to_string()),
                chat_id: Some("parent-trajectory-chat".to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let worktree = created.worktree.meta.clone();
        let parent_chat_id = "parent-trajectory-chat".to_string();
        let thread = ThreadParams {
            id: parent_chat_id.clone(),
            title: "Parent".to_string(),
            model: "model".to_string(),
            worktree: Some(worktree.clone()),
            ..Default::default()
        };
        let messages = vec![ChatMessage::new("user".to_string(), "hello".to_string())];
        save_trajectory_as(gcx.clone(), &thread, &messages).await;

        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if parent_thread_worktree(gcx.clone(), &parent_chat_id)
                    .await
                    .is_some()
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("checkpoint should persist the parent worktree");
        assert_eq!(
            parent_thread_worktree(gcx, &parent_chat_id).await,
            Some(worktree)
        );
    }

    #[tokio::test]
    async fn subchat_worktree_active_detached_session_does_not_restore_stale_trajectory_scope() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        }
        let service = crate::worktrees::service::WorktreeService::new(cache, source).unwrap();
        let created = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                branch: Some("refact/chat/subchat-detached-parent".to_string()),
                chat_id: Some("parent-detached-chat".to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let parent_chat_id = "parent-detached-chat".to_string();
        let persisted_thread = ThreadParams {
            id: parent_chat_id.clone(),
            title: "Parent".to_string(),
            model: "model".to_string(),
            worktree: Some(created.worktree.meta.clone()),
            ..Default::default()
        };
        let messages = vec![ChatMessage::new("user".to_string(), "hello".to_string())];
        save_trajectory_as(gcx.clone(), &persisted_thread, &messages).await;
        let sessions = gcx.chat_sessions.clone();
        {
            let mut sessions_write = sessions.write().await;
            sessions_write.insert(
                parent_chat_id.clone(),
                Arc::new(tokio::sync::Mutex::new(
                    crate::chat::types::ChatSession::new(parent_chat_id.clone()),
                )),
            );
        }

        assert_eq!(parent_thread_worktree(gcx, &parent_chat_id).await, None);
    }

    #[tokio::test]
    async fn subchat_worktree_registers_stateful_child_reference() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        let service = crate::worktrees::service::WorktreeService::new(cache, source).unwrap();
        let created = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                branch: Some("refact/chat/subchat-child-reference".to_string()),
                chat_id: Some("parent-ref-chat".to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let config = SubchatConfig {
            parent_inherited_launch: None,
            runner_lease_token: None,
            native_job_fence: None,
            unlimited_configured_steps: false,
            history_source_model: None,
            tool_name: "subagent".to_string(),
            stateful: true,
            autonomous_no_confirm: false,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            chat_id: Some("child-ref-chat".to_string()),
            title: Some("Subchat".to_string()),
            parent_id: Some("parent-ref-chat".to_string()),
            link_type: Some("subagent".to_string()),
            root_chat_id: Some("parent-ref-chat".to_string()),
            tools: ToolsPolicy::Only(vec!["cat".to_string()]),
            max_steps: 1,
            prepend_system_prompt: false,
            wrap_up: None,
            task_meta: None,
            worktree: Some(created.worktree.meta.clone()),
            model: "model".to_string(),
            mode: "agent".to_string(),
            n_ctx: 4096,
            implicit_context_window: false,
            max_new_tokens: 512,
            temperature: None,
            reasoning_effort: None,
            cache_control: crate::llm::params::CacheControl::Ephemeral,
            parent_tool_call_id: None,
            parent_subchat_tx: None,
            abort_flag: None,
            abort_token: None,
            soft_abort: false,
            activity_stamp: None,
            background_agent_id: None,
            subchat_depth: 1,
            final_step_force_answer: false,
            buddy_meta: None,
            step_progress: None,
            trace_parent: TraceParent::unattributed(),
            bound_scope: None,
        };
        let thread = stateful_thread_from_config("child-ref-chat", &config);
        let mut config = config;
        config.runner_lease_token = Some("checkout-runner".into());
        config.abort_flag = Some(Arc::new(AtomicBool::new(false)));

        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let mut messages = vec![ChatMessage::new(
            "user".into(),
            "retained runner history".into(),
        )];
        let mut tool_message = ChatMessage::new("assistant".into(), String::new());
        // Timing merges use the assistant identity, as assigned to real provider replies.
        tool_message.message_id = "timed-assistant".into();
        tool_message.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id": "timed-call", "type": "function",
            "function": {"name": "cat", "arguments": "{}"}
        }))
        .unwrap()]);
        messages.push(tool_message);
        let mut tool_result = ChatMessage::new("tool".into(), "retained result".into());
        tool_result.tool_call_id = "timed-call".into();
        messages.push(tool_result);
        let _runner_guard = super::install_stateful_subchat_session(
            &app,
            "child-ref-chat",
            &config,
            &messages,
            None,
        )
        .await
        .unwrap();
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get("child-ref-chat")
            .cloned()
            .unwrap();
        assert_eq!(
            session.lock().await.runtime.state,
            crate::chat::types::SessionState::Idle
        );
        let before = serde_json::to_value(&session.lock().await.thread).unwrap();
        assert!(!before["worktree"]["id"].as_str().unwrap().is_empty());
        let registry_before = serde_json::to_value(service.load_registry().await.unwrap()).unwrap();
        let transition = crate::chat::worktree_lifecycle::try_transition_lock(&session).unwrap();
        let error = super::save_subchat_trajectory(&app, &config, &thread, &messages)
            .await
            .unwrap_err();
        assert!(error.contains("transition in progress"));
        assert_eq!(
            serde_json::to_value(&session.lock().await.thread).unwrap(),
            before
        );
        assert_eq!(
            serde_json::to_value(service.load_registry().await.unwrap()).unwrap(),
            registry_before
        );
        drop(transition);
        super::save_subchat_trajectory(&app, &config, &thread, &messages)
            .await
            .unwrap();
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let loaded = crate::chat::trajectories::load_trajectory_for_chat(gcx, "child-ref-chat")
            .await
            .unwrap();
        let mut appended = messages.clone();
        appended.push(ChatMessage::new(
            "assistant".into(),
            "checkpoint output".into(),
        ));
        assert!(session
            .lock()
            .await
            .stamp_tool_call_timing("timed-call", Some(100), None));
        super::save_subchat_trajectory(&app, &config, &thread, &appended)
            .await
            .unwrap();
        session.lock().await.trajectory_dirty = true;
        assert_eq!(
            session.lock().await.runtime.state,
            crate::chat::types::SessionState::Idle
        );
        let mut final_messages = appended.clone();
        final_messages.push(ChatMessage::new("assistant".into(), "final output".into()));
        assert!(session
            .lock()
            .await
            .stamp_tool_call_timing("timed-call", None, Some(200)));
        super::save_subchat_trajectory(&app, &config, &thread, &final_messages)
            .await
            .unwrap();
        let call = &mut final_messages[1].tool_calls.as_mut().unwrap()[0];
        call.started_at_ms = Some(100);
        call.completed_at_ms = Some(200);
        assert_eq!(
            serde_json::to_value(&session.lock().await.messages).unwrap(),
            serde_json::to_value(&final_messages).unwrap()
        );
        let bytes = std::fs::read(&loaded.source_path).unwrap();
        session
            .lock()
            .await
            .add_message(ChatMessage::new("user".into(), "foreign live edit".into()));
        let error = super::save_subchat_trajectory(&app, &config, &thread, &final_messages)
            .await
            .unwrap_err();
        assert!(error.contains("no longer owns"));
        assert_eq!(
            session
                .lock()
                .await
                .messages
                .last()
                .unwrap()
                .content
                .content_text_only(),
            "foreign live edit"
        );
        assert_eq!(std::fs::read(&loaded.source_path).unwrap(), bytes);
        {
            let mut session = session.lock().await;
            session.mirror_runner_messages(final_messages.clone());
            session.thread.worktree = None;
        }
        let error = super::save_subchat_trajectory(
            &app,
            &config,
            &thread,
            &[ChatMessage::new(
                "user".into(),
                "stale runner replacement".into(),
            )],
        )
        .await
        .unwrap_err();
        assert!(error.contains("scope or ownership changed"));
        assert!(session.lock().await.thread.worktree.is_none());
        assert_eq!(
            session.lock().await.messages[0].content.content_text_only(),
            "retained runner history"
        );
        assert_eq!(std::fs::read(&loaded.source_path).unwrap(), bytes);
        assert_eq!(thread.worktree, Some(created.worktree.meta.clone()));

        let view = service
            .get_worktree(&created.worktree.meta.id)
            .await
            .unwrap();
        assert_eq!(view.reference_count, 2);
        assert!(view
            .references
            .iter()
            .any(|reference| reference.chat_id.as_deref() == Some("parent-ref-chat")));
        assert!(view
            .references
            .iter()
            .any(|reference| reference.chat_id.as_deref() == Some("child-ref-chat")));
    }

    #[tokio::test]
    async fn runner_progress_survives_a_rebase_in_progress_but_finishing_needs_the_branch() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("repo");
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        let service = crate::worktrees::service::WorktreeService::new(cache, source).unwrap();
        let branch = "refact/subagent/rebasing-child";
        let created = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                branch: Some(branch.to_string()),
                chat_id: Some("rebasing-parent".to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let root = created.worktree.meta.root.clone();
        let chat_id = "rebasing-child";
        let mut config = super::test_support::minimal_config(chat_id, "rebasing-parent");
        config.worktree = Some(created.worktree.meta.clone());
        config.runner_lease_token = Some("rebasing-runner".into());
        config.abort_flag = Some(Arc::new(AtomicBool::new(false)));
        let app = AppState::from_gcx(gcx.clone()).await;
        let mut messages = vec![ChatMessage::new("user".into(), "rewrite the branch".into())];
        let _runner =
            super::install_stateful_subchat_session(&app, chat_id, &config, &messages, None)
                .await
                .unwrap();
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new(
                gcx.clone(),
                4096,
                1,
                false,
                vec![],
                chat_id.to_string(),
                None,
                "model".to_string(),
                None,
                None,
            )
            .await,
        ));
        let progress = new_subchat_progress(Vec::new());
        for name in ["one", "two"] {
            fs::write(root.join(format!("{name}.txt")), name).unwrap();
            run_git(&root, &["add", "."]);
            run_git(&root, &["commit", "-m", name]);
        }
        // Like `git rebase -i` stopped at an `edit` step: HEAD is detached
        // until the rebase is continued or aborted.
        let stopped = Command::new("git")
            .args(["rebase", "--exec", "false", "HEAD~1"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(!stopped.status.success());

        messages.push(ChatMessage::new(
            "assistant".into(),
            "stopped at the edit".into(),
        ));
        super::persist_subchat_progress(&ccx, &config, &progress, &messages)
            .await
            .expect("progress made during a rebase is kept, not refused");
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get(chat_id)
            .cloned()
            .unwrap();
        assert_eq!(session.lock().await.messages.len(), messages.len());

        // The save that ends a successful run (what `run_subchat` calls) needs
        // the branch back, and says how to get there.
        messages.push(ChatMessage::new("assistant".into(), "all done".into()));
        let finishing =
            super::save_ended_subchat_trajectory(&app, &config, chat_id, &messages, false)
                .await
                .unwrap_err();
        assert!(
            finishing.contains("detached HEAD")
                && finishing.contains(branch)
                && finishing.contains("git rebase --continue")
                && finishing.contains("git rebase --abort"),
            "{finishing}"
        );
        // An aborted run is not finished work: it keeps progress custody.
        super::save_ended_subchat_trajectory(&app, &config, chat_id, &messages, true)
            .await
            .expect("an aborted run mid-rebase keeps its progress");
        assert_eq!(session.lock().await.messages.len(), messages.len());

        // Without an operation in progress a detached HEAD is still refused.
        run_git(&root, &["rebase", "--abort"]);
        run_git(&root, &["checkout", "--detach"]);
        messages.push(ChatMessage::new("assistant".into(), "detached".into()));
        let refused = super::persist_subchat_progress(&ccx, &config, &progress, &messages)
            .await
            .unwrap_err();
        assert!(
            refused.starts_with(
                "Runner progress save refused; retained progress and delivery payloads:"
            ) && refused.contains("detached HEAD"),
            "{refused}"
        );
        for aborted in [false, true] {
            let ended =
                super::save_ended_subchat_trajectory(&app, &config, chat_id, &messages, aborted)
                    .await
                    .unwrap_err();
            assert!(
                ended.contains("detached HEAD"),
                "aborted={aborted}: {ended}"
            );
        }
        let finishing =
            super::save_ended_subchat_trajectory(&app, &config, chat_id, &messages, false)
                .await
                .unwrap_err();
        assert!(
            finishing.contains(&format!("Check out '{branch}' again")),
            "{finishing}"
        );

        run_git(&root, &["checkout", branch]);
        super::save_ended_subchat_trajectory(&app, &config, chat_id, &messages, false)
            .await
            .unwrap();
        assert_eq!(session.lock().await.messages.len(), messages.len());
    }

    #[test]
    fn test_parse_subchat_cache_control_rejects_invalid_values() {
        let err = parse_subchat_cache_control("bad_cache_agent", Some("forever")).unwrap_err();

        assert!(err.contains("invalid cache_control 'forever'"));
        assert!(err.contains("bad_cache_agent"));
        assert!(err.contains("expected: off, ephemeral"));
    }

    #[tokio::test]
    async fn test_resolve_subchat_model_errors_when_light_model_missing() {
        let gcx = make_test_gcx().await;
        let default_model_id = "openai/gpt-4o".to_string();

        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            default_model_id.clone(),
            chat_model_record(
                &default_model_id,
                128_000,
                "https://api.openai.com/v1/chat/completions",
            ),
        );
        caps.defaults.chat_default_model = default_model_id;

        install_caps(gcx.clone(), caps).await;

        let params = SubchatParameters {
            subchat_model_type: ChatModelType::Light,
            subchat_model: String::new(),
            subchat_n_ctx: 128_000,
            subchat_max_new_tokens: 8_192,
            subchat_temperature: None,
            subchat_tokens_for_rag: 0,
            subchat_reasoning_effort: None,
            subchat_cache_control: crate::llm::params::CacheControl::Ephemeral,
        };

        let err = resolve_subchat_model(gcx, &params).await.unwrap_err();
        assert!(err.contains("Light model is not set up"));
        assert!(err.contains("Default model settings"));
    }

    #[tokio::test]
    async fn test_resolve_subchat_model_errors_when_endpoint_empty() {
        let gcx = make_test_gcx().await;
        let default_model_id = "openai/gpt-4o".to_string();
        let thinking_model_id = "broken/o1".to_string();

        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            default_model_id.clone(),
            chat_model_record(
                &default_model_id,
                128_000,
                "https://api.openai.com/v1/chat/completions",
            ),
        );
        caps.chat_models.insert(
            thinking_model_id.clone(),
            chat_model_record(&thinking_model_id, 128_000, ""),
        );
        caps.defaults.chat_default_model = default_model_id;
        caps.defaults.chat_light_model = "openai/gpt-4o-mini".to_string();
        caps.defaults.chat_thinking_model = thinking_model_id.clone();

        install_caps(gcx.clone(), caps).await;

        let params = SubchatParameters {
            subchat_model_type: ChatModelType::Thinking,
            subchat_model: String::new(),
            subchat_n_ctx: 128_000,
            subchat_max_new_tokens: 8_192,
            subchat_temperature: None,
            subchat_tokens_for_rag: 0,
            subchat_reasoning_effort: None,
            subchat_cache_control: crate::llm::params::CacheControl::Ephemeral,
        };

        let err = resolve_subchat_model(gcx, &params).await.unwrap_err();
        assert!(err.contains("Thinking model 'broken/o1' is misconfigured"));
        assert!(err.contains("an empty LLM endpoint URL"));
        assert!(err.contains("Default model settings"));
    }

    #[tokio::test]
    async fn test_resolve_subchat_model_errors_when_endpoint_relative() {
        let gcx = make_test_gcx().await;
        let default_model_id = "openai/gpt-4o".to_string();
        let thinking_model_id = "openai/o1".to_string();

        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            default_model_id.clone(),
            chat_model_record(
                &default_model_id,
                128_000,
                "https://api.openai.com/v1/chat/completions",
            ),
        );
        caps.chat_models.insert(
            thinking_model_id.clone(),
            chat_model_record(&thinking_model_id, 128_000, "/v1/chat/completions"),
        );
        caps.defaults.chat_default_model = default_model_id;
        caps.defaults.chat_thinking_model = thinking_model_id.clone();

        install_caps(gcx.clone(), caps).await;

        let params = SubchatParameters {
            subchat_model_type: ChatModelType::Thinking,
            subchat_model: String::new(),
            subchat_n_ctx: 128_000,
            subchat_max_new_tokens: 8_192,
            subchat_temperature: None,
            subchat_tokens_for_rag: 0,
            subchat_reasoning_effort: None,
            subchat_cache_control: crate::llm::params::CacheControl::Ephemeral,
        };

        let err = resolve_subchat_model(gcx, &params).await.unwrap_err();
        assert!(err.contains("Thinking model 'openai/o1' is misconfigured"));
        assert!(err.contains("an invalid LLM endpoint URL"));
        assert!(err.contains("Default model settings"));
    }

    #[tokio::test]
    async fn test_resolve_subchat_params_names_gather_files_light_model_requirement() {
        let gcx = make_test_gcx().await;
        let config_dir = gcx.config_dir.clone();
        global_configs_try_create_all(&config_dir).await.unwrap();
        crate::yaml_configs::customization_registry::get_project_registry_for_root(
            gcx.clone(),
            None,
            false,
        )
        .await
        .unwrap();

        let thinking_model_id = "openai/gpt-5".to_string();
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            thinking_model_id.clone(),
            chat_model_record(
                &thinking_model_id,
                128_000,
                "https://api.openai.com/v1/chat/completions",
            ),
        );
        caps.defaults.chat_default_model = thinking_model_id.clone();
        caps.defaults.chat_thinking_model = thinking_model_id;

        install_caps(gcx.clone(), caps).await;

        let err = resolve_subchat_params(gcx, "title_generation")
            .await
            .unwrap_err();

        assert!(err.contains("Light model required by subagent 'title_generation'"));
        assert!(err.contains("model_type: light"));
        assert!(err.contains("Default model settings"));
    }

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn invalid_project_recovery_file_does_not_fail_a_subchat_request() {
        crate::runtime_settings::reset_for_test();
        let ccx = abort_test_ccx().await;
        ccx.lock().await.chat_id = "subchat-invalid-recovery-file".into();
        let workspace = tempfile::tempdir().unwrap();
        let (app, chat_id) = {
            let context = ccx.lock().await;
            (context.app.clone(), context.chat_id.clone())
        };
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let path = crate::runtime_settings::project_coordination_path(workspace.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "recovery_max_retries: 101\n").unwrap();
        *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 4096,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
        let session = Arc::new(tokio::sync::Mutex::new(
            crate::chat::types::ChatSession::new(chat_id.clone()),
        ));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        super::install_model_fixture(
            &chat_id,
            vec![super::ChoiceFinal {
                content: "done".into(),
                ..Default::default()
            }],
            None,
        );
        let result = super::subchat_stream(
            ccx,
            "model",
            "agent",
            vec![ChatMessage::new("user".into(), "work".into())],
            vec![],
            false,
            None,
            128,
            None,
            CacheControl::Off,
            false,
            None,
            false,
        )
        .await;
        let fixture = super::take_model_fixture(&chat_id).unwrap();
        crate::runtime_settings::reset_for_test();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fixture.requests.len(), 1);
        // The chat is at rest, so the notice is shown at once instead of waiting in the queue.
        let source = serde_json::json!("chat.recovery_settings");
        let live = session.lock().await;
        let notices = live
            .messages
            .iter()
            .chain(live.post_tool_side_effects.iter())
            .filter(|m| m.extra.get("event").and_then(|e| e.get("source")) == Some(&source))
            .map(|message| message.content.content_text_only())
            .collect::<Vec<_>>();
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("recovery_max_retries") && notice.contains("global")),
            "{notices:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn a_subchat_notice_belongs_to_the_turn_that_started_it() {
        // `None`: the parent stays in the turn that started the subchat, which shows the notice.
        // `Some(stop)`: the parent stops, or takes a new prompt, while the subchat prepares.
        for moves_on in [None, Some(false), Some(true)] {
            crate::runtime_settings::reset_for_test();
            let ccx = abort_test_ccx().await;
            let chat_id = format!("subchat-notice-owner-{}", uuid::Uuid::new_v4());
            ccx.lock().await.chat_id = chat_id.clone();
            let workspace = tempfile::tempdir().unwrap();
            let app = ccx.lock().await.app.clone();
            *app.gcx.documents_state.workspace_folders.lock().unwrap() =
                vec![workspace.path().to_path_buf()];
            let path = crate::runtime_settings::project_coordination_path(workspace.path());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "recovery_max_retries: 101\n").unwrap();
            *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
            let mut caps = CodeAssistantCaps::default();
            caps.chat_models.insert(
                "model".into(),
                Arc::new(ChatModelRecord {
                    base: BaseModelRecord {
                        id: "model".into(),
                        tokenizer: "fake".into(),
                        n_ctx: 4096,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            );
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
            let mut parent = crate::chat::types::ChatSession::new(chat_id.clone());
            parent.add_message(ChatMessage::new("user".into(), "first".into()));
            let session = Arc::new(tokio::sync::Mutex::new(parent));
            app.chat
                .sessions
                .write()
                .await
                .insert(chat_id.clone(), session.clone());
            super::install_model_fixture(
                &chat_id,
                vec![super::ChoiceFinal {
                    content: "done".into(),
                    ..Default::default()
                }],
                None,
            );
            let (entered, release) = (
                Arc::new(tokio::sync::Notify::new()),
                Arc::new(tokio::sync::Notify::new()),
            );
            let subchat = tokio::spawn(super::SUBCHAT_PREPARE_GATE.scope(
                (entered.clone(), release.clone()),
                async move {
                    super::subchat_stream(
                        ccx,
                        "model",
                        "agent",
                        vec![ChatMessage::new("user".into(), "work".into())],
                        vec![],
                        false,
                        None,
                        128,
                        None,
                        CacheControl::Off,
                        false,
                        None,
                        false,
                    )
                    .await
                },
            ));
            // The parent moves on while the subchat prepares its request.
            entered.notified().await;
            {
                let mut live = session.lock().await;
                match moves_on {
                    Some(true) => {
                        live.abort_stream();
                        live.abort_flag.store(false, Ordering::SeqCst);
                    }
                    Some(false) => {
                        live.add_message(ChatMessage::new("user".into(), "second".into()));
                    }
                    None => {}
                }
            }
            release.notify_one();
            let result = subchat.await.unwrap();
            let _ = super::take_model_fixture(&chat_id);
            crate::runtime_settings::reset_for_test();
            assert!(result.is_ok(), "{result:?}");
            let source = serde_json::json!("chat.recovery_settings");
            let live = session.lock().await;
            let notices = live
                .messages
                .iter()
                .chain(live.post_tool_side_effects.iter())
                .filter(|m| m.extra.get("event").and_then(|e| e.get("source")) == Some(&source))
                .count();
            assert_eq!(
                notices,
                usize::from(moves_on.is_none()),
                "case {moves_on:?}: the notice must show in the turn that started the subchat only"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn subchat_reads_recovery_settings_from_its_chat_project_not_the_first_root() {
        crate::runtime_settings::reset_for_test();
        let ccx = abort_test_ccx().await;
        ccx.lock().await.chat_id = "subchat-two-project-roots".into();
        let (first, own) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (app, chat_id) = {
            let context = ccx.lock().await;
            (context.app.clone(), context.chat_id.clone())
        };
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![first.path().to_path_buf(), own.path().to_path_buf()];
        let write = |root: &Path, yaml: &str| {
            let path = crate::runtime_settings::project_coordination_path(root);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, yaml).unwrap();
            path
        };
        write(first.path(), "recovery_max_retries: 101\n");
        write(own.path(), "recovery_max_retries: 2\n");
        *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let mut caps = CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: "model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 4096,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
        let mut session = crate::chat::types::ChatSession::new(chat_id.clone());
        session.work_project_root = Some(own.path().to_path_buf());
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session.clone());
        let done = || super::ChoiceFinal {
            content: "done".into(),
            ..Default::default()
        };
        super::install_model_fixture(&chat_id, vec![done(), done()], None);
        let subchat = |ccx| {
            super::subchat_stream(
                ccx,
                "model",
                "agent",
                vec![ChatMessage::new("user".into(), "work".into())],
                vec![],
                false,
                None,
                128,
                None,
                CacheControl::Off,
                false,
                None,
                false,
            )
        };
        // A chat at rest shows the notice at once; a busy one keeps it queued.
        let notices = |session: &crate::chat::types::ChatSession| {
            let source = serde_json::json!("chat.recovery_settings");
            session
                .messages
                .iter()
                .chain(session.post_tool_side_effects.iter())
                .filter(|m| m.extra.get("event").and_then(|e| e.get("source")) == Some(&source))
                .map(|message| message.content.content_text_only())
                .collect::<Vec<_>>()
        };
        let valid_own = subchat(ccx.clone()).await;
        let after_valid_own = notices(&*session.lock().await);
        let own_path = write(own.path(), "recovery_max_retries: 102\n");
        let invalid_own = subchat(ccx).await;
        let after_invalid_own = notices(&*session.lock().await);
        let fixture = super::take_model_fixture(&chat_id).unwrap();
        crate::runtime_settings::reset_for_test();
        assert!(
            valid_own.is_ok() && invalid_own.is_ok(),
            "{valid_own:?} {invalid_own:?}"
        );
        assert_eq!(fixture.requests.len(), 2);
        assert!(
            after_valid_own.is_empty(),
            "the first root's file was read: {after_valid_own:?}"
        );
        let own_path = own_path.display().to_string();
        assert!(
            after_invalid_own
                .iter()
                .any(|notice| notice.contains(&own_path)),
            "{after_invalid_own:?}"
        );
    }
}
