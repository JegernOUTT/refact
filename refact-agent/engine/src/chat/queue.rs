use chrono::Utc;
use std::collections::{BTreeSet, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex as AMutex;
use tracing::warn;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::chat::internal_roles::{self, mode_switch_event_with_diff, EventSubkind};
use crate::files_correction::get_project_dirs;
use crate::yaml_configs::customization_registry::get_mode_config;
use crate::yaml_configs::customization_types::ModeConfig;

use refact_chat_api::{PromptOutcome, PromptOutcomeKind};
use refact_core::chat_types::{AT_COMMAND_RESULT_EXTRA_KEY, REBUILT_SUMMARY_EXTRA_KEY};

use super::content::parse_content_with_attachments;
use super::generation::start_generation;
use super::goal_verifier::{
    should_verify_goal_on_done, verify_goal_before_completion, GoalCompletionGateOutcome,
};
use super::tools::{execute_session_batch, resolve_tool_call_aliases_with_catalog};
use super::trajectories::maybe_save_trajectory_background;
use super::types::*;
use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::{WorktreeMeta, WorktreeReference};

#[path = "command_handlers.rs"]
pub mod command_handlers;
#[cfg(test)]
pub(crate) use command_handlers::{BrowserSnapshotFixture, BROWSER_SNAPSHOT_FIXTURE};
#[cfg(any(test, feature = "test-support"))]
pub use command_handlers::{latch_answer_turn, latch_turn_origin};

/// Runs one command through the queue dispatcher; `true` when it finished.
#[cfg(test)]
pub(crate) async fn run_command_for_test(
    app: AppState,
    session: Arc<AMutex<ChatSession>>,
    request: CommandRequest,
) -> bool {
    command_handlers::handle_queue_command(app, session, request).await
        == command_handlers::QueueCommandOutcome::Finished
}

pub fn worktree_activation_message(worktree: &WorktreeMeta) -> ChatMessage {
    let branch = worktree.branch.as_deref().unwrap_or("unknown");
    let base = worktree.base_branch.as_deref().unwrap_or("unknown");
    let landing = if worktree.is_adopted() {
        "Refact did not create this worktree. Whoever did reviews and merges the changes, so leave them here."
    } else {
        "To merge completed work, call `worktree_merge` or use the Worktrees UI merge action."
    };
    ChatMessage {
        role: "cd_instruction".to_string(),
        content: ChatContent::SimpleText(format!(
            "💿 WORKTREE_ENABLED\n\nActive worktree scope is now ON for this chat.\n\n- Worktree id: `{}`\n- Branch: `{}`\n- Base/target branch: `{}`\n- Worktree root: `{}`\n- Source workspace root: `{}`\n\nEffects for this thread:\n- File reads, edits, shell commands, searches, and @file resolution should operate inside the worktree root unless a tool explicitly says otherwise.\n- Treat the main workspace as the merge target and do not edit it directly for this chat.\n- Use relative paths as usual; absolute paths outside the worktree may be rejected or remapped.\n- {landing}\n- If you need to leave the isolated scope, ask the user to detach the worktree first.",
            worktree.id,
            branch,
            base,
            worktree.root.display(),
            worktree.source_workspace_root.display()
        )),
        tool_call_id: "worktree_enabled".to_string(),
        ..Default::default()
    }
}

pub fn worktree_disabled_message(worktree: Option<&WorktreeMeta>) -> ChatMessage {
    let previous = worktree
        .map(|worktree| {
            let branch = worktree.branch.as_deref().unwrap_or("unknown");
            format!(
                "\n\nPrevious worktree scope:\n- Worktree id: `{}`\n- Branch: `{}`\n- Worktree root: `{}`",
                worktree.id,
                branch,
                worktree.root.display()
            )
        })
        .unwrap_or_default();
    ChatMessage {
        role: "cd_instruction".to_string(),
        content: ChatContent::SimpleText(format!(
            "💿 WORKTREE_DISABLED\n\nActive worktree scope is now OFF for this chat. File reads, edits, shell commands, searches, and @file resolution should use the main workspace again.{previous}"
        )),
        tool_call_id: "worktree_disabled".to_string(),
        ..Default::default()
    }
}

fn manual_context_files_message(context_files: &[serde_json::Value]) -> Option<ChatMessage> {
    let validated: Vec<crate::call_validation::ContextFile> = context_files
        .iter()
        .filter_map(|file| serde_json::from_value(file.clone()).ok())
        .collect();
    (!validated.is_empty()).then(|| ChatMessage {
        message_id: Uuid::new_v4().to_string(),
        role: "context_file".to_string(),
        content: ChatContent::ContextFiles(validated),
        tool_call_id: "manual_memory_enrichment".to_string(),
        ..Default::default()
    })
}

fn user_message_with_client_message_id(
    content: ChatContent,
    client_message_id: Option<String>,
    author: Option<&refact_chat_api::MessageAuthor>,
) -> ChatMessage {
    let mut message = ChatMessage {
        message_id: Uuid::new_v4().to_string(),
        role: "user".to_string(),
        content,
        ..Default::default()
    };
    super::author::stamp(&mut message, author);
    if let Some(client_message_id) = client_message_id {
        message.extra.insert(
            CLIENT_MESSAGE_ID_EXTRA_KEY.to_string(),
            serde_json::Value::String(client_message_id),
        );
    }
    message
}

async fn aborted_before_start_generation(
    session_arc: &Arc<AMutex<super::types::ChatSession>>,
) -> bool {
    let mut session = session_arc.lock().await;
    if session.yield_next_step() {
        return true;
    }
    if !session.user_interrupt_flag.load(Ordering::SeqCst) {
        return false;
    }
    session.drop_turn_settings();
    session.live_diagnostics.clear_accepted();
    session.abort_flag.store(false, Ordering::SeqCst);
    session.user_interrupt_flag.store(false, Ordering::SeqCst);
    if session.runtime.state == SessionState::Generating {
        session.set_runtime_state(SessionState::Idle, None);
    }
    session.queue_notify.notify_one();
    true
}

pub(crate) fn reject_guard(session: &mut ChatSession, request_id: &str, error: String) {
    crate::chat::decision_receipts::transition(session, request_id, "stale", Some(error.clone()));
    session.emit(ChatEvent::Ack {
        client_request_id: request_id.to_string(),
        accepted: false,
        result: Some(serde_json::json!({"error": error})),
    });
    let snapshot = session.snapshot();
    session.emit(snapshot);
}

/// Refuses a destructive history command because it would change or erase a message that has
/// a discussion thread. The `result` names the locked message and the branch alternative.
pub(crate) fn reject_locked_message(
    session: &mut ChatSession,
    request_id: &str,
    locked: &crate::chat::collaboration::history::LockedMessage,
) {
    crate::chat::decision_receipts::transition(session, request_id, "stale", Some(locked.error()));
    session.emit(ChatEvent::Ack {
        client_request_id: request_id.to_string(),
        accepted: false,
        result: Some(locked.to_json()),
    });
    let snapshot = session.snapshot();
    session.emit(snapshot);
}

pub(super) fn is_guarded_retry(command: &ChatCommand) -> bool {
    matches!(
        command,
        ChatCommand::RetryFromIndex {
            expected_message_id: Some(_),
            ..
        } | ChatCommand::RetryFromIndex {
            expected_settings_revision: Some(_),
            ..
        }
    )
}

pub(super) const RETRY_BUSY: &str = "Retry is unavailable while this chat is busy or paused.";

pub(super) fn guarded_retry_blocked_at_dispatch(session: &ChatSession) -> bool {
    session.closed
        || session.runner_lease.is_some()
        || session.turn_depth > 0
        || matches!(
            session.runtime.state,
            SessionState::ExecutingTools | SessionState::Paused | SessionState::WaitingIde
        )
        || session.runtime.interruption.is_some()
        || session.planner_paused()
        || session.interruptible_waits > 0
        || session.draft_message.is_some()
        || session.draft_usage.is_some()
        || session.stream_started_at.is_some()
        || session.runtime.paused
        || !session.runtime.pause_reasons.is_empty()
        || session.confirmation_paused_at.is_some()
        || session.planner_pause_pending_tools
        || session.has_pending_tool_result_window()
        || session.pending_context_rebuild.is_some()
        || session.pending_mode_handoff.is_some()
        || session.pending_browser_message.is_some()
        || super::context_rebuild::compression_attempt_active(session)
}

pub(super) fn validate_retry_guard(
    session: &ChatSession,
    command: &ChatCommand,
) -> Result<(), String> {
    let ChatCommand::RetryFromIndex {
        index,
        expected_message_id,
        expected_settings_revision,
        ..
    } = command
    else {
        return Ok(());
    };
    let (message_id, settings_revision) = match (expected_message_id, expected_settings_revision) {
        (None, None) => return Ok(()),
        (Some(message_id), Some(settings_revision)) => (message_id, settings_revision),
        _ => {
            return Err(
                "Retry requires both expected_message_id and expected_settings_revision".into(),
            )
        }
    };
    if session.closed
        || message_id.is_empty()
        || !session
            .messages
            .get(*index)
            .is_some_and(|message| message.role == "user" && &message.message_id == message_id)
    {
        return Err("The user message at the retry index has changed; reopen the edit.".into());
    }
    if settings_revision != &String::from(session.settings_revision()) {
        return Err(
            "Chat settings changed before retry; review the current settings and try again.".into(),
        );
    }
    Ok(())
}

fn reject_unappended_send(session: &mut ChatSession, request_id: &str, error: String) {
    crate::chat::app_context::release(&session.chat_id, request_id);
    if session
        .settings
        .get_mut()
        .unwrap()
        .sends
        .receipt(request_id)
        .is_some()
    {
        session.publish_send_event(refact_chat_api::SendEvent::SubmissionRejected {
            request_id: request_id.to_owned(),
            reason: error.clone(),
            phase: "before_append".into(),
            retryable: true,
        });
    }
    reject_guard(session, request_id, error);
}

fn reject_queued_command(session: &mut ChatSession, request: &CommandRequest, error: String) {
    if matches!(request.command, ChatCommand::UserMessage { .. }) {
        reject_unappended_send(session, &request.client_request_id, error);
    } else {
        reject_guard(session, &request.client_request_id, error);
    }
}

pub(crate) fn prepare_guarded_command(
    session: &mut ChatSession,
    request: &CommandRequest,
) -> Result<(), String> {
    validate_guarded_command(session, request)?;
    apply_guarded_command_authority(session, request)
}

pub(super) fn validate_guarded_command(
    session: &ChatSession,
    request: &CommandRequest,
) -> Result<(), String> {
    if session.runner_lease.is_some() {
        return Err("Background runner owns this conversation; use the parent conversation or agent lifecycle controls".into());
    }
    if session.runtime.interruption.is_some()
        && matches!(
            request.command,
            ChatCommand::Regenerate { .. }
                | ChatCommand::UserMessage { .. }
                | ChatCommand::RetryFromIndex { .. }
        )
    {
        return Err(
            "Execution interrupted; recover in the owning planner with restart_agent(card, resume)"
                .into(),
        );
    }
    if let Some(guard) = &request.supervision_guard {
        if request.native_approval_guard.is_some() || request.priority {
            return Err("supervision cannot carry native approval or priority authority".into());
        }
        crate::supervision::authority::validate_chat_command(
            guard,
            &session.chat_id,
            &request.command,
        )?;
    }
    if request.native_approval_guard.is_some()
        && (request.priority
            || !matches!(
                request.command,
                ChatCommand::ToolDecision { .. }
                    | ChatCommand::ToolDecisions { .. }
                    | ChatCommand::BrowserContextDecision { .. }
            ))
    {
        return Err("native approval guard is not valid for this command".into());
    }
    Ok(())
}

pub(super) fn apply_guarded_command_authority(
    session: &ChatSession,
    request: &CommandRequest,
) -> Result<(), String> {
    if request.supervision_guard.is_none()
        && matches!(
            request.command,
            ChatCommand::UserMessage { .. }
                | ChatCommand::RetryFromIndex { .. }
                | ChatCommand::Abort { .. }
                | ChatCommand::SetParams { .. }
                | ChatCommand::GoalControl { .. }
                | ChatCommand::SetGoal { .. }
                | ChatCommand::SetGoalBudget { .. }
                | ChatCommand::AnswerQuestions { .. }
                | ChatCommand::SubmitQuestionResponse { .. }
                | ChatCommand::UpdateMessage { .. }
                | ChatCommand::RemoveMessage { .. }
                | ChatCommand::PatchMessages { .. }
        )
    {
        crate::supervision::authority::invalidate_chat(&session.chat_id)?;
    }
    Ok(())
}

fn consume_native_guard(
    session: &mut ChatSession,
    guard: Option<&refact_chat_api::NativeApprovalGuard>,
    root: Option<&str>,
    request_id: &str,
) -> bool {
    let Some(guard) = guard else {
        return true;
    };
    match crate::chat::decision_receipts::find(session, request_id) {
        Err(_) => return false,
        Ok(Some(receipt))
            if receipt.status != "queued" || receipt.engine_identity != guard.engine_identity =>
        {
            return false
        }
        _ => {}
    }
    let result = if root != Some(guard.project_root.as_str()) {
        Err("Native project changed; refresh before responding".into())
    } else {
        crate::chat::native_decisions::validate_native_approval(
            session,
            root.unwrap_or_default(),
            &guard.engine_identity,
            &guard.source_version,
        )
    };
    if let Err(error) = result {
        reject_guard(session, request_id, error);
        return false;
    }
    true
}

fn consume_tool_guard(
    session: &mut ChatSession,
    guard: Option<&refact_chat_api::NativeApprovalGuard>,
    root: Option<&str>,
    request_id: &str,
    decisions: &[ToolDecisionItem],
) -> bool {
    if !consume_native_guard(session, guard, root, request_id) {
        return false;
    }
    if guard.is_some() {
        if let Ok(Some(receipt)) = crate::chat::decision_receipts::find(session, request_id) {
            if decisions.len() != 1
                || decisions[0].tool_call_id != receipt.target_id
                || Some(decisions[0].accepted) != receipt.accepted
            {
                reject_guard(
                    session,
                    request_id,
                    "Queued decision payload does not match immutable receipt".into(),
                );
                return false;
            }
        }
        let mut ids = BTreeSet::new();
        if session.runtime.state != SessionState::Paused
            || decisions.is_empty()
            || decisions.iter().any(|decision| {
                !ids.insert(&decision.tool_call_id)
                    || session
                        .runtime
                        .accepted_tool_ids
                        .contains(&decision.tool_call_id)
                    || !session.runtime.pause_reasons.iter().any(|reason| {
                        reason.reason_type == "confirmation"
                            && reason.tool_call_id == decision.tool_call_id
                    })
            })
        {
            reject_guard(
                session,
                request_id,
                "Native tool approval is not pending".into(),
            );
            return false;
        }
    }
    true
}

async fn native_guard_root(
    app: &AppState,
    guard: Option<&refact_chat_api::NativeApprovalGuard>,
) -> Option<String> {
    if guard.is_none() {
        return None;
    }
    crate::chat::native_decisions::decision_root(app).await.ok()
}

fn command_triggers_generation(cmd: &ChatCommand) -> bool {
    matches!(
        cmd,
        ChatCommand::UserMessage { .. }
            | ChatCommand::RetryFromIndex { .. }
            | ChatCommand::Regenerate {}
            | ChatCommand::StartCompressionContinuation {}
    )
}

fn reset_stale_abort_for_selected_turn(session: &mut ChatSession, command: &ChatCommand) {
    if command_triggers_generation(command)
        || matches!(
            command,
            ChatCommand::UpdateMessage {
                regenerate: true,
                ..
            } | ChatCommand::RemoveMessage {
                regenerate: true,
                ..
            }
        )
    {
        session.abort_flag.store(false, Ordering::SeqCst);
        session.user_interrupt_flag.store(false, Ordering::SeqCst);
    }
}

fn answer_questions_content(tool_call_id: &str, answers: &[QuestionAnswer]) -> String {
    serde_json::json!({"type":"ask_questions_answer","tool_call_id":tool_call_id,"answers":answers})
        .to_string()
}

fn next_state_after_released_answer(session: &ChatSession) -> SessionState {
    if !session.runtime.pause_reasons.is_empty() {
        SessionState::Paused
    } else if session
        .pending_questions
        .iter()
        .any(|set| set.status == PendingQuestionStatus::Pending)
    {
        SessionState::WaitingUserInput
    } else {
        SessionState::Idle
    }
}

fn reject_question_answers(session: &mut ChatSession, client_request_id: &str, error: String) {
    if session.runtime.state == SessionState::Generating {
        session.set_runtime_state(next_state_after_released_answer(session), None);
    }
    session.emit(ChatEvent::Ack {
        client_request_id: client_request_id.to_string(),
        accepted: false,
        result: Some(serde_json::json!({ "error": error })),
    });
    let snapshot = session.snapshot();
    session.emit(snapshot);
    session.queue_notify.notify_one();
}

#[cfg(test)]
fn release_answer_questions_failure(
    session: &mut ChatSession,
    client_request_id: &str,
    error: String,
    emit_snapshot: bool,
) {
    session.append_error_message_deduped(&error);
    session.emit(ChatEvent::Ack {
        client_request_id: client_request_id.to_string(),
        accepted: false,
        result: Some(serde_json::json!({ "error": error.clone() })),
    });
    if emit_snapshot {
        let snapshot = session.snapshot();
        session.emit(snapshot);
    }
    if session.runtime.state == SessionState::Generating {
        session.set_runtime_state(SessionState::Error, Some(error));
    } else {
        let compression_phase = session.compression_phase;
        let compression_reason = session.compression_reason;
        let event = session.runtime_update_event(
            SessionState::Error,
            Some(error),
            false,
            compression_phase,
            compression_reason,
        );
        session.emit(event);
    }
    session.queue_notify.notify_one();
}

fn note_user_turn_resets_goal_pursuit(session: &mut ChatSession) {
    session.goal_reset_no_progress();
    session.reactivate_goal_stopped_by_manual_abort();
}

fn drain_redundant_regenerates(
    queue: &mut VecDeque<CommandRequest>,
    priority: bool,
) -> Vec<String> {
    let mut removed = Vec::new();
    while queue.front().is_some_and(|request| {
        request.priority == priority && matches!(request.command, ChatCommand::Regenerate {})
    }) {
        if let Some(request) = queue.pop_front() {
            removed.push(request.client_request_id);
        }
    }
    removed
}

pub fn find_allowed_command_while_paused(queue: &VecDeque<CommandRequest>) -> Option<usize> {
    for (i, req) in queue.iter().enumerate() {
        match &req.command {
            ChatCommand::ToolDecision {
                ..
            }
            | ChatCommand::ToolDecisions {
                ..
            }
            | ChatCommand::AnswerQuestions {
                ..
            }
            | ChatCommand::SubmitQuestionResponse {
                ..
            }
            | ChatCommand::Abort {} => {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

pub fn find_allowed_command_while_waiting_ide(queue: &VecDeque<CommandRequest>) -> Option<usize> {
    for (i, req) in queue.iter().enumerate() {
        match &req.command {
            ChatCommand::IdeToolResult {
                ..
            }
            | ChatCommand::Abort {} => {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

fn explicit_auto_compression_cap(patch: &serde_json::Value) -> Option<Option<usize>> {
    let cap = patch.get("auto_compression_cap")?;
    if cap.is_null() {
        Some(None)
    } else {
        cap.as_u64().map(|value| Some(value as usize))
    }
}

pub(crate) fn apply_live_setparams_patch(
    session: &mut ChatSession,
    patch: &serde_json::Value,
) -> (bool, serde_json::Value) {
    apply_setparams_patch(&mut session.thread, patch)
}

pub fn apply_setparams_patch(
    thread: &mut ThreadParams,
    patch: &serde_json::Value,
) -> (bool, serde_json::Value) {
    let mut changed = false;
    if let Some(value) = patch.get("recovery_policy") {
        let parsed = if value.is_null() {
            Ok(None)
        } else {
            serde_json::from_value::<refact_core::recovery::RecoveryPolicyOverrides>(value.clone())
                .map(Some)
        };
        if let Ok(policy) = parsed {
            let policy = policy.filter(|p| !p.is_empty());
            if policy
                .as_ref()
                .map(|p| p.resolve(Default::default()).is_ok())
                .unwrap_or(true)
                && thread.recovery_policy != policy
            {
                thread.recovery_policy = policy;
                changed = true;
            }
        }
    }

    if let Some(model) = patch.get("model").and_then(|v| v.as_str()) {
        if thread.model != model {
            thread.model = model.to_string();
            if super::codex_modes::selected(thread).is_some() {
                thread.reasoning_effort = None;
            }
            thread.sent_provider_history = None;
            thread.codex_developer_instructions = true;
            // Clear provider-specific state that's invalid across models.
            // OpenAI Responses API previous_response_id is tied to a specific
            // model+endpoint; switching models makes it invalid.
            if thread.previous_response_id.is_some() {
                tracing::info!("Clearing previous_response_id on model switch");
                thread.previous_response_id = None;
            }
            changed = true;
        }
    }
    if let Some(mode) = patch.get("mode").and_then(|v| v.as_str()) {
        let normalized_mode =
            crate::yaml_configs::customization_registry::map_legacy_mode_to_id(mode);
        if thread.mode != normalized_mode {
            thread.mode = normalized_mode.to_string();
            thread.sent_provider_history = None;
            thread.codex_developer_instructions = true;
            changed = true;
        }
    }
    if let Some(boost_val) = patch.get("boost_reasoning") {
        let new_boost = if boost_val.is_null() {
            None
        } else if let Some(boost) = boost_val.as_bool() {
            Some(boost)
        } else {
            thread.boost_reasoning
        };
        if thread.boost_reasoning != new_boost {
            thread.boost_reasoning = new_boost;
            changed = true;
        }
    }
    if let Some(effort_val) = patch.get("reasoning_effort") {
        let new_val = if effort_val.is_null() {
            None
        } else if let Some(effort) = effort_val.as_str() {
            if effort.is_empty() {
                None
            } else {
                Some(effort.to_string())
            }
        } else {
            thread.reasoning_effort.clone()
        };
        if thread.reasoning_effort != new_val {
            thread.reasoning_effort = new_val;
            changed = true;
        }
    }
    if let Some(budget_val) = patch.get("thinking_budget") {
        if budget_val.is_null() {
            if thread.thinking_budget.is_some() {
                thread.thinking_budget = None;
                changed = true;
            }
        } else if let Some(b) = budget_val.as_u64() {
            let new_val = Some(b as usize);
            if thread.thinking_budget != new_val {
                thread.thinking_budget = new_val;
                changed = true;
            }
        }
    }
    if let Some(temp_val) = patch.get("temperature") {
        if temp_val.is_null() {
            if thread.temperature.is_some() {
                thread.temperature = None;
                changed = true;
            }
        } else if let Some(t) = temp_val.as_f64() {
            let new_val = Some((t as f32).clamp(0.0, 2.0));
            if thread.temperature != new_val {
                thread.temperature = new_val;
                changed = true;
            }
        }
        // Invalid type (not null, not number) - ignore, keep current value
    }
    if let Some(freq_val) = patch.get("frequency_penalty") {
        if freq_val.is_null() {
            if thread.frequency_penalty.is_some() {
                thread.frequency_penalty = None;
                changed = true;
            }
        } else if let Some(f) = freq_val.as_f64() {
            let new_val = Some((f as f32).clamp(-2.0, 2.0));
            if thread.frequency_penalty != new_val {
                thread.frequency_penalty = new_val;
                changed = true;
            }
        }
        // Invalid type - ignore
    }
    if let Some(max_val) = patch.get("max_tokens") {
        if max_val.is_null() {
            if thread.max_tokens.is_some() {
                thread.max_tokens = None;
                changed = true;
            }
        } else if let Some(m) = max_val.as_u64() {
            let new_val = Some((m as usize).min(1_000_000));
            if thread.max_tokens != new_val {
                thread.max_tokens = new_val;
                changed = true;
            }
        }
        // Invalid type - ignore
    }
    if let Some(parallel_val) = patch.get("parallel_tool_calls") {
        if parallel_val.is_null() {
            if thread.parallel_tool_calls.is_some() {
                thread.parallel_tool_calls = None;
                changed = true;
            }
        } else if let Some(p) = parallel_val.as_bool() {
            let new_val = Some(p);
            if thread.parallel_tool_calls != new_val {
                thread.parallel_tool_calls = new_val;
                changed = true;
            }
        }
        // Invalid type - ignore
    }
    if let Some(tool_use) = patch.get("tool_use").and_then(|v| v.as_str()) {
        if thread.tool_use != tool_use {
            thread.tool_use = tool_use.to_string();
            changed = true;
        }
    }
    if let Some(cap) = patch.get("context_tokens_cap") {
        if cap.is_null() {
            if thread.context_tokens_cap.is_some() {
                thread.context_tokens_cap = None;
                changed = true;
            }
        } else if let Some(n) = cap.as_u64() {
            let new_cap = Some(n as usize);
            if thread.context_tokens_cap != new_cap {
                thread.context_tokens_cap = new_cap;
                changed = true;
            }
        }
        // Invalid type (not null, not number) - ignore, keep current value
    }
    if let Some(cap) = explicit_auto_compression_cap(patch) {
        if thread.auto_compression_cap_pending {
            thread.auto_compression_cap_pending = false;
            changed = true;
        }
        if cap.is_none() {
            thread.auto_compression_cap_pending = true;
            changed = true;
        }
        if thread.auto_compression_cap != cap {
            thread.auto_compression_cap = cap;
            changed = true;
        }
    }
    if let Some(include) = patch.get("include_project_info").and_then(|v| v.as_bool()) {
        if thread.include_project_info != include {
            thread.include_project_info = include;
            changed = true;
        }
    }
    if let Some(val) = patch
        .get("auto_approve_editing_tools")
        .and_then(|v| v.as_bool())
    {
        if thread.auto_approve_editing_tools != val {
            thread.auto_approve_editing_tools = val;
            changed = true;
        }
    }
    if let Some(val) = patch
        .get("auto_approve_dangerous_commands")
        .and_then(|v| v.as_bool())
    {
        if thread.auto_approve_dangerous_commands != val {
            thread.auto_approve_dangerous_commands = val;
            changed = true;
        }
    }
    if let Some(val) = patch.get("autonomous_no_confirm").and_then(|v| v.as_bool()) {
        if thread.autonomous_no_confirm != val {
            thread.autonomous_no_confirm = val;
            changed = true;
        }
    }
    if let Some(val) = patch.get("auto_enrichment_enabled") {
        if val.is_null() {
            if thread.auto_enrichment_enabled.is_some() {
                thread.auto_enrichment_enabled = None;
                changed = true;
            }
        } else if let Some(b) = val.as_bool() {
            let new_val = Some(b);
            if thread.auto_enrichment_enabled != new_val {
                thread.auto_enrichment_enabled = new_val;
                changed = true;
            }
        }
    }
    if let Some(val) = patch.get("auto_compact_enabled") {
        if val.is_null() {
            if thread.auto_compact_enabled.is_some() {
                thread.auto_compact_enabled = None;
                changed = true;
            }
        } else if let Some(b) = val.as_bool() {
            let new_val = Some(b);
            if thread.auto_compact_enabled != new_val {
                thread.auto_compact_enabled = new_val;
                changed = true;
            }
        }
    }
    if let Some(task_meta_value) = patch.get("task_meta") {
        if !task_meta_value.is_null() {
            if let Ok(task_meta) =
                serde_json::from_value::<super::types::TaskMeta>(task_meta_value.clone())
            {
                let new_task_meta = Some(task_meta);
                if thread.task_meta != new_task_meta {
                    thread.task_meta = new_task_meta;
                    changed = true;
                }
            }
        }
    }
    if let Some(v) = patch.get("buddy_meta") {
        if let Ok(meta) =
            serde_json::from_value::<Option<refact_buddy_core::types::BuddyThreadMeta>>(v.clone())
        {
            thread.buddy_meta = meta;
            changed = true;
        }
    }
    if let Some(parent_id) = patch.get("parent_id").and_then(|v| v.as_str()) {
        let new_val = if parent_id.is_empty() {
            None
        } else {
            Some(parent_id.to_string())
        };
        if thread.parent_id != new_val {
            thread.parent_id = new_val;
            changed = true;
        }
    }
    if let Some(link_type) = patch.get("link_type").and_then(|v| v.as_str()) {
        let new_val = if link_type.is_empty() {
            None
        } else {
            Some(link_type.to_string())
        };
        if thread.link_type != new_val {
            thread.link_type = new_val;
            changed = true;
        }
    }
    if let Some(root_chat_id) = patch.get("root_chat_id").and_then(|v| v.as_str()) {
        let new_val = if root_chat_id.is_empty() {
            None
        } else {
            Some(root_chat_id.to_string())
        };
        if thread.root_chat_id != new_val {
            thread.root_chat_id = new_val;
            changed = true;
        }
    }

    if let Some(worktree_val) = patch.get("worktree") {
        if worktree_val.is_null() && thread.worktree.is_some() {
            thread.worktree = None;
            changed = true;
        }
    }

    let mut sanitized_patch = patch.clone();
    if let Some(obj) = sanitized_patch.as_object_mut() {
        if obj.contains_key("recovery_policy") {
            obj.insert(
                "recovery_policy".into(),
                serde_json::json!(thread.recovery_policy),
            );
        }
    }
    if let Some(obj) = sanitized_patch.as_object_mut() {
        obj.remove("type");
        obj.remove("chat_id");
        obj.remove("seq");
        obj.remove("worktree_id");
        obj.remove("checkpoints_enabled");
        if let Some(value) = patch.get("code_mode_enabled") {
            if value.is_null() || value.is_boolean() {
                obj.insert(
                    // Accept legacy toggles as no-ops without changing stored history.
                    "code_mode_enabled".into(),
                    serde_json::json!(true),
                );
            } else {
                obj.remove("code_mode_enabled");
            }
        }
        if patch.get("mode").and_then(|v| v.as_str()).is_some() {
            obj.insert("mode".to_string(), serde_json::json!(thread.mode));
        }
        if let Some(worktree_val) = patch.get("worktree") {
            if worktree_val.is_null() {
                obj.insert("worktree".to_string(), serde_json::Value::Null);
            } else {
                obj.remove("worktree");
            }
        }
    }

    (changed, sanitized_patch)
}

const MODE_SWITCH_TOOL_NAMES_LIMIT: usize = 20;

fn mode_switch_bool_delta(from: bool, to: bool) -> serde_json::Value {
    serde_json::json!({
        "from": from,
        "to": to,
        "changed": from != to,
    })
}

fn mode_switch_tool_delta(from: &BTreeSet<String>, to: &BTreeSet<String>) -> serde_json::Value {
    let names: Vec<_> = to
        .difference(from)
        .take(MODE_SWITCH_TOOL_NAMES_LIMIT)
        .cloned()
        .collect();
    let count = to.difference(from).count();
    serde_json::json!({
        "count": count,
        "names": names,
        "truncated": count > MODE_SWITCH_TOOL_NAMES_LIMIT,
    })
}

fn tool_confirm_changed(from: &ModeConfig, to: &ModeConfig) -> bool {
    from.tool_confirm.rules.len() != to.tool_confirm.rules.len()
        || from
            .tool_confirm
            .rules
            .iter()
            .zip(&to.tool_confirm.rules)
            .any(|(from, to)| from.match_pattern != to.match_pattern || from.action != to.action)
}

pub(crate) fn mode_switch_diff(from: &ModeConfig, to: &ModeConfig) -> serde_json::Value {
    let from_tools: BTreeSet<_> = from.tools.iter().cloned().collect();
    let to_tools: BTreeSet<_> = to.tools.iter().cloned().collect();
    let tool_confirm_changed = tool_confirm_changed(from, to);
    serde_json::json!({
        "resolved": true,
        "tools": {
            "added": mode_switch_tool_delta(&from_tools, &to_tools),
            "removed": mode_switch_tool_delta(&to_tools, &from_tools),
        },
        "system_prompt": {
            "changed": from.prompt != to.prompt,
        },
        "permissions": {
            "allow_integrations": mode_switch_bool_delta(
                from.allow_integrations,
                to.allow_integrations,
            ),
            "allow_mcp": mode_switch_bool_delta(from.allow_mcp, to.allow_mcp),
            "allow_subagents": mode_switch_bool_delta(
                from.allow_subagents,
                to.allow_subagents,
            ),
        },
        "tool_confirm": {
            "changed": tool_confirm_changed,
            "from_rules_count": from.tool_confirm.rules.len(),
            "to_rules_count": to.tool_confirm.rules.len(),
        },
        "thread_defaults": {
            "auto_approve_editing_tools": mode_switch_bool_delta(
                from.thread_defaults.auto_approve_editing_tools.unwrap_or(false),
                to.thread_defaults.auto_approve_editing_tools.unwrap_or(false),
            ),
            "auto_approve_dangerous_commands": mode_switch_bool_delta(
                from.thread_defaults.auto_approve_dangerous_commands.unwrap_or(false),
                to.thread_defaults.auto_approve_dangerous_commands.unwrap_or(false),
            ),
        },
    })
}

pub(crate) async fn add_mode_switch_event_and_plan_if_changed(
    app: AppState,
    session: &mut ChatSession,
    old_mode: &str,
    reason: Option<&str>,
    source: &str,
) -> bool {
    let new_mode = session.thread.mode.clone();
    if new_mode == old_mode {
        return false;
    }

    let model_id = if session.thread.model.is_empty() {
        None
    } else {
        Some(session.thread.model.as_str())
    };
    let from_config = get_mode_config(app.gcx.clone(), old_mode, model_id).await;
    let to_config = get_mode_config(app.gcx.clone(), &new_mode, model_id).await;
    let diff = match (&from_config, &to_config) {
        (Some(from), Some(to)) => mode_switch_diff(from, to),
        _ => serde_json::json!({"resolved": false}),
    };
    session.add_message(mode_switch_event_with_diff(
        source, old_mode, &new_mode, reason, diff,
    ));

    if session.goal.is_some()
        && session
            .try_accepted_control_projection()
            .is_ok_and(|projection| {
                crate::chat::goal_role::current_goal_plan(
                    &projection.messages,
                    crate::runtime_settings::plan_projection_limits(),
                    false,
                )
                .is_none()
            })
    {
        if let Some(mode_config) = to_config {
            let plan_template = mode_config.plan_template.trim();
            if !plan_template.is_empty() {
                let rendered = super::prompts::render_mode_plan_template(
                    app,
                    plan_template,
                    &mode_config.title,
                    session.thread.include_project_info,
                    &session.thread.task_meta,
                )
                .await;
                if !rendered.trim().is_empty() {
                    session.install_plan(&new_mode, rendered.trim());
                }
            }
        }
    }

    true
}

fn epoch_ms_now() -> u64 {
    Utc::now().timestamp_millis().max(0) as u64
}

fn goal_exists_including_pending(session: &ChatSession) -> bool {
    session.goal.is_some()
        || crate::chat::goal_role::current_base_goal(session).is_some()
        || session
            .post_tool_side_effects
            .iter()
            .any(|message| message.role == internal_roles::GOAL_ROLE)
}

fn goal_queued_for_install(session: &ChatSession) -> bool {
    session
        .post_tool_side_effects
        .iter()
        .chain(
            session
                .pending_deliveries
                .iter()
                .flat_map(|delivery| delivery.messages.iter()),
        )
        .any(|message| message.role == internal_roles::GOAL_ROLE)
}

pub fn ensure_set_goal_allowed(session: &ChatSession) -> Result<(), String> {
    if session.project_goal_custody.is_some() {
        return Err("this chat already controls a durable goal; recover that work instead of installing another goal".into());
    }
    if !goal_exists_including_pending(session) {
        return Ok(());
    }
    let replaceable = !goal_queued_for_install(session)
        && session.goal.as_ref().is_some_and(|goal| {
            !goal.active && !matches!(goal.owner, Some(refact_chat_api::GoalOwner::Task { .. }))
        });
    if replaceable {
        Ok(())
    } else {
        Err("goal already exists; use update_goal".to_string())
    }
}

pub(crate) fn foreign_goal_owner_hint(session: &ChatSession) -> Option<String> {
    let goal = session.goal.as_ref()?;
    goal.transferred_to
        .clone()
        .or_else(|| match &goal.owner {
            Some(refact_chat_api::GoalOwner::Chat {
                id,
            }) if *id != session.chat_id => Some(id.clone()),
            _ => None,
        })
        .or_else(|| {
            (session.thread.link_type.as_deref() == Some("branch"))
                .then(|| session.thread.parent_id.clone())
                .flatten()
        })
        .filter(|id| !id.is_empty() && *id != session.chat_id)
}

pub fn unowned_goal_error(session: &ChatSession, action: &str) -> String {
    let owner = foreign_goal_owner_hint(session)
        .map(|id| format!(" (owned by chat `{id}`; {action} it there)"))
        .unwrap_or_default();
    format!(
        "this chat does not own the goal{owner}; call set_goal to start a new goal in this chat"
    )
}

fn goal_delta_count_including_pending(session: &ChatSession) -> usize {
    crate::chat::goal_role::effective_goal_delta_count(&session.accepted_control_projection())
}

fn update_goal_result(
    seq: usize,
    truncation: Option<internal_roles::PlanDeltaTruncation>,
) -> serde_json::Value {
    let Some(truncation) = truncation else {
        return serde_json::json!({"seq": seq, "truncated": false});
    };
    serde_json::json!({
        "seq": seq,
        "truncated": true,
        "original_chars": truncation.original_chars,
        "kept_chars": truncation.kept_chars,
    })
}

fn handle_set_goal_command(
    session: &mut ChatSession,
    content: String,
    budget: Option<GoalBudget>,
    criteria: Option<Vec<GoalCriterion>>,
    plan: Option<refact_chat_api::GoalPlanInstall>,
) -> Result<serde_json::Value, String> {
    if content.trim().is_empty() {
        return Err("argument `content` must be non-empty".to_string());
    }
    ensure_set_goal_allowed(session)?;
    let current_mode =
        crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&session.thread.mode)
            .to_string();
    let budget = match budget {
        Some(mut budget) => {
            budget.explicit = true;
            budget.migrate_legacy_default_hard_limits()
        }
        None => GoalBudget::default(),
    };
    let plan_meta = plan
        .as_ref()
        .map(|p| crate::chat::goal_role::goal_plan_metadata(&p.content, &current_mode))
        .transpose()?;
    let report = session.install_goal_with_criteria(
        &current_mode,
        &content,
        true,
        budget,
        criteria.unwrap_or_default(),
    );
    if current_mode == "plan"
        || session
            .thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| meta.role == "planner")
    {
        session.goal_set_status_reason(GoalStatus::Paused, "awaiting user approval");
    }
    if let Some(meta) = plan_meta {
        let mutation =
            refact_chat_api::GoalPlanMutation::Install(refact_chat_api::GoalPlanInstall {
                content: meta["content"].as_str().unwrap_or_default().into(),
            });
        for message in crate::chat::goal_role::prepare_goal_update(
            session,
            None,
            Some(&mutation),
            "chat.command.set_goal",
        )? {
            session.add_message(message);
        }
    }
    session.add_message(internal_roles::event(
        EventSubkind::SystemNotice,
        "chat.command.set_goal",
        serde_json::json!({"version": report.version}),
        format!("Goal updated to v{}", report.version),
    ));
    Ok(serde_json::json!({
        "version": report.version,
        "supersedes": report.supersedes,
    }))
}

fn handle_set_goal_budget_command(
    session: &mut ChatSession,
    mut budget: GoalBudget,
) -> Result<serde_json::Value, String> {
    if session.goal.is_none() {
        return Err("no goal to set budget for; call set_goal first".to_string());
    }

    let view = refact_core::active_context::active_context(&session.messages)
        .map_err(|e| e.to_string())?;
    let mut messages = if session.task_goal_messages.is_some() {
        session.try_accepted_control_projection()?.messages
    } else {
        view.messages.clone()
    };
    let Some((base_index, _, _)) = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            crate::chat::goal_role::goal_version(message).map(|version| (index, version, message))
        })
        .max_by_key(|(index, version, _)| (*version, *index))
    else {
        return Err("no goal to set budget for; call set_goal first".to_string());
    };

    budget.explicit = true;
    budget = budget
        .without_hard_limits()
        .migrate_legacy_default_hard_limits();
    let serialized_budget = serde_json::to_value(&budget)
        .map_err(|error| format!("failed to serialize goal budget: {error}"))?;
    let goal_meta = messages[base_index]
        .extra
        .get_mut("goal")
        .and_then(|value| value.as_object_mut())
        .ok_or_else(|| "no goal to set budget for; call set_goal first".to_string())?;
    goal_meta.insert("budget".to_string(), serialized_budget.clone());

    if session.task_goal_messages.is_some() {
        session.task_goal_messages = Some(
            messages
                .into_iter()
                .filter(|message| {
                    matches!(message.role.as_str(), "goal" | "plan")
                        || (message.role == "event"
                            && matches!(
                                message
                                    .extra
                                    .get("event")
                                    .and_then(|event| event.get("subkind"))
                                    .and_then(serde_json::Value::as_str),
                                Some("goal_delta" | "plan_delta" | "goal_pursuit")
                            ))
                })
                .collect(),
        );
    } else {
        session.messages = refact_core::active_context::writeback_active_context(
            &session.messages,
            &view,
            &messages,
        )
        .map_err(|e| e.to_string())?;
        session.refresh_persistence_history();
    }
    session.rebuild_goal_projection_from_messages();
    session.goal_ledger_append(GoalLedgerOp::BudgetSet {
        budget: budget.clone(),
    });
    let budget_status_change = session.goal.as_ref().and_then(|goal| {
        match goal.goal_budget_exhaustion_status_at(epoch_ms_now()) {
            Some(status) if goal.active && goal.status != status => Some(status),
            None if matches!(
                goal.status,
                GoalStatus::BudgetExhausted | GoalStatus::NoProgress
            ) =>
            {
                Some(if goal.active {
                    GoalStatus::Active
                } else {
                    GoalStatus::Paused
                })
            }
            _ => None,
        }
    });
    if let Some(status) = budget_status_change {
        session.goal_set_status_reason(status, "budget_set");
    }
    session.mark_persisted_runtime_changed();
    session.emit_goal_status();

    Ok(serde_json::json!({ "budget": serialized_budget }))
}

fn handle_update_goal_command(
    session: &mut ChatSession,
    note: Option<String>,
    plan: Option<refact_chat_api::GoalPlanMutation>,
    progress: Option<refact_chat_api::goal_progress::WorkProgressUpdate>,
) -> Result<serde_json::Value, String> {
    if note.is_none() && plan.is_none() && progress.is_none() {
        return Err("provide at least one of note, plan, or progress".into());
    }
    if let Some(update) = &progress {
        crate::chat::goal_role::validate_work_progress(session, update)?;
    }
    let messages = if note.is_some() || plan.is_some() {
        crate::chat::goal_role::prepare_goal_update(
            session,
            note.as_deref(),
            plan.as_ref(),
            "chat.command.update_goal",
        )?
    } else {
        Vec::new()
    };
    let seq = goal_delta_count_including_pending(session) + usize::from(note.is_some());
    let truncation = messages.iter().find_map(|m| {
        let p = m.extra.get("event")?.get("payload")?;
        p["truncated"]
            .as_bool()
            .filter(|v| *v)
            .map(|_| internal_roles::PlanDeltaTruncation {
                original_chars: p["original_chars"].as_u64().unwrap_or_default() as usize,
                kept_chars: p["kept_chars"].as_u64().unwrap_or_default() as usize,
            })
    });
    for message in messages {
        session.add_message(message);
    }
    let published = progress.is_some();
    if let Some(progress) = progress {
        let revision = crate::chat::goal_role::goal_revision(session);
        session.publish_work_progress(progress, None, revision);
    }
    if session.task_goal_messages.is_none() {
        session.emit_goal_status();
    }
    let mut result = update_goal_result(seq, truncation);
    if published {
        result["work_progress"] = serde_json::json!(session
            .goal
            .as_ref()
            .and_then(|goal| goal.work_progress.as_ref()));
    }
    Ok(result)
}

pub fn validate_goal_control(session: &ChatSession, action: &str) -> Result<(), String> {
    if session.project_goal_custody.is_some()
        && session.project_goal_run.is_none()
        && action.trim().eq_ignore_ascii_case("resume")
    {
        return Ok(());
    }
    let Some(goal) = session.goal.as_ref() else {
        return Err("no goal to control; call set_goal first".into());
    };
    match action.trim().to_ascii_lowercase().as_str() {
        "pause" | "stop" => Ok(()),
        "clear"
            if session.project_goal_custody.is_some()
                || session.task_goal_messages.is_some()
                || matches!(goal.owner, Some(refact_chat_api::GoalOwner::Task { .. })) =>
        {
            Err(
                "this goal belongs to a task and can't be cleared from the chat; stop it instead"
                    .into(),
            )
        }
        "clear" if goal_queued_for_install(session) => {
            Err("a goal is being installed; try again when the turn ends".into())
        }
        "clear" => Ok(()),
        "resume" if !goal.active => Err(unowned_goal_error(session, "resume")),
        "resume"
            if matches!(
                session.goal_status,
                Some(GoalStatus::Paused | GoalStatus::Stopped)
            ) =>
        {
            Ok(())
        }
        "resume" => Err("goal_control resume requires a paused or stopped goal".into()),
        _ => Err("goal_control action must be pause, resume, stop, or clear".into()),
    }
}

/// Removes the chat's own goal. Its row stays in the history, marked as cleared, and a note tells
/// the model that the goal no longer applies.
fn clear_goal(session: &mut ChatSession) -> Result<(), String> {
    use crate::chat::goal_role::{goal_version, mark_cleared};
    let view = refact_core::active_context::active_context(&session.messages)
        .map_err(|error| error.to_string())?;
    let mut messages = view.messages.clone();
    let marked = messages
        .iter_mut()
        .enumerate()
        .filter_map(|(index, message)| goal_version(message).map(|v| ((v, index), message)))
        .max_by_key(|(latest, _)| *latest)
        .is_some_and(|(_, message)| mark_cleared(message));
    if !marked {
        return Err(
            "this goal was made from a plan of an older Refact version; stop it instead".into(),
        );
    }
    session.messages =
        refact_core::active_context::writeback_active_context(&session.messages, &view, &messages)
            .map_err(|error| error.to_string())?;
    session.refresh_persistence_history();
    session.purge_goal_generated_wakes();
    session.set_goal_projection(None);
    session.set_goal_ledger(Vec::new());
    session.goal_verification_blocked_until_ms = None;
    session.add_message(internal_roles::event(
        EventSubkind::GoalPursuit,
        "chat.command.goal_control",
        serde_json::json!({"kind": "cleared", "at_ms": epoch_ms_now()}),
        "The user removed this chat's goal. It no longer applies.".to_string(),
    ));
    session.mark_persisted_runtime_changed();
    session.emit_goal_status();
    Ok(())
}

fn handle_goal_control_command(
    session: &mut ChatSession,
    action: String,
) -> Result<serde_json::Value, String> {
    validate_goal_control(session, &action)?;
    let normalized = action.trim().to_ascii_lowercase();
    if normalized == "clear" {
        session.clear_goal_stopped_by_abort_marker();
        clear_goal(session)?;
        return Ok(serde_json::json!({"action": normalized}));
    }
    let status = match normalized.as_str() {
        "pause" => GoalStatus::Paused,
        "resume" => GoalStatus::Active,
        "stop" => GoalStatus::Stopped,
        _ => return Err("goal_control action must be pause, resume, stop, or clear".to_string()),
    };
    if normalized == "resume"
        && !matches!(
            session.goal_status,
            Some(GoalStatus::Paused | GoalStatus::Stopped)
        )
    {
        return Err("goal_control resume requires a paused or stopped goal".to_string());
    }
    session.clear_goal_stopped_by_abort_marker();
    if matches!(status, GoalStatus::Paused | GoalStatus::Stopped) {
        session.purge_goal_generated_wakes();
    }
    session.goal_set_status_reason(status, "goal_control");
    if status == GoalStatus::Stopped {
        session.add_message(internal_roles::event(
            EventSubkind::GoalPursuit,
            "chat.command.goal_control",
            serde_json::json!({"kind": "stopped", "trigger": "goal_control", "at_ms": epoch_ms_now()}),
            "Goal pursuit stopped by user.".to_string(),
        ));
    }
    Ok(serde_json::json!({
        "action": normalized,
        "status": status,
    }))
}

/// The command was accepted and then failed: its sender has to learn that too.
fn emit_goal_command_error(session: &mut ChatSession, request_id: &str, error: String) {
    session.emit(ChatEvent::Ack {
        client_request_id: request_id.to_owned(),
        accepted: false,
        result: Some(serde_json::json!({"error": error})),
    });
    session.append_error_message_deduped(&error);
    let event = session.runtime_update_event(
        SessionState::Error,
        Some(error),
        session.is_compressing,
        session.compression_phase,
        session.compression_reason,
    );
    session.emit(event);
}

#[derive(Clone)]
pub struct WorktreeSetParamsUpdate {
    pub worktree: Option<WorktreeMeta>,
    pub previous_worktree: Option<WorktreeMeta>,
    pub changed: bool,
    pub sse_value: serde_json::Value,
}

fn reference_for_thread(
    chat_id: &str,
    thread: &ThreadParams,
    worktree_kind: &str,
) -> WorktreeReference {
    let task_meta = thread.task_meta.as_ref();
    WorktreeReference {
        kind: worktree_kind.to_string(),
        chat_id: Some(chat_id.to_string()),
        task_id: task_meta.map(|meta| meta.task_id.clone()),
        card_id: task_meta.and_then(|meta| meta.card_id.clone()),
        agent_id: task_meta.and_then(|meta| meta.agent_id.clone()),
    }
}

pub(super) async fn worktree_service_from_gcx(
    app: AppState,
    requested_source_root: Option<&std::path::Path>,
) -> Result<WorktreeService, String> {
    let cache_dir = app.paths.cache_dir.clone();
    let project_dirs = get_project_dirs(app.gcx.clone()).await;
    if project_dirs.is_empty() {
        return Err("No project root available".to_string());
    }
    let source_root = match requested_source_root {
        Some(requested) => {
            let requested = tokio::fs::canonicalize(requested).await.map_err(|e| {
                format!(
                    "Failed to resolve worktree source root '{}': {}",
                    requested.display(),
                    e
                )
            })?;
            let requested = dunce::simplified(&requested).to_path_buf();
            let mut matches = false;
            for dir in &project_dirs {
                if tokio::fs::canonicalize(dir)
                    .await
                    .map(|canonical| dunce::simplified(&canonical).to_path_buf() == requested)
                    .unwrap_or(false)
                {
                    matches = true;
                    break;
                }
            }
            if !matches {
                return Err("Worktree source root is not a current workspace directory".to_string());
            }
            requested
        }
        None => project_dirs[0].clone(),
    };
    WorktreeService::new_async(cache_dir, source_root).await
}

async fn remove_thread_reference(
    app: AppState,
    chat_id: &str,
    thread: &ThreadParams,
    worktree: &WorktreeMeta,
) {
    let reference = reference_for_thread(chat_id, thread, &worktree.kind);
    let Ok(service) = worktree_service_from_gcx(app, Some(&worktree.source_workspace_root)).await
    else {
        warn!(
            "Failed to resolve worktree service while detaching '{}'",
            worktree.id
        );
        return;
    };
    if let Err(e) = service.remove_reference(&worktree.id, &reference).await {
        warn!(
            "Failed to remove worktree reference '{}': {}",
            worktree.id, e
        );
    }
}

async fn add_thread_worktree_reference(
    app: AppState,
    chat_id: &str,
    thread: &ThreadParams,
    worktree: &WorktreeMeta,
) -> Option<WorktreeMeta> {
    let service = match worktree_service_from_gcx(app, Some(&worktree.source_workspace_root)).await
    {
        Ok(service) => service,
        Err(e) => {
            warn!(
                "Failed to resolve worktree service while preserving '{}': {}",
                worktree.id, e
            );
            return None;
        }
    };
    let reference = reference_for_thread(chat_id, thread, &worktree.kind);
    // The branch of an adopted worktree may have been switched meanwhile.
    let is_same = |current: &WorktreeMeta| {
        current == worktree || (worktree.is_adopted() && current.id == worktree.id)
    };
    match service.validate_worktree_meta_strict(worktree).await {
        Ok(validated) if is_same(&validated) => {}
        _ => {
            warn!(
                "Branch checkout identity changed for chat '{}'; retain current scope",
                chat_id
            );
            return None;
        }
    }
    match service.add_reference(&worktree.id, reference).await {
        Ok(view) if is_same(&view.meta) => Some(view.meta),
        Ok(_) => {
            warn!("Branch checkout identity changed while adding reference; retain current scope");
            None
        }
        Err(e) => {
            warn!(
                "Failed to add worktree reference '{}' for chat '{}': {}",
                worktree.id, chat_id, e
            );
            None
        }
    }
}

pub(crate) async fn check_worktree_setparams_authority(
    app: &AppState,
    chat_id: &str,
    thread: &ThreadParams,
    patch: &serde_json::Value,
) -> Result<(), String> {
    if patch.get("worktree_id").is_some() && patch.get("worktree").is_some() {
        return Err("ambiguous_worktree_scope: SetParams cannot contain both worktree_id and worktree; attachment unchanged".into());
    }
    let rebinds_worktree = super::worktree_lifecycle::changes_attachment(thread, patch);
    let changes_ownership = super::worktree_lifecycle::changes_scope_identity(thread, patch);
    if rebinds_worktree || changes_ownership {
        let task_agent = super::worktree_lifecycle::has_managed_task_binding(thread)
            || patch
                .get("task_meta")
                .and_then(|meta| meta.get("role"))
                .and_then(|role| role.as_str())
                .is_some_and(|role| matches!(role, "agent" | "agents"));
        if task_agent
            || (changes_ownership && thread.task_meta.is_some())
            || crate::tasks::admission::is_tracked(chat_id).await
        {
            return Err(super::worktree_lifecycle::TASK_SCOPE_REFUSAL.into());
        }
    }
    if rebinds_worktree {
        if let Some(reason) = crate::agents::seal::seal_reason(app, chat_id).await {
            return Err(reason.message());
        }
        if app
            .agents
            .find_agent_id_by_child_chat_id(chat_id)
            .await
            .is_some()
        {
            return Err("Background agent child chats cannot change their worktree".to_string());
        }
    }
    Ok(())
}

pub async fn resolve_worktree_setparams_update(
    app: AppState,
    chat_id: &str,
    thread: &ThreadParams,
    patch: &serde_json::Value,
) -> Result<Option<WorktreeSetParamsUpdate>, String> {
    resolve_worktree_setparams_update_inner(app, chat_id, thread, patch, None).await
}

pub async fn resolve_recovered_worktree_setparams_update(
    app: AppState,
    chat_id: &str,
    thread: &ThreadParams,
    expected: &crate::worktrees::types::WorktreeMeta,
) -> Result<Option<WorktreeSetParamsUpdate>, String> {
    resolve_worktree_setparams_update_inner(
        app,
        chat_id,
        thread,
        &serde_json::json!({"worktree_id": expected.id}),
        Some(expected),
    )
    .await
}

async fn resolve_worktree_setparams_update_inner(
    app: AppState,
    chat_id: &str,
    thread: &ThreadParams,
    patch: &serde_json::Value,
    recovered: Option<&crate::worktrees::types::WorktreeMeta>,
) -> Result<Option<WorktreeSetParamsUpdate>, String> {
    check_worktree_setparams_authority(&app, chat_id, thread, patch).await?;
    if let Some(worktree_id) = patch.get("worktree_id") {
        let worktree_id = worktree_id
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| "worktree_id must be a non-empty string".to_string())?;
        if thread
            .worktree
            .as_ref()
            .map(|worktree| worktree.id.as_str())
            == Some(worktree_id)
        {
            return Ok(None);
        }
        let service = worktree_service_from_gcx(app.clone(), None).await?;
        let view = service.get_worktree(worktree_id).await?;
        if view.meta.kind == "task_agent" {
            return Err(super::worktree_lifecycle::TASK_SCOPE_REFUSAL.into());
        }
        let reference = reference_for_thread(chat_id, thread, &view.meta.kind);
        let view = if let Some(expected) = recovered {
            service
                .add_recovered_chat_reference(worktree_id, chat_id, expected, reference)
                .await?
        } else {
            service.add_reference(worktree_id, reference).await?
        };
        if let Some(old) = thread
            .worktree
            .as_ref()
            .filter(|old| old.id != view.meta.id)
        {
            remove_thread_reference(app, chat_id, thread, old).await;
        }
        let changed = thread
            .worktree
            .as_ref()
            .map(|worktree| worktree.id.as_str())
            != Some(view.meta.id.as_str());
        return Ok(Some(WorktreeSetParamsUpdate {
            worktree: Some(view.meta.clone()),
            previous_worktree: thread.worktree.clone(),
            changed,
            sse_value: serde_json::to_value(view.meta).unwrap_or(serde_json::Value::Null),
        }));
    }

    if patch.get("worktree").map_or(false, |value| value.is_null()) {
        if let Some(old) = thread.worktree.as_ref() {
            remove_thread_reference(app, chat_id, thread, old).await;
        }
        return Ok(Some(WorktreeSetParamsUpdate {
            worktree: None,
            previous_worktree: thread.worktree.clone(),
            changed: thread.worktree.is_some(),
            sse_value: serde_json::Value::Null,
        }));
    }

    Ok(None)
}

fn fresh_compression_child(session: &ChatSession) -> bool {
    session.persistence_binding.is_some()
        && session.thread.link_type.as_deref() == Some("mode_transition")
        && session.thread.previous_response_id.is_none()
        && session.thread.sent_provider_history.is_none()
        && session.messages.len() == 1
        && session.messages[0].role == "compression_report"
}

/// Only called by the modern Compression transaction after the child is saved.
pub async fn queue_compression_first_reply(
    app: AppState,
    child_id: &str,
    parent_id: &str,
    expected_scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> Result<(), String> {
    use futures::FutureExt;
    queue_compression_first_reply_body(app, child_id, parent_id, expected_scope)
        .boxed()
        .await
}

async fn queue_compression_first_reply_body(
    app: AppState,
    child_id: &str,
    parent_id: &str,
    expected_scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> Result<(), String> {
    let child =
        super::get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, child_id)
            .await
            .map_err(|error| error.to_string())?;
    let request = CommandRequest {
        author: None,
        client_request_id: format!("compression-start-{child_id}"),
        command: ChatCommand::StartCompressionContinuation {},
        priority: false,
        supervision_guard: None,
        native_approval_guard: None,
    };
    let binding = crate::yaml_configs::mode_scope::ScopeBinding::of(&*child.lock().await);
    if &binding.resolve(&app.gcx) != expected_scope {
        return Err("The saved continuation's project scope changed before its first reply".into());
    }
    let mut session = child.lock().await;
    if session
        .recent_request_ids_set
        .contains(&request.client_request_id)
    {
        return Ok(());
    }
    if guarded_retry_blocked_at_dispatch(&session)
        || crate::yaml_configs::mode_scope::ScopeBinding::of(&session) != binding
        || session.commands_taken != 0
        || !session.command_queue.is_empty()
        || session.runtime.state != SessionState::Idle
        || session.thread.parent_id.as_deref() != Some(parent_id)
        || !fresh_compression_child(&session)
    {
        return Err("The saved continuation changed before its first reply could start".into());
    }
    match session.enqueue_command(request) {
        EnqueueCommandOutcome::Accepted => {}
        EnqueueCommandOutcome::Duplicate => return Ok(()),
        _ => return Err("Couldn't queue the saved continuation's first reply".into()),
    }
    let notify = session.queue_notify.clone();
    let running = session.queue_processor_running.clone();
    drop(session);
    if !running.swap(true, Ordering::SeqCst) {
        tokio::spawn(process_command_queue(app, child, running));
    } else {
        notify.notify_one();
    }
    Ok(())
}

pub fn process_command_queue(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    processor_running: Arc<AtomicBool>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(process_command_queue_inner(
        app,
        session_arc,
        processor_running,
    ))
}

fn http_transition_reserved(session: &ChatSession) -> bool {
    session
        .pending_mode_handoff
        .as_ref()
        .is_some_and(|marker| marker.get("http_transition").is_some())
}

pub(super) struct GoalWakeCustody {
    source: Option<super::goal_retention::LegacyGoalSource>,
    _guard: Option<(
        super::persistence::SourceLock,
        Option<super::persistence::SourceLock>,
    )>,
    missing: bool,
}

#[derive(Clone, Debug)]
pub(super) struct GoalWakePin {
    source: Option<super::goal_retention::LegacyGoalSource>,
    origin: refact_core::chat_types::GoalWakeOrigin,
    objective_digest: Option<[u8; 32]>,
    verification_generation: u64,
    status_seq: u64,
}

impl GoalWakePin {
    fn objective_digest(goal: &GoalSnapshot) -> [u8; 32] {
        use sha2::{Digest, Sha256};

        Sha256::digest(goal.content.as_bytes()).into()
    }

    pub(super) fn capture(
        session: &ChatSession,
        origin: refact_core::chat_types::GoalWakeOrigin,
    ) -> Self {
        Self {
            source: super::goal_retention::LegacyGoalSource::capture(session),
            origin,
            objective_digest: session.goal.as_ref().map(Self::objective_digest),
            verification_generation: session.goal_verification_generation(),
            status_seq: session.goal_ledger_last_seq(),
        }
    }

    pub(super) fn is_current(&self, session: &ChatSession) -> bool {
        !session.closed
            && (session.project_goal_custody.is_none() || session.project_goal_run.is_some())
            && !session.runtime.paused
            && session.runtime.pause_reasons.is_empty()
            && !session.planner_paused()
            && !session.abort_flag.load(Ordering::Acquire)
            && !session.user_interrupt_flag.load(Ordering::Acquire)
            && session.goal.as_ref().is_some_and(|goal| {
                goal.active
                    && goal.status == GoalStatus::Active
                    && goal.wait.is_none()
                    && goal
                        .snoozed_until_ms
                        .is_none_or(|until| until <= epoch_ms_now())
                    && self.objective_digest == Some(Self::objective_digest(goal))
            })
            && session.goal_wake_origin().as_ref() == Some(&self.origin)
            && session.goal_verification_generation() == self.verification_generation
            && !session.goal_status_changed_since(self.status_seq)
            && self.source.as_ref().is_none_or(|source| {
                super::goal_retention::LegacyGoalSource::capture(session).as_ref() == Some(source)
            })
    }

    pub(super) fn can_prepare(&self, session: &ChatSession) -> bool {
        self.is_current(session)
            && session.command_queue.is_empty()
            && !session
                .delivery_wake_sources
                .iter()
                .any(|source| *source != "goal")
    }

    pub(super) fn can_claim(&self, session: &ChatSession, custody: &GoalWakeCustody) -> bool {
        self.can_prepare(session)
            && !self.source_changed(session, custody)
            && !(custody.missing
                && (session
                    .persistence_binding
                    .as_ref()
                    .is_some_and(|(_, pin)| pin.is_some())
                    || session
                        .persistence_source
                        .as_ref()
                        .is_some_and(|source| source.has_saved_backing())))
    }

    pub(super) fn source_changed(&self, session: &ChatSession, custody: &GoalWakeCustody) -> bool {
        super::goal_retention::LegacyGoalSource::capture(session) != custody.source
    }

    pub(super) async fn check_custody(
        &self,
        app: &AppState,
        owner: &Arc<AMutex<ChatSession>>,
    ) -> Result<GoalWakeCustody, ()> {
        use super::goal_retention::LegacyGoalAdmission;
        loop {
            let (id, changed, source) = {
                let session = owner.lock().await;
                if !self.can_prepare(&session) || app.gcx.shutdown.is_cancelled() {
                    return Err(());
                }
                let mut changed = Box::pin(session.queue_notify.clone().notified_owned());
                changed.as_mut().enable();
                let source = super::goal_retention::LegacyGoalSource::capture(&session);
                (session.chat_id.clone(), changed, source)
            };
            let Some(source) = source else {
                return Ok(GoalWakeCustody {
                    source: None,
                    _guard: None,
                    missing: false,
                });
            };
            match source.lock(app, &id).await {
                Ok(LegacyGoalAdmission::Current {
                    guard,
                    missing,
                }) => {
                    return Ok(GoalWakeCustody {
                        source: Some(source),
                        _guard: Some(guard),
                        missing,
                    });
                }
                Ok(LegacyGoalAdmission::Retained) => return Err(()),
                Ok(LegacyGoalAdmission::Busy) => {
                    #[cfg(test)]
                    let _ = SELECTED_GOAL_WAKE_WAITS.try_with(|tx| tx.send(GoalWakeWait::Custody));
                    tokio::select! {
                        _ = app.gcx.shutdown.cancelled() => return Err(()),
                        _ = changed => {},
                        _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {},
                    }
                }
                Err(error) => {
                    warn!(chat_id = %id, %error, "Selected goal wake custody unavailable");
                    return Err(());
                }
            }
        }
    }
}

pub struct SelectedCommand {
    pub command: Option<CommandRequest>,
    /// A prompt ended before this selection; the chat has to be saved with its outcome.
    prompt_ended: bool,
    goal_wake: Option<GoalWakePin>,
    waiter: Option<Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
}

pub async fn select_next_command(
    session_arc: &Arc<AMutex<ChatSession>>,
) -> Option<SelectedCommand> {
    let mut session = session_arc.lock().await;

    if session.closed {
        return None;
    }

    let mut waiter = Box::pin(session.queue_notify.clone().notified_owned());
    let _ = Pin::as_mut(&mut waiter).enable();
    let waiter: Pin<Box<dyn std::future::Future<Output = ()> + Send>> = waiter;

    let mut index = 0;
    while index < session.command_queue.len() {
        let request = session.command_queue[index].clone();
        if is_guarded_retry(&request.command)
            && (index > 0 || guarded_retry_blocked_at_dispatch(&session))
        {
            session.command_queue.remove(index);
            session.clear_queue_timestamp(&request.client_request_id);
            reject_guard(&mut session, &request.client_request_id, RETRY_BUSY.into());
            session.emit_queue_update();
            continue;
        }
        if request.supervision_guard.is_some() || request.native_approval_guard.is_some() {
            if let Err(error) = prepare_guarded_command(&mut session, &request) {
                session.command_queue.remove(index);
                session.clear_queue_timestamp(&request.client_request_id);
                session
                    .settings
                    .get_mut()
                    .unwrap()
                    .queued
                    .remove(&request.client_request_id);
                reject_queued_command(&mut session, &request, error);
                session.emit_queue_update();
                continue;
            }
        }
        index += 1;
    }

    if (session
        .review_readiness_pending
        .as_ref()
        .is_some_and(|pending| pending.ready)
        || session
            .verifier_readiness_pending
            .as_ref()
            .is_some_and(|pending| pending.ready))
        && session.command_queue.is_empty()
        && session.turn_depth == 0
        && session.runtime.state == SessionState::Idle
        && !session.planner_paused()
        && !session.runtime.paused
        && session.runtime.pause_reasons.is_empty()
        && session.runner_lease.is_none()
    {
        // Close the completion/check/register race without polling.
        session.queue_notify.notify_one();
        return Some(SelectedCommand {
            command: None,
            prompt_ended: false,
            goal_wake: None,
            waiter: Some(waiter),
        });
    }
    let state = session.runtime.state;
    let is_busy = session.runner_lease.is_some()
        || state == SessionState::Generating
        || state == SessionState::ExecutingTools
        || session.turn_depth > 0
        || http_transition_reserved(&session)
        || crate::chat::context_rebuild::compression_attempt_active(&session);

    let prompt_ended = !is_busy && session.settle_prompts();
    if !is_busy && session.command_queue.is_empty() {
        session.discard_superseded_goal_wake();
    }
    let mut goal_wake = None;
    let mut goal_wake_turn = false;
    let (command, waiter) = if is_busy {
        session
            .queue_processor_counters
            .empty_locks
            .fetch_add(1, Ordering::Relaxed);
        (None, Some(waiter))
    } else if session.runtime.interruption.is_some() || session.planner_paused() {
        let command = session
            .command_queue
            .iter()
            .position(|request| matches!(request.command, ChatCommand::Abort {}))
            .and_then(|index| session.command_queue.remove(index));
        if let Some(request) = command.as_ref() {
            session.record_command_queue_wait(&request.client_request_id);
            session.emit_queue_update();
            (command, None)
        } else {
            (None, Some(waiter))
        }
    } else if state == SessionState::WaitingIde {
        if let Some(idx) = find_allowed_command_while_waiting_ide(&session.command_queue) {
            let cmd = session.command_queue.remove(idx);
            if let Some(request) = cmd.as_ref() {
                session.record_command_queue_wait(&request.client_request_id);
            }
            session.emit_queue_update();
            (cmd, None)
        } else {
            session
                .queue_processor_counters
                .empty_locks
                .fetch_add(1, Ordering::Relaxed);
            (None, Some(waiter))
        }
    } else if state == SessionState::Paused {
        if let Some(idx) = find_allowed_command_while_paused(&session.command_queue) {
            let cmd = session.command_queue.remove(idx);
            if let Some(request) = cmd.as_ref() {
                session.record_command_queue_wait(&request.client_request_id);
            }
            session.emit_queue_update();
            (cmd, None)
        } else {
            session
                .queue_processor_counters
                .empty_locks
                .fetch_add(1, Ordering::Relaxed);
            (None, Some(waiter))
        }
    } else if session.pending_browser_message.is_some() {
        let command = session
            .command_queue
            .iter()
            .position(|request| {
                request.priority || !matches!(request.command, ChatCommand::UserMessage { .. })
            })
            .and_then(|index| session.command_queue.remove(index));
        if let Some(request) = command.as_ref() {
            reset_stale_abort_for_selected_turn(&mut session, &request.command);
            session.record_command_queue_wait(&request.client_request_id);
            session.emit_queue_update();
            (command, None)
        } else {
            (None, Some(waiter))
        }
    } else if !session.delivery_wake_sources.is_empty()
        && session.command_queue.is_empty()
        && session.pending_browser_message.is_none()
        && !session
            .runtime
            .recovery
            .as_ref()
            .is_some_and(|r| r.holds_goal())
    {
        goal_wake_turn = session.delivery_wake_sources.len() == 1
            && session.delivery_wake_sources.contains("goal");
        if goal_wake_turn {
            if let Some(origin) = session.landed_goal_wake.take() {
                goal_wake = Some(GoalWakePin::capture(&session, origin));
            }
        } else {
            session.abort_flag.store(false, Ordering::SeqCst);
            session.user_interrupt_flag.store(false, Ordering::SeqCst);
            session.set_runtime_state(SessionState::Idle, None);
        }
        session.clear_delivery_wake_sources();
        (
            Some(CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: format!("delivery-wake-{}", uuid::Uuid::new_v4()),
                priority: false,
                command: ChatCommand::Regenerate {},
            }),
            None,
        )
    } else if session.command_queue.is_empty() {
        session
            .queue_processor_counters
            .empty_locks
            .fetch_add(1, Ordering::Relaxed);
        (None, Some(waiter))
    } else {
        let cmd = session.command_queue.pop_front();
        if let Some(ref req) = cmd {
            session.record_command_queue_wait(&req.client_request_id);
            if matches!(req.command, ChatCommand::Regenerate {}) {
                for request_id in
                    drain_redundant_regenerates(&mut session.command_queue, req.priority)
                {
                    session.record_command_queue_wait(&request_id);
                }
            }
            reset_stale_abort_for_selected_turn(&mut session, &req.command);
            // A message ends the wait for agents or a timer once it is part of the turn: it may
            // still be refused or stopped.
            let keeps_wait =
                matches!(req.command, ChatCommand::UserMessage { .. }) && session.waits_for_work();
            if command_triggers_generation(&req.command)
                && !is_guarded_retry(&req.command)
                && !keeps_wait
            {
                session.set_runtime_state(SessionState::Idle, None);
            }
        }
        session.emit_queue_update();
        (cmd, None)
    };

    if let Some(request) = &command {
        if command_triggers_generation(&request.command)
            || matches!(
                request.command,
                ChatCommand::UpdateMessage {
                    regenerate: true,
                    ..
                } | ChatCommand::RemoveMessage {
                    regenerate: true,
                    ..
                } | ChatCommand::DeliverMessages { .. }
            )
        {
            session.goal_wake_turn = goal_wake_turn;
        }
        session
            .settings
            .get_mut()
            .unwrap()
            .claim_queued(&request.client_request_id);
        if matches!(request.command, ChatCommand::UserMessage { .. }) {
            session.claim_prompt(&request.client_request_id);
        }
        session.commands_taken += 1;
        session.goal_wake_awaiting_preparation = goal_wake.is_some();
    }
    Some(SelectedCommand {
        command,
        prompt_ended,
        goal_wake,
        waiter,
    })
}

#[cfg(test)]
pub(super) async fn take_test_command(
    session: &Arc<AMutex<ChatSession>>,
) -> Option<CommandRequest> {
    select_next_command(session).await?.command
}

/// Test barrier in the gap after the processor took a command and before its handler runs.
#[cfg(any(test, feature = "test-support"))]
pub static COMMAND_TAKEN_GATE: std::sync::Mutex<
    Option<(String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
> = std::sync::Mutex::new(None);

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub(crate) static SCOPED_COMMAND_TAKEN_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}
#[cfg(test)]
tokio::task_local! {
    pub(crate) static SELECTED_GOAL_WAKE_WAITS: tokio::sync::mpsc::UnboundedSender<GoalWakeWait>;
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GoalWakeWait {
    Custody,
    Registry,
    Transition,
}

#[cfg(any(test, feature = "test-support"))]
async fn command_taken_gate(session_arc: &Arc<AMutex<ChatSession>>) {
    if let Ok((entered, resume)) = SCOPED_COMMAND_TAKEN_GATE.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
        return;
    }
    let chat_id = session_arc.lock().await.chat_id.clone();
    let gate = COMMAND_TAKEN_GATE
        .lock()
        .unwrap()
        .clone()
        .filter(|(id, _, _)| *id == chat_id);
    if let Some((_, entered, resume)) = gate {
        entered.notify_one();
        resume.notified().await;
    }
}

async fn process_command_queue_inner(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    processor_running: Arc<AtomicBool>,
) {
    struct ProcessorGuard<'a> {
        app: AppState,
        processor_running: Arc<AtomicBool>,
        session_arc: &'a Arc<AMutex<ChatSession>>,
        active_request_id: Option<String>,
    }

    impl Drop for ProcessorGuard<'_> {
        fn drop(&mut self) {
            let app = self.app.clone();
            let processor_running = self.processor_running.clone();
            let session_arc = Arc::clone(self.session_arc);
            let active_request_id = self.active_request_id.take();
            tokio::spawn(async move {
                let restart = {
                    let mut session = session_arc.lock().await;
                    if let Some(request_id) = active_request_id {
                        release_settings_preparation(&mut session, &request_id);
                    }
                    session.commands_taken = 0;
                    session.finish_early_stop();
                    session.goal_wake_awaiting_preparation = false;
                    session.queue_notify.notify_waiters();
                    session
                        .queue_processor_counters
                        .processor_exits
                        .fetch_add(1, Ordering::Relaxed);
                    processor_running.store(false, Ordering::SeqCst);
                    session.state_changed.notify_waiters();
                    !session.closed
                        && (!session.command_queue.is_empty() || session.has_open_prompts())
                };
                if restart {
                    if !processor_running.swap(true, Ordering::SeqCst) {
                        tokio::spawn(process_command_queue(app, session_arc, processor_running));
                    }
                }
            });
        }
    }
    let mut guard = ProcessorGuard {
        app: app.clone(),
        processor_running,
        session_arc: &session_arc,
        active_request_id: None,
    };

    {
        let session = session_arc.lock().await;
        session
            .queue_processor_counters
            .processor_starts
            .fetch_add(1, Ordering::Relaxed);
    }

    loop {
        super::refusal_followup::schedule(app.clone(), session_arc.clone());
        // Internal readiness resumes are not Regenerate commands: retain the
        // original command restrictions and consume the parked nonce exactly once.
        if super::goal_verifier::resume_ready_verifier(&app, &session_arc).await {
            continue;
        }
        if let Some(resume) = super::generation::take_ready_review_continuation(&session_arc).await
        {
            resume.run(app.clone(), session_arc.clone()).await;
            continue;
        }
        let Some(SelectedCommand {
            command,
            prompt_ended,
            goal_wake,
            waiter,
        }) = select_next_command(&session_arc).await
        else {
            return;
        };
        if prompt_ended {
            maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }

        if let Some(waiter) = waiter {
            waiter.await;
            let session = session_arc.lock().await;
            session
                .queue_processor_counters
                .notify_wakes
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let Some(request) = command else {
            continue;
        };
        guard.active_request_id = Some(request.client_request_id.clone());
        #[cfg(any(test, feature = "test-support"))]
        if crate::test_mode::active() {
            command_taken_gate(&session_arc).await;
        }

        // A command that may not run ends like any other, below: what was meant for it, above all
        // a Stop that came before its turn, must not reach the next one.
        let (turn_id, timing, admitted) = loop {
            let wake_custody = match goal_wake.as_ref() {
                Some(pin) => pin.check_custody(&app, &session_arc).await.ok(),
                None => None,
            };
            let mut session = session_arc.lock().await;
            let _registry = if let Some(pin) = &goal_wake {
                if wake_custody
                    .as_ref()
                    .is_some_and(|custody| pin.source_changed(&session, custody))
                    && pin.can_prepare(&session)
                    && !app.gcx.shutdown.is_cancelled()
                {
                    continue;
                }
                let mut registry = None;
                if wake_custody
                    .as_ref()
                    .is_some_and(|custody| pin.can_claim(&session, custody))
                    && !app.gcx.shutdown.is_cancelled()
                {
                    if http_transition_reserved(&session) {
                        let mut changed = Box::pin(session.queue_notify.clone().notified_owned());
                        changed.as_mut().enable();
                        drop(session);
                        drop(wake_custody);
                        #[cfg(test)]
                        let _ = SELECTED_GOAL_WAKE_WAITS
                            .try_with(|tx| tx.send(GoalWakeWait::Transition));
                        tokio::select! {
                            _ = app.gcx.shutdown.cancelled() => {},
                            _ = changed => {},
                        }
                        continue;
                    }
                    match app.chat.sessions.try_read() {
                        Ok(sessions) => registry = Some(sessions),
                        Err(_) => {
                            let mut changed =
                                Box::pin(session.queue_notify.clone().notified_owned());
                            changed.as_mut().enable();
                            drop(session);
                            drop(wake_custody);
                            #[cfg(test)]
                            let _ = SELECTED_GOAL_WAKE_WAITS
                                .try_with(|tx| tx.send(GoalWakeWait::Registry));
                            tokio::select! {
                                _ = app.gcx.shutdown.cancelled() => {},
                                _ = changed => {},
                                _ = app.chat.sessions.read() => {},
                            }
                            continue;
                        }
                    }
                }
                session.goal_wake_awaiting_preparation = false;
                if !registry.as_ref().is_some_and(|sessions| {
                    sessions
                        .get(&session.chat_id)
                        .is_some_and(|owner| Arc::ptr_eq(owner, &session_arc))
                }) {
                    break (None, None, false);
                }
                session.set_runtime_state(SessionState::Idle, None);
                registry
            } else {
                None
            };
            let timing = session
                .settings
                .get_mut()
                .unwrap()
                .preparing_pin(&request.client_request_id)
                .and_then(|pin| pin.timing.clone());
            if let Err(error) = prepare_guarded_command(&mut session, &request) {
                reject_queued_command(&mut session, &request, error);
                break (None, timing, false);
            }
            let turn_id = if command_triggers_generation(&request.command) {
                session.begin_turn_progress().inspect(|id| {
                    session
                        .advance_turn_progress(*id, refact_chat_api::TurnProgressStage::Preparing);
                })
            } else {
                None
            };
            break (turn_id, timing, true);
        };
        if turn_id.is_some() {
            let mut session = session_arc.lock().await;
            session
                .settings
                .get_mut()
                .unwrap()
                .sends
                .note_turn(&request.client_request_id, turn_id);
        }
        let request_id = request.client_request_id.clone();
        let error_artifacts = session_arc.lock().await.error_artifact_fingerprint();
        let outcome = if admitted {
            super::request_timing::ACTIVE
                .scope(
                    timing.clone(),
                    Box::pin(command_handlers::handle_selected_command(
                        app.clone(),
                        session_arc.clone(),
                        request,
                        goal_wake,
                    )),
                )
                .await
        } else {
            command_handlers::QueueCommandOutcome::Continue
        };
        checkpoint_changed_error_artifacts(&app, &session_arc, error_artifacts).await;
        let parked = {
            let mut session = session_arc.lock().await;
            session.commands_taken = session.commands_taken.saturating_sub(1);
            session.queue_notify.notify_waiters();
            release_settings_preparation(&mut session, &request_id);
            guard.active_request_id = None;
            let settings = session.settings.get_mut().unwrap();
            let parked = settings
                .browser
                .as_ref()
                .is_some_and(|(_, pin)| pin.request_id == request_id);
            let pinned = parked
                || settings
                    .awaiting_dispatch
                    .as_ref()
                    .is_some_and(|pin| pin.request_id == request_id);
            let disposition = if outcome == command_handlers::QueueCommandOutcome::Continue {
                refact_chat_history::trajectory_snapshot::SendReceiptDisposition::Rejected
            } else {
                refact_chat_history::trajectory_snapshot::SendReceiptDisposition::Completed
            };
            if !pinned && settings.sends.finish(&request_id, disposition) {
                super::generation::keep_review_ticket(&mut session, ChatSession::increment_version);
            }
            session.state_changed.notify_waiters();
            if let Some(turn_id) = turn_id {
                use refact_chat_api::TurnProgressStage;
                let stage = if session.user_interrupt_flag.load(Ordering::Acquire) {
                    TurnProgressStage::Cancelled
                } else if session.runtime.error.is_some()
                    || session.runtime.state == SessionState::Error
                {
                    TurnProgressStage::Failed
                } else if outcome != command_handlers::QueueCommandOutcome::Finished
                    || matches!(
                        session.runtime.state,
                        SessionState::Paused | SessionState::Interrupted
                    )
                {
                    TurnProgressStage::Blocked
                } else {
                    TurnProgressStage::Completed
                };
                session.advance_turn_progress(turn_id, stage);
            }
            session.finish_early_stop();
            parked
        };
        if !parked {
            if let Some(timing) = timing {
                timing.finish();
            }
        }
        if outcome != command_handlers::QueueCommandOutcome::Finished {
            continue;
        }

        // A command finished: land any delivery whose boundary just opened.
        super::delivery::drain_deliveries_at_boundary(app.clone(), session_arc.clone()).await;
    }
}

fn release_settings_preparation(session: &mut ChatSession, request_id: &str) {
    if let Some(pin) = session
        .settings
        .get_mut()
        .unwrap()
        .take_preparing(request_id)
    {
        super::app_context::release(&session.chat_id, &pin.request_id);
    }
}

async fn checkpoint_changed_error_artifacts(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    before: u64,
) -> bool {
    let changed = {
        let session = session_arc.lock().await;
        session.trajectory_dirty && session.error_artifact_fingerprint() != before
    };
    if changed {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
    changed
}

/// Delivered user-visible messages start a fresh pursuit turn, exactly like a
/// genuine user message, without going through the `UserMessage` command path.
async fn note_delivered_messages_reset_goal_pursuit(session_arc: &Arc<AMutex<ChatSession>>) {
    let mut session = session_arc.lock().await;
    note_user_turn_resets_goal_pursuit(&mut session);
}

fn is_plan_delta_event(msg: &ChatMessage) -> bool {
    msg.role == "event"
        && msg
            .extra
            .get("event")
            .and_then(|event| event.get("subkind"))
            .and_then(|subkind| subkind.as_str())
            == Some("plan_delta")
}

fn is_goal_delta_event(msg: &ChatMessage) -> bool {
    msg.role == "event"
        && msg
            .extra
            .get("event")
            .and_then(|event| event.get("subkind"))
            .and_then(|subkind| subkind.as_str())
            == Some("goal_delta")
}

fn is_goal_pursuit_event(msg: &ChatMessage) -> bool {
    msg.role == "event"
        && msg
            .extra
            .get("event")
            .and_then(|event| event.get("subkind"))
            .and_then(|subkind| subkind.as_str())
            == Some("goal_pursuit")
}

fn is_goal_hidden_event(msg: &ChatMessage) -> bool {
    is_goal_delta_event(msg) || is_goal_pursuit_event(msg)
}

fn hidden_role_extra(msg: &ChatMessage) -> serde_json::Map<String, serde_json::Value> {
    if matches!(
        msg.role.as_str(),
        "plan"
            | "goal"
            | "event"
            | "compression_report"
            | refact_chat_api::internal_roles::ERROR_ROLE
    ) {
        msg.extra.clone()
    } else {
        let mut extra = serde_json::Map::new();
        if super::diagnostics::is_ui_only_message(msg) {
            extra.insert("_ui_only".into(), serde_json::Value::Bool(true));
        }
        if msg.role == "user" {
            if let Some(stamp) = msg.extra.get(refact_chat_api::DELIVERY_EXTRA_KEY) {
                extra.insert(refact_chat_api::DELIVERY_EXTRA_KEY.into(), stamp.clone());
            }
        }
        // Without them the @-commands of earlier messages would run again.
        for key in [AT_COMMAND_RESULT_EXTRA_KEY, REBUILT_SUMMARY_EXTRA_KEY] {
            if let Some(mark) = msg.extra.get(key) {
                extra.insert(key.into(), mark.clone());
            }
        }
        extra
    }
}

fn is_allowed_for_restore(msg: &ChatMessage) -> bool {
    matches!(
        msg.role.as_str(),
        "user"
            | "assistant"
            | "system"
            | "tool"
            | "plan"
            | "goal"
            | "compression_report"
            | refact_chat_api::internal_roles::ERROR_ROLE
    ) || is_plan_delta_event(msg)
        || is_goal_hidden_event(msg)
}

/// Sanitize message for restoring from external trajectory — strips tool_calls for security
/// and transient metadata.
fn sanitize_message_for_restore(msg: &ChatMessage) -> ChatMessage {
    ChatMessage {
        message_id: Uuid::new_v4().to_string(),
        role: msg.role.clone(),
        content: msg.content.clone(),
        tool_calls: None, // Security: strip tool_calls to prevent prerun of restored messages
        tool_call_id: msg.tool_call_id.clone(),
        tool_failed: msg.tool_failed,
        preserve: msg.preserve,
        reasoning_content: msg.reasoning_content.clone(),
        thinking_blocks: msg.thinking_blocks.clone(),
        citations: msg.citations.clone(),
        server_content_blocks: msg.server_content_blocks.clone(),
        summarized_range: msg.summarized_range,
        summarization_tier: msg.summarization_tier.clone(),
        summarized_token_estimate: msg.summarized_token_estimate,
        extra: hidden_role_extra(msg),
        ..Default::default()
    }
}

/// Sanitize message for branching — preserves the conversation structure (including tool_calls
/// and context_file messages) but strips thinking blocks and transient metadata.
fn sanitize_message_for_branch(msg: &ChatMessage) -> ChatMessage {
    let mut extra = hidden_role_extra(msg);
    if msg.role == "user" {
        if let Some(author) = msg.extra.get("author") {
            extra.insert("author".into(), author.clone());
        }
    }
    ChatMessage {
        message_id: Uuid::new_v4().to_string(),
        role: msg.role.clone(),
        content: msg.content.clone(),
        tool_calls: msg.tool_calls.clone(),
        tool_call_id: msg.tool_call_id.clone(),
        tool_failed: msg.tool_failed,
        preserve: msg.preserve,
        reasoning_content: msg.reasoning_content.clone(),
        citations: msg.citations.clone(),
        server_content_blocks: msg.server_content_blocks.clone(),
        summarized_range: msg.summarized_range,
        summarization_tier: msg.summarization_tier.clone(),
        summarized_token_estimate: msg.summarized_token_estimate,
        extra,
        ..Default::default()
    }
}

pub fn is_allowed_for_branch(msg: &ChatMessage) -> bool {
    matches!(
        msg.role.as_str(),
        "user"
            | "assistant"
            | "system"
            | "tool"
            | "context_file"
            | "plan"
            | "goal"
            | "compression_report"
            | refact_chat_api::internal_roles::ERROR_ROLE
    ) || is_plan_delta_event(msg)
        || is_goal_hidden_event(msg)
}

/// A queued decision whose ask was replaced: the person is shown the new ask and decides again.
pub(crate) const STALE_TOOL_DECISION: &str = "Stale decision: the approval request it answered was replaced by a new one (the call is asked about again); review the current request and decide again.";

/// Tool decisions from the command queue. A decision answers only the pause it was admitted
/// against, `admitted_pause`, which the queued command itself carries (stamped at admission, never
/// keyed by its client request id, which can be admitted again): the batch it approved may have
/// run and asked about one of its calls again under the same tool call id, and a second decision
/// for the earlier ask (from another view, or queued while the first ran) must not answer the new
/// one. Such a decision is refused, visibly.
pub(crate) async fn handle_queued_tool_decisions(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    decisions: &[ToolDecisionItem],
    native_guard: Option<&refact_chat_api::NativeApprovalGuard>,
    request_id: &str,
    admitted_pause: Option<u64>,
) {
    {
        let mut session = session_arc.lock().await;
        if !session.decision_answers_current_pause(admitted_pause) {
            reject_guard(&mut session, request_id, STALE_TOOL_DECISION.into());
            return;
        }
    }
    handle_tool_decisions_guarded(app, session_arc, decisions, native_guard, request_id).await;
}

pub(crate) async fn handle_tool_decisions_guarded(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    decisions: &[ToolDecisionItem],
    native_guard: Option<&refact_chat_api::NativeApprovalGuard>,
    request_id: &str,
) {
    let operation = if decisions.iter().any(|decision| decision.accepted) {
        match super::session_runtime::begin_board_decision_operation(&app, &session_arc).await {
            Ok(operation) => operation,
            Err(reason) => {
                reject_guard(
                    &mut *session_arc.lock().await,
                    request_id,
                    reason.recovery_message(),
                );
                return;
            }
        }
    } else {
        None
    };
    let hooked = crate::chat::permission_decision_hooks::apply_confirmation_permission_hooks(
        &app,
        &session_arc,
        decisions,
    )
    .await;
    let decisions: &[ToolDecisionItem] = &hooked.decisions;
    let root = native_guard_root(&app, native_guard).await;
    let is_cache_guard_pause = {
        let session = session_arc.lock().await;
        session
            .runtime
            .pause_reasons
            .iter()
            .any(crate::chat::cache_guard::is_cache_guard_pause_reason)
    };

    if is_cache_guard_pause
        || decisions
            .iter()
            .any(|d| super::cache_guard::is_cache_guard_pause_id(&d.tool_call_id))
    {
        handle_cache_guard_tool_decisions(
            app,
            session_arc,
            decisions,
            native_guard,
            request_id,
            root.as_deref(),
            operation,
        )
        .await;
        return;
    }

    handle_regular_tool_decisions(
        app,
        session_arc,
        decisions,
        &hooked.denial_reasons,
        native_guard,
        request_id,
        root.as_deref(),
        operation,
    )
    .await;
}

async fn handle_cache_guard_tool_decisions(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    decisions: &[ToolDecisionItem],
    native_guard: Option<&refact_chat_api::NativeApprovalGuard>,
    request_id: &str,
    root: Option<&str>,
    operation: Option<crate::chat::session_runtime::BoardOperation>,
) {
    let accepted_any = decisions.iter().any(|d| d.accepted);

    {
        let mut session = session_arc.lock().await;
        let current = matches!(session.runtime.pause_reasons.as_slice(), [reason]
            if session.runtime.state == SessionState::Paused
                && reason.tool_name == "cache_guard"
                && reason.tool_call_id.starts_with("cacheguard_force_")
                && matches!(decisions, [d] if d.tool_call_id == reason.tool_call_id));
        if !current {
            reject_guard(&mut session, request_id, STALE_TOOL_DECISION.into());
            return;
        }
        if !consume_tool_guard(&mut session, native_guard, root, request_id, decisions) {
            return;
        }
        if accepted_any {
            session.reset_cache_guard_snapshot();
        }
        let approved_ids = decisions
            .iter()
            .filter(|d| d.accepted)
            .map(|d| d.tool_call_id.clone())
            .collect::<Vec<_>>();
        let rejected_ids = decisions
            .iter()
            .filter(|d| !d.accepted)
            .map(|d| d.tool_call_id.clone())
            .collect::<Vec<_>>();
        session.add_tool_decision_event("approve", approved_ids, "once");
        session.add_tool_decision_event("reject", rejected_ids, "once");
        crate::chat::decision_receipts::transition(&mut session, request_id, "applied", None);
        session.drain_post_tool_side_effects();
        session.runtime.pause_reasons.clear();
        session.runtime.accepted_tool_ids.clear();
        session.runtime.auto_approved_tool_ids.clear();
        session.runtime.paused_message_index = None;
        session.complete_confirmation_wait();
        if accepted_any {
            session.release_turn_only_state();
            session.set_runtime_state(SessionState::Idle, None);
        } else {
            session.set_runtime_state(SessionState::Idle, None);
            session.release_turn_only_state();
            session.note_prompt_failure(PromptOutcome::new(PromptOutcomeKind::Declined));
        }
    }

    drop(operation);
    if !accepted_any {
        super::refusal_followup::schedule(app.clone(), session_arc.clone());
    }
    if accepted_any {
        if !aborted_before_start_generation(&session_arc).await {
            start_generation(app.clone(), session_arc.clone()).await;
        }
    } else {
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
    }
}

async fn handle_regular_tool_decisions(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    decisions: &[ToolDecisionItem],
    denial_reasons: &std::collections::HashMap<String, String>,
    native_guard: Option<&refact_chat_api::NativeApprovalGuard>,
    request_id: &str,
    root: Option<&str>,
    operation: Option<crate::chat::session_runtime::BoardOperation>,
) {
    let (
        auto_approved_ids,
        has_remaining_pauses,
        tool_calls_to_execute,
        messages,
        assistant_message_id,
        thread,
        any_rejected,
        paused_binding,
    ) = {
        let mut session = session_arc.lock().await;
        if !consume_tool_guard(
            &mut session,
            native_guard,
            root.as_deref(),
            request_id,
            decisions,
        ) {
            return;
        }
        let auto_approved = session.runtime.auto_approved_tool_ids.clone();
        let paused_msg_idx = session.runtime.paused_message_index;
        let paused_binding = session.paused_tool_binding.clone();
        let outcome = session.process_tool_decisions_with_reasons(decisions, denial_reasons);
        crate::chat::decision_receipts::transition(&mut session, request_id, "applied", None);
        let any_rejected = !outcome.denied_ids.is_empty();

        for id in &outcome.denied_ids {
            session.automation_approval_receipts.remove(id);
            if let Some(call) = session.approval_wrapper_calls.remove(id) {
                if let Ok(args) =
                    serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                {
                    if args.get("action").and_then(serde_json::Value::as_str) == Some("approve") {
                        if let Some(request_id) =
                            args.get("request_id").and_then(serde_json::Value::as_str)
                        {
                            let now = crate::agents::approval::now_ms();
                            if let Ok(request) =
                                app.agent_approvals.get(&session.thread.id, request_id, now)
                            {
                                let _ = app.agent_approvals.decide(
                                    &session.thread.id,
                                    request.run_generation,
                                    request_id,
                                    false,
                                    now,
                                );
                            }
                        }
                    }
                }
            }
        }

        for id in &outcome.accepted_ids {
            if let Err(error) =
                crate::wiring::features::accept_automation_approval(&mut session, id)
            {
                session.automation_approval_receipts.remove(id);
                tracing::warn!(tool_call_id = %id, "automation human approval refused: {error}");
            }
            if !session.runtime.accepted_tool_ids.contains(id) {
                session.runtime.accepted_tool_ids.push(id.clone());
            }
        }

        let remaining = !session.runtime.pause_reasons.is_empty();

        let mut ids_to_execute: std::collections::HashSet<String> =
            session.runtime.accepted_tool_ids.iter().cloned().collect();
        if !any_rejected && !remaining {
            for id in &auto_approved {
                ids_to_execute.insert(id.clone());
            }
        }

        let mut tool_calls: Vec<crate::call_validation::ChatToolCall> =
            if let Some(msg_idx) = paused_msg_idx {
                session
                    .messages
                    .get(msg_idx)
                    .and_then(|m| m.tool_calls.as_ref())
                    .map(|tcs| {
                        tcs.iter()
                            .filter(|tc| ids_to_execute.contains(&tc.id))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                session
                    .messages
                    .iter()
                    .filter_map(|m| m.tool_calls.as_ref())
                    .flatten()
                    .filter(|tc| ids_to_execute.contains(&tc.id))
                    .cloned()
                    .collect()
            };

        let invalid_wrappers: Vec<_> = session
            .approval_wrapper_calls
            .iter()
            .filter(|(id, _)| ids_to_execute.contains(*id))
            .filter(|(_, original)| {
                !tool_calls.iter().any(|call| {
                    call.id == original.id
                        && call.function.name == original.function.name
                        && call.function.arguments == original.function.arguments
                })
            })
            .map(|(id, call)| (id.clone(), call.clone()))
            .collect();
        for (id, original) in invalid_wrappers {
            if let Ok(args) =
                serde_json::from_str::<serde_json::Value>(&original.function.arguments)
            {
                if let Some(request_id) = args.get("request_id").and_then(serde_json::Value::as_str)
                {
                    let now = crate::agents::approval::now_ms();
                    if let Ok(request) =
                        app.agent_approvals.get(&session.thread.id, request_id, now)
                    {
                        let _ = app.agent_approvals.cancel(
                            &session.thread.id,
                            request.run_generation,
                            request_id,
                            now,
                        );
                    }
                }
            }
            tool_calls.retain(|call| call.id != id);
            session
                .runtime
                .accepted_tool_ids
                .retain(|accepted| accepted != &id);
            session.approval_wrapper_calls.remove(&id);
            if session
                .messages
                .iter()
                .filter_map(|message| message.tool_calls.as_ref())
                .flatten()
                .any(|call| call.id == id)
                && !session
                    .messages
                    .iter()
                    .any(|message| message.role == "tool" && message.tool_call_id == id)
            {
                session.add_message(ChatMessage {
                    role: "tool".into(),
                    tool_call_id: id,
                    tool_failed: Some(true),
                    content: ChatContent::SimpleText(
                        "Child approval wrapper changed while awaiting the user decision; no authority granted."
                            .into(),
                    ),
                    ..Default::default()
                });
            }
        }
        tool_calls.retain(|call| {
            if call.function.name != "agent_approval"
                && !session.approval_wrapper_calls.contains_key(&call.id)
            {
                return true;
            }
            let matches = session
                .approval_wrapper_calls
                .get(&call.id)
                .is_some_and(|original| {
                    original.function.name == call.function.name
                        && original.function.arguments == call.function.arguments
                });
            if !matches {
                session.add_message(ChatMessage {
                    role: "tool".into(),
                    tool_call_id: call.id.clone(),
                    tool_failed: Some(true),
                    content: ChatContent::SimpleText(
                        "Child approval wrapper changed while awaiting the user decision; no authority granted."
                            .into(),
                    ),
                    ..Default::default()
                });
            }
            matches
        });
        for call in &tool_calls {
            if !remaining && session.runtime.accepted_tool_ids.contains(&call.id) {
                crate::agents::approval::grant_by_user(
                    &app,
                    &session.thread.id,
                    &call.id,
                    &call.function.name,
                    &call.function.arguments,
                );
            }
        }

        (
            auto_approved,
            remaining,
            tool_calls,
            session.messages.clone(),
            paused_msg_idx
                .and_then(|idx| session.messages.get(idx))
                .filter(|message| message.role == "assistant")
                .map(|message| message.message_id.clone()),
            session.thread.clone(),
            any_rejected,
            paused_binding,
        )
    };

    if has_remaining_pauses {
        return;
    }

    {
        let mut session = session_arc.lock().await;
        session.runtime.accepted_tool_ids.clear();
        session.runtime.auto_approved_tool_ids.clear();
        session.runtime.paused_message_index = None;
        session.paused_tool_binding = None;
    }

    if any_rejected && !auto_approved_ids.is_empty() {
        let mut session = session_arc.lock().await;
        for id in &auto_approved_ids {
            let already_handled = session
                .messages
                .iter()
                .any(|m| m.role == "tool" && m.tool_call_id == *id);
            if already_handled {
                continue;
            }
            let tool_message = ChatMessage {
                message_id: Uuid::new_v4().to_string(),
                role: "tool".to_string(),
                content: ChatContent::SimpleText(
                    "Tool execution skipped due to user rejection of related tools".to_string(),
                ),
                tool_call_id: id.clone(),
                tool_failed: Some(true),
                ..Default::default()
            };
            session.add_message(tool_message);
        }
        session.drain_post_tool_side_effects();
    }

    drop(operation);
    execute_regular_tool_calls(
        app,
        session_arc,
        tool_calls_to_execute,
        messages,
        assistant_message_id,
        thread,
        any_rejected,
        paused_binding,
    )
    .await;
}

/// The stop has closed the run's calls and set the chat's state. What the run still left behind must not
/// reach the next one.
fn leave_stopped_run(
    app: &AppState,
    session_arc: &Arc<AMutex<ChatSession>>,
    mut session: tokio::sync::MutexGuard<'_, ChatSession>,
) {
    session.drain_post_tool_side_effects();
    session.release_turn_only_state();
    drop(session);
    maybe_save_trajectory_background(app.clone(), session_arc.clone());
}

async fn execute_regular_tool_calls(
    app: AppState,
    session_arc: Arc<AMutex<ChatSession>>,
    tool_calls_to_execute: Vec<crate::call_validation::ChatToolCall>,
    messages: Vec<ChatMessage>,
    assistant_message_id: Option<String>,
    thread: ThreadParams,
    any_rejected: bool,
    paused_binding: Option<(String, super::tools::ToolBatchBinding)>,
) {
    let Ok(operation) =
        super::session_runtime::begin_board_decision_operation(&app, &session_arc).await
    else {
        return;
    };
    let had_tool_calls = !tool_calls_to_execute.is_empty();
    if had_tool_calls {
        // The batch runs under the binding it was checked against, kept with its pause. Without
        // it, the batch is admitted again as the turn's preflight admits it, under the chat's
        // binding now (its mode, model and verified scope), before any call of it runs.
        let checked_binding = paused_binding
            .filter(|(message_id, _)| assistant_message_id.as_deref() == Some(message_id.as_str()))
            .map(|(_, binding)| binding);
        let (mode, model, tool_calls_to_execute) = match &checked_binding {
            Some(binding) => (
                binding.mode.clone(),
                binding.model.clone(),
                resolve_tool_call_aliases_with_catalog(tool_calls_to_execute, &binding.catalog),
            ),
            None => (
                thread.mode.clone(),
                Some(thread.model.clone()),
                tool_calls_to_execute,
            ),
        };

        {
            let mut session = session_arc.lock().await;
            if session.is_run_stopped() {
                return leave_stopped_run(&app, &session_arc, session);
            }
            session.set_runtime_state(SessionState::ExecutingTools, None);
        }

        drop(operation);
        let batch = execute_session_batch(
            app.clone(),
            session_arc.clone(),
            &tool_calls_to_execute,
            &messages,
            &thread,
            &mode,
            model.as_deref(),
            super::tools::ExecuteToolsOptions {
                checked_binding,
                assistant_message_id: assistant_message_id.clone(),
                ..Default::default()
            },
            true,
        )
        .await;
        let (tool_results, repause) = (batch.results, batch.repause);

        if super::session_runtime::board_execution_interrupted(&*session_arc.lock().await) {
            let mut session = session_arc.lock().await;
            if session.is_run_stopped() {
                return leave_stopped_run(&app, &session_arc, session);
            }
            for message in tool_results {
                session.add_message(message);
            }
            return;
        }
        // Determine tool-requested final state before checking abort.
        // Some tools (ask_questions/agent_finish) set abort_flag=true as part of
        // normal operation to stop further LLM generation.
        let (final_state, completion_trigger) =
            super::tools::tool_requested_stop(&tool_calls_to_execute, &tool_results);

        let tool_initiated_stop = matches!(
            final_state,
            SessionState::Completed | SessionState::WaitingUserInput
        );

        // Check if we were aborted during tool execution
        let was_aborted = {
            let session = session_arc.lock().await;
            session
                .abort_flag
                .load(std::sync::atomic::Ordering::Relaxed)
        };

        let request_id = super::goal_completion::request_id(&tool_calls_to_execute, &tool_results);
        let mut verify_completion = false;
        {
            let mut session = session_arc.lock().await;
            if session.is_run_stopped() {
                return leave_stopped_run(&app, &session_arc, session);
            }
            for result_msg in tool_results {
                session.add_message(result_msg);
            }
            if tool_initiated_stop
                || (was_aborted && !session.user_interrupt_flag.load(Ordering::Acquire))
            {
                session.close_tool_calls_skipped_by_stop(&tool_calls_to_execute);
            }
            session.drain_post_tool_side_effects();
            // The binding the batch ran under changed: the calls that still need the person wait
            // for a fresh ask under the new one; the calls that ran keep their results.
            if let Some(repause) = repause.filter(|_| !tool_initiated_stop && !was_aborted) {
                let index = assistant_message_id.as_ref().and_then(|id| {
                    session
                        .messages
                        .iter()
                        .position(|message| &message.message_id == id)
                });
                session.set_paused_tool_batch(
                    repause.asks,
                    repause.admitted_ids,
                    index,
                    repause.binding,
                );
                drop(session);
                maybe_save_trajectory_background(app.clone(), session_arc.clone());
                return;
            }
            if tool_initiated_stop {
                if final_state == SessionState::Completed
                    && completion_trigger.is_some()
                    && should_verify_goal_on_done(&session)
                {
                    session.set_runtime_state(SessionState::ExecutingTools, None);
                    verify_completion = true;
                } else {
                    session.set_runtime_state(final_state, None);
                }
            } else if was_aborted {
                session.set_runtime_state(SessionState::Idle, None);
                session.release_turn_only_state();
            } else {
                session.release_turn_only_state();
                session.set_runtime_state(SessionState::Idle, None);
            }
        }

        if let Some(id) = request_id.as_deref() {
            let outcome = super::goal_verifier::verify_goal_before_completion_with_request(
                app.clone(),
                session_arc.clone(),
                super::goal_completion::TRIGGER,
                Some(id),
            )
            .await;
            if !matches!(
                outcome,
                GoalCompletionGateOutcome::Passthrough
                    | GoalCompletionGateOutcome::VerificationUnavailable
            ) {
                session_arc.lock().await.note_prompt_ended_by_tool();
                maybe_save_trajectory_background(app.clone(), session_arc.clone());
                return;
            }
        }

        if verify_completion {
            let trigger = completion_trigger.as_deref().unwrap_or("agent_finish");
            match verify_goal_before_completion(app.clone(), session_arc.clone(), trigger).await {
                GoalCompletionGateOutcome::Passthrough => {
                    let mut session = session_arc.lock().await;
                    session.set_runtime_state(SessionState::Completed, None);
                }
                GoalCompletionGateOutcome::Finalized => {}
                GoalCompletionGateOutcome::Rearmed | GoalCompletionGateOutcome::Waiting => {
                    session_arc.lock().await.note_prompt_ended_by_tool();
                    maybe_save_trajectory_background(app.clone(), session_arc.clone());
                    return;
                }
                GoalCompletionGateOutcome::BudgetExhausted(_) => {}
                GoalCompletionGateOutcome::VerificationUnavailable
                | GoalCompletionGateOutcome::VerificationStalled => {
                    let mut session = session_arc.lock().await;
                    session.set_runtime_state(SessionState::Completed, None);
                }
                GoalCompletionGateOutcome::Aborted => {
                    maybe_save_trajectory_background(app.clone(), session_arc.clone());
                    return;
                }
            }
        }

        if was_aborted || tool_initiated_stop {
            maybe_save_trajectory_background(app.clone(), session_arc.clone());
        } else {
            maybe_save_trajectory_background(app.clone(), session_arc.clone());
        }

        if was_aborted || tool_initiated_stop {
            session_arc.lock().await.note_prompt_ended_by_tool();
            return;
        }
    } else {
        drop(operation);
    }

    if any_rejected {
        {
            let mut session = session_arc.lock().await;
            session.set_runtime_state(SessionState::Idle, None);
            session.release_turn_only_state();
            session.note_prompt_failure(PromptOutcome::new(PromptOutcomeKind::Declined));
        }
        maybe_save_trajectory_background(app.clone(), session_arc.clone());
        super::refusal_followup::schedule(app, session_arc);
    } else if had_tool_calls {
        if !aborted_before_start_generation(&session_arc).await {
            start_generation(app, session_arc).await;
        }
    } else {
        {
            let mut session = session_arc.lock().await;
            session.set_runtime_state(SessionState::Idle, None);
            session.release_turn_only_state();
        }
        maybe_save_trajectory_background(app, session_arc);
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn reserved_receiver_refuses_imported_goal_controls_without_changing_history() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let mut target = ChatSession::new("reserved-receiver".into());
        target.project_goal_custody = Some(refact_work_core::store::goals::GoalWorkCustody {
            key: refact_work_core::WorkKey::goal("origin:goal"),
            origin_chat_id: "origin".into(),
            controller_chat_id: Some(target.chat_id.clone()),
            revision: refact_work_core::store::goals::GoalWorkRevision {
                custody: 2,
                state: 2,
            },
        });
        let target = Arc::new(AMutex::new(target));
        let mut events = target.lock().await.subscribe();
        let mut goal = internal_roles::goal(
            "agent",
            1,
            "competing goal",
            None,
            true,
            GoalBudget::default(),
        );
        goal.message_id = "competing-goal".into();
        let report = refact_core::active_context::make_reconstruction_report(
            vec![goal.clone()],
            Default::default(),
        )
        .unwrap();
        for control in [
            goal,
            report,
            internal_roles::plan("agent", 1, "legacy plan", None),
        ] {
            let request: CommandRequest = serde_json::from_value(json!({
                "client_request_id": "restore", "type": "restore_messages", "messages": [
                    {"role": "user", "content": "not partially restored"}, control.clone()
                ]
            }))
            .unwrap();
            let outcome =
                command_handlers::handle_queue_command(app.clone(), target.clone(), request).await;
            assert!(outcome == command_handlers::QueueCommandOutcome::Continue);
            let ack: EventEnvelope =
                serde_json::from_str(events.try_recv().unwrap().as_str()).unwrap();
            assert!(
                matches!(ack.event, ChatEvent::Ack { accepted: false, result: Some(result), .. }
                if result["error"].as_str().is_some_and(|error| error.contains("durable goal")))
            );
            while events.try_recv().is_ok() {}
            let mut target = target.lock().await;
            let delivery = PendingDelivery::new(vec![control], PushMode::Append, "test", false);
            assert!(target
                .enqueue_delivery(delivery)
                .unwrap_err()
                .contains("durable goal"));
            assert!(target.messages.is_empty());
            assert!(target.goal.is_none());
            assert!(target.pending_deliveries.is_empty());
        }
        let request: CommandRequest = serde_json::from_value(json!({
            "client_request_id": "ordinary", "type": "restore_messages", "messages": [
                {"role": "user", "content": "ordinary restored message"}
            ]
        }))
        .unwrap();
        let outcome = command_handlers::handle_queue_command(app, target.clone(), request).await;
        assert!(outcome == command_handlers::QueueCommandOutcome::Finished);
        let target = target.lock().await;
        assert_eq!(
            target.messages[0].content.content_text_only(),
            "ordinary restored message"
        );
        assert!(target.project_goal_custody.is_some());
    }

    #[test]
    fn errors_retain_all_extra_through_restore_and_branch() {
        let mut error = super::super::diagnostics::make_ui_only_error_message("expired token");
        error.extra.insert("repeat_count".into(), json!(3));
        error
            .extra
            .insert("recovery_operation_id".into(), json!("operation"));
        error.extra.insert("recovery_run_id".into(), json!("run"));
        error
            .extra
            .insert("future_diagnostic".into(), json!({"detail": [1, 2]}));
        assert!(is_allowed_for_restore(&error));
        assert!(is_allowed_for_branch(&error));
        for copy in [
            sanitize_message_for_restore(&error),
            sanitize_message_for_branch(&error),
        ] {
            assert_eq!(copy.role, "error");
            assert_eq!(copy.content, error.content);
            assert_eq!(copy.extra, error.extra);
            assert_ne!(copy.message_id, error.message_id);
        }
    }

    /// A3, T15: a user message a script wrote keeps its delivery stamp through a branch, a fork
    /// and a restore, so its text stays literal in the copy; other extras are still dropped.
    #[test]
    fn copies_of_a_user_message_keep_its_delivery_stamp() {
        let mut user = ChatMessage::new("user".into(), "see @web https://x.example".into());
        user.extra.insert(
            refact_chat_api::DELIVERY_EXTRA_KEY.into(),
            json!({"id":"d1","source":"engine.chats.send","push":"when_idle","at_ms":1}),
        );
        user.extra.insert("transient".into(), json!(true));
        for copy in [
            sanitize_message_for_branch(&user),
            sanitize_message_for_restore(&user),
        ] {
            assert_eq!(
                copy.extra[refact_chat_api::DELIVERY_EXTRA_KEY]["source"],
                "engine.chats.send"
            );
            assert!(!copy.extra.contains_key("transient"));
        }
        let typed = ChatMessage::new("user".into(), "typed".into());
        assert!(sanitize_message_for_branch(&typed).extra.is_empty());
    }

    #[test]
    fn copies_keep_what_decides_whether_at_commands_run() {
        let mut result = ChatMessage::new("context_file".into(), "text".into());
        let mut summary = ChatMessage::new("user".into(), "It said @file a.md".into());
        result
            .extra
            .insert(AT_COMMAND_RESULT_EXTRA_KEY.into(), json!(true));
        summary
            .extra
            .insert(REBUILT_SUMMARY_EXTRA_KEY.into(), json!({}));
        for message in [result, summary] {
            for copy in [
                sanitize_message_for_branch(&message),
                sanitize_message_for_restore(&message),
            ] {
                assert_eq!(copy.extra, message.extra);
            }
        }
    }

    #[test]
    fn author_stamp_survives_trusted_branch_and_model_switch_but_not_client_restore() {
        let stamp = refact_chat_api::MessageAuthor {
            id: "a".into(),
            name: "Alice".into(),
            at_ms: 41,
        };
        let original = user_message_with_client_message_id(
            ChatContent::SimpleText("hello".into()),
            Some("client".into()),
            Some(&stamp),
        );
        assert_eq!(original.extra["author"], json!(stamp));
        assert_eq!(original.extra[CLIENT_MESSAGE_ID_EXTRA_KEY], "client");
        let mut copied = vec![sanitize_message_for_branch(&original)];
        assert_eq!(copied[0].extra["author"], json!(stamp));
        crate::chat::trajectory_ops::sanitize_messages_for_model_switch(&mut copied);
        assert_eq!(copied[0].extra["author"], json!(stamp));
        assert!(!sanitize_message_for_restore(&original)
            .extra
            .contains_key("author"));
    }

    #[test]
    fn goal_command_error_is_persisted_without_recovery() {
        let mut session = ChatSession::new("goal-error".into());
        let mut rx = session.subscribe();
        emit_goal_command_error(&mut session, "resume", "goal cannot resume".into());
        assert_eq!(session.runtime.state, SessionState::Idle);
        assert!(session.runtime.recovery.is_none());
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, "error");
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "goal cannot resume"
        );
        assert!(!session.messages[0]
            .extra
            .contains_key("recovery_operation_id"));
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|event| matches!(event, ChatEvent::RuntimeUpdated { state: SessionState::Error, error: Some(error), .. } if error == "goal cannot resume")));
        assert!(events.iter().any(|event| matches!(event, ChatEvent::MessageAdded { message, .. } if message.role == "error")));
        assert!(!events
            .iter()
            .any(|event| matches!(event, ChatEvent::RecoveryUpdated { .. })));
    }

    #[test]
    fn interrupted_assistant_stays_off_wire_after_branch_and_restore() {
        let mut artifact = ChatMessage {
            role: "assistant".into(),
            content: crate::call_validation::ChatContent::SimpleText("INTERRUPTED_SENTINEL".into()),
            ..Default::default()
        };
        artifact
            .extra
            .insert("_ui_only".into(), serde_json::json!(true));
        let branch = sanitize_message_for_branch(&artifact);
        let restored = sanitize_message_for_restore(&branch);
        assert_eq!(restored.content.content_text_only(), "INTERRUPTED_SENTINEL");
        let wire = crate::chat::linearize::apply_summarization_linearize(vec![restored]).unwrap();
        assert!(
            wire.is_empty(),
            "inert recovery assistant leaked after copy"
        );
    }

    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::Path;
    use std::process::Command;

    #[test]
    fn manual_context_preserves_every_valid_attachment_in_order() {
        let large = format!("{}\nend", "界".repeat(50_001));
        let mut input = vec![json!({
            "file_name": "large.md", "file_content": large, "line1": 1, "line2": 2
        })];
        input.push(serde_json::Value::Null);
        for i in 1..=6 {
            input.push(json!({
                "file_name": format!("{i}.md"), "file_content": "ok", "line1": 1, "line2": 1
            }));
        }
        let message = manual_context_files_message(&input).unwrap();
        assert_eq!(message.tool_call_id, "manual_memory_enrichment");
        let ChatContent::ContextFiles(files) = message.content else {
            panic!("expected context files");
        };
        assert_eq!(files.len(), 7);
        assert_eq!(files[0].file_content, large);
        assert_eq!(files[0].line2, 2);
        for (i, file) in files.iter().enumerate().skip(1) {
            assert_eq!(file.file_name, format!("{i}.md"));
        }
        assert!(manual_context_files_message(&[serde_json::Value::Null]).is_none());
    }

    #[tokio::test]
    async fn deferred_confirmation_resume_binds_the_paused_assistant() {
        use std::sync::atomic::Ordering;

        const TURN_ID: &str = "confirmed-assistant-uuid";
        const CALL_ID: &str = "confirmed-provider-call";
        let base = super::super::tools::tests::warm_global_tool_policy().await;
        let (app, barrier) = super::super::tools::tests::streamed_job_fixture_app(base);
        let runtime = &app.runtime.tool_jobs;
        runtime.set_test_inline_budget(None);
        let mut live = ChatSession::new("deferred-confirmation-resume".into());
        live.admission_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Global);
        let chat = live.chat_id.clone();
        live.thread.mode = "agent".into();
        let mut prior_assistant = ChatMessage::new("assistant".into(), "prior output".into());
        prior_assistant.message_id = "preceding-assistant-uuid".into();
        live.add_message(prior_assistant);
        // Streaming published this request history before persisting the paused assistant.
        live.last_prompt_messages = live.messages.clone();
        let index = live.messages.len();
        let mut paused = ChatMessage::new("assistant".into(), String::new());
        paused.message_id = TURN_ID.into();
        paused.tool_calls = Some(vec![serde_json::from_value(json!({
            "id": CALL_ID, "type": "function",
            "function": {"name": "activate_skill", "arguments": "{}"},
        }))
        .unwrap()]);
        live.add_message(paused);
        live.set_paused_with_reasons_and_auto_approved(
            vec![PauseReason {
                reason_type: "confirmation".into(),
                tool_name: "activate_skill".into(),
                command: "activate_skill".into(),
                rule: "ask".into(),
                tool_call_id: CALL_ID.into(),
                integr_config_path: None,
            }],
            vec![],
            Some(index),
        );
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.clone(), session.clone());
        // Suppress only the next model request; the real queue still handles the
        // decision, dispatches the tool, and merges its accepted receipt.
        app.runtime.shutdown_flag.store(true, Ordering::Release);
        let timeout = std::time::Duration::from_secs(15);
        tokio::time::timeout(
            timeout,
            handle_regular_tool_decisions(
                app.clone(),
                session.clone(),
                &[ToolDecisionItem {
                    tool_call_id: CALL_ID.into(),
                    accepted: true,
                }],
                &HashMap::new(),
                None,
                "confirm-once",
                None,
                None,
            ),
        )
        .await
        .unwrap();
        let job_id = {
            let live = session.lock().await;
            let receipt = live
                .messages
                .iter()
                .find_map(|message| {
                    message
                        .extra
                        .get("tool_job")
                        .filter(|meta| meta["status"] == "accepted")
                })
                .expect("the confirmed tool was admitted by the real producer");
            receipt["job_id"].as_str().unwrap().to_owned()
        };
        let binding = runtime.get(&chat, &job_id).unwrap().receipt.binding;
        assert_eq!(binding.tool_call_id, CALL_ID);
        assert_eq!(binding.turn_id, TURN_ID);
        tokio::time::timeout(timeout, barrier.wait()).await.unwrap();
        tokio::time::timeout(timeout, runtime.wait_terminal(&chat, &job_id))
            .await
            .unwrap()
            .unwrap();
        runtime.shutdown().await;
    }

    /// Answers a confirmation check as the tool binding it was built for would: `before` while
    /// built before `rebuilt` flips, `after` once built after it. Records the calls it ran, as
    /// `name@before` or `name@after` by the instance that ran it.
    struct BindingSensitiveTool {
        name: &'static str,
        before: refact_tool_api::MatchConfirmDenyResult,
        after: refact_tool_api::MatchConfirmDenyResult,
        built_after: bool,
        runs: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for BindingSensitiveTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
            tool_call_id: &String,
            _args: &HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            let built = if self.built_after { "after" } else { "before" };
            self.runs
                .lock()
                .unwrap()
                .push(format!("{}@{built}", self.name));
            let mut message = ChatMessage::new("tool".into(), format!("{} ran", self.name));
            message.tool_call_id = tool_call_id.clone();
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            refact_tool_api::ToolDesc {
                name: self.name.into(),
                experimental: false,
                allow_parallel: true,
                description: format!("{} fixture", self.name),
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
                display_name: self.name.into(),
                source: refact_tool_api::ToolSource {
                    source_type: refact_tool_api::ToolSourceType::Builtin,
                    config_path: String::new(),
                },
            }
        }

        async fn match_against_confirm_deny(
            &self,
            _ccx: Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
            _args: &HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            Ok(refact_tool_api::MatchConfirmDeny {
                result: if self.built_after {
                    self.after.clone()
                } else {
                    self.before.clone()
                },
                command: self.name.into(),
                rule: format!("{} fixture", self.name),
            })
        }
    }

    struct SnapshotsOn(Option<std::ffi::OsString>);

    impl SnapshotsOn {
        fn set() -> Self {
            let previous = std::env::var_os(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV);
            std::env::set_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV, "1");
            Self(previous)
        }
    }

    impl Drop for SnapshotsOn {
        fn drop(&mut self) {
            match self.0.take() {
                Some(previous) => {
                    std::env::set_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV, previous)
                }
                None => std::env::remove_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV),
            }
        }
    }

    /// The batch an approval resume runs, as the calls `approved`, `asking`, `denied` and `plain`
    /// of the tools `names`: `approved` asks and a person approves it; the three siblings pass the
    /// turn's check and are admitted with it. Under a replaced binding `asking` would be asked
    /// about, `denied` denied, and `plain` still passes. The batch is the chat's last message.
    async fn binding_resume_fixture(
        chat: &str,
        names: [&'static str; 4],
    ) -> (
        AppState,
        Arc<AMutex<ChatSession>>,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use refact_tool_api::MatchConfirmDenyResult::{CONFIRMATION, DENY, PASS};
        let base = super::super::tools::tests::warm_global_tool_policy().await;
        let rebuilt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory_rebuilt = rebuilt.clone();
        let factory_runs = runs.clone();
        let app = AppState {
            tool_registry: Arc::new(
                crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                    base.gcx.clone(),
                    Arc::new(move || {
                        let built_after = factory_rebuilt.load(std::sync::atomic::Ordering::SeqCst);
                        names
                            .into_iter()
                            .zip([
                                (CONFIRMATION, CONFIRMATION),
                                (PASS, CONFIRMATION),
                                (PASS, DENY),
                                (PASS, PASS),
                            ])
                            .map(|(name, (before, after))| {
                                Box::new(BindingSensitiveTool {
                                    name,
                                    before,
                                    after,
                                    built_after,
                                    runs: factory_runs.clone(),
                                })
                                    as Box<dyn crate::tools::tools_description::Tool + Send>
                            })
                            .collect()
                    }),
                ),
            ),
            ..base
        };
        let mut live = ChatSession::new(chat.into());
        live.admission_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Global);
        live.thread.mode = "agent".into();
        live.thread.model = "chat-model".into();
        let mut batch = ChatMessage::new("assistant".into(), String::new());
        batch.message_id = format!("{chat}-batch");
        batch.tool_calls = Some(
            ["approved", "asking", "denied", "plain"]
                .into_iter()
                .zip(names)
                .map(|(id, name)| {
                    serde_json::from_value(json!({
                        "id": id, "type": "function",
                        "function": {"name": name, "arguments": "{}"},
                    }))
                    .unwrap()
                })
                .collect(),
        );
        live.add_message(batch);
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), session.clone());
        (app, session, rebuilt, runs)
    }

    async fn approve_and_resume(app: &AppState, session: &Arc<AMutex<ChatSession>>) {
        decide(app, session, "approved", true).await;
    }

    async fn decide(app: &AppState, session: &Arc<AMutex<ChatSession>>, id: &str, accepted: bool) {
        decide_all(app, session, &[(id, accepted)]).await;
    }

    /// The person's decisions on a paused batch, through the real queue: it handles them and
    /// dispatches the batch. Only the model request after it is suppressed.
    async fn decide_all(
        app: &AppState,
        session: &Arc<AMutex<ChatSession>>,
        decisions: &[(&str, bool)],
    ) {
        app.runtime
            .shutdown_flag
            .store(true, std::sync::atomic::Ordering::Release);
        let items: Vec<ToolDecisionItem> = decisions
            .iter()
            .map(|(id, accepted)| ToolDecisionItem {
                tool_call_id: (*id).into(),
                accepted: *accepted,
            })
            .collect();
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            handle_regular_tool_decisions(
                app.clone(),
                session.clone(),
                &items,
                &HashMap::new(),
                None,
                &format!("decide-{}", decisions[0].0),
                None,
                None,
            ),
        )
        .await
        .unwrap();
    }

    fn tool_result(live: &ChatSession, id: &str) -> ChatMessage {
        live.messages
            .iter()
            .find(|message| message.role == "tool" && message.tool_call_id == id)
            .cloned()
            .unwrap_or_else(|| panic!("no result for {id}"))
    }

    // An approval resume runs its batch under the binding the batch was checked against. When it
    // cannot (here the binding is gone, as after an engine restart), the batch is admitted again
    // as the turn's preflight admits it, under the binding it would run with, and the person's
    // approval, given under a binding that cannot be verified, answers nothing there. A call that
    // would be denied is refused, visibly; the calls that would be asked about, the approved one
    // included, are asked about again under the new binding, and the calls that pass wait with
    // them. Approved again, they run under the new binding; the denied call never does.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn approval_resume_rechecks_the_whole_batch_against_a_replaced_binding() {
        let _snapshots = SnapshotsOn::set();
        let names = ["tool_job", "worktree_merge", "get_goal", "review_open"];
        let (app, session, rebuilt, runs) =
            binding_resume_fixture("approval-resume-replaced-binding", names).await;
        {
            // Paused as a restored chat is: what the batch was checked against is not known.
            let mut live = session.lock().await;
            let index = live.messages.len() - 1;
            live.set_paused_with_reasons_and_auto_approved(
                vec![PauseReason {
                    reason_type: "confirmation".into(),
                    tool_name: names[0].into(),
                    command: names[0].into(),
                    rule: format!("{} fixture", names[0]),
                    tool_call_id: "approved".into(),
                    integr_config_path: None,
                }],
                vec!["asking".into(), "denied".into(), "plain".into()],
                Some(index),
            );
        }
        // Every tool vector built from now on answers as the replaced binding would.
        rebuilt.store(true, std::sync::atomic::Ordering::SeqCst);
        approve_and_resume(&app, &session).await;

        assert!(
            runs.lock().unwrap().is_empty(),
            "{:?}",
            runs.lock().unwrap()
        );
        {
            let live = session.lock().await;
            assert_eq!(live.runtime.state, SessionState::Paused);
            assert_eq!(paused_ids(&live), ["approved", "asking"]);
            assert_eq!(live.runtime.auto_approved_tool_ids, ["plain"]);
            assert!(live.paused_tool_binding.is_some());
            let denied = tool_result(&live, "denied");
            assert_eq!(denied.tool_failed, Some(true), "{denied:?}");
            assert_eq!(
                denied
                    .extra
                    .get("error_kind")
                    .and_then(|kind| kind.as_str()),
                Some("policy_denied"),
                "{denied:?}"
            );
            for id in ["approved", "asking", "plain"] {
                assert_eq!(results_for(&live, id), 0, "{id}");
            }
        }
        decide_all(&app, &session, &[("approved", true), ("asking", true)]).await;

        let mut ran = runs.lock().unwrap().clone();
        ran.sort();
        assert_eq!(
            ran,
            [
                "review_open@after",
                "tool_job@after",
                "worktree_merge@after"
            ]
        );
        let live = session.lock().await;
        for id in ["approved", "asking", "denied", "plain"] {
            assert_eq!(results_for(&live, id), 1, "{id}");
        }
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    // A model-only SetParams while a batch is paused keeps the pause and drops the binding the
    // batch was checked under. Approving it then admits the batch as the new model's preflight
    // would: the calls the new binding asks about, the approved one among them, are asked about
    // again under it, and approved again they run, once each.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn approval_after_a_model_switch_asks_again_under_the_new_binding() {
        let _snapshots = SnapshotsOn::set();
        let names = ["tool_job", "worktree_merge", "get_goal", "review_open"];
        let (app, session, rebuilt, runs) =
            binding_resume_fixture("approval-after-model-switch-asks", names).await;
        assert!(run_turn_tools(&app, &session).await);
        assert_eq!(paused_ids(&*session.lock().await), ["approved"]);
        // The new model's tools answer as a replaced binding would.
        rebuilt.store(true, std::sync::atomic::Ordering::SeqCst);
        let switch = make_request(ChatCommand::SetParams {
            patch: json!({"model": "switched-model"}),
        });
        assert!(matches!(
            command_handlers::handle_queue_command(app.clone(), session.clone(), switch).await,
            command_handlers::QueueCommandOutcome::Finished
        ));
        assert!(session.lock().await.paused_tool_binding.is_none());
        approve_and_resume(&app, &session).await;

        assert!(
            runs.lock().unwrap().is_empty(),
            "{:?}",
            runs.lock().unwrap()
        );
        {
            let live = session.lock().await;
            assert_eq!(live.runtime.state, SessionState::Paused);
            assert_eq!(paused_ids(&live), ["approved", "asking"]);
            let (_, binding) = live.paused_tool_binding.as_ref().unwrap();
            assert_eq!(binding.model.as_deref(), Some("switched-model"));
        }
        decide_all(&app, &session, &[("approved", true), ("asking", true)]).await;

        let mut ran = runs.lock().unwrap().clone();
        ran.sort();
        assert_eq!(
            ran,
            [
                "review_open@after",
                "tool_job@after",
                "worktree_merge@after"
            ]
        );
        let live = session.lock().await;
        for id in ["approved", "asking", "plain"] {
            assert_eq!(results_for(&live, id), 1, "{id}");
            assert_ne!(tool_result(&live, id).tool_failed, Some(true), "{id}");
        }
        assert_eq!(
            tool_result(&live, "denied")
                .extra
                .get("error_kind")
                .and_then(|kind| kind.as_str()),
            Some("policy_denied")
        );
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    // A live approval resume runs the batch under the binding the turn checked it against, kept
    // with the pause: the turn's model (a skill's, not the chat's) and its tool pool. Every call
    // runs as it was checked, on that pool's instances, though a binding built now would ask
    // about or deny two of the siblings.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn approval_resume_runs_the_batch_under_the_binding_kept_with_its_pause() {
        let _snapshots = SnapshotsOn::set();
        // Tools the provider declares; the agent mode does not answer for `tool_job` itself.
        let names = ["tool_job", "worktree_merge", "get_goal", "review_open"];
        let (app, session, rebuilt, runs) =
            binding_resume_fixture("approval-resume-kept-binding", names).await;
        let outcome = super::super::tools::process_tool_calls_once(
            app.clone(),
            session.clone(),
            "agent",
            Some("skill-model"),
        )
        .await;
        assert!(matches!(
            outcome,
            super::super::tools::ToolStepOutcome::Paused
        ));
        {
            let live = session.lock().await;
            let paused: Vec<_> = live
                .runtime
                .pause_reasons
                .iter()
                .map(|reason| reason.tool_call_id.as_str())
                .collect();
            assert_eq!(paused, ["approved"]);
            let (message_id, binding) = live
                .paused_tool_binding
                .as_ref()
                .expect("the pause keeps what its batch was checked against");
            assert_eq!(message_id, "approval-resume-kept-binding-batch");
            assert_eq!(binding.mode, "agent");
            assert_eq!(binding.model.as_deref(), Some("skill-model"));
            assert!(binding.pool.is_some());
        }
        rebuilt.store(true, std::sync::atomic::Ordering::SeqCst);
        approve_and_resume(&app, &session).await;

        let mut ran = runs.lock().unwrap().clone();
        ran.sort();
        assert_eq!(
            ran,
            [
                "get_goal@before",
                "review_open@before",
                "tool_job@before",
                "worktree_merge@before",
            ]
        );
        let live = session.lock().await;
        for id in ["approved", "asking", "denied", "plain"] {
            let result = tool_result(&live, id);
            assert_ne!(result.tool_failed, Some(true), "{result:?}");
        }
        assert!(live.paused_tool_binding.is_none());
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    // A model-only SetParams while a batch is paused keeps the pause and drops the binding the
    // batch was checked under. Approving it then admits the batch as the new model's preflight
    // would: the provider declares no tools to a model without tool support, so every call of the
    // batch is refused, visibly, and none runs.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn approval_after_a_model_switch_admits_the_batch_as_the_new_models_preflight() {
        let _snapshots = SnapshotsOn::set();
        let names = ["tool_job", "worktree_merge", "get_goal", "review_open"];
        let (app, session, _rebuilt, runs) =
            binding_resume_fixture("approval-after-model-switch", names).await;
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "no-tools-model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "no-tools-model".into(),
                    name: "no-tools-model".into(),
                    tokenizer: "fake".into(),
                    n_ctx: 8192,
                    ..Default::default()
                },
                supports_tools: false,
                ..Default::default()
            }),
        );
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
        let outcome = super::super::tools::process_tool_calls_once(
            app.clone(),
            session.clone(),
            "agent",
            None,
        )
        .await;
        assert!(matches!(
            outcome,
            super::super::tools::ToolStepOutcome::Paused
        ));
        assert!(session.lock().await.paused_tool_binding.is_some());
        let switch = make_request(ChatCommand::SetParams {
            patch: json!({"model": "no-tools-model"}),
        });
        assert!(matches!(
            command_handlers::handle_queue_command(app.clone(), session.clone(), switch).await,
            command_handlers::QueueCommandOutcome::Finished
        ));
        {
            let live = session.lock().await;
            assert_eq!(live.runtime.state, SessionState::Paused);
            assert_eq!(live.thread.model, "no-tools-model");
            assert!(live.paused_tool_binding.is_none());
        }
        approve_and_resume(&app, &session).await;

        assert!(
            runs.lock().unwrap().is_empty(),
            "{:?}",
            runs.lock().unwrap()
        );
        let live = session.lock().await;
        for id in ["approved", "asking", "denied", "plain"] {
            let result = tool_result(&live, id);
            assert_eq!(result.tool_failed, Some(true), "{result:?}");
            assert_eq!(
                result
                    .extra
                    .get("error_kind")
                    .and_then(|kind| kind.as_str()),
                Some("tool_does_not_exist"),
                "{result:?}"
            );
        }
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    // A chat bound to project A while B is the workspace's current project: a resumed batch whose
    // binding is gone is admitted in A, the chat's own scope, for its catalog and its rules alike.
    // A's mode offers only `get_goal`, and denies it; B's offers `tool_job` too, and allows both.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn approval_resume_admits_a_pinned_chats_batch_in_its_own_project() {
        let _snapshots = SnapshotsOn::set();
        const MODE: &str = "pinned_fixture";
        let temp = tempfile::tempdir().unwrap();
        let a = crate::chat::preamble_install_fixture::project(&temp, "project-a");
        let b = crate::chat::preamble_install_fixture::project(&temp, "project-b");
        let write_mode = |root: &Path, tools: &str, action: &str| {
            let dir = root.join(".refact/modes");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{MODE}.yaml")),
                format!(
                    "schema_version: 1\nid: {MODE}\ntitle: {MODE}\nprompt: \"pinned\"\ntools: [{tools}]\ntool_confirm:\n  rules:\n    - match: get_goal\n      action: {action}\n"
                ),
            )
            .unwrap();
        };
        write_mode(&a, "get_goal", "deny");
        write_mode(&b, "get_goal, tool_job", "auto");
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![b.clone()];
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let app = AppState::from_gcx(gcx).await;
        for root in [&a, &b] {
            crate::chat::preamble_install_fixture::commit_registry(&app, root).await;
        }
        crate::client_state::refresh::publish_current_modes_for_test(&app.gcx).await;
        let chat = "pinned-project-resume";
        let mut live = ChatSession::new(chat.into());
        live.thread.mode = MODE.into();
        live.thread.model = "chat-model".into();
        live.work_project_root = Some(a.clone());
        let mut batch = ChatMessage::new("assistant".into(), String::new());
        batch.message_id = format!("{chat}-batch");
        batch.tool_calls = Some(
            [("approved", "tool_job"), ("plain", "get_goal")]
                .into_iter()
                .map(|(id, name)| {
                    serde_json::from_value(json!({
                        "id": id, "type": "function",
                        "function": {"name": name, "arguments": "{}"},
                    }))
                    .unwrap()
                })
                .collect(),
        );
        live.add_message(batch);
        // Paused as a restored chat is: what the batch was checked against is not known.
        live.set_paused_with_reasons_and_auto_approved(
            vec![PauseReason {
                reason_type: "confirmation".into(),
                tool_name: "tool_job".into(),
                command: "tool_job".into(),
                rule: "tool_job".into(),
                tool_call_id: "approved".into(),
                integr_config_path: None,
            }],
            vec!["plain".into()],
            Some(0),
        );
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), session.clone());
        approve_and_resume(&app, &session).await;

        let live = session.lock().await;
        // A's catalog does not offer `tool_job`.
        let ungranted = tool_result(&live, "approved");
        assert_eq!(ungranted.tool_failed, Some(true), "{ungranted:?}");
        assert_eq!(
            ungranted
                .extra
                .get("error_kind")
                .and_then(|kind| kind.as_str()),
            Some("tool_unavailable"),
            "{ungranted:?}"
        );
        // A's rules deny `get_goal`.
        let denied = tool_result(&live, "plain");
        assert_eq!(denied.tool_failed, Some(true), "{denied:?}");
        assert_eq!(
            denied
                .extra
                .get("error_kind")
                .and_then(|kind| kind.as_str()),
            Some("policy_denied"),
            "{denied:?}"
        );
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// Answers a call's check with `in_worktree` once its context runs in a worktree, and passes
    /// it before. Records the calls it ran, as `name@worktree` or `name@workspace`.
    struct WorktreeSensitiveTool {
        name: &'static str,
        in_workspace: refact_tool_api::MatchConfirmDenyResult,
        in_worktree: refact_tool_api::MatchConfirmDenyResult,
        parallel: bool,
        runs: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl crate::tools::tools_description::Tool for WorktreeSensitiveTool {
        async fn tool_execute(
            &mut self,
            ccx: Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
            tool_call_id: &String,
            _args: &HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            let place = if ccx.lock().await.execution_scope.is_some() {
                "worktree"
            } else {
                "workspace"
            };
            self.runs
                .lock()
                .unwrap()
                .push(format!("{}@{place}", self.name));
            let mut message = ChatMessage::new("tool".into(), format!("{} ran", self.name));
            message.tool_call_id = tool_call_id.clone();
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> refact_tool_api::ToolDesc {
            refact_tool_api::ToolDesc {
                name: self.name.into(),
                experimental: false,
                allow_parallel: self.parallel,
                description: format!("{} fixture", self.name),
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                annotations: None,
                display_name: self.name.into(),
                source: refact_tool_api::ToolSource {
                    source_type: refact_tool_api::ToolSourceType::Builtin,
                    config_path: String::new(),
                },
            }
        }

        async fn match_against_confirm_deny(
            &self,
            ccx: Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
            _args: &HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            let in_worktree = ccx.lock().await.execution_scope.is_some();
            Ok(refact_tool_api::MatchConfirmDeny {
                result: if in_worktree {
                    self.in_worktree.clone()
                } else {
                    self.in_workspace.clone()
                },
                command: self.name.into(),
                rule: format!("{} fixture", self.name),
            })
        }
    }

    /// A chat in a git project whose last message is a batch of `calls` (id, tool): the real
    /// `worktree_create`, and worktree-sensitive fixtures that pass in the workspace and answer
    /// `in_worktree` in a worktree (the `review_open` one runs in parallel). Returns what the
    /// fixtures ran.
    async fn worktree_batch_fixture(
        chat: &str,
        calls: &[(&str, &str)],
        in_worktree: refact_tool_api::MatchConfirmDenyResult,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<AMutex<ChatSession>>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        worktree_batch_fixture_answering(
            chat,
            calls,
            refact_tool_api::MatchConfirmDenyResult::PASS,
            in_worktree,
        )
        .await
    }

    /// [`worktree_batch_fixture`] whose fixtures answer `in_workspace` in the workspace.
    async fn worktree_batch_fixture_answering(
        chat: &str,
        calls: &[(&str, &str)],
        in_workspace: refact_tool_api::MatchConfirmDenyResult,
        in_worktree: refact_tool_api::MatchConfirmDenyResult,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<AMutex<ChatSession>>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let source = dunce::canonicalize(&source).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &source)
            .await;
        let runs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory_runs = runs.clone();
        let mut fixtures: Vec<&'static str> = Vec::new();
        for (_, name) in calls {
            if *name != "worktree_create" && !fixtures.contains(name) {
                fixtures.push(Box::leak(name.to_string().into_boxed_str()));
            }
        }
        let mut app = AppState::from_gcx(gcx.clone()).await;
        app.tool_registry = Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                gcx,
                Arc::new(move || {
                    let mut tools: Vec<Box<dyn crate::tools::tools_description::Tool + Send>> =
                        vec![Box::new(
                            crate::tools::tool_worktree_create::ToolWorktreeCreate,
                        )];
                    for name in fixtures.iter().copied() {
                        tools.push(Box::new(WorktreeSensitiveTool {
                            name,
                            in_workspace: in_workspace.clone(),
                            in_worktree: in_worktree.clone(),
                            parallel: name == "review_open",
                            runs: factory_runs.clone(),
                        }));
                    }
                    tools
                }),
            ),
        );
        let mut live = ChatSession::new(chat.into());
        live.thread.mode = "agent".into();
        live.thread.model = "chat-model".into();
        live.work_project_root = Some(source.clone());
        let mut batch = ChatMessage::new("assistant".into(), String::new());
        batch.message_id = format!("{chat}-batch");
        batch.tool_calls = Some(
            calls
                .iter()
                .map(|(id, name)| {
                    serde_json::from_value(json!({
                        "id": id, "type": "function",
                        "function": {"name": name, "arguments": "{}"},
                    }))
                    .unwrap()
                })
                .collect(),
        );
        live.add_message(batch);
        let session = Arc::new(AMutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), session.clone());
        (temp, app, session, runs)
    }

    async fn run_turn_tools(app: &AppState, session: &Arc<AMutex<ChatSession>>) -> bool {
        matches!(
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                super::super::tools::process_tool_calls_once(
                    app.clone(),
                    session.clone(),
                    "agent",
                    None,
                ),
            )
            .await
            .unwrap(),
            super::super::tools::ToolStepOutcome::Paused
        )
    }

    fn results_for(live: &ChatSession, id: &str) -> usize {
        live.messages
            .iter()
            .filter(|message| message.role == "tool" && message.tool_call_id == id)
            .count()
    }

    fn paused_ids(live: &ChatSession) -> Vec<String> {
        live.runtime
            .pause_reasons
            .iter()
            .map(|reason| reason.tool_call_id.clone())
            .collect()
    }

    /// The checkouts registered for the project of a [`worktree_batch_fixture`].
    async fn checkouts(temp: &tempfile::TempDir) -> usize {
        let source = dunce::canonicalize(temp.path().join("repo")).unwrap();
        WorktreeService::new(temp.path().join("cache"), source)
            .unwrap()
            .load_registry()
            .await
            .unwrap()
            .records
            .len()
    }

    // A call that attaches a worktree changes the execution scope of the calls after it in its
    // batch: they are admitted again, under the chat's new binding, before any of them runs.
    // `get_goal` passes the turn's check and is denied once it would run in the worktree.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn a_batch_admits_its_calls_again_after_one_attaches_a_worktree() {
        let _snapshots = SnapshotsOn::set();
        let (_temp, app, session, runs) = worktree_batch_fixture(
            "batch-attaches-a-worktree",
            &[("create", "worktree_create"), ("after", "get_goal")],
            refact_tool_api::MatchConfirmDenyResult::DENY,
        )
        .await;
        assert!(!run_turn_tools(&app, &session).await);

        let live = session.lock().await;
        let created = tool_result(&live, "create");
        assert_ne!(created.tool_failed, Some(true), "{created:?}");
        assert!(live.thread.worktree.is_some(), "{created:?}");
        assert!(
            runs.lock().unwrap().is_empty(),
            "{:?}",
            runs.lock().unwrap()
        );
        let after = tool_result(&live, "after");
        assert_eq!(after.tool_failed, Some(true), "{after:?}");
        assert_eq!(
            after.extra.get("error_kind").and_then(|kind| kind.as_str()),
            Some("policy_denied"),
            "{after:?}"
        );
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    // The worktree's binding asks about the sibling of the call that attached it: the batch pauses
    // again with a fresh ask under that binding, keeping the attach's result. Approved, the
    // sibling runs once, in the worktree, and the attaching call does not run again.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn a_sibling_asked_about_after_a_worktree_attach_is_asked_again_and_runs_once() {
        let _snapshots = SnapshotsOn::set();
        let (temp, app, session, runs) = worktree_batch_fixture(
            "attach-then-ask",
            &[("create", "worktree_create"), ("after", "tool_job")],
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
        )
        .await;
        assert!(
            run_turn_tools(&app, &session).await,
            "the batch pauses again"
        );
        {
            let live = session.lock().await;
            assert_eq!(live.runtime.state, SessionState::Paused);
            assert_eq!(paused_ids(&live), ["after"]);
            assert_eq!(results_for(&live, "create"), 1);
            assert_eq!(results_for(&live, "after"), 0);
            let worktree = live
                .thread
                .worktree
                .clone()
                .expect("the checkout is attached");
            let (_, binding) = live
                .paused_tool_binding
                .as_ref()
                .expect("the pause keeps the new binding");
            assert_eq!(
                binding.execution_scope.as_deref(),
                Some(worktree.root.to_string_lossy().as_ref())
            );
        }
        assert!(runs.lock().unwrap().is_empty());
        assert_eq!(checkouts(&temp).await, 1);
        decide(&app, &session, "after", true).await;

        assert_eq!(*runs.lock().unwrap(), ["tool_job@worktree"]);
        let live = session.lock().await;
        assert_eq!(results_for(&live, "create"), 1);
        assert_eq!(results_for(&live, "after"), 1);
        assert_ne!(tool_result(&live, "after").tool_failed, Some(true));
        drop(live);
        assert_eq!(checkouts(&temp).await, 1, "the checkout is created once");
        app.runtime.tool_jobs.shutdown().await;
    }

    // Denied, the sibling asked about again does not run; the attach's result stays the only one.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn a_sibling_asked_about_after_a_worktree_attach_and_denied_does_not_run() {
        let _snapshots = SnapshotsOn::set();
        let (temp, app, session, runs) = worktree_batch_fixture(
            "attach-then-deny",
            &[("create", "worktree_create"), ("after", "tool_job")],
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
        )
        .await;
        assert!(run_turn_tools(&app, &session).await);
        decide(&app, &session, "after", false).await;

        assert!(
            runs.lock().unwrap().is_empty(),
            "{:?}",
            runs.lock().unwrap()
        );
        let live = session.lock().await;
        assert_ne!(live.runtime.state, SessionState::Paused);
        assert_eq!(results_for(&live, "create"), 1);
        let denied = tool_result(&live, "after");
        assert!(
            denied.content.content_text_only().contains("denied"),
            "{denied:?}"
        );
        drop(live);
        assert_eq!(checkouts(&temp).await, 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    // Parallel siblings before the attaching call run in the workspace with the batch's first
    // binding and keep their results; only the calls after the attach wait for the person, and
    // approval runs those alone.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn parallel_siblings_before_an_attach_run_once_and_only_later_calls_wait() {
        let _snapshots = SnapshotsOn::set();
        let (temp, app, session, runs) = worktree_batch_fixture(
            "parallel-then-attach",
            &[
                ("before", "review_open"),
                ("create", "worktree_create"),
                ("after", "tool_job"),
            ],
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
        )
        .await;
        assert!(run_turn_tools(&app, &session).await);
        {
            let live = session.lock().await;
            assert_eq!(paused_ids(&live), ["after"]);
            assert_eq!(results_for(&live, "before"), 1);
            assert_eq!(results_for(&live, "create"), 1);
            assert_eq!(results_for(&live, "after"), 0);
        }
        assert_eq!(*runs.lock().unwrap(), ["review_open@workspace"]);
        decide(&app, &session, "after", true).await;

        assert_eq!(
            *runs.lock().unwrap(),
            ["review_open@workspace", "tool_job@worktree"]
        );
        let live = session.lock().await;
        for id in ["before", "create", "after"] {
            assert_eq!(results_for(&live, id), 1, "{id}");
        }
        drop(live);
        assert_eq!(checkouts(&temp).await, 1, "the checkout is created once");
        app.runtime.tool_jobs.shutdown().await;
    }

    // The approval resume pauses again in the middle of its batch. The person approves a call
    // under the workspace binding; the batch's attach changes the scope, and the worktree's binding
    // asks about the call as well. That approval was given under the binding that is gone and
    // answers nothing in the worktree: the resume pauses with a fresh ask under the worktree's
    // binding, keeping the attach's result. Approved again, the call runs once, in the worktree;
    // denied, it never runs. Either way the attach does not run again.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn a_call_approved_before_its_batch_attaches_a_worktree_is_asked_again_there() {
        let _snapshots = SnapshotsOn::set();
        for approve in [true, false] {
            let (temp, app, session, runs) = worktree_batch_fixture_answering(
                &format!("approved-then-attach-{approve}"),
                &[("create", "worktree_create"), ("after", "tool_job")],
                refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
                refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
            )
            .await;
            assert!(run_turn_tools(&app, &session).await, "the turn asks first");
            {
                let live = session.lock().await;
                assert_eq!(paused_ids(&live), ["after"]);
                assert!(live.thread.worktree.is_none());
                assert_eq!(results_for(&live, "create"), 0);
            }
            decide(&app, &session, "after", true).await;
            {
                let live = session.lock().await;
                assert_eq!(live.runtime.state, SessionState::Paused);
                assert_eq!(paused_ids(&live), ["after"]);
                assert_eq!(results_for(&live, "create"), 1);
                assert_eq!(results_for(&live, "after"), 0);
                let worktree = live
                    .thread
                    .worktree
                    .clone()
                    .expect("the checkout is attached");
                let (_, binding) = live
                    .paused_tool_binding
                    .as_ref()
                    .expect("the pause keeps the worktree's binding");
                assert_eq!(
                    binding.execution_scope.as_deref(),
                    Some(worktree.root.to_string_lossy().as_ref())
                );
            }
            assert!(
                runs.lock().unwrap().is_empty(),
                "{:?}",
                runs.lock().unwrap()
            );
            assert_eq!(checkouts(&temp).await, 1);
            decide(&app, &session, "after", approve).await;

            let expected: &[&str] = if approve { &["tool_job@worktree"] } else { &[] };
            assert_eq!(*runs.lock().unwrap(), expected);
            let live = session.lock().await;
            assert_ne!(live.runtime.state, SessionState::Paused);
            assert_eq!(results_for(&live, "create"), 1);
            assert_eq!(results_for(&live, "after"), 1);
            let after = tool_result(&live, "after").content.content_text_only();
            if approve {
                assert!(after.contains("tool_job ran"), "{after}");
            } else {
                assert!(after.contains("denied"), "{after}");
            }
            drop(live);
            assert_eq!(checkouts(&temp).await, 1, "the checkout is created once");
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    /// The person's decision on `call`, sent the way the GUI, IDE and native clients send one.
    async fn submit_decision(
        app: &AppState,
        chat: &str,
        request_id: &str,
        call: &str,
        accepted: bool,
    ) {
        let response = crate::chat::handle_v1_chat_command(
            axum::extract::State(app.clone()),
            axum::extract::Path(chat.to_string()),
            serde_json::to_vec(&json!({
                "client_request_id": request_id, "type": "tool_decision",
                "tool_call_id": call, "accepted": accepted,
            }))
            .unwrap()
            .into(),
        )
        .await
        .unwrap();
        assert_eq!(
            response.status(),
            hyper::StatusCode::ACCEPTED,
            "{request_id}"
        );
    }

    /// The refusal the chat sends for `request_id`.
    async fn refusal_of(
        events: &mut tokio::sync::broadcast::Receiver<Arc<String>>,
        request_id: &str,
    ) -> String {
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            loop {
                let raw = match events.recv().await {
                    Ok(raw) => raw,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(error) => panic!("{error}"),
                };
                let envelope: EventEnvelope = serde_json::from_str(&raw).unwrap();
                if let ChatEvent::Ack {
                    client_request_id,
                    accepted: false,
                    result,
                } = envelope.event
                {
                    if client_request_id == request_id {
                        return result.unwrap()["error"].as_str().unwrap().to_owned();
                    }
                }
            }
        })
        .await
        .expect("the request was not refused")
    }

    async fn wait_for_chat(
        session: &Arc<AMutex<ChatSession>>,
        done: impl Fn(&ChatSession) -> bool,
    ) {
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            while !done(&*session.lock().await) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the chat did not reach the expected state");
    }

    // Two decisions for the same ask, from two views: both are admitted while it asks. The first
    // runs the batch: the attach, then the call is asked about again under the worktree's binding,
    // under the same tool call id. The second still answers the earlier ask, so it is refused,
    // visibly, and the call does not run; a fresh decision for the new ask runs it, once.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn a_second_decision_for_a_replaced_ask_is_refused_and_a_fresh_one_runs_the_call() {
        let _snapshots = SnapshotsOn::set();
        let chat = "two-views-one-ask";
        let (temp, app, session, runs) = worktree_batch_fixture_answering(
            chat,
            &[("create", "worktree_create"), ("after", "tool_job")],
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
        )
        .await;
        assert!(run_turn_tools(&app, &session).await);
        // The queue runs once both views have answered, as when the second answers while the
        // first is queued or running; only the model request after the batch is suppressed.
        app.runtime.shutdown_flag.store(true, Ordering::Release);
        let (running, mut events) = {
            let live = session.lock().await;
            (live.queue_processor_running.clone(), live.subscribe())
        };
        running.store(true, Ordering::SeqCst);
        submit_decision(&app, chat, "first-view", "after", true).await;
        submit_decision(&app, chat, "second-view", "after", true).await;
        let processor = tokio::spawn(process_command_queue(app.clone(), session.clone(), running));

        assert_eq!(
            refusal_of(&mut events, "second-view").await,
            STALE_TOOL_DECISION
        );
        {
            let live = session.lock().await;
            assert_eq!(live.runtime.state, SessionState::Paused);
            assert_eq!(paused_ids(&live), ["after"]);
            assert_eq!(results_for(&live, "create"), 1);
            assert_eq!(results_for(&live, "after"), 0);
            assert!(live.thread.worktree.is_some());
        }
        assert!(
            runs.lock().unwrap().is_empty(),
            "{:?}",
            runs.lock().unwrap()
        );

        submit_decision(&app, chat, "fresh-view", "after", true).await;
        wait_for_chat(&session, |live| {
            results_for(live, "after") == 1 && live.runtime.state != SessionState::ExecutingTools
        })
        .await;
        assert_eq!(*runs.lock().unwrap(), ["tool_job@worktree"]);
        {
            let live = session.lock().await;
            assert_ne!(live.runtime.state, SessionState::Paused);
            assert_eq!(results_for(&live, "create"), 1);
            assert_ne!(tool_result(&live, "after").tool_failed, Some(true));
        }
        let refused: Vec<_> = drain_events(&mut events)
            .into_iter()
            .filter_map(|event| match event {
                ChatEvent::Ack {
                    client_request_id,
                    accepted: false,
                    ..
                } => Some(client_request_id),
                _ => None,
            })
            .collect();
        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(checkouts(&temp).await, 1);
        close_processor(&session, processor).await;
        app.runtime.tool_jobs.shutdown().await;
    }

    // The ordinary path through the same queue: one decision for the ask runs its call, once.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn a_single_queued_approval_runs_its_call_once() {
        let _snapshots = SnapshotsOn::set();
        let chat = "one-view-one-ask";
        let (_temp, app, session, runs) = worktree_batch_fixture_answering(
            chat,
            &[("after", "tool_job")],
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
        )
        .await;
        assert!(run_turn_tools(&app, &session).await);
        app.runtime.shutdown_flag.store(true, Ordering::Release);
        let (running, mut events) = {
            let live = session.lock().await;
            (live.queue_processor_running.clone(), live.subscribe())
        };
        running.store(true, Ordering::SeqCst);
        submit_decision(&app, chat, "only-view", "after", true).await;
        let processor = tokio::spawn(process_command_queue(app.clone(), session.clone(), running));
        wait_for_chat(&session, |live| {
            results_for(live, "after") == 1 && live.runtime.state != SessionState::ExecutingTools
        })
        .await;
        assert_eq!(*runs.lock().unwrap(), ["tool_job@workspace"]);
        assert!(!drain_events(&mut events).iter().any(|event| matches!(
            event,
            ChatEvent::Ack {
                accepted: false,
                ..
            }
        )));
        {
            let live = session.lock().await;
            assert_ne!(live.runtime.state, SessionState::Paused);
            assert_ne!(tool_result(&live, "after").tool_failed, Some(true));
        }
        close_processor(&session, processor).await;
        app.runtime.tool_jobs.shutdown().await;
    }

    // Native approvals echo the version of the pause they were shown. A call asked about again
    // keeps its id and reasons, but its ask is a new one: the version changes with it.
    #[test]
    fn a_call_asked_about_again_has_a_new_native_source_version() {
        let mut live = ChatSession::new("native-pause-version".into());
        let mut batch = ChatMessage::new("assistant".into(), String::new());
        batch.tool_calls = Some(vec![serde_json::from_value(json!({
            "id": "call", "type": "function",
            "function": {"name": "shell", "arguments": "{}"},
        }))
        .unwrap()]);
        live.add_message(batch);
        let reason = PauseReason {
            reason_type: "confirmation".into(),
            tool_name: "shell".into(),
            command: "shell".into(),
            rule: "ask".into(),
            tool_call_id: "call".into(),
            integr_config_path: None,
        };
        let version =
            |live: &ChatSession| crate::chat::native_decisions::source_version(live, "/root");
        live.set_paused_with_reasons_and_auto_approved(vec![reason.clone()], vec![], Some(0));
        let shown = version(&live);
        assert_eq!(version(&live), shown);
        live.set_paused_with_reasons_and_auto_approved(vec![reason], vec![], Some(0));
        assert_ne!(version(&live), shown);
    }

    /// Keeps only `capacity` recent request ids while it lives: the HTTP dedup forgets older ones,
    /// and a client request id can be admitted again.
    struct RecentRequestIds;

    impl RecentRequestIds {
        fn keep(capacity: usize) -> Self {
            let mut settings = crate::runtime_settings::current();
            settings.recent_request_ids_capacity = capacity;
            crate::runtime_settings::install_live(&settings);
            Self
        }
    }

    impl Drop for RecentRequestIds {
        fn drop(&mut self) {
            crate::runtime_settings::reset_for_test();
        }
    }

    // One pause asks about three calls, and the decisions for them reuse a client request id the
    // dedup has already forgotten (x, y, x): each queued decision is its own, and all three apply.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn decisions_reusing_a_request_id_in_one_pause_all_apply() {
        let _snapshots = SnapshotsOn::set();
        let _recent = RecentRequestIds::keep(1);
        let chat = "one-ask-reused-request-ids";
        let (_temp, app, session, runs) = worktree_batch_fixture_answering(
            chat,
            &[("a", "tool_job"), ("b", "tool_job"), ("c", "tool_job")],
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
        )
        .await;
        assert!(run_turn_tools(&app, &session).await);
        assert_eq!(paused_ids(&*session.lock().await), ["a", "b", "c"]);
        app.runtime.shutdown_flag.store(true, Ordering::Release);
        let (running, mut events) = {
            let live = session.lock().await;
            (live.queue_processor_running.clone(), live.subscribe())
        };
        running.store(true, Ordering::SeqCst);
        for (request_id, call) in [("x", "a"), ("y", "b"), ("x", "c")] {
            submit_decision(&app, chat, request_id, call, true).await;
        }
        let processor = tokio::spawn(process_command_queue(app.clone(), session.clone(), running));
        wait_for_chat(&session, |live| {
            ["a", "b", "c"]
                .iter()
                .all(|call| results_for(live, call) == 1)
                && live.runtime.state != SessionState::ExecutingTools
        })
        .await;
        assert_eq!(*runs.lock().unwrap(), ["tool_job@workspace"; 3]);
        assert!(!drain_events(&mut events).iter().any(|event| matches!(
            event,
            ChatEvent::Ack {
                accepted: false,
                ..
            }
        )));
        close_processor(&session, processor).await;
        app.runtime.tool_jobs.shutdown().await;
    }

    // A queued decision answers the ask it was admitted against, whatever its client request id.
    // Two approvals of the call ("first" and "x"); "first" runs the batch, which attaches the
    // worktree and asks about the call again. The queue holds the old "x", taken and not yet
    // handled, while a fresh rejection reusing "x" (the dedup has forgotten it) is admitted for
    // the new ask. The old approval is refused as stale and the call never runs; the fresh
    // rejection applies.
    #[serial_test::serial(runtime_settings)]
    #[tokio::test]
    async fn a_held_old_decision_is_stale_though_a_fresh_one_reuses_its_request_id() {
        let _snapshots = SnapshotsOn::set();
        let _recent = RecentRequestIds::keep(1);
        let chat = "re-ask-reused-request-id";
        let (temp, app, session, runs) = worktree_batch_fixture_answering(
            chat,
            &[("create", "worktree_create"), ("after", "tool_job")],
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
            refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
        )
        .await;
        assert!(run_turn_tools(&app, &session).await);
        app.runtime.shutdown_flag.store(true, Ordering::Release);
        let (running, mut events) = {
            let live = session.lock().await;
            (live.queue_processor_running.clone(), live.subscribe())
        };
        running.store(true, Ordering::SeqCst);
        submit_decision(&app, chat, "first", "after", true).await;
        submit_decision(&app, chat, "x", "after", true).await;
        let taken = Arc::new(tokio::sync::Notify::new());
        let handle = Arc::new(tokio::sync::Notify::new());
        let processor = tokio::spawn(SCOPED_COMMAND_TAKEN_GATE.scope(
            (taken.clone(), handle.clone()),
            process_command_queue(app.clone(), session.clone(), running),
        ));
        // "first" runs the batch: the attach, then the call is asked about again.
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, taken.notified())
            .await
            .unwrap();
        handle.notify_one();
        // The old "x" is taken, and held before it is handled.
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, taken.notified())
            .await
            .unwrap();
        {
            let live = session.lock().await;
            assert_eq!(live.runtime.state, SessionState::Paused);
            assert_eq!(paused_ids(&live), ["after"]);
            assert_eq!(results_for(&live, "create"), 1);
            assert!(live.command_queue.is_empty());
        }
        // Another admitted request makes the dedup forget "x"; the fresh rejection reuses it.
        submit_decision(&app, chat, "forget-x", "create", true).await;
        submit_decision(&app, chat, "x", "after", false).await;
        handle.notify_one();
        let release = tokio::spawn(async move {
            loop {
                taken.notified().await;
                handle.notify_one();
            }
        });

        assert_eq!(refusal_of(&mut events, "x").await, STALE_TOOL_DECISION);
        wait_for_chat(&session, |live| {
            results_for(live, "after") == 1
                && !matches!(
                    live.runtime.state,
                    SessionState::Paused | SessionState::ExecutingTools
                )
        })
        .await;
        assert!(
            runs.lock().unwrap().is_empty(),
            "{:?}",
            runs.lock().unwrap()
        );
        {
            let live = session.lock().await;
            assert_eq!(results_for(&live, "create"), 1);
            let after = tool_result(&live, "after").content.content_text_only();
            assert!(after.contains("denied"), "{after}");
        }
        let refused: Vec<_> = drain_events(&mut events)
            .into_iter()
            .filter_map(|event| match event {
                ChatEvent::Ack {
                    client_request_id,
                    accepted: false,
                    ..
                } => Some(client_request_id),
                _ => None,
            })
            .collect();
        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(checkouts(&temp).await, 1);
        release.abort();
        close_processor(&session, processor).await;
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn restore_gate_fixture() -> (
        tempfile::TempDir,
        AppState,
        Arc<AMutex<ChatSession>>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let source = dunce::canonicalize(&source).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &source)
            .await;
        let mut app = AppState::from_gcx(gcx.clone()).await;
        app.python_tool = Arc::new(crate::python_tool::PythonToolRuntime {
            registry: crate::python_tool::registry::KernelRegistry::new(
                crate::python_tool::registry::WorkerBackend::InThread,
            ),
            ..Default::default()
        });
        let task = crate::tasks::storage::create_task(gcx.clone(), "Restore gate")
            .await
            .unwrap();
        let chat_id = format!("unprefixed-{}", Uuid::new_v4());
        let planner = format!("planner-{}", Uuid::new_v4());
        let service = WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap();
        let managed = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                kind: Some("task_agent".into()),
                task_id: Some(task.id.clone()),
                card_id: Some("T-1".into()),
                agent_id: Some("restore-agent".into()),
                chat_id: Some(chat_id.clone()),
                ..Default::default()
            })
            .await
            .unwrap()
            .worktree
            .meta;
        let mut card = crate::tasks::test_fixtures::test_card();
        card.column = "doing".into();
        card.assignee = Some("restore-agent".into());
        card.agent_chat_id = Some(chat_id.clone());
        card.agent_worktree = Some(managed.root.to_string_lossy().into_owned());
        card.agent_worktree_name = Some(managed.id.clone());
        crate::tasks::storage::update_board_atomic(gcx.clone(), &task.id, |board| {
            board.cards.push(card);
            board.owner_chat_id = Some(planner.clone());
            Ok(())
        })
        .await
        .unwrap();
        let (board, _) = crate::tasks::storage::claim_card(
            gcx.clone(),
            &task.id,
            "T-1",
            &chat_id,
            "restore-claim",
        )
        .await
        .unwrap();
        assert_eq!(board.card_claim("T-1").unwrap().claimant_chat_id, chat_id);
        assert_eq!(board.owner_chat_id.as_deref(), Some(planner.as_str()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (model_calls, server) = super::super::generation_retry_tests::serve_statuses(listener, vec![(200, None,
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        )]).await;
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "test/restore-gate".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "test/restore-gate".into(),
                    name: "restore-gate".into(),
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    tokenizer: "fake".into(),
                    n_ctx: 128_000,
                    ..Default::default()
                },
                supports_temperature: false,
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        caps.defaults.chat_default_model = "test/restore-gate".into();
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
        *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        app.tool_registry = Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                gcx,
                Arc::new(move || {
                    vec![Box::new(
                        super::super::planner_pause_edge_tests::CountingTool {
                            calls: seen.clone(),
                            needs_confirmation: false,
                        },
                    )]
                }),
            ),
        );
        let mut session = ChatSession::new(chat_id.clone());
        session.thread = crate::tools::task_tool_helpers::build_agent_thread_params(
            &chat_id,
            "Restore gate",
            "test/restore-gate",
            &task.id,
            "restore-agent",
            "T-1",
            &planner,
            managed,
        );
        session.thread.mode = "agent".into();
        session.thread.include_project_info = false;
        session.work_project_root = Some(source);
        session.add_message(crate::chat::prompts::base_system_message());
        session.add_message(ChatMessage::new("user".into(), "Work".into()));
        session.add_message(ChatMessage {
            role: "assistant".into(),
            tool_calls: Some(vec![crate::call_validation::ChatToolCall {
                id: "restore-pending".into(),
                index: Some(0),
                function: crate::call_validation::ChatToolFunction {
                    name: super::super::planner_pause_edge_tests::COUNTING_TOOL_NAME.into(),
                    arguments: "{}".into(),
                },
                tool_type: "function".into(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        });
        assert!(session.has_pending_tool_result_window());
        let session = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id, session.clone());
        (temp, app, session, calls, model_calls, server)
    }

    #[tokio::test]
    async fn task_board_freshness_keeps_queued_send_admitted_during_refresh() {
        let (_temp, app, session, _, model_calls, server) = restore_gate_fixture().await;
        let (chat_id, task_id) = {
            let mut session = session.lock().await;
            session.messages.pop().unwrap();
            (
                session.chat_id.clone(),
                session.thread.task_meta.as_ref().unwrap().task_id.clone(),
            )
        };
        crate::tasks::admission::reserve(&app, &chat_id, "restore-project", "restore-root", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&chat_id)
            .await
            .unwrap();
        let task_dir = crate::tasks::storage::find_task_dir(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        let held_board = crate::tasks::board_lock::acquire_board(&task_dir)
            .await
            .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let refresh = tokio::spawn(crate::tasks::board_lock::BOARD_LOCK_CONTENDED.scope(
            started.clone(),
            {
                let gcx = app.gcx.clone();
                async move {
                    crate::tasks::storage::refresh_execution_board_at(
                        &gcx,
                        task_dir.parent().unwrap(),
                        &task_id,
                    )
                    .await
                }
            },
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
            .await
            .expect("refresh must contend on the held board lock");
        let request = crate::chat::queued_user_message(
            "board-refresh-send",
            json!({"content": "Send while the board is refreshing"}),
        );
        crate::chat::enqueue_live_test_send(&app, &session, request).await;
        let selected = select_next_command(&session)
            .await
            .unwrap()
            .command
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            command_handlers::handle_queue_command(app.clone(), session.clone(), selected),
        )
        .await
        .expect("send must not wait for a board refresh");
        let appended = session.lock().await.messages.iter().any(|message| {
            message.role == "user"
                && message.content.content_text_only() == "Send while the board is refreshing"
        });
        let dispatched = model_calls.load(Ordering::SeqCst);
        drop(held_board);
        refresh.await.unwrap().unwrap();
        crate::tasks::admission::end(&chat_id).await;
        server.abort();
        assert!(appended, "a blocked board refresh rejected the queued send");
        assert_eq!(
            dispatched, 1,
            "send must dispatch during the blocked refresh"
        );
    }

    #[tokio::test]
    async fn board_reconcile_accepts_send_while_valid_external_edit_is_pending() {
        use crate::tasks::storage;

        let mut outcomes = Vec::new();
        for (writing, malformed) in [(false, false), (true, false), (true, true)] {
            let (_temp, app, session, _, model_calls, server) = restore_gate_fixture().await;
            let (chat_id, id, root) = {
                let mut session = session.lock().await;
                session.messages.pop().unwrap();
                (
                    session.chat_id.clone(),
                    session.thread.task_meta.as_ref().unwrap().task_id.clone(),
                    session.work_project_root.clone().unwrap(),
                )
            };
            let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
            let (rows, unavailable) = app.gcx.work_boards.rows(&root).await;
            assert!(!unavailable && !rows.is_empty());
            let revision = app
                .gcx
                .task_card_states
                .execution_board(&app.gcx.config_dir, Some(&root), &id)
                .unwrap()
                .rev;
            crate::tasks::admission::reserve(&app, &chat_id, "restore-project", "restore-root", 0)
                .await
                .unwrap();
            crate::tasks::admission::wait_for_permit(&chat_id)
                .await
                .unwrap();
            let entered = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let work = tokio::spawn({
                let gcx = app.gcx.clone();
                let id = id.clone();
                let root = root.clone();
                let gate = (entered.clone(), resume.clone());
                async move {
                    if writing {
                        storage::BOARD_AFTER_WRITE
                            .scope(
                                gate,
                                storage::update_board_atomic(gcx, &id, |board| {
                                    board.cards[0].title = "Attempted write".to_owned();
                                    Ok(())
                                }),
                            )
                            .await
                            .unwrap();
                    } else {
                        storage::REFRESH_BOARD_READ_GATE
                            .scope(gate, storage::test_load_bound_board(gcx, &root, &id))
                            .await;
                    }
                }
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
                .await
                .unwrap();
            let mut replacement = storage::load_board_unlocked(app.gcx.clone(), &id)
                .await
                .unwrap();
            replacement.rev += 1;
            replacement.cards[0].title = "External edit".into();
            let contents = if malformed {
                "cards: [".into()
            } else {
                serde_yaml::to_string(&replacement).unwrap()
            };
            tokio::fs::write(dir.join("board.yaml"), contents)
                .await
                .unwrap();
            resume.notify_one();
            work.await.unwrap();
            let current = app
                .gcx
                .task_card_states
                .execution_board(&app.gcx.config_dir, Some(&root), &id)
                .map(|board| board.rev);
            let requested = app
                .gcx
                .task_card_states
                .take_reconcile_requests()
                .contains(&dir);
            let (rows, _) = app.gcx.work_boards.rows(&root).await;
            let has_attempted_row = rows
                .iter()
                .any(|row| row.title.as_deref() == Some("Attempted write"));
            let has_external_row = rows
                .iter()
                .any(|row| row.title.as_deref() == Some("External edit"));
            let request = crate::chat::queued_user_message(
                "replacement-window-send",
                json!({"content": "Send during a board replacement"}),
            );
            crate::chat::enqueue_live_test_send(&app, &session, request).await;
            let selected = select_next_command(&session)
                .await
                .unwrap()
                .command
                .unwrap();
            command_handlers::handle_queue_command(app.clone(), session.clone(), selected).await;
            let dispatches = model_calls.load(Ordering::SeqCst);
            if !malformed {
                storage::refresh_execution_board_at(&app.gcx, dir.parent().unwrap(), &id)
                    .await
                    .unwrap();
                assert_eq!(
                    app.gcx
                        .task_card_states
                        .execution_board(&app.gcx.config_dir, Some(&root), &id)
                        .unwrap()
                        .rev,
                    replacement.rev
                );
            }
            crate::tasks::admission::end(&chat_id).await;
            server.abort();
            outcomes.push((
                writing,
                malformed,
                current == (!malformed).then_some(revision),
                requested,
                dispatches,
                has_attempted_row,
                has_external_row,
            ));
        }
        assert_eq!(
            outcomes,
            vec![
                (false, false, true, true, 1, false, false),
                (true, false, true, true, 1, false, true),
                (true, true, true, true, 0, false, false)
            ]
        );
    }

    #[tokio::test]
    async fn board_reconcile_seeds_a_new_workspace_before_idle_send() {
        use crate::tasks::board_watch::listen_for_board_changes;
        use crate::tasks::storage;

        let (_temp, app, session, _, model_calls, server) = restore_gate_fixture().await;
        let (chat_id, id, root) = {
            let mut session = session.lock().await;
            session.messages.pop().unwrap();
            (
                session.chat_id.clone(),
                session.thread.task_meta.as_ref().unwrap().task_id.clone(),
                session.work_project_root.clone().unwrap(),
            )
        };
        let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
        app.gcx.task_card_states.invalidate_execution(&dir);
        app.gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clear();
        let (_sender, events) = tokio::sync::broadcast::channel(1);
        listen_for_board_changes(&app.gcx, events);
        app.gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .push(root.clone());
        app.gcx.client_state_refresh.workspace_changed(&app.gcx);
        app.gcx
            .task_card_states
            .wait_execution_board(&app.gcx.config_dir, &root, &id, |board| board.is_some())
            .await;
        crate::tasks::admission::reserve(&app, &chat_id, "restore-project", "restore-root", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&chat_id)
            .await
            .unwrap();
        let request = crate::chat::queued_user_message(
            "late-workspace-send",
            json!({"content": "Use the newly added workspace"}),
        );
        crate::chat::enqueue_live_test_send(&app, &session, request).await;
        let selected = select_next_command(&session)
            .await
            .unwrap()
            .command
            .unwrap();
        command_handlers::handle_queue_command(app.clone(), session.clone(), selected).await;
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);
        crate::tasks::admission::end(&chat_id).await;
        server.abort();
    }

    #[tokio::test]
    async fn board_reconcile_lag_and_absence_preserve_send_authority() {
        use crate::tasks::board_watch::listen_for_board_changes;
        use crate::tasks::{board_lock, storage};

        for lagged in [true, false] {
            let (_temp, app, session, tools, model_calls, server) = restore_gate_fixture().await;
            let (chat_id, id) = {
                let mut session = session.lock().await;
                session.messages.pop().unwrap();
                (
                    session.chat_id.clone(),
                    session.thread.task_meta.as_ref().unwrap().task_id.clone(),
                )
            };
            crate::tasks::admission::reserve(&app, &chat_id, "restore-project", "restore-root", 0)
                .await
                .unwrap();
            crate::tasks::admission::wait_for_permit(&chat_id)
                .await
                .unwrap();
            let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
            let held = board_lock::acquire_board(&dir).await.unwrap();
            let (sender, events) = tokio::sync::broadcast::channel(1);
            if lagged {
                let contended = Arc::new(tokio::sync::Notify::new());
                sender.send(dir.join("board.yaml").into()).unwrap();
                sender.send(dir.join("unrelated").into()).unwrap();
                board_lock::BOARD_LOCK_CONTENDED
                    .scope(contended.clone(), async {
                        listen_for_board_changes(&app.gcx, events);
                    })
                    .await;
                tokio::time::timeout(std::time::Duration::from_secs(5), contended.notified())
                    .await
                    .unwrap();
            } else {
                app.gcx.task_card_states.invalidate_execution(&dir);
            }
            let request = crate::chat::queued_user_message(
                "lag-or-absence",
                json!({"content": "Check committed board authority"}),
            );
            crate::chat::enqueue_live_test_send(&app, &session, request).await;
            let selected = select_next_command(&session)
                .await
                .unwrap()
                .command
                .unwrap();
            let mut receipts = session.lock().await.event_tx.subscribe();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                command_handlers::handle_queue_command(app.clone(), session.clone(), selected),
            )
            .await
            .unwrap();
            let session = session.lock().await;
            assert_eq!(
                session.messages.iter().any(|message| {
                    message.content.content_text_only() == "Check committed board authority"
                }),
                lagged
            );
            assert_eq!(model_calls.load(Ordering::SeqCst), usize::from(lagged));
            assert_eq!(tools.load(Ordering::SeqCst), 0);
            if !lagged {
                let mut refused = false;
                while let Ok(event) = receipts.try_recv() {
                    let event: serde_json::Value = serde_json::from_str(&event).unwrap();
                    refused |= event["type"] == "ack"
                        && event["client_request_id"] == "lag-or-absence"
                        && event["accepted"] == false
                        && event["result"]["error"]
                            .as_str()
                            .is_some_and(|error| error.contains("board_unreadable"));
                }
                assert!(
                    refused,
                    "a missing projection must refuse the exact queued Send"
                );
            }
            drop(session);
            drop(held);
            crate::tasks::admission::end(&chat_id).await;
            server.abort();
        }
    }

    #[tokio::test]
    async fn board_reconcile_fence_checks_equal_revision_claim_and_disappearance() {
        use crate::tasks::admission::{ExecutionUnavailable, StaleReason};
        use crate::tasks::storage;

        let (_temp, app, session, _, _, server) = restore_gate_fixture().await;
        let (chat_id, id) = {
            let session = session.lock().await;
            (
                session.chat_id.clone(),
                session.thread.task_meta.as_ref().unwrap().task_id.clone(),
            )
        };
        crate::tasks::admission::reserve(&app, &chat_id, "restore-project", "restore-root", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&chat_id)
            .await
            .unwrap();
        let dir = storage::find_task_dir(app.gcx.clone(), &id).await.unwrap();
        let original = storage::load_board(app.gcx.clone(), &id).await.unwrap();
        for update in ["foreign", "released", "missing"] {
            let entered = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let pending =
                tokio::spawn(super::super::session_runtime::EXECUTION_FENCE_GATE.scope(
                    (entered.clone(), resume.clone()),
                    {
                        let app = app.clone();
                        let session = session.clone();
                        async move {
                            super::super::session_runtime::board_execution(&app, &session).await
                        }
                    },
                ));
            tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
                .await
                .unwrap();
            let result = if update == "missing" {
                app.gcx.task_card_states.invalidate_execution(&dir);
                Err(ExecutionUnavailable::StaleBinding(
                    StaleReason::BoardUnreadable,
                ))
            } else {
                let mut replacement = original.clone();
                let expected = if update == "foreign" {
                    replacement
                        .card_claims
                        .get_mut("T-1")
                        .unwrap()
                        .claimant_chat_id = "other".into();
                    Err(ExecutionUnavailable::StaleBinding(
                        StaleReason::ClaimHeldByOther,
                    ))
                } else {
                    replacement.card_claims.remove("T-1");
                    Ok(true)
                };
                tokio::fs::write(
                    dir.join("board.yaml"),
                    serde_yaml::to_string(&replacement).unwrap(),
                )
                .await
                .unwrap();
                storage::refresh_execution_board_at(&app.gcx, dir.parent().unwrap(), &id)
                    .await
                    .unwrap();
                expected
            };
            resume.notify_one();
            assert_eq!(
                pending.await.unwrap().map(|execution| execution.is_some()),
                result
            );
        }
        crate::tasks::admission::end(&chat_id).await;
        server.abort();
    }

    #[tokio::test]
    async fn task_board_freshness_rechecks_committed_revision_at_execution_fence() {
        use crate::tasks::admission::{ExecutionUnavailable, StaleReason};

        let (_temp, app, session, _, _, server) = restore_gate_fixture().await;
        let (chat_id, task_id) = {
            let session = session.lock().await;
            (
                session.chat_id.clone(),
                session.thread.task_meta.as_ref().unwrap().task_id.clone(),
            )
        };
        crate::tasks::admission::reserve(&app, &chat_id, "restore-project", "restore-root", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&chat_id)
            .await
            .unwrap();
        let mut outcomes = Vec::new();
        for (update, reason) in [
            ("unrelated", None),
            ("custody", Some(StaleReason::PlannerNotInCustody)),
            ("binding", Some(StaleReason::CardBindingMismatch)),
        ] {
            let entered = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let pending =
                tokio::spawn(super::super::session_runtime::EXECUTION_FENCE_GATE.scope(
                    (entered.clone(), resume.clone()),
                    {
                        let app = app.clone();
                        let session = session.clone();
                        async move {
                            super::super::session_runtime::board_execution(&app, &session).await
                        }
                    },
                ));
            entered.notified().await;
            let original_owner = session
                .lock()
                .await
                .thread
                .task_meta
                .as_ref()
                .unwrap()
                .planner_chat_id
                .clone();
            crate::tasks::storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
                match update {
                    "unrelated" => {
                        let mut other_card = crate::tasks::test_fixtures::test_card();
                        other_card.id = "T-2".into();
                        board.cards.push(other_card);
                    }
                    "custody" => board.owner_chat_id = None,
                    "binding" => board.get_card_mut("T-1").unwrap().agent_chat_id = None,
                    _ => unreachable!(),
                }
                Ok(())
            })
            .await
            .unwrap();
            resume.notify_one();
            outcomes.push((
                update,
                pending.await.unwrap().map(|execution| execution.is_some()),
                reason
                    .map(ExecutionUnavailable::StaleBinding)
                    .map_or(Ok(true), Err),
            ));
            if update == "custody" {
                crate::tasks::storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
                    board.owner_chat_id = original_owner;
                    Ok(())
                })
                .await
                .unwrap();
            }
        }
        crate::tasks::admission::end(&chat_id).await;
        server.abort();
        for (update, actual, expected) in outcomes {
            assert_eq!(
                actual, expected,
                "execution fence after {update} publication"
            );
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn expired_recovery_does_not_dispatch_without_a_board_projection() {
        use refact_core::recovery::{
            RecoveryBudget, RecoveryError, RecoveryPolicy, RecoveryPolicySource, RecoveryRecord,
            RecoveryState,
        };
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let (_temp, app, session, calls, model_calls, server) = restore_gate_fixture().await;
        let (chat_id, task_id) = {
            let session = session.lock().await;
            (
                session.chat_id.clone(),
                session.thread.task_meta.as_ref().unwrap().task_id.clone(),
            )
        };
        crate::tasks::admission::reserve(&app, &chat_id, "restore-project", "restore-root", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&chat_id)
            .await
            .unwrap();
        assert!(app.agent_executions.get(&chat_id).is_some());
        let source = session.lock().await.work_project_root.clone().unwrap();
        let task_dir = source.join(".refact/tasks").join(&task_id);
        app.gcx.task_card_states.invalidate_execution(&task_dir);
        assert!(app
            .gcx
            .task_card_states
            .execution_board(&app.gcx.config_dir, Some(&source), &task_id)
            .is_none());
        let policy = RecoveryPolicy {
            total_timeout_ms: 60_000,
            ..Default::default()
        };
        let budget = Arc::new(RecoveryBudget::new_manual(policy.clone()));
        {
            let mut session = session.lock().await;
            session.recovery_budget = Some(budget);
            session.runtime.recovery = Some(RecoveryRecord {
                operation_id: "operation".into(),
                run_id: "run".into(),
                revision: 1,
                state: RecoveryState::Attempting,
                policy,
                policy_source: RecoveryPolicySource::Thread,
                manual: true,
                retries_used: 0,
                latest_error: RecoveryError {
                    category: "network".into(),
                    title: "Network error".into(),
                    explanation: "Connection interrupted".into(),
                    suggested_action: "Retry".into(),
                    is_retryable: true,
                    raw_error: "connection interrupted".into(),
                },
                next_retry_at_ms: None,
                deadline_at_ms: None,
                terminal_reason: None,
                attempts: vec![],
            });
        }
        tokio::time::advance(Duration::from_millis(60_001)).await;
        tokio::time::timeout(
            Duration::from_secs(10),
            start_generation(app.clone(), session.clone()),
        )
        .await
        .expect("expired recovery must settle without board I/O");
        let session = session.lock().await;
        let record = session.runtime.recovery.as_ref().unwrap();
        assert_eq!(record.state, RecoveryState::Exhausted);
        assert_eq!(
            record.terminal_reason.as_deref(),
            Some("deadline_exhausted")
        );
        assert_eq!(session.runtime.state, SessionState::Error);
        assert_eq!(model_calls.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(session);
        server.abort();
    }

    #[tokio::test]
    async fn restored_board_missing_admission_refuses_wakes_tools_and_stale_decisions() {
        let (_temp, app, original, calls, model_calls, server) = restore_gate_fixture().await;
        let (chat_id, thread, history) = {
            let session = original.lock().await;
            (
                session.chat_id.clone(),
                session.thread.clone(),
                serde_json::to_value(&session.messages).unwrap(),
            )
        };
        let meta = thread.task_meta.as_ref().unwrap();
        assert!(!meta.task_id.is_empty() && !thread.model.is_empty());
        let caps = app.model.caps.read().await.caps.clone().unwrap();
        assert!(crate::caps::resolve_chat_model(caps, &thread.model)
            .unwrap()
            .base
            .endpoint
            .starts_with("http://127.0.0.1:"));
        assert!(!crate::tasks::admission::is_tracked(&chat_id).await);
        assert!(app.agent_executions.get(&chat_id).is_none());
        crate::chat::trajectories::wait_live_writer_for_test(&app, &original).await;
        let board_before = serde_json::to_value(
            crate::tasks::storage::load_board(app.gcx.clone(), &meta.task_id)
                .await
                .unwrap(),
        )
        .unwrap();
        app.chat.sessions.write().await.remove(&chat_id);
        let restored = super::super::session_runtime::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            &chat_id,
        )
        .await
        .unwrap();
        {
            let session = restored.lock().await;
            assert_eq!(session.runtime.state, SessionState::Interrupted);
            assert_eq!(
                session.runtime.interruption.as_ref().unwrap().condition,
                "needs_explicit_tool_reconciliation"
            );
            assert!(session
                .runtime
                .error
                .as_deref()
                .unwrap()
                .starts_with("Interrupted: needs_explicit_tool_reconciliation."));
            assert!(session.board_restored_pending_tools);
            assert!(session.command_queue.is_empty());
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), history);
        }
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
        assert_eq!(model_calls.load(Ordering::SeqCst), 0);
        for command in [
            ChatCommand::Regenerate {},
            ChatCommand::UserMessage {
                content: json!("Wake"),
                attachments: Vec::new(),
                context_files: Vec::new(),
                suppress_auto_enrichment: false,
                client_message_id: None,
                app_context_ids: Vec::new(),
            },
        ] {
            command_handlers::handle_queue_command(
                app.clone(),
                restored.clone(),
                CommandRequest {
                    author: None,
                    client_request_id: Uuid::new_v4().to_string(),
                    priority: false,
                    command,
                    native_approval_guard: None,
                    supervision_guard: None,
                },
            )
            .await;
            assert_eq!(model_calls.load(Ordering::SeqCst), 0);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                serde_json::to_value(&restored.lock().await.messages).unwrap(),
                history
            );
        }
        restored.lock().await.planner_pause_pending_tools = true;
        start_generation(app.clone(), restored.clone()).await;
        assert!(restored.lock().await.planner_pause_pending_tools);
        assert!(matches!(
            super::super::tools::process_tool_calls_once(
                app.clone(),
                restored.clone(),
                "agent",
                None
            )
            .await,
            super::super::tools::ToolStepOutcome::Stop
        ));
        let result = super::super::generation::run_llm_generation(
            app.clone(),
            restored.clone(),
            thread.clone(),
            thread.model.clone(),
            chat_id.clone(),
            Arc::new(AtomicBool::new(false)),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            super::super::generation::GenerationResult::PausedForUserDecision
        ));
        let tool_calls = original
            .lock()
            .await
            .messages
            .last()
            .unwrap()
            .tool_calls
            .clone()
            .unwrap();
        assert!(super::super::tools::execute_tools_with_session(
            app.clone(),
            restored.clone(),
            &tool_calls,
            &[],
            &thread,
            "agent",
            None,
            Default::default()
        )
        .await
        .0
        .is_empty());
        crate::tasks::admission::reserve(
            &app,
            &chat_id,
            "restore-project",
            meta.planner_chat_id.as_deref().unwrap(),
            0,
        )
        .await
        .unwrap();
        crate::tasks::admission::wait_for_permit(&chat_id)
            .await
            .unwrap();
        {
            let mut session = restored.lock().await;
            session.set_paused_with_reasons_and_auto_approved(
                vec![PauseReason {
                    reason_type: "confirmation".into(),
                    tool_name: super::super::planner_pause_edge_tests::COUNTING_TOOL_NAME.into(),
                    command: super::super::planner_pause_edge_tests::COUNTING_TOOL_NAME.into(),
                    rule: "ask".into(),
                    tool_call_id: "restore-pending".into(),
                    integr_config_path: None,
                }],
                Vec::new(),
                Some(2),
            );
        }
        handle_tool_decisions_guarded(
            app.clone(),
            restored.clone(),
            &[ToolDecisionItem {
                tool_call_id: "restore-pending".into(),
                accepted: true,
            }],
            None,
            "old-confirmation",
        )
        .await;
        let session = restored.lock().await;
        assert_eq!(session.runtime.state, SessionState::Paused);
        assert_eq!(session.runtime.pause_reasons.len(), 1);
        assert!(session.runtime.accepted_tool_ids.is_empty());
        assert!(session
            .runtime
            .error
            .as_deref()
            .unwrap()
            .starts_with("Interrupted: needs_explicit_tool_reconciliation."));
        assert_eq!(serde_json::to_value(&session.messages).unwrap(), history);
        assert!(session.draft_message.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(model_calls.load(Ordering::SeqCst), 0);
        drop(session);
        assert_eq!(
            serde_json::to_value(
                crate::tasks::storage::load_board(app.gcx.clone(), &meta.task_id)
                    .await
                    .unwrap()
            )
            .unwrap(),
            board_before
        );
        crate::tasks::admission::end(&chat_id).await;
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn admitted_parked_board_reacquires_and_ordinary_chat_reaches_fake_model() {
        let (_temp, app, session, calls, model_calls, server) = restore_gate_fixture().await;
        let (chat_id, meta) = {
            let session = session.lock().await;
            (
                session.chat_id.clone(),
                session.thread.task_meta.clone().unwrap(),
            )
        };
        crate::tasks::storage::release_card_claim(app.gcx.clone(), &meta.task_id, "T-1", &chat_id)
            .await
            .unwrap();
        let board = crate::tasks::storage::load_board(app.gcx.clone(), &meta.task_id)
            .await
            .unwrap();
        assert!(board.card_claim("T-1").is_none());
        assert_eq!(
            board.get_card("T-1").unwrap().agent_chat_id.as_deref(),
            Some(chat_id.as_str())
        );
        assert_eq!(board.get_card("T-1").unwrap().assignee, meta.agent_id);
        assert_eq!(board.owner_chat_id, meta.planner_chat_id);
        crate::tasks::admission::reserve(&app, &chat_id, "restore-project", "restore-root", 0)
            .await
            .unwrap();
        crate::tasks::admission::wait_for_permit(&chat_id)
            .await
            .unwrap();
        let execution = app.agent_executions.get(&chat_id).unwrap();
        execution.park().await.unwrap();
        assert_eq!(
            execution.state(),
            crate::agents::execution::ExecutionState::Parked
        );
        {
            let mut held = session.lock().await;
            let meta = held.thread.task_meta.clone().unwrap();
            held.update_card_planner_pause(
                &meta.task_id,
                "T-1",
                Some((chrono::Utc::now().to_rfc3339(), meta.planner_chat_id)),
            );
        }
        start_generation(app.clone(), session.clone()).await;
        assert_eq!(
            execution.state(),
            crate::agents::execution::ExecutionState::Parked
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(session.lock().await.planner_paused());
        session.lock().await.clear_planner_pause();
        assert!(matches!(
            super::super::tools::process_tool_calls_once(
                app.clone(),
                session.clone(),
                "agent",
                None
            )
            .await,
            super::super::tools::ToolStepOutcome::Stop
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(execution.holds_permit());
        assert_eq!(execution.active_operations(), 0);
        crate::tasks::admission::end(&chat_id).await;

        let (mut internal_thread, pending_calls) = {
            let session = session.lock().await;
            (
                session.thread.clone(),
                session
                    .messages
                    .iter()
                    .find_map(|message| message.tool_calls.clone())
                    .unwrap(),
            )
        };
        internal_thread.id = format!("internal-fixture-{}", Uuid::new_v4());
        let mut internal_context =
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                8192,
                20,
                false,
                Vec::new(),
                internal_thread.id.clone(),
                internal_thread.root_chat_id.clone(),
                internal_thread.model.clone(),
                internal_thread.task_meta.clone(),
                internal_thread.worktree.clone(),
            )
            .await;
        internal_context.subchat_depth = 1;
        let internal_context = Arc::new(AMutex::new(internal_context));
        let internal_results = super::super::tools::execute_tools(
            app.clone(),
            &pending_calls,
            &[],
            &internal_thread,
            "agent",
            None,
            super::super::tools::ExecuteToolsOptions {
                execution_context: Some(internal_context),
                ..Default::default()
            },
        )
        .await
        .0;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(internal_results
            .iter()
            .any(|message| message.tool_call_id == "restore-pending"
                && message.content.content_text_only() == "executed"));
        let model_id = "test/restore-gate";
        let mut ordinary = ChatSession::new(format!("ordinary-{}", Uuid::new_v4()));
        ordinary.thread.model = model_id.into();
        ordinary.thread.mode = "ask".into();
        ordinary.thread.include_project_info = false;
        ordinary.work_project_root = session.lock().await.work_project_root.clone();
        ordinary.add_message(crate::chat::prompts::base_system_message());
        ordinary.add_message(ChatMessage::new("user".into(), "Hello".into()));
        let ordinary = Arc::new(AMutex::new(ordinary));
        let ordinary_id = ordinary.lock().await.chat_id.clone();
        app.chat
            .sessions
            .write()
            .await
            .insert(ordinary_id, ordinary.clone());
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            start_generation(app.clone(), ordinary.clone()),
        )
        .await
        .unwrap();
        server.abort();
        let _ = server.await;
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);
        assert!(ordinary
            .lock()
            .await
            .messages
            .iter()
            .any(|message| message.role == "assistant"
                && message.content.content_text_only() == "done"));
    }

    #[tokio::test]
    async fn native_refusal_receipt_commits_with_consumer_and_rejects_payload_reuse() {
        use crate::chat::decision_receipts as receipts;
        let workspace = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            workspace.path().join("cache"),
            workspace.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let root = crate::chat::native_decisions::decision_root(&app)
            .await
            .unwrap();
        let mut session = ChatSession::new("receipt-consumer".into());
        session.work_project_root = Some(workspace.path().canonicalize().unwrap());
        session.thread.title = "Refusal receipt".into();
        session.thread.is_title_generated = true;
        session.runtime.state = SessionState::Paused;
        session.runtime.paused_message_index = Some(0);
        session.messages.push(ChatMessage {
            role: "assistant".into(),
            message_id: "requesting-assistant".into(),
            tool_calls: Some(vec![crate::call_validation::ChatToolCall {
                id: "pending".into(),
                tool_type: "function".into(),
                index: None,
                function: crate::call_validation::ChatToolFunction {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        });
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "confirmation".into(),
            tool_name: "shell".into(),
            command: "shell".into(),
            rule: "ask".into(),
            tool_call_id: "pending".into(),
            integr_config_path: None,
        });
        let guard = refact_chat_api::NativeApprovalGuard {
            project_root: root.clone(),
            engine_identity: crate::chat::native_decisions::native_engine_identity().into(),
            source_version: crate::chat::native_decisions::source_version(&session, &root),
        };
        let receipt = receipts::DecisionReceipt {
            source_user_id: None,
            schema_version: 1,
            project_root: root.clone(),
            engine_identity: guard.engine_identity.clone(),
            chat_id: session.chat_id.clone(),
            client_request_id: "once".into(),
            target_id: "pending".into(),
            accepted: Some(false),
            request_identity: crate::chat::native_decisions::request_identity(&session, "pending"),
            source_version: guard.source_version.clone(),
            payload_hash: "refuse".into(),
            status: "queued".into(),
            followup: "not_requested".into(),
            reason: None,
            message_id: None,
            decision_version: 0,
            version: 0,
        };
        assert!(receipts::reserve(&mut session, receipt.clone()).unwrap());
        assert!(!receipts::reserve(&mut session, receipt.clone()).unwrap());
        let mut conflicting = receipt.clone();
        conflicting.payload_hash = "approve".into();
        assert!(receipts::reserve(&mut session, conflicting).is_err());
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert("receipt-consumer".into(), session_arc.clone());
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        handle_tool_decisions_guarded(
            app.clone(),
            session_arc.clone(),
            &[ToolDecisionItem {
                tool_call_id: "pending".into(),
                accepted: false,
            }],
            Some(&guard),
            "once",
        )
        .await;
        let session = session_arc.lock().await;
        let applied = receipts::find(&session, "once").unwrap().unwrap();
        assert_eq!(
            receipts::visible(&session, applied, &guard.engine_identity).status,
            "applied"
        );
        assert!(session.runtime.pause_reasons.is_empty());
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|m| m.role == "tool" && m.tool_call_id == "pending")
                .count(),
            1
        );
        drop(session);
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        let loaded = super::super::trajectories::load_trajectory_for_chat(gcx, "receipt-consumer")
            .await
            .unwrap();
        let mut restored = ChatSession::new("receipt-consumer".into());
        restored.native_decision_receipts = loaded.native_decision_receipts;
        restored.trajectory_committed_version = u64::MAX;
        assert_eq!(
            receipts::visible(
                &restored,
                receipts::find(&restored, "once").unwrap().unwrap(),
                "new-engine"
            )
            .status,
            "applied"
        );
        let mut second = receipt;
        second.client_request_id = "other-client".into();
        assert!(receipts::reserve(&mut restored, second).is_err());
    }

    #[tokio::test]
    async fn guarded_tool_decision_rechecks_source_after_waiting_for_session_lock() {
        let workspace = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            workspace.path().join("cache"),
            workspace.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let app = AppState::from_gcx(gcx).await;
        let root = crate::chat::native_decisions::decision_root(&app)
            .await
            .unwrap();
        let session_arc = Arc::new(AMutex::new(ChatSession::new("guard-toctou".into())));
        let mut session = session_arc.lock().await;
        let mut alias = std::ffi::OsString::from(dunce::simplified(std::path::Path::new(&root)));
        alias.push(format!("{}.", std::path::MAIN_SEPARATOR));
        let alias = std::path::PathBuf::from(alias);
        assert_ne!(alias.as_os_str(), std::path::Path::new(&root).as_os_str());
        assert_eq!(
            dunce::canonicalize(&alias).unwrap(),
            std::path::PathBuf::from(&root)
        );
        session.work_project_root = Some(alias);
        session.runtime.state = SessionState::Paused;
        session.runtime.pause_reasons.push(PauseReason {
            reason_type: "confirmation".into(),
            tool_name: "shell".into(),
            command: "shell".into(),
            rule: "ask".into(),
            tool_call_id: "pending".into(),
            integr_config_path: None,
        });
        let guard = refact_chat_api::NativeApprovalGuard {
            project_root: root.clone(),
            engine_identity: crate::chat::native_decisions::native_engine_identity().into(),
            source_version: crate::chat::native_decisions::source_version(&session, &root),
        };
        assert!(consume_native_guard(
            &mut session,
            Some(&guard),
            Some(&root),
            "preflight"
        ));
        let mut events = session.subscribe();
        let worker_session = session_arc.clone();
        let task = tokio::spawn(async move {
            handle_tool_decisions_guarded(
                app,
                worker_session,
                &[ToolDecisionItem {
                    tool_call_id: "pending".into(),
                    accepted: true,
                }],
                Some(&guard),
                "stale",
            )
            .await;
        });
        session.runtime.pause_reasons[0].command = "replacement command".into();
        drop(session);
        task.await.unwrap();
        let session = session_arc.lock().await;
        assert_eq!(session.runtime.state, SessionState::Paused);
        assert_eq!(
            session.runtime.pause_reasons[0].command,
            "replacement command"
        );
        assert!(session.runtime.accepted_tool_ids.is_empty());
        assert!(session.messages.is_empty());
        let ack: serde_json::Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
        assert_eq!(ack["accepted"], false);
        assert!(events.try_recv().is_ok());
    }

    #[tokio::test]
    async fn queued_browser_approval_preserves_replaced_pending_request() {
        let workspace = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            workspace.path().join("cache"),
            workspace.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let app = AppState::from_gcx(gcx).await;
        let root = crate::chat::native_decisions::decision_root(&app)
            .await
            .unwrap();
        let session_arc = Arc::new(AMutex::new(ChatSession::new("guard-browser".into())));
        let mut session = session_arc.lock().await;
        session.runtime.state = SessionState::WaitingUserInput;
        session.pending_browser_message = Some(PendingBrowserMessage {
            pending_message_id: "old-browser".into(),
            content: json!("pending message"),
            attachments: vec![],
            client_message_id: None,
            context_files: vec![],
            suppress_auto_enrichment: false,
            skill_activation: None,
        });
        let guard = refact_chat_api::NativeApprovalGuard {
            project_root: root.clone(),
            engine_identity: crate::chat::native_decisions::native_engine_identity().into(),
            source_version: crate::chat::native_decisions::source_version(&session, &root),
        };
        let mut request = make_request(ChatCommand::BrowserContextDecision {
            pending_message_id: "old-browser".into(),
            include_actions: false,
            include_console: false,
            include_network: false,
            include_mutations: false,
            include_screenshot: false,
            last_n_actions: None,
            last_n_console: None,
            last_n_network: None,
        });
        request.native_approval_guard = Some(guard);
        assert_eq!(
            session.enqueue_command(request),
            EnqueueCommandOutcome::Accepted
        );
        session
            .pending_browser_message
            .as_mut()
            .unwrap()
            .pending_message_id = "new-browser".into();
        let mut events = session.subscribe();
        let running = session.queue_processor_running.clone();
        running.store(true, Ordering::SeqCst);
        drop(session);
        let worker = tokio::spawn(process_command_queue(app, session_arc.clone(), running));
        loop {
            let event: serde_json::Value =
                serde_json::from_str(&events.recv().await.unwrap()).unwrap();
            if event["client_request_id"] == "req-1" {
                assert_eq!(event["accepted"], false);
                break;
            }
        }
        let mut session = session_arc.lock().await;
        assert_eq!(
            session
                .pending_browser_message
                .as_ref()
                .unwrap()
                .pending_message_id,
            "new-browser"
        );
        assert!(session.messages.is_empty());
        assert_eq!(session.runtime.state, SessionState::WaitingUserInput);
        session.close_event_channel();
        drop(session);
        worker.await.unwrap();
    }

    #[test]
    fn guarded_command_wire_roundtrip_and_wrong_kind_fail_closed() {
        let mut request = make_request(ChatCommand::Abort {});
        request.native_approval_guard = Some(refact_chat_api::NativeApprovalGuard {
            project_root: "p".into(),
            engine_identity: "e".into(),
            source_version: "v".into(),
        });
        let decoded: CommandRequest =
            serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
        assert_eq!(decoded.native_approval_guard, request.native_approval_guard);
        let mut session = ChatSession::new("guard-kind".into());
        assert!(prepare_guarded_command(&mut session, &decoded).is_err());
        assert!(session.command_queue.is_empty());
        let legacy: CommandRequest =
            serde_json::from_value(json!({"client_request_id":"legacy", "type":"abort"})).unwrap();
        assert!(legacy.native_approval_guard.is_none());
        assert!(legacy.supervision_guard.is_none());
    }

    #[tokio::test]
    async fn approval_continuation_yields_to_queue_before_delivery_wake() {
        let session = Arc::new(AMutex::new(ChatSession::new("approval-boundary".into())));
        {
            let mut locked = session.lock().await;
            locked.set_runtime_state(SessionState::ExecutingTools, None);
            assert_eq!(
                locked.enqueue_command(make_request(ChatCommand::Regenerate {})),
                EnqueueCommandOutcome::Accepted
            );
            locked.begin_interruptible_wait();
            locked.end_interruptible_wait();
            locked.drain_pending_deliveries();
            locked.delivery_wake_sources.insert("delivery".into());
            locked.live_diagnostics.accept(std::time::Instant::now());
        }
        assert!(aborted_before_start_generation(&session).await);
        let selected = select_next_command(&session)
            .await
            .unwrap()
            .command
            .unwrap();
        assert_eq!(selected.client_request_id, "req-1");
        let locked = session.lock().await;
        assert!(locked.delivery_wake_sources.contains("delivery"));
        assert!(!locked.abort_flag.load(Ordering::SeqCst));
        assert_eq!(locked.live_diagnostics.accepted_count, 1);
    }

    #[tokio::test]
    async fn live_diagnostics_clear_reaccepted_answer_at_pre_generation_user_interrupt() {
        let session = Arc::new(AMutex::new(ChatSession::new(
            "answer-abort-boundary".into(),
        )));
        {
            let mut locked = session.lock().await;
            locked.set_runtime_state(SessionState::Generating, None);
            locked.abort_stream();
            locked.user_interrupt_flag.store(true, Ordering::SeqCst);
            locked.live_diagnostics.accept(std::time::Instant::now());
            assert_eq!(locked.live_diagnostics.accepted_count, 1);
        }
        assert!(aborted_before_start_generation(&session).await);
        let locked = session.lock().await;
        assert_eq!(locked.runtime.state, SessionState::Idle);
        assert!(!locked.user_interrupt_flag.load(Ordering::SeqCst));
        assert_eq!(locked.live_diagnostics.accepted_count, 0);
        assert!(locked.live_diagnostics.accepted_at.is_none());
        assert!(locked.live_diagnostics.phase.is_none());
    }

    fn enqueue_for_test(
        session: &mut ChatSession,
        request: CommandRequest,
    ) -> EnqueueCommandOutcome {
        if matches!(request.command, ChatCommand::UserMessage { .. }) {
            crate::chat::enqueue_test_send(session, request);
            return EnqueueCommandOutcome::Accepted;
        }
        session.enqueue_command(request)
    }

    fn generation_requests() -> Vec<CommandRequest> {
        vec![
            crate::chat::queued_user_message("new-user", json!({"content": "next turn"})),
            make_request(ChatCommand::RetryFromIndex {
                index: 0,
                content: json!("retry turn"),
                attachments: vec![],
                expected_message_id: None,
                expected_settings_revision: None,
            }),
            make_request(ChatCommand::Regenerate {}),
        ]
    }

    #[tokio::test]
    async fn queued_goal_wake_cannot_start_a_replacement_goal() {
        use super::super::goal_monitor::{
            try_apply_goal_nudge, GoalNudgeConfig, GoalNudgeOutcome, GoalNudgeReason,
            GoalNudgeTrigger,
        };

        for independent_wake in [false, true] {
            let mut live = ChatSession::new("superseded-goal-wake".into());
            live.install_goal("agent", "Original goal", true, GoalBudget::default());
            assert_eq!(
                try_apply_goal_nudge(
                    &mut live,
                    GoalNudgeTrigger::InlineTurnEnd,
                    epoch_ms_now(),
                    std::time::Instant::now(),
                    GoalNudgeConfig::default(),
                    None,
                ),
                GoalNudgeOutcome::Nudged(GoalNudgeReason::TurnEnd)
            );
            assert!(live.delivery_wake_sources.contains("goal"));
            let replacement = internal_roles::goal(
                "agent",
                2,
                "Replacement goal",
                None,
                true,
                GoalBudget::default(),
            );
            let replacement_id = replacement.message_id.clone();
            assert!(matches!(
                live.enqueue_delivery(PendingDelivery::new(
                    vec![replacement],
                    PushMode::Append,
                    "test.goal-replacement",
                    false,
                )),
                Ok(DeliveryOutcome::Delivered)
            ));
            assert_eq!(live.goal.as_ref().unwrap().version, 2);
            if independent_wake {
                assert!(matches!(
                    live.enqueue_delivery(PendingDelivery::new(
                        vec![ChatMessage::new("user".into(), "Independent input".into())],
                        PushMode::Append,
                        "process.subscribe",
                        true,
                    )),
                    Ok(DeliveryOutcome::Delivered)
                ));
            }

            let live = Arc::new(AMutex::new(live));
            let selected = select_next_command(&live).await.unwrap();
            assert_eq!(selected.command.is_some(), independent_wake);
            assert!(selected.goal_wake.is_none());
            if let Some(command) = selected.command {
                assert!(matches!(command.command, ChatCommand::Regenerate {}));
            }
            let live = live.lock().await;
            assert!(live
                .messages
                .iter()
                .any(|message| message.message_id == replacement_id));
            assert_eq!(live.commands_taken, usize::from(independent_wake));
            assert!(live.delivery_wake_sources.is_empty());
        }
    }

    #[tokio::test]
    async fn queued_goal_wake_rejects_an_edited_base_with_the_same_id() {
        use super::super::goal_monitor::{
            try_apply_goal_nudge, GoalNudgeConfig, GoalNudgeOutcome, GoalNudgeReason,
            GoalNudgeTrigger,
        };

        let mut live = ChatSession::new("edited-goal-wake".into());
        live.install_goal("agent", "Original goal", true, GoalBudget::default());
        assert_eq!(
            try_apply_goal_nudge(
                &mut live,
                GoalNudgeTrigger::InlineTurnEnd,
                epoch_ms_now(),
                std::time::Instant::now(),
                GoalNudgeConfig::default(),
                None,
            ),
            GoalNudgeOutcome::Nudged(GoalNudgeReason::TurnEnd)
        );
        assert!(live.delivery_wake_sources.contains("goal"));
        let mut edited = live.messages[0].clone();
        let id = edited.message_id.clone();
        edited.content = ChatContent::SimpleText("Replacement objective".into());
        assert_eq!(live.update_message(&id, edited), Some(0));
        let goal = live.goal.as_ref().unwrap();
        assert_eq!(goal.version, 1);
        assert!(goal.active);
        assert_eq!(goal.content, "Replacement objective");

        let live = Arc::new(AMutex::new(live));
        let selected = select_next_command(&live).await.unwrap();
        assert!(selected.command.is_none());
        assert!(live.lock().await.delivery_wake_sources.is_empty());
    }

    #[tokio::test]
    async fn queued_goal_wake_keeps_its_origin_across_a_delivery_boundary() {
        use super::super::goal_wait::settle_goal_wait_in_session;

        for replace_goal in [false, true] {
            let mut live = ChatSession::new("deferred-goal-wake".into());
            live.install_goal("agent", "Original goal", true, GoalBudget::default());
            let now = epoch_ms_now();
            assert!(live.goal_begin_wait(
                GoalWait::new(
                    GoalWaitSubject::Deadline {
                        until_ms: now
                    },
                    None
                ),
                now,
            ));
            live.start_stream().unwrap();
            if replace_goal {
                // Even the same goal version can appear in a replacement history.
                let replacement = internal_roles::goal(
                    "agent",
                    1,
                    "Replacement goal",
                    None,
                    true,
                    GoalBudget::default(),
                );
                assert_eq!(
                    live.enqueue_delivery(PendingDelivery::new(
                        vec![replacement],
                        PushMode::Append,
                        "test.goal-replacement",
                        false,
                    ))
                    .unwrap(),
                    DeliveryOutcome::Queued
                );
            }
            assert!(
                settle_goal_wait_in_session(&mut live, None, GoalWaitResume::Expired, now)
                    .is_some()
            );
            assert_eq!(live.pending_deliveries.len(), 1 + usize::from(replace_goal));
            assert!(live.delivery_wake_sources.is_empty());
            live.finish_stream(Some("stop".into()));
            let (delivered, wake) = live.drain_pending_deliveries();
            assert_eq!(delivered.len(), 1 + usize::from(replace_goal));
            assert_eq!(wake, !replace_goal);
            if replace_goal {
                assert_eq!(live.goal.as_ref().unwrap().content, "Replacement goal");
            }
            let live = Arc::new(AMutex::new(live));
            let selected = select_next_command(&live).await.unwrap();
            assert_eq!(selected.command.is_some(), !replace_goal);
            assert_eq!(selected.goal_wake.is_some(), !replace_goal);
        }
    }

    #[tokio::test]
    async fn guarded_retry_rejects_if_priority_command_overtakes_it() {
        let mut live = ChatSession::new("retry-overtaken".into());
        live.add_message(ChatMessage::new("user".into(), "original".into()));
        let retry = make_request(ChatCommand::RetryFromIndex {
            index: 0,
            content: json!("new text"),
            attachments: vec![],
            expected_message_id: Some(live.messages[0].message_id.clone()),
            expected_settings_revision: Some(String::from(live.settings_revision())),
        });
        let mut urgent = make_request(ChatCommand::Regenerate {});
        urgent.client_request_id = "urgent".into();
        urgent.priority = true;
        let mut events = live.subscribe();
        assert_eq!(live.enqueue_command(retry), EnqueueCommandOutcome::Accepted);
        assert_eq!(
            live.enqueue_command(urgent),
            EnqueueCommandOutcome::Accepted
        );

        let session = Arc::new(AMutex::new(live));
        let selected = select_next_command(&session)
            .await
            .unwrap()
            .command
            .unwrap();
        assert_eq!(selected.client_request_id, "urgent");
        let live = session.lock().await;
        assert!(live.command_queue.is_empty());
        assert_eq!(live.messages[0].content.content_text_only(), "original");
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|raw| {
            matches!(
                serde_json::from_str::<EventEnvelope>(&raw).unwrap().event,
                ChatEvent::Ack { client_request_id, accepted: false, .. } if client_request_id == "req-1"
            )
        }));
    }

    #[tokio::test]
    async fn idle_abort_new_dequeue_reaches_generation_boundary() {
        for request in generation_requests() {
            let mut session = ChatSession::new("idle-abort-new-turn".into());
            session.abort_stream();
            assert_eq!(session.runtime.state, SessionState::Idle);
            assert!(session.abort_flag.load(Ordering::SeqCst));
            assert!(session.user_interrupt_flag.load(Ordering::SeqCst));
            let request_id = request.client_request_id.clone();
            assert_eq!(
                enqueue_for_test(&mut session, request),
                EnqueueCommandOutcome::Accepted
            );
            let session = Arc::new(AMutex::new(session));
            let selected = select_next_command(&session)
                .await
                .unwrap()
                .command
                .unwrap();
            assert_eq!(selected.client_request_id, request_id);
            assert!(command_triggers_generation(&selected.command));
            assert!(session.lock().await.command_queue.is_empty());
            assert!(
                !aborted_before_start_generation(&session).await,
                "idle abort silently suppressed new command: {:?}",
                selected.command
            );
            let locked = session.lock().await;
            assert!(!locked.abort_flag.load(Ordering::SeqCst));
            assert!(!locked.user_interrupt_flag.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn idle_abort_after_dequeue_still_suppresses_selected_turn() {
        for request in generation_requests() {
            let mut session = ChatSession::new("abort-after-dequeue".into());
            assert_eq!(
                enqueue_for_test(&mut session, request),
                EnqueueCommandOutcome::Accepted
            );
            let session = Arc::new(AMutex::new(session));
            let selected = select_next_command(&session)
                .await
                .unwrap()
                .command
                .unwrap();
            assert!(command_triggers_generation(&selected.command));
            session.lock().await.abort_stream();
            assert!(aborted_before_start_generation(&session).await);
        }
    }

    #[tokio::test]
    async fn idle_abort_busy_dequeue_preserves_interrupt_flags() {
        for busy_gate in ["runner", "turn_depth", "generating", "tools", "compression"] {
            let mut session = ChatSession::new("busy-abort".into());
            session.abort_stream();
            assert_eq!(
                session.enqueue_command(make_request(ChatCommand::Regenerate {})),
                EnqueueCommandOutcome::Accepted
            );
            match busy_gate {
                "runner" => {
                    session.runner_lease = Some(("runner".into(), Arc::new(AtomicBool::new(false))))
                }
                "turn_depth" => session.turn_depth = 1,
                "generating" => session.set_runtime_state(SessionState::Generating, None),
                "tools" => session.set_runtime_state(SessionState::ExecutingTools, None),
                "compression" => {
                    session.is_compressing = true;
                }
                _ => unreachable!(),
            }
            let session = Arc::new(AMutex::new(session));
            let selected = select_next_command(&session).await.unwrap();
            assert!(
                selected.command.is_none(),
                "busy gate bypassed: {busy_gate}"
            );
            assert!(selected.waiter.is_some());
            let locked = session.lock().await;
            assert_eq!(locked.command_queue.len(), 1);
            assert!(locked.abort_flag.load(Ordering::SeqCst), "{busy_gate}");
            assert!(
                locked.user_interrupt_flag.load(Ordering::SeqCst),
                "{busy_gate}"
            );
        }
    }

    #[tokio::test]
    async fn idle_abort_dequeue_preserves_old_execution_abort_until_new_origin() {
        let mut session = ChatSession::new("execution-abort-dequeue".into());
        session.begin_execution_origin();
        let old_origin = session.execution_abort.clone();
        session.abort_stream();
        assert!(old_origin.load(Ordering::SeqCst));
        assert_eq!(
            session.enqueue_command(make_request(ChatCommand::Regenerate {})),
            EnqueueCommandOutcome::Accepted
        );
        let session = Arc::new(AMutex::new(session));
        assert!(select_next_command(&session)
            .await
            .unwrap()
            .command
            .is_some());
        let mut locked = session.lock().await;
        assert!(Arc::ptr_eq(&old_origin, &locked.execution_abort));
        assert!(locked.execution_abort.load(Ordering::SeqCst));
        locked.begin_execution_origin();
        assert!(!Arc::ptr_eq(&old_origin, &locked.execution_abort));
        assert!(!locked.execution_abort.load(Ordering::SeqCst));
        assert!(old_origin.load(Ordering::SeqCst));
    }

    fn edit_requests(regenerate: bool) -> Vec<CommandRequest> {
        vec![
            make_request(ChatCommand::UpdateMessage {
                message_id: "existing-user".into(),
                content: json!("edited"),
                attachments: vec![],
                regenerate,
            }),
            make_request(ChatCommand::RemoveMessage {
                message_id: "existing-user".into(),
                regenerate,
            }),
        ]
    }

    fn pending_browser_fixture() -> PendingBrowserMessage {
        PendingBrowserMessage {
            pending_message_id: "held-browser".into(),
            content: json!("held"),
            attachments: vec![],
            client_message_id: None,
            context_files: vec![],
            suppress_auto_enrichment: false,
            skill_activation: None,
        }
    }

    #[tokio::test]
    async fn idle_abort_browser_and_edit_dequeues_reset_only_selected_turn() {
        for browser_pending in [false, true] {
            let mut requests = generation_requests();
            requests[0].priority = true;
            requests.extend(edit_requests(true));
            for request in requests {
                let expected = serde_json::to_value(&request.command).unwrap();
                let mut session = ChatSession::new("idle-abort-selected-edge".into());
                if browser_pending {
                    session.pending_browser_message = Some(pending_browser_fixture());
                }
                assert!(session.start_stream().is_some());
                let old_origin = session.execution_abort.clone();
                session.apply_priority_abort();
                assert!(session.abort_flag.load(Ordering::SeqCst));
                assert!(session.user_interrupt_flag.load(Ordering::SeqCst));
                session.command_queue.push_back(request);
                let session = Arc::new(AMutex::new(session));
                let selected = select_next_command(&session)
                    .await
                    .unwrap()
                    .command
                    .unwrap();
                assert_eq!(serde_json::to_value(selected.command).unwrap(), expected);
                {
                    let locked = session.lock().await;
                    assert!(locked.command_queue.is_empty());
                    assert_eq!(locked.pending_browser_message.is_some(), browser_pending);
                    assert!(Arc::ptr_eq(&old_origin, &locked.execution_abort));
                    assert!(old_origin.load(Ordering::SeqCst));
                    assert!(!locked.abort_flag.load(Ordering::SeqCst));
                    assert!(!locked.user_interrupt_flag.load(Ordering::SeqCst));
                }
                assert!(!aborted_before_start_generation(&session).await);
                session.lock().await.abort_stream();
                assert!(aborted_before_start_generation(&session).await);
            }
        }
    }

    #[tokio::test]
    async fn idle_abort_browser_hold_and_non_generation_preserve_flags() {
        let mut held = ChatSession::new("idle-abort-browser-held".into());
        assert!(held.start_stream().is_some());
        held.pending_browser_message = Some(pending_browser_fixture());
        held.apply_priority_abort();
        held.command_queue
            .push_back(generation_requests().remove(0));
        let held = Arc::new(AMutex::new(held));
        let selected = select_next_command(&held).await.unwrap();
        assert!(selected.command.is_none());
        assert!(selected.waiter.is_some());
        {
            let locked = held.lock().await;
            assert_eq!(locked.command_queue.len(), 1);
            assert!(locked.pending_browser_message.is_some());
            assert!(locked.abort_flag.load(Ordering::SeqCst));
            assert!(locked.user_interrupt_flag.load(Ordering::SeqCst));
        }
        for browser_pending in [false, true] {
            let mut requests = edit_requests(false);
            requests.push(make_request(ChatCommand::SetParams {
                patch: json!({}),
            }));
            for request in requests {
                let expected = serde_json::to_value(&request.command).unwrap();
                let mut session = ChatSession::new("idle-abort-non-generation".into());
                assert!(session.start_stream().is_some());
                if browser_pending {
                    session.pending_browser_message = Some(pending_browser_fixture());
                }
                session.apply_priority_abort();
                session.command_queue.push_back(request);
                let session = Arc::new(AMutex::new(session));
                let selected = select_next_command(&session)
                    .await
                    .unwrap()
                    .command
                    .unwrap();
                assert_eq!(serde_json::to_value(selected.command).unwrap(), expected);
                let locked = session.lock().await;
                assert!(locked.command_queue.is_empty());
                assert_eq!(locked.pending_browser_message.is_some(), browser_pending);
                assert!(locked.abort_flag.load(Ordering::SeqCst));
                assert!(locked.user_interrupt_flag.load(Ordering::SeqCst));
                assert!(locked.execution_abort.load(Ordering::SeqCst));
            }
        }
    }

    fn make_request(cmd: ChatCommand) -> CommandRequest {
        CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "req-1".into(),
            priority: false,
            command: cmd,
        }
    }

    fn abort_request(request_id: &str) -> CommandRequest {
        CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: request_id.to_string(),
            priority: false,
            command: ChatCommand::Abort {},
        }
    }

    const QUEUE_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

    async fn wait_for_empty_lock(session_arc: &Arc<AMutex<ChatSession>>) {
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            loop {
                let waiting = session_arc
                    .lock()
                    .await
                    .queue_processor_counters
                    .empty_locks
                    .load(Ordering::Relaxed);
                if waiting > 0 {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("queue processor did not wait for notification");
    }

    async fn wait_for_queue_to_drain(session_arc: &Arc<AMutex<ChatSession>>) {
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            loop {
                if session_arc.lock().await.command_queue.is_empty() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("queue processor did not drain queued command");
    }

    async fn close_processor(
        session_arc: &Arc<AMutex<ChatSession>>,
        handle: tokio::task::JoinHandle<()>,
    ) {
        session_arc.lock().await.close_event_channel();
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, handle)
            .await
            .expect("queue processor did not exit after session close")
            .expect("queue processor panicked");
    }

    fn user_message_command(content: &str, client_message_id: Option<&str>) -> ChatCommand {
        ChatCommand::UserMessage {
            content: json!(content),
            attachments: vec![],
            context_files: vec![],
            suppress_auto_enrichment: false,
            client_message_id: client_message_id.map(str::to_string),
            app_context_ids: Vec::new(),
        }
    }

    #[tokio::test]
    async fn command_owned_error_is_checkpointed_at_dispatch_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace];
        let app = AppState::from_gcx(gcx.clone()).await;
        let chat_id = format!("command-error-checkpoint-{}", Uuid::new_v4());
        let mut session = ChatSession::new(chat_id.clone());
        session.add_message(ChatMessage::new("user".into(), "hello".into()));
        session.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "goal-resume".into(),
            priority: false,
            command: ChatCommand::GoalControl {
                action: "resume".into(),
                work: None,
            },
        });
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session_arc.clone());
        let running = session_arc.lock().await.queue_processor_running.clone();
        running.store(true, Ordering::SeqCst);
        let processor = tokio::spawn(process_command_queue(
            app.clone(),
            session_arc.clone(),
            running,
        ));
        wait_for_queue_to_drain(&session_arc).await;
        let saved = tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            loop {
                if let Some(saved) =
                    super::super::trajectories::load_trajectory_for_chat(gcx.clone(), &chat_id)
                        .await
                {
                    if saved.messages.iter().any(|message| message.role == "error") {
                        return saved;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("command-owned error was never checkpointed");
        let error = saved
            .messages
            .iter()
            .find(|message| message.role == "error")
            .unwrap();
        assert!(error
            .content
            .content_text_only()
            .contains("no goal to control"));
        session_arc.lock().await.close_event_channel();
        let _ = tokio::time::timeout(QUEUE_TEST_TIMEOUT, processor).await;

        let fingerprint = session_arc.lock().await.error_artifact_fingerprint();
        session_arc
            .lock()
            .await
            .add_message(ChatMessage::new("user".into(), "no error here".into()));
        assert!(session_arc.lock().await.trajectory_dirty);
        assert!(!checkpoint_changed_error_artifacts(&app, &session_arc, fingerprint).await);
        session_arc
            .lock()
            .await
            .append_error_message_deduped("no goal to control; call set_goal first");
        assert!(checkpoint_changed_error_artifacts(&app, &session_arc, fingerprint).await);
    }

    #[tokio::test]
    async fn process_command_queue_restarts_after_enqueue_races_processor_teardown() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(
            "queue-notify-teardown".to_string(),
        )));
        let processor_running = session_arc.lock().await.queue_processor_running.clone();
        processor_running.store(true, Ordering::SeqCst);
        let handle = tokio::spawn(process_command_queue(
            app,
            session_arc.clone(),
            processor_running,
        ));
        wait_for_empty_lock(&session_arc).await;

        {
            let mut session = session_arc.lock().await;
            session
                .command_queue
                .push_back(abort_request("teardown-race"));
            session.queue_notify.notify_one();
            handle.abort();
        }
        let _ = handle.await;

        wait_for_queue_to_drain(&session_arc).await;
        let counters = session_arc.lock().await.queue_processor_counters.clone();
        assert!(counters.processor_starts.load(Ordering::Relaxed) >= 2);
        assert!(counters.processor_exits.load(Ordering::Relaxed) >= 1);
        let next_processor = session_arc.lock().await.queue_processor_running.clone();
        assert!(next_processor.load(Ordering::SeqCst));
        session_arc.lock().await.close_event_channel();
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            while next_processor.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restarted queue processor did not exit after session close");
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
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn source() {}\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "initial"]);
    }

    #[test]
    fn test_apply_setparams_include_project_info() {
        let mut thread = ThreadParams::default();
        let patch = json!({"include_project_info": false});
        let (changed, _) = apply_setparams_patch(&mut thread, &patch);
        assert!(changed);
        assert!(!thread.include_project_info);
    }

    #[test]
    fn setparams_ignores_the_retired_workspace_checkpoint_flag() {
        let mut thread = ThreadParams::default();
        let legacy = json!({"checkpoints_enabled": false});
        let (changed, sanitized) = apply_setparams_patch(&mut thread, &legacy);
        assert!(!changed);
        assert_eq!(sanitized, json!({}));

        let mixed = json!({"checkpoints_enabled": false, "include_project_info": false});
        let (changed, sanitized) = apply_setparams_patch(&mut thread, &mixed);
        assert!(changed);
        assert!(!thread.include_project_info);
        assert_eq!(sanitized, json!({"include_project_info": false}));
    }

    #[test]
    fn test_apply_setparams_autonomous_no_confirm_persists_in_trajectory_snapshot() {
        let mut thread = ThreadParams::default();
        let (changed, sanitized) =
            apply_setparams_patch(&mut thread, &json!({"autonomous_no_confirm": true}));

        assert!(changed);
        assert!(thread.autonomous_no_confirm);
        assert_eq!(sanitized["autonomous_no_confirm"], json!(true));

        let snapshot =
            refact_chat_history::trajectory_snapshot::TrajectorySnapshot::from_thread_parts(
                "autonomous-no-confirm".to_string(),
                &thread,
                Vec::new(),
                "2026-08-24T00:00:00Z".to_string(),
                1,
            );
        let encoded = serde_json::to_value(snapshot).unwrap();
        let decoded: refact_chat_history::trajectory_snapshot::TrajectorySnapshot =
            serde_json::from_value(encoded).unwrap();
        assert!(decoded.autonomous_no_confirm);

        let (changed, _) =
            apply_setparams_patch(&mut thread, &json!({"autonomous_no_confirm": "invalid"}));
        assert!(!changed);
        assert!(thread.autonomous_no_confirm);
    }

    #[test]
    fn trajectory_worktree_apply_setparams_ignores_attach_object() {
        let mut thread = ThreadParams::default();
        let patch = json!({"worktree": {"root": "/tmp/untrusted"}});
        let (changed, sanitized) = apply_setparams_patch(&mut thread, &patch);
        assert!(!changed);
        assert!(thread.worktree.is_none());
        assert!(sanitized.get("worktree").is_none());
    }

    #[tokio::test]
    async fn worktree_setparams_attach_by_id_resolves_registry_and_scopes_create() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        let cache = temp.path().join("cache");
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
        let app = AppState::from_gcx(gcx.clone()).await;
        let service = WorktreeService::new(cache, source.clone()).unwrap();
        let created = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                branch: Some("refact/chat/attach-id".to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut thread = ThreadParams::default();
        thread.id = "chat-attach".to_string();
        let registry_before = service.load_registry().await.unwrap();
        let ambiguous = resolve_worktree_setparams_update(
            app.clone(),
            "chat-attach",
            &thread,
            &json!({"worktree_id": created.worktree.meta.id, "worktree": null}),
        )
        .await;
        assert_eq!(ambiguous.err().as_deref(), Some("ambiguous_worktree_scope: SetParams cannot contain both worktree_id and worktree; attachment unchanged"));
        assert_eq!(service.load_registry().await.unwrap(), registry_before);
        let update = resolve_worktree_setparams_update(
            app.clone(),
            "chat-attach",
            &thread,
            &json!({"worktree_id": created.worktree.meta.id.clone()}),
        )
        .await
        .unwrap()
        .unwrap();
        thread.worktree = update.worktree;
        let scope = crate::worktrees::scope::ExecutionScope::from_thread(&thread).unwrap();
        let resolved = scope
            .resolve_creatable_path(Path::new("nested/file.rs"))
            .unwrap();
        assert!(resolved.path.starts_with(&created.worktree.meta.root));
        assert!(!resolved.path.starts_with(&source));
        let registry = service.load_registry().await.unwrap();
        assert_eq!(registry.records[0].references.len(), 1);
        assert_eq!(
            registry.records[0].references[0].chat_id.as_deref(),
            Some("chat-attach")
        );
        let task_checkout = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                kind: Some("task_agent".into()),
                chat_id: Some("task-owner".into()),
                task_id: Some("task-1".into()),
                card_id: Some("T-1".into()),
                agent_id: Some("agent-1".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let registry_before = service.load_registry().await.unwrap();
        let refused = resolve_worktree_setparams_update(
            app.clone(),
            "chat-attach",
            &thread,
            &json!({"worktree_id": task_checkout.worktree.meta.id}),
        )
        .await;
        assert_eq!(
            refused.err().as_deref(),
            Some(crate::chat::worktree_lifecycle::TASK_SCOPE_REFUSAL)
        );
        let task_thread = ThreadParams {
            worktree: Some(task_checkout.worktree.meta),
            ..Default::default()
        };
        let refused = resolve_worktree_setparams_update(
            app.clone(),
            "task-owner",
            &task_thread,
            &json!({"worktree": null}),
        )
        .await;
        assert_eq!(
            refused.err().as_deref(),
            Some(crate::chat::worktree_lifecycle::TASK_SCOPE_REFUSAL)
        );
        assert_eq!(service.load_registry().await.unwrap(), registry_before);
        assert_eq!(thread.worktree, Some(created.worktree.meta.clone()));

        let mut source_session = ChatSession::new("branch-source".into());
        source_session.thread.worktree = Some(created.worktree.meta.clone());
        let mut copied = ChatMessage::new("user".into(), "copied source".into());
        copied.message_id = Uuid::new_v4().to_string();
        let message_id = copied.message_id.clone();
        source_session.add_message(copied);
        let mut target = ChatSession::new("branch-target".into());
        target.thread.worktree = Some(created.worktree.meta.clone());
        target.add_message(ChatMessage::new("user".into(), "retained target".into()));
        let target = Arc::new(AMutex::new(target));
        {
            let mut sessions = app.chat.sessions.write().await;
            sessions.insert(
                "branch-source".into(),
                Arc::new(AMutex::new(source_session)),
            );
            sessions.insert("branch-target".into(), target.clone());
        }
        let before = serde_json::to_value(&target.lock().await.thread).unwrap();
        assert!(!before["worktree"]["id"].as_str().unwrap().is_empty());
        let registry_before = serde_json::to_value(service.load_registry().await.unwrap()).unwrap();
        let transition = super::super::worktree_lifecycle::try_transition_lock(&target).unwrap();
        let request: CommandRequest = serde_json::from_value(json!({
            "client_request_id":"branch-fenced", "type":"branch_from_chat",
            "source_chat_id":"branch-source", "up_to_message_id":message_id,
        }))
        .unwrap();
        let mut events = target.lock().await.subscribe();
        assert!(
            command_handlers::handle_queue_command(app.clone(), target.clone(), request.clone())
                .await
                == command_handlers::QueueCommandOutcome::Continue
        );
        assert_eq!(
            serde_json::to_value(&target.lock().await.thread).unwrap(),
            before
        );
        assert_eq!(target.lock().await.messages.len(), 1);
        assert_eq!(
            serde_json::to_value(service.load_registry().await.unwrap()).unwrap(),
            registry_before
        );
        assert!(drain_events(&mut events).iter().any(|event| matches!(event,
            ChatEvent::Ack { accepted:false, result:Some(result), .. }
            if result["error"].as_str().unwrap().contains("transition in progress"))));
        assert!(app
            .chat
            .facade
            .create_session(refact_runtime_api::CreateSessionRequest {
                chat_id: "branch-target".into(),
                thread: ThreadParams {
                    id: "branch-target".into(),
                    ..Default::default()
                },
                messages: vec![],
            })
            .await
            .is_err());
        drop(transition);
        assert!(
            command_handlers::handle_queue_command(app.clone(), target.clone(), request).await
                == command_handlers::QueueCommandOutcome::Finished
        );
        let session = target.lock().await;
        assert_eq!(session.thread.worktree, Some(created.worktree.meta.clone()));
        assert_eq!(session.thread.parent_id.as_deref(), Some("branch-source"));
        assert_eq!(
            session.thread.root_chat_id.as_deref(),
            Some("branch-source")
        );
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "retained target"
        );
        assert_eq!(
            session.messages[1].content.content_text_only(),
            "copied source"
        );
        drop(session);
        let duplicate = super::super::session_runtime::create_fresh_worker_session(
            app.clone(),
            refact_runtime_api::CreateSessionRequest {
                chat_id: "branch-target".into(),
                thread: ThreadParams {
                    id: "branch-target".into(),
                    ..Default::default()
                },
                messages: vec![],
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(duplicate,
            super::super::session_runtime::SessionOpenError::Failed(detail)
                if detail == "the new chat ID already exists"
        ));
        assert!(app
            .chat
            .sessions
            .is_committed_owner("branch-target", &target));
        assert_eq!(
            target.lock().await.thread.worktree,
            Some(created.worktree.meta.clone())
        );
    }

    #[tokio::test]
    async fn worktree_setparams_detach_clears_registry_reference() {
        // Worktree metadata is canonical; keep the workspace spelling canonical too.
        let temp = crate::test_paths::tempdir();
        let source = temp.path().join("repo");
        let cache = temp.path().join("cache");
        std::fs::create_dir_all(&source).unwrap();
        init_repo(&source);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.clone(),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let service = WorktreeService::new(cache, source.clone()).unwrap();
        let created = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                branch: Some("refact/chat/detach-id".to_string()),
                chat_id: Some("chat-detach".to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut thread = ThreadParams::default();
        thread.id = "chat-detach".into();
        thread.worktree = Some(created.worktree.meta.clone());
        let registry_before = service.load_registry().await.unwrap();
        assert!(!registry_before.records[0].references.is_empty());
        let owner = TaskMeta {
            task_id: "task-1".into(),
            role: "agents".into(),
            agent_id: Some("agent-1".into()),
            card_id: Some("T-1".into()),
            planner_chat_id: Some("planner-1".into()),
        };
        thread.task_meta = Some(owner.clone());
        let mut session = ChatSession::new("chat-detach".into());
        session.thread = thread.clone();
        session.add_message(ChatMessage {
            role: "assistant".into(),
            tool_calls: Some(vec![serde_json::from_value(json!({
                "id": "pending-shell", "type": "function",
                "function": {"name": "shell", "arguments": "{\"command\":\"pwd\"}"}
            }))
            .unwrap()]),
            ..Default::default()
        });
        session.set_paused_with_reasons_and_auto_approved(
            vec![PauseReason {
                reason_type: "confirmation".into(),
                tool_name: "shell".into(),
                command: "pwd".into(),
                rule: "ask".into(),
                tool_call_id: "pending-shell".into(),
                integr_config_path: None,
            }],
            vec!["approved-sibling".into()],
            Some(0),
        );
        session.confirmation_paused_at = Some((
            std::time::Instant::now(),
            std::collections::HashSet::from(["pending-shell".into()]),
        ));
        session.begin_interruptible_wait();
        assert_eq!(session.runtime.state, SessionState::Paused);
        assert!(session.runtime.paused);
        assert_eq!(session.runtime.pause_reasons.len(), 1);
        assert_eq!(session.messages[0].tool_calls.as_ref().unwrap().len(), 1);
        assert_eq!(session.interruptible_waits, 1);
        assert!(session.runtime.waiting_interruptible);
        let before_runtime = serde_json::to_value(&session.runtime).unwrap();
        let before_messages = serde_json::to_value(&session.messages).unwrap();
        let before_thread = serde_json::to_value(&session.thread).unwrap();
        let before_confirmation = session.confirmation_paused_at.clone();
        let before_version = session.trajectory_version;
        let mut events = session.subscribe();
        let session = Arc::new(AMutex::new(session));
        let strip = make_request(ChatCommand::SetParams {
            patch: json!({"task_meta": {"task_id": "task-1", "role": "planner"}}),
        });
        assert!(matches!(
            command_handlers::handle_queue_command(app.clone(), session.clone(), strip).await,
            command_handlers::QueueCommandOutcome::Continue
        ));
        let detach = make_request(ChatCommand::SetParams {
            patch: json!({"worktree": null}),
        });
        assert!(matches!(
            command_handlers::handle_queue_command(app.clone(), session.clone(), detach).await,
            command_handlers::QueueCommandOutcome::Continue
        ));
        let refused = drain_events(&mut events);
        let acks: Vec<_> = refused
            .iter()
            .filter_map(|event| match event {
                ChatEvent::Ack {
                    accepted,
                    result,
                    ..
                } => Some((accepted, result)),
                _ => None,
            })
            .collect();
        assert_eq!(acks.len(), 2);
        for (accepted, result) in acks {
            assert!(!accepted);
            assert_eq!(
                result.as_ref().unwrap()["error"],
                crate::chat::worktree_lifecycle::TASK_SCOPE_REFUSAL
            );
        }
        {
            let session = session.lock().await;
            assert_eq!(session.thread.task_meta, Some(owner));
            assert_eq!(session.thread.worktree, thread.worktree);
            assert_eq!(
                serde_json::to_value(&session.thread).unwrap(),
                before_thread
            );
            assert_eq!(
                serde_json::to_value(&session.runtime).unwrap(),
                before_runtime
            );
            assert_eq!(session.runtime.paused_message_index, Some(0));
            assert_eq!(session.runtime.auto_approved_tool_ids, ["approved-sibling"]);
            assert!(session.runtime.accepted_tool_ids.is_empty());
            assert_eq!(session.confirmation_paused_at, before_confirmation);
            assert_eq!(session.interruptible_waits, 1);
            assert!(!session.wait_interrupt_flag.load(Ordering::SeqCst));
            assert_eq!(session.trajectory_version, before_version);
            assert_eq!(
                serde_json::to_value(&session.messages).unwrap(),
                before_messages
            );
        }
        assert_eq!(service.load_registry().await.unwrap(), registry_before);
        let task_checkout = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                kind: Some("task_agent".into()),
                chat_id: Some("task-owner".into()),
                task_id: Some("task-1".into()),
                card_id: Some("T-1".into()),
                agent_id: Some("agent-1".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let registry_with_target = service.load_registry().await.unwrap();
        let ordinary_thread = {
            let mut session = session.lock().await;
            session.thread.task_meta = None;
            serde_json::to_value(&session.thread).unwrap()
        };
        let target = make_request(ChatCommand::SetParams {
            patch: json!({"worktree_id": task_checkout.worktree.meta.id}),
        });
        assert!(matches!(
            command_handlers::handle_queue_command(app.clone(), session.clone(), target).await,
            command_handlers::QueueCommandOutcome::Continue
        ));
        let refused = drain_events(&mut events);
        {
            let session = session.lock().await;
            assert_eq!(session.runtime.state, SessionState::Paused);
            assert_eq!(
                serde_json::to_value(&session.runtime).unwrap(),
                before_runtime
            );
            assert_eq!(
                serde_json::to_value(&session.thread).unwrap(),
                ordinary_thread
            );
            assert_eq!(session.runtime.paused_message_index, Some(0));
            assert_eq!(session.runtime.auto_approved_tool_ids, ["approved-sibling"]);
            assert!(session.runtime.accepted_tool_ids.is_empty());
            assert_eq!(session.confirmation_paused_at, before_confirmation);
            assert_eq!(session.interruptible_waits, 1);
            assert!(!session.wait_interrupt_flag.load(Ordering::SeqCst));
            assert_eq!(session.trajectory_version, before_version);
            assert_eq!(
                serde_json::to_value(&session.messages).unwrap(),
                before_messages
            );
        }
        assert_eq!(refused.len(), 2);
        assert!(matches!(
            &refused[0],
            ChatEvent::Ack { accepted: false, result: Some(result), .. }
                if result["error"] == "Worktree scope cannot change while this chat is running; retry when idle"
        ));
        assert!(matches!(&refused[1], ChatEvent::Snapshot { .. }));
        assert_eq!(service.load_registry().await.unwrap(), registry_with_target);
        session.lock().await.thread.task_meta = thread.task_meta.clone();
        let same_binding = make_request(ChatCommand::SetParams {
            patch: json!({
                "task_meta": thread.task_meta,
                "worktree_id": created.worktree.meta.id,
                "mode": "no_tools", "model": "hotfix-model"
            }),
        });
        assert_ne!(session.lock().await.thread.mode, "explore");
        assert_ne!(session.lock().await.thread.model, "hotfix-model");
        assert!(matches!(
            command_handlers::handle_queue_command(app.clone(), session.clone(), same_binding)
                .await,
            command_handlers::QueueCommandOutcome::Finished
        ));
        {
            let session = session.lock().await;
            assert_eq!(session.thread.mode, "explore");
            assert_eq!(session.thread.model, "hotfix-model");
            assert_eq!(session.thread.task_meta, thread.task_meta);
            assert_eq!(session.thread.worktree, thread.worktree);
            assert_eq!(session.runtime.state, SessionState::Paused);
            assert!(session.runtime.paused);
            assert_eq!(
                serde_json::to_value(&session.runtime.pause_reasons).unwrap(),
                before_runtime["pause_reasons"]
            );
            assert_eq!(session.runtime.paused_message_index, Some(0));
            assert_eq!(session.runtime.auto_approved_tool_ids, ["approved-sibling"]);
            assert!(session.runtime.accepted_tool_ids.is_empty());
            assert_eq!(session.confirmation_paused_at, before_confirmation);
            assert_eq!(session.interruptible_waits, 1);
            assert!(session.runtime.waiting_interruptible);
            assert!(!session.wait_interrupt_flag.load(Ordering::SeqCst));
            assert_eq!(
                serde_json::to_value(&session.messages[0]).unwrap(),
                before_messages[0]
            );
        }
        let model_only = make_request(ChatCommand::SetParams {
            patch: json!({"model": "hotfix-model-only"}),
        });
        assert!(matches!(
            command_handlers::handle_queue_command(app.clone(), session.clone(), model_only).await,
            command_handlers::QueueCommandOutcome::Finished
        ));
        {
            let session = session.lock().await;
            assert_eq!(session.thread.model, "hotfix-model-only");
            assert_eq!(session.thread.mode, "explore");
            assert_eq!(session.thread.task_meta, thread.task_meta);
            assert_eq!(session.thread.worktree, thread.worktree);
            assert_eq!(session.runtime.state, SessionState::Paused);
            assert!(session.runtime.paused);
            assert_eq!(session.runtime.pause_reasons.len(), 1);
        }
        assert_eq!(service.load_registry().await.unwrap(), registry_with_target);
        thread.task_meta.as_mut().unwrap().role = "agent".into();
        let refused = resolve_worktree_setparams_update(
            app.clone(),
            "chat-detach",
            &thread,
            &json!({"task_meta": null}),
        )
        .await;
        assert_eq!(
            refused.err().as_deref(),
            Some(crate::chat::worktree_lifecycle::TASK_SCOPE_REFUSAL)
        );
        thread.task_meta = None;
        let admission_id = format!("metadata-missing-{}", Uuid::new_v4());
        crate::tasks::admission::reserve(&app, &admission_id, "project", "planner-1", 0)
            .await
            .unwrap();
        assert!(crate::tasks::admission::is_tracked(&admission_id).await);
        let refused = resolve_worktree_setparams_update(
            app.clone(),
            &admission_id,
            &thread,
            &json!({"worktree": null}),
        )
        .await;
        crate::tasks::admission::end(&admission_id).await;
        assert_eq!(
            refused.err().as_deref(),
            Some(crate::chat::worktree_lifecycle::TASK_SCOPE_REFUSAL)
        );
        assert_eq!(service.load_registry().await.unwrap(), registry_with_target);
        let update = resolve_worktree_setparams_update(
            app.clone(),
            "chat-detach",
            &thread,
            &json!({"worktree": null}),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(update.worktree.is_none());
        let registry = service.load_registry().await.unwrap();
        let detached = registry
            .records
            .iter()
            .find(|record| record.meta.id == created.worktree.meta.id)
            .unwrap();
        assert!(detached.references.is_empty());
        let task_target = registry
            .records
            .iter()
            .find(|record| record.meta.id == task_checkout.worktree.meta.id)
            .unwrap();
        let task_target_before = registry_with_target
            .records
            .iter()
            .find(|record| record.meta.id == task_checkout.worktree.meta.id)
            .unwrap();
        assert!(!task_target_before.references.is_empty());
        assert_eq!(task_target.references, task_target_before.references);

        let update = resolve_worktree_setparams_update(
            app.clone(),
            "chat-detach",
            &ThreadParams {
                id: "chat-detach".into(),
                ..Default::default()
            },
            &json!({"worktree_id": created.worktree.meta.id}),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(update.worktree, Some(created.worktree.meta.clone()));
        let mut interactive = ChatSession::new("chat-detach".into());
        interactive.thread.worktree = Some(created.worktree.meta.clone());
        let interactive = Arc::new(AMutex::new(interactive));
        app.chat
            .sessions
            .write()
            .await
            .insert("chat-detach".into(), interactive.clone());
        let response = crate::chat::handle_v1_chat_command(
            axum::extract::State(app.clone()),
            axum::extract::Path("chat-detach".into()),
            serde_json::to_vec(&json!({
                "client_request_id":"interactive-detach", "type":"set_params", "patch":{"worktree":null}
            }))
            .unwrap()
            .into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), hyper::StatusCode::OK);
        assert!(interactive.lock().await.thread.worktree.is_none());
        assert!(service
            .load_registry()
            .await
            .unwrap()
            .records
            .iter()
            .find(|record| record.meta.id == created.worktree.meta.id)
            .unwrap()
            .references
            .is_empty());

        let task = crate::tasks::storage::create_task(gcx.clone(), "Managed scope")
            .await
            .unwrap();
        let chat_id = format!("agent-scope-{}", Uuid::new_v4());
        let managed = service
            .create_worktree(crate::worktrees::types::CreateWorktreeRequest {
                kind: Some("task_agent".into()),
                task_id: Some(task.id.clone()),
                card_id: Some("T-1".into()),
                agent_id: Some("scope-agent".into()),
                chat_id: Some(chat_id.clone()),
                ..Default::default()
            })
            .await
            .unwrap()
            .worktree
            .meta;
        let mut card = crate::tasks::test_fixtures::test_card();
        card.column = "doing".into();
        card.assignee = Some("scope-agent".into());
        card.agent_chat_id = Some(chat_id.clone());
        card.agent_worktree = Some(managed.root.to_string_lossy().into_owned());
        card.agent_worktree_name = Some(managed.id.clone());
        card.agent_branch = managed.branch.clone();
        crate::tasks::storage::update_board_atomic(gcx.clone(), &task.id, move |board| {
            board.owner_chat_id = Some("scope-planner".into());
            board.cards.push(card);
            Ok(())
        })
        .await
        .unwrap();
        let (board, _) = crate::tasks::storage::claim_card(
            gcx.clone(),
            &task.id,
            "T-1",
            &chat_id,
            "scope-claim",
        )
        .await
        .unwrap();
        assert_eq!(board.card_claim("T-1").unwrap().claimant_chat_id, chat_id);
        assert_eq!(
            board
                .get_card("T-1")
                .unwrap()
                .agent_worktree_name
                .as_deref(),
            Some(managed.id.as_str())
        );
        crate::tasks::admission::reserve(
            &app,
            &chat_id,
            &crate::coordination::roots::project_identity(&source),
            "scope-planner",
            0,
        )
        .await
        .unwrap();
        crate::tasks::admission::wait_for_permit(&chat_id)
            .await
            .unwrap();
        let thread = crate::tools::task_tool_helpers::build_agent_thread_params(
            &chat_id,
            "Managed scope",
            "test/model",
            &task.id,
            "scope-agent",
            "T-1",
            "scope-planner",
            managed.clone(),
        );
        let mut session = ChatSession::new(chat_id.clone());
        session.thread = thread.clone();
        session.work_project_root = Some(source.clone());
        session.add_message(ChatMessage::new("user".into(), "retained history".into()));
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.clone(), session_arc.clone());
        std::fs::write(managed.root.join("wip.txt"), "mutable WIP\n").unwrap();
        assert_eq!(
            super::super::worktree_lifecycle::check_managed_attachment(&app, &chat_id, &thread)
                .await,
            Ok(())
        );
        let registry_before = serde_json::to_value(service.load_registry().await.unwrap()).unwrap();
        let (thread_before, runtime_before, history_before, version_before, mut events) = {
            let session = session_arc.lock().await;
            (
                serde_json::to_value(&session.thread).unwrap(),
                serde_json::to_value(&session.runtime).unwrap(),
                serde_json::to_value(&session.messages).unwrap(),
                session.trajectory_version,
                session.subscribe(),
            )
        };
        let mut changed_meta = thread.task_meta.clone().unwrap();
        changed_meta.role = "planner".into();
        for (queued, patch) in [
            (false, json!({"worktree": null})),
            (
                true,
                json!({"worktree_id": created.worktree.meta.id, "temperature": 0.7}),
            ),
            (true, json!({"task_meta": changed_meta})),
            (false, json!({"root_chat_id": "", "link_type": "branch"})),
        ] {
            assert_eq!(session_arc.lock().await.runtime.state, SessionState::Idle);
            let request_id = Uuid::new_v4().to_string();
            let request =
                json!({"client_request_id": request_id, "type":"set_params", "patch":patch});
            if queued {
                let request: CommandRequest = serde_json::from_value(request).unwrap();
                assert_eq!(
                    session_arc.lock().await.enqueue_command(request),
                    EnqueueCommandOutcome::Accepted
                );
                let selected = select_next_command(&session_arc).await.unwrap();
                let outcome = command_handlers::handle_queue_command(
                    app.clone(),
                    session_arc.clone(),
                    selected.command.unwrap(),
                )
                .await;
                assert!(outcome == command_handlers::QueueCommandOutcome::Continue);
            } else {
                let response = crate::chat::handle_v1_chat_command(
                    axum::extract::State(app.clone()),
                    axum::extract::Path(chat_id.clone()),
                    serde_json::to_vec(&request).unwrap().into(),
                )
                .await
                .unwrap();
                assert_eq!(response.status(), hyper::StatusCode::BAD_REQUEST);
            }
            let emitted = drain_events(&mut events);
            assert!(emitted.iter().any(|event| matches!(event,
                ChatEvent::Ack { client_request_id, accepted: false, result: Some(result) }
                    if client_request_id == &request_id && result["error"] == crate::chat::worktree_lifecycle::TASK_SCOPE_REFUSAL
            )));
            assert!(!emitted.iter().any(|event| matches!(
                event,
                ChatEvent::MessageAdded { .. }
                    | ChatEvent::ThreadUpdated { .. }
                    | ChatEvent::RuntimeUpdated { .. }
            )));
            let session = session_arc.lock().await;
            assert_eq!(
                serde_json::to_value(&session.thread).unwrap(),
                thread_before
            );
            assert_eq!(
                serde_json::to_value(&session.runtime).unwrap(),
                runtime_before
            );
            assert_eq!(
                serde_json::to_value(&session.messages).unwrap(),
                history_before
            );
            assert_eq!(session.trajectory_version, version_before);
            drop(session);
            assert_eq!(
                serde_json::to_value(service.load_registry().await.unwrap()).unwrap(),
                registry_before
            );
            assert_eq!(
                std::fs::read_to_string(managed.root.join("wip.txt")).unwrap(),
                "mutable WIP\n"
            );
        }
        let mut ordinary = ThreadParams::default();
        ordinary.id = "ordinary-no-grant".into();
        assert!(resolve_worktree_setparams_update(
            app.clone(),
            &ordinary.id,
            &ordinary,
            &json!({"worktree_id":managed.id})
        )
        .await
        .is_err());
        assert_eq!(
            serde_json::to_value(service.load_registry().await.unwrap()).unwrap(),
            registry_before
        );
        session_arc.lock().await.thread.worktree = None;
        start_generation(app.clone(), session_arc.clone()).await;
        assert_eq!(
            serde_json::to_value(service.load_registry().await.unwrap()).unwrap(),
            registry_before
        );
        assert_eq!(
            std::fs::read_to_string(managed.root.join("wip.txt")).unwrap(),
            "mutable WIP\n"
        );
        let session = session_arc.lock().await;
        assert_eq!(session.runtime.state, SessionState::Error);
        assert!(session
            .runtime
            .error
            .as_deref()
            .unwrap()
            .contains("accepted checkout is missing"));
        assert_eq!(session.turn_depth, 0);
        assert!(session.command_queue.is_empty());
        drop(session);
        crate::tasks::admission::end(&chat_id).await;
    }

    #[tokio::test]
    async fn queued_send_waits_for_the_running_turn_without_cancelling_or_merging() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        async fn request_body(socket: &mut tokio::net::TcpStream) -> serde_json::Value {
            let mut bytes = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let count = socket.read(&mut chunk).await.unwrap();
                assert_ne!(count, 0, "provider request ended before body");
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&bytes[..end]).unwrap();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        return serde_json::from_slice(&bytes[end + 4..end + 4 + length]).unwrap();
                    }
                }
            }
        }
        async fn respond(socket: &mut tokio::net::TcpStream, text: &str) {
            let body = format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":null}}]}}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        struct OwnedTasks(Vec<tokio::task::AbortHandle>);
        impl Drop for OwnedTasks {
            fn drop(&mut self) {
                for task in &self.0 {
                    task.abort();
                }
            }
        }
        let mut tasks = OwnedTasks(Vec::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (second_tx, second_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            first_tx.send(request_body(&mut first).await).unwrap();
            release_rx.await.unwrap();
            respond(&mut first, "done").await;
            let (mut second, _) = listener.accept().await.unwrap();
            let body = request_body(&mut second).await;
            respond(&mut second, "second done").await;
            second_tx.send(body).unwrap();
        });
        tasks.0.push(server.abort_handle());
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::client_state::refresh::publish_current_modes_for_test(&gcx).await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let model_id = "test/queued-turn";
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            model_id.into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: model_id.into(),
                    name: "queued-turn".into(),
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                    tokenizer: "fake".into(),
                    n_ctx: 8192,
                    ..Default::default()
                },
                supports_tools: false,
                supports_temperature: false,
                ..Default::default()
            }),
        );
        caps.defaults.chat_default_model = model_id.into();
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
        let mut session = ChatSession::new("queued-turn-handler".into());
        session.thread.model = model_id.into();
        session.thread.mode = "ask".into();
        session.thread.include_project_info = false;
        session.add_message(crate::chat::prompts::base_system_message());
        session.add_message(ChatMessage {
            message_id: "original".into(),
            role: "user".into(),
            content: ChatContent::SimpleText("first".into()),
            ..Default::default()
        });
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert("queued-turn-handler".into(), session_arc.clone());
        let generation = tokio::spawn(start_generation(app.clone(), session_arc.clone()));
        tasks.0.push(generation.abort_handle());
        let initial = tokio::time::timeout(QUEUE_TEST_TIMEOUT, first_rx)
            .await
            .expect("initial request not received")
            .unwrap();
        assert!(initial["messages"].to_string().contains("first"));
        crate::chat::enqueue_live_test_send(
            &app,
            &session_arc,
            crate::chat::queued_user_message(
                "queued",
                json!({"content": "second", "context_files": [
                    {"file_name":"context.rs","file_content":"retained context","line1":1,"line2":1}
                ]}),
            ),
        )
        .await;
        {
            let session = session_arc.lock().await;
            assert!(session.turn_depth > 0);
            assert!(
                !session.abort_flag.load(Ordering::SeqCst),
                "a queued Send must not cancel the running turn"
            );
            assert_eq!(session.command_queue.len(), 1);
        }
        let running = session_arc.lock().await.queue_processor_running.clone();
        let mut events = session_arc.lock().await.subscribe();
        running.store(true, Ordering::SeqCst);
        let processor = tokio::spawn(process_command_queue(app, session_arc.clone(), running));
        tasks.0.push(processor.abort_handle());
        release_tx.send(()).unwrap();
        let second = tokio::time::timeout(QUEUE_TEST_TIMEOUT, second_rx)
            .await
            .expect("queued Send never reached the provider")
            .unwrap();
        let users: Vec<_> = second["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && !message["content"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("## Tool availability\n"))
            })
            .collect();
        let send_acks: Vec<_> = drain_events(&mut events)
            .into_iter()
            .filter(|event| matches!(event, ChatEvent::Ack { client_request_id, .. } if client_request_id == "queued"))
            .collect();
        assert_eq!(
            users.len(),
            3,
            "queued Send did not reach the provider: {second}; Send acknowledgements: {send_acks:?}"
        );
        assert!(second["messages"]
            .as_array()
            .unwrap()
            .starts_with(initial["messages"].as_array().unwrap()));
        assert!(users[0]["content"].to_string().contains("first"));
        assert!(users[1]["content"].to_string().contains("retained context"));
        assert!(users[2]["content"].to_string().contains("second"));
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, generation)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, server)
            .await
            .unwrap()
            .unwrap();
        {
            let session = session_arc.lock().await;
            let roles: Vec<_> = session.messages.iter().map(|m| m.role.as_str()).collect();
            let first_user = roles.iter().position(|role| *role == "user").unwrap();
            let assistant = roles.iter().position(|role| *role == "assistant").unwrap();
            let second_user = roles.iter().rposition(|role| *role == "user").unwrap();
            assert!(first_user < assistant && assistant < second_user);
            let context_index = session
                .messages
                .iter()
                .position(|message| message.tool_call_id == "manual_memory_enrichment")
                .expect("manual context preserved");
            assert_eq!(
                context_index + 1,
                second_user,
                "context must precede its own user message"
            );
        }
        close_processor(&session_arc, processor).await;
    }

    #[tokio::test]
    async fn queued_browser_pending_holds_only_ordinary_user_messages() {
        let mut session = ChatSession::new("browser-fifo".into());
        session.pending_browser_message = Some(PendingBrowserMessage {
            pending_message_id: "pending".into(),
            content: json!("second"),
            attachments: vec![],
            client_message_id: None,
            context_files: vec![],
            suppress_auto_enrichment: false,
            skill_activation: None,
        });
        session
            .command_queue
            .push_back(crate::chat::queued_user_message(
                "third",
                json!({"content":"third"}),
            ));
        let session_arc = Arc::new(AMutex::new(session));
        let selected = select_next_command(&session_arc).await.unwrap();
        assert!(
            selected.command.is_none(),
            "ordinary user bypassed pending browser decision"
        );
        assert!(selected.waiter.is_some());
        for command in [
            serde_json::from_value(
                json!({"client_request_id":"abort", "type":"abort", "priority":false}),
            )
            .unwrap(),
            crate::chat::queued_user_message(
                "priority",
                json!({"content":"priority", "priority":true}),
            ),
        ] {
            let expected = command.client_request_id.clone();
            session_arc.lock().await.command_queue.push_back(command);
            assert_eq!(
                select_next_command(&session_arc)
                    .await
                    .unwrap()
                    .command
                    .unwrap()
                    .client_request_id,
                expected
            );
            assert_eq!(
                session_arc.lock().await.command_queue[0].client_request_id,
                "third"
            );
        }
        session_arc.lock().await.pending_browser_message = None;
        assert_eq!(
            select_next_command(&session_arc)
                .await
                .unwrap()
                .command
                .unwrap()
                .client_request_id,
            "third"
        );
    }

    #[tokio::test]
    async fn cancelling_a_queued_send_drops_its_pin_and_reports_cancellation() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let mut session = ChatSession::new("queued-cancel".into());
        session.add_message(ChatMessage::new("user".into(), "first".into()));
        session.start_stream().unwrap();
        crate::chat::enqueue_test_send(
            &mut session,
            crate::chat::queued_user_message("cancelled", json!({"content": "second"})),
        );
        let mut events = session.subscribe();
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert("queued-cancel".into(), session_arc.clone());
        let response = super::super::handlers::handle_v1_chat_cancel_queued(
            axum::extract::State(app),
            axum::extract::Path(("queued-cancel".into(), "cancelled".into())),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let session = session_arc.lock().await;
        assert!(session.command_queue.is_empty());
        assert!(!session.has_queued_settings_pin("cancelled"));
        assert!(
            !session.abort_flag.load(Ordering::SeqCst),
            "cancelling a queued Send does not stop the running turn"
        );
        assert_eq!(session.messages.len(), 1);
        let projection = session.submission_projections();
        assert_eq!(projection.len(), 1);
        assert_eq!(
            projection[0].state,
            refact_chat_api::SubmissionState::Cancelled
        );
        let mut cancelled = false;
        while let Ok(raw) = events.try_recv() {
            let event: serde_json::Value = serde_json::from_str(&raw).unwrap();
            cancelled |=
                event["type"] == "send_event" && event["event"]["kind"] == "submission_cancelled";
        }
        assert!(cancelled);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn hook_denied_send_ignores_title_changes_but_checks_its_quarantined_batch() {
        for remove_context in [false, true] {
            let dir = crate::test_paths::tempdir();
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                dir.path().join("cache"),
                dir.path().join("config"),
            )
            .await;
            std::fs::create_dir_all(&gcx.config_dir).unwrap();
            let marker = dir.path().join("hook-ran");
            std::fs::write(gcx.config_dir.join("hooks.yaml"), format!("hooks:\n  UserPromptSubmit:\n    - hooks:\n        - type: command\n          command: \"cat >/dev/null; touch {}; echo denied >&2; exit 2\"\n", marker.display())).unwrap();
            let app = AppState::from_gcx(gcx).await;
            let session_arc = Arc::new(AMutex::new(ChatSession::new("hook-denied-send".into())));
            session_arc.lock().await.add_message(ChatMessage {
                message_id: "original".into(),
                role: "user".into(),
                content: ChatContent::SimpleText("first".into()),
                ..Default::default()
            });
            app.chat
                .sessions
                .write()
                .await
                .insert("hook-denied-send".into(), session_arc.clone());
            crate::chat::enqueue_live_test_send(
                &app,
                &session_arc,
                crate::chat::queued_user_message(
                    "denied",
                    json!({"content": "denied text", "context_files": [
                        {"file_name":"hook-context.rs","file_content":"hook context","line1":1,"line2":1}
                    ]}),
                ),
            )
            .await;
            let request = select_next_command(&session_arc)
                .await
                .unwrap()
                .command
                .unwrap();
            let barrier =
                crate::ext::hooks_runner::prompt_hook_launch_fixture::Barrier::install_matching(
                    "hook-denied-send",
                    None,
                );
            let gcx = app.gcx.clone();
            *gcx.privacy_settings.write().unwrap() = Arc::new(Default::default());
            let _reload = gcx.privacy_policy_io.lock().await;
            let handle = command_handlers::handle_queue_command(app, session_arc.clone(), request);
            tokio::pin!(handle);
            tokio::select! {
                entered = tokio::time::timeout(std::time::Duration::from_secs(5), barrier.entered()) => {
                    entered.expect("hook must reach its launch barrier");
                    assert_eq!(barrier.counts(), (0, 0), "hook should not have launched yet");
                    assert!(!marker.exists());
                    let mut session = session_arc.lock().await;
                    if remove_context {
                        let context = session.messages.iter().find(|message| {
                            matches!(message.content, ChatContent::ContextFiles(_))
                        }).expect("context must already be appended");
                        assert!(refact_core::chat_types::is_never_model_visible(context));
                        let id = context.message_id.clone();
                        assert!(session.remove_message(&id).is_some());
                    } else {
                        session.set_title("Updated while preparing the hook".into(), false);
                    }
                }
                _ = &mut handle => panic!("send completed before reaching the hook launch barrier"),
            }
            barrier.release();
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut handle)
                .await
                .unwrap();
            let expected_launches = usize::from(!remove_context);
            assert_eq!(barrier.counts(), (expected_launches, expected_launches));
            assert_eq!(marker.is_file(), !remove_context);
            let session = session_arc.lock().await;
            let denied = session
                .messages
                .iter()
                .find(|m| m.content.content_text_only() == "denied text")
                .unwrap();
            assert_eq!(denied.role, "user");
            assert!(refact_core::chat_types::is_never_model_visible(denied));
            assert_eq!(
                session.messages.iter().filter(|m| m.role == "user").count(),
                2
            );
            let failure = session
                .messages
                .last()
                .expect("failed Send records a diagnostic");
            assert_eq!(failure.role, "error");
            let detail = failure.content.content_text_only();
            if remove_context {
                assert_eq!(
                    detail,
                    format!(
                        "Could not verify prompt hooks: {}",
                        crate::ext::hooks_runner::STALE_PROMPT_HOOK_SCOPE,
                    )
                );
            } else {
                assert!(detail.starts_with("Message blocked by hook:"), "{detail}");
                assert!(
                    !detail.contains(crate::ext::hooks_runner::STALE_PROMPT_HOOK_SCOPE),
                    "{detail}"
                );
            }
            assert!(!session.submission_projections().iter().any(|submission| {
                submission.request_id == "denied"
                    && submission.state == refact_chat_api::SubmissionState::Rejected
            }));
            assert!(session.draft_message.is_none());
        }
    }

    async fn prompt_hook_send_fixture(
        dir: &Path,
        chat_id: &str,
        hook: Option<String>,
        project: Option<std::path::PathBuf>,
    ) -> (
        AppState,
        Arc<AMutex<ChatSession>>,
        tokio_util::task::AbortOnDropHandle<()>,
    ) {
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.join("cache"),
            dir.join("config"),
        )
        .await;
        std::fs::create_dir_all(&gcx.config_dir).unwrap();
        if let Some(command) = hook {
            let hooks = json!({"type": "command", "command": command});
            let body = json!({"hooks": {"UserPromptSubmit": [{"hooks": [hooks]}]}});
            std::fs::write(gcx.config_dir.join("hooks.yaml"), body.to_string()).unwrap();
        }
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
        for root in std::iter::once(&workspace).chain(project.as_ref()) {
            let root = dunce::canonicalize(root).unwrap();
            crate::yaml_configs::customization_registry::tests::commit_project_registry(
                &gcx, &root,
            )
            .await;
        }
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let app = AppState::from_gcx(gcx).await;
        let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = provider.local_addr().unwrap();
        let provider = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut socket, _)) = provider.accept().await {
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 65536];
                    let _ = socket.read(&mut buffer).await;
                    let body = concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},",
                        "\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},",
                        "\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        }));
        let model_id = "test/prompt-hook-send";
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            model_id.into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: model_id.into(),
                    name: "prompt-hook-send".into(),
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                    tokenizer: "fake".into(),
                    n_ctx: 8192,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        caps.defaults.chat_default_model = model_id.into();
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
        let mut session = ChatSession::new(chat_id.into());
        session.thread.model = model_id.into();
        session.thread.mode = "ask".into();
        session.thread.include_project_info = false;
        session.work_project_root = project;
        session.add_message(crate::chat::prompts::base_system_message());
        let session_arc = Arc::new(AMutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session_arc.clone());
        crate::chat::enqueue_live_test_send(
            &app,
            &session_arc,
            CommandRequest {
                author: None,
                native_approval_guard: None,
                supervision_guard: None,
                client_request_id: format!("{chat_id}-send"),
                priority: false,
                command: user_message_command("hello", None),
            },
        )
        .await;
        (app, session_arc, provider)
    }

    async fn start_prompt_hook_send(
        app: &AppState,
        session_arc: &Arc<AMutex<ChatSession>>,
    ) -> tokio::task::JoinHandle<()> {
        let running = session_arc.lock().await.queue_processor_running.clone();
        running.store(true, Ordering::SeqCst);
        tokio::spawn(process_command_queue(
            app.clone(),
            session_arc.clone(),
            running,
        ))
    }

    /// Errors and answers once the queued Send has either failed or been answered.
    async fn prompt_hook_send_outcome(
        session_arc: &Arc<AMutex<ChatSession>>,
    ) -> (Vec<String>, usize) {
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            loop {
                {
                    let session = session_arc.lock().await;
                    let errors: Vec<_> = session
                        .messages
                        .iter()
                        .filter(|m| m.role == "error")
                        .map(|m| m.content.content_text_only())
                        .collect();
                    let answers = session
                        .messages
                        .iter()
                        .filter(|m| m.role == "assistant")
                        .count();
                    if session.command_queue.is_empty() && (answers > 0 || !errors.is_empty()) {
                        return (errors, answers);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the Send neither failed nor was answered")
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn hookless_send_dispatches_after_its_project_leaves_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let removed = dunce::canonicalize(dir.path()).unwrap().join("removed");
        std::fs::create_dir(&removed).unwrap();
        let (app, session_arc, _provider) =
            prompt_hook_send_fixture(dir.path(), "hookless-send", None, Some(removed)).await;
        assert!(app.gcx.hooks_config.enabled);
        let handle = start_prompt_hook_send(&app, &session_arc).await;
        let (errors, answers) = prompt_hook_send_outcome(&session_arc).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(answers, 1);
        close_processor(&session_arc, handle).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn allowed_prompt_hook_waits_for_a_busy_session_and_dispatches() {
        use crate::ext::hooks_runner::prompt_hook_launch_fixture::Barrier;

        let dir = crate::test_paths::tempdir();
        let marker = dir.path().join("hook-ran");
        let hook = format!("cat >/dev/null; touch '{}'", marker.display());
        let chat_id = "busy-session-hook-send";
        let (app, session_arc, _provider) =
            prompt_hook_send_fixture(dir.path(), chat_id, Some(hook), None).await;
        let barrier = Barrier::install_matching(chat_id, None);
        let handle = start_prompt_hook_send(&app, &session_arc).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), barrier.entered())
            .await
            .expect("hook must reach its launch barrier");
        // Hold the session until the launch is observed waiting for it, then let it go.
        let held = session_arc.lock().await;
        barrier.release();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            barrier.authority_waiting(),
        )
        .await
        .expect("the launch must wait for the busy session");
        assert!(!marker.exists());
        drop(held);
        let (errors, answers) = prompt_hook_send_outcome(&session_arc).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert!(marker.exists());
        assert_eq!(answers, 1);
        drop(barrier);
        close_processor(&session_arc, handle).await;
    }

    #[tokio::test]
    async fn sequential_sends_keep_their_client_message_ids_during_caps_publication() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::client_state::refresh::publish_current_modes_for_test(&gcx).await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
        let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = provider.local_addr().unwrap();
        let _provider = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = provider.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 65536];
                    let _ = socket.read(&mut buffer).await;
                    let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        }));
        let model_id = "test/sequential-sends";
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            model_id.into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: model_id.into(),
                    name: "sequential-sends".into(),
                    endpoint: format!("http://{address}/v1/chat/completions"),
                    wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                    tokenizer: "fake".into(),
                    n_ctx: 8192,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        caps.defaults.chat_default_model = model_id.into();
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
        let mut initial = ChatSession::new("ordinary-client-message-ids".to_string());
        initial.thread.model = model_id.into();
        initial.thread.mode = "ask".into();
        initial.thread.include_project_info = false;
        initial.add_message(crate::chat::prompts::base_system_message());
        let session_arc = Arc::new(AMutex::new(initial));
        app.chat
            .sessions
            .write()
            .await
            .insert("ordinary-client-message-ids".into(), session_arc.clone());
        {
            let mut session = session_arc.lock().await;
            session.runtime.recovery = Some(
                serde_json::from_value(json!({
                    "operation_id": "prior-operation", "run_id": "prior-run", "revision": 1,
                    "state": "waiting", "policy": refact_core::recovery::RecoveryPolicy::default(),
                    "policy_source": "thread", "manual": false, "retries_used": 0,
                    "latest_error": {"category": "Timeout", "title": "Timed out",
                        "explanation": "Provider timed out", "suggested_action": "Retry",
                        "is_retryable": true, "raw_error": "previous timeout"},
                    "next_retry_at_ms": 123, "deadline_at_ms": 456,
                    "terminal_reason": null, "attempts": []
                }))
                .unwrap(),
            );
        }
        for (id, client_id) in [
            ("ordinary-first", "optimistic-1"),
            ("ordinary-second", "optimistic-2"),
        ] {
            crate::chat::enqueue_live_test_send(
                &app,
                &session_arc,
                CommandRequest {
                    author: None,
                    native_approval_guard: None,
                    supervision_guard: None,
                    client_request_id: id.to_string(),
                    priority: false,
                    command: user_message_command("same content", Some(client_id)),
                },
            )
            .await;
        }
        let processor_running = session_arc.lock().await.queue_processor_running.clone();
        let mut events = session_arc.lock().await.subscribe();
        let caps_state = app.gcx.caps_state.clone();
        let _publication = caps_state.write().await;
        processor_running.store(true, Ordering::SeqCst);
        let handle = tokio::spawn(process_command_queue(
            app,
            session_arc.clone(),
            processor_running,
        ));

        tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            loop {
                {
                    let session = session_arc.lock().await;
                    if session
                        .messages
                        .iter()
                        .filter(|m| m.role == "assistant")
                        .count()
                        == 2
                        && session.command_queue.is_empty()
                    {
                        return;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both Sends were not answered");

        {
            let session = session_arc.lock().await;
            let archived = session.messages.iter().find(|m| m.role == "error").unwrap();
            assert_eq!(archived.content.content_text_only(), "previous timeout");
            assert_eq!(archived.extra["recovery_record"]["state"], "cancelled");
            assert_eq!(
                archived.extra["recovery_record"]["terminal_reason"],
                "superseded"
            );
            assert_eq!(
                session
                    .messages
                    .iter()
                    .filter(|m| m.role == "assistant")
                    .count(),
                2,
                "each admitted Send gets its own model request"
            );
            let messages = session
                .messages
                .iter()
                .filter(|message| message.role == "user")
                .collect::<Vec<_>>();
            assert_eq!(
                messages.len(),
                2,
                "Send events: {:?}",
                drain_events(&mut events)
            );
            assert_eq!(
                messages[0].extra.get(CLIENT_MESSAGE_ID_EXTRA_KEY),
                Some(&json!("optimistic-1"))
            );
            assert_eq!(
                messages[1].extra.get(CLIENT_MESSAGE_ID_EXTRA_KEY),
                Some(&json!("optimistic-2"))
            );
            assert_ne!(messages[0].message_id, messages[1].message_id);
            assert!(uuid::Uuid::parse_str(&messages[0].message_id).is_ok());
            assert!(uuid::Uuid::parse_str(&messages[1].message_id).is_ok());
        }
        close_processor(&session_arc, handle).await;
    }

    #[tokio::test]
    async fn promoted_multimodal_send_is_selected_first_and_appended_unchanged() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new(
            "priority-multimodal".to_string(),
        )));
        app.chat
            .sessions
            .write()
            .await
            .insert("priority-multimodal".into(), session_arc.clone());
        let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIW2Nk+M/wHwAF/gL+3MxZ5wAAAABJRU5ErkJggg==";
        for (id, content) in [
            ("ordinary", json!("ordinary")),
            (
                "multimodal-user",
                json!([
                    {"type": "text", "text": "describe this"},
                    {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{image_data}")}}
                ]),
            ),
        ] {
            crate::chat::enqueue_live_test_send(
                &app,
                &session_arc,
                crate::chat::queued_user_message(id, json!({"content": content})),
            )
            .await;
        }
        assert!(session_arc
            .lock()
            .await
            .reprioritize_queued_command("multimodal-user", true));
        let request = select_next_command(&session_arc)
            .await
            .unwrap()
            .command
            .unwrap();
        assert_eq!(request.client_request_id, "multimodal-user");
        assert!(session_arc
            .lock()
            .await
            .settings
            .lock()
            .unwrap()
            .preparing_pin("multimodal-user")
            .is_some());
        let ChatCommand::UserMessage {
            content, ..
        } = request.command
        else {
            panic!("expected the queued Send");
        };
        let context = command_handlers::QueueCommandContext::for_test(
            app,
            session_arc.clone(),
            "multimodal-user",
        );
        let prepared = command_handlers::prepare_user_message_for_test(&context, content).await;
        assert!(command_handlers::add_user_messages_for_test(&context, prepared).await);
        let session = session_arc.lock().await;
        let user_message = session
            .messages
            .iter()
            .find(|message| message.role == "user")
            .expect("promoted user message");
        let ChatContent::Multimodal(elements) = &user_message.content else {
            panic!("expected multimodal user message");
        };
        assert_eq!(elements[0].m_type, "text");
        assert_eq!(elements[0].m_content, "describe this");
        assert_eq!(elements[1].m_type, "image/png");
        assert_eq!(elements[1].m_content, image_data);
        assert_eq!(session.command_queue.len(), 1);
        assert_eq!(session.command_queue[0].client_request_id, "ordinary");
    }

    #[test]
    fn test_model_switch_clears_previous_response_id() {
        let mut thread = ThreadParams::default();
        thread.model = "openai/gpt-4".into();
        thread.previous_response_id = Some("resp_abc123".to_string());

        let patch = json!({"model": "anthropic/claude-3"});
        let (changed, _) = apply_setparams_patch(&mut thread, &patch);

        assert!(changed);
        assert_eq!(thread.model, "anthropic/claude-3");
        assert_eq!(
            thread.previous_response_id, None,
            "previous_response_id must be cleared on model switch"
        );
    }

    #[test]
    fn test_same_model_preserves_previous_response_id() {
        let mut thread = ThreadParams::default();
        thread.model = "openai/gpt-4".into();
        thread.previous_response_id = Some("resp_abc123".to_string());

        let patch = json!({"model": "openai/gpt-4"});
        let (changed, _) = apply_setparams_patch(&mut thread, &patch);

        assert!(!changed);
        assert_eq!(
            thread.previous_response_id,
            Some("resp_abc123".to_string()),
            "previous_response_id should be preserved when model doesn't change"
        );
    }

    fn make_plan_message(content: &str) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "plan".to_string(),
            json!({
                "mode": "agent",
                "version": 1,
                "created_at_ms": 123,
                "supersedes": null,
            }),
        );
        ChatMessage {
            message_id: Uuid::new_v4().to_string(),
            role: "plan".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            preserve: Some(true),
            extra,
            ..Default::default()
        }
    }

    fn make_plan_delta_event(content: &str, seq: u32) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "event".to_string(),
            json!({
                "subkind": "plan_delta",
                "source": "tool.set_plan",
                "payload": {"seq": seq},
            }),
        );
        ChatMessage {
            message_id: Uuid::new_v4().to_string(),
            role: "event".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            extra,
            ..Default::default()
        }
    }

    fn make_goal_message(content: &str) -> ChatMessage {
        crate::chat::internal_roles::goal("agent", 1, content, None, true, GoalBudget::default())
    }

    fn make_goal_event(content: &str, subkind: &str) -> ChatMessage {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "event".to_string(),
            json!({
                "subkind": subkind,
                "source": "goal.test",
                "payload": {"seq": 1},
            }),
        );
        ChatMessage {
            message_id: Uuid::new_v4().to_string(),
            role: "event".to_string(),
            content: ChatContent::SimpleText(content.to_string()),
            extra,
            ..Default::default()
        }
    }

    fn drain_events(rx: &mut tokio::sync::broadcast::Receiver<Arc<String>>) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        while let Ok(json) = rx.try_recv() {
            let envelope: EventEnvelope = serde_json::from_str(&json).unwrap();
            events.push(envelope.event);
        }
        events
    }

    fn answer_question_set(tool_call_id: &str) -> PendingQuestionSet {
        PendingQuestionSet {
            tool_call_id: tool_call_id.to_string(),
            questions: vec![PendingQuestion {
                id: "proceed".into(),
                question_type: "yes_no".into(),
                text: "Proceed?".into(),
                options: None,
            }],
            asked_at_ms: 1,
            status: PendingQuestionStatus::Pending,
            answers: Vec::new(),
            resolution_id: None,
            response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
            response: None,
            turn_client: None,
        }
    }

    #[test]
    fn answer_questions_generation_trigger_releases_queue_on_invalid_answer() {
        let mut session = ChatSession::new("answer-release".to_string());
        session
            .register_pending_questions(answer_question_set("ask-release"))
            .unwrap();
        session.set_runtime_state(SessionState::Generating, None);
        let mut rx = session.subscribe();

        reject_question_answers(
            &mut session,
            "req-invalid",
            "invalid answer for question id: proceed".to_string(),
        );

        assert_eq!(session.runtime.state, SessionState::WaitingUserInput);
        assert!(session.runtime.error.is_none());
        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|event| matches!(
            event,
            ChatEvent::Ack {
                client_request_id,
                accepted: false,
                result: Some(result),
            } if client_request_id == "req-invalid"
                && result["error"].as_str().is_some_and(|error| error.contains("invalid answer"))
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ChatEvent::RuntimeUpdated {
                state: SessionState::WaitingUserInput,
                ..
            }
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            ChatEvent::RuntimeUpdated {
                state: SessionState::Generating,
                ..
            }
        )));
        assert!(!matches!(session.runtime.state, SessionState::Generating));
    }

    #[test]
    fn answer_questions_save_failure_rolls_back_and_emits_snapshot_with_pending_set() {
        let mut session = ChatSession::new("answer-save-failure".to_string());
        session
            .register_pending_questions(answer_question_set("ask-save"))
            .unwrap();
        session
            .answer_pending_questions(
                "ask-save",
                vec![QuestionAnswer {
                    id: "proceed".into(),
                    answer: serde_json::json!(true),
                }],
                "req-save".into(),
            )
            .unwrap();
        let staged = user_message_with_client_message_id(
            ChatContent::SimpleText("answer".into()),
            Some("req-save".to_string()),
            None,
        );
        let staged_id = staged.message_id.clone();
        session.add_message(staged);
        session.set_runtime_state(SessionState::Generating, None);
        let mut rx = session.subscribe();

        let rolled_back =
            session.rollback_answered_questions("ask-save", "req-save", Some(&staged_id));
        assert!(rolled_back);
        release_answer_questions_failure(
            &mut session,
            "req-save",
            "failed to persist question answers: disk full".to_string(),
            rolled_back,
        );

        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, "error");
        assert_eq!(
            session.messages[0].content.content_text_only(),
            "failed to persist question answers: disk full"
        );
        assert!(session.runtime.recovery.is_none());
        assert!(!session.messages[0]
            .extra
            .contains_key("recovery_operation_id"));
        assert_eq!(session.runtime.state, SessionState::Error);
        let events = drain_events(&mut rx);
        assert!(!events
            .iter()
            .any(|event| matches!(event, ChatEvent::RecoveryUpdated { .. })));
        assert!(events.iter().any(|event| matches!(
            event,
            ChatEvent::Ack {
                client_request_id,
                accepted: false,
                ..
            } if client_request_id == "req-save"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ChatEvent::Snapshot {
                pending_questions,
                messages,
                ..
            } if messages.len() == 1 && messages[0].role == "error"
                && pending_questions
                    .iter()
                    .all(|set| set.status == PendingQuestionStatus::Pending)
        )));
    }

    #[test]
    fn answer_questions_conflict_preserves_new_pending_question() {
        let mut session = ChatSession::new("answer-conflict".to_string());
        session
            .register_pending_questions(answer_question_set("old"))
            .unwrap();
        session
            .answer_pending_questions(
                "old",
                vec![QuestionAnswer {
                    id: "proceed".into(),
                    answer: json!(true),
                }],
                "first-answer".into(),
            )
            .unwrap();
        session
            .register_pending_questions(answer_question_set("current"))
            .unwrap();
        session.set_runtime_state(SessionState::Generating, None);
        let mut rx = session.subscribe();
        let before = session.pending_questions.clone();
        let error = session
            .answer_pending_questions(
                "old",
                vec![QuestionAnswer {
                    id: "proceed".into(),
                    answer: json!(false),
                }],
                "second-answer".into(),
            )
            .unwrap_err();

        reject_question_answers(&mut session, "second-answer", error);

        assert_eq!(session.pending_questions, before);
        assert_eq!(session.runtime.state, SessionState::WaitingUserInput);
        assert!(session.runtime.error.is_none());
        let events = drain_events(&mut rx);
        assert!(events.iter().any(|event| matches!(event,
            ChatEvent::Ack { client_request_id, accepted: false, .. }
                if client_request_id == "second-answer"
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            ChatEvent::RuntimeUpdated {
                state: SessionState::Error,
                ..
            }
        )));
    }

    #[test]
    fn answer_questions_rejection_preserves_paused_runtime() {
        let mut session = ChatSession::new("answer-paused-rejection".to_string());
        session.set_runtime_state(SessionState::Paused, None);
        let mut rx = session.subscribe();

        reject_question_answers(&mut session, "stale", "unknown question".into());

        assert_eq!(session.runtime.state, SessionState::Paused);
        assert!(session.runtime.error.is_none());
        assert!(!drain_events(&mut rx).iter().any(|event| matches!(
            event,
            ChatEvent::RuntimeUpdated {
                state: SessionState::Error,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn abort_command_cancels_pending_browser_message() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let session_arc = Arc::new(AMutex::new(ChatSession::new("browser-abort".into())));
        let processor_running = {
            let mut session = session_arc.lock().await;
            session.pending_browser_message = Some(PendingBrowserMessage {
                pending_message_id: "pending-browser".into(),
                content: json!("message waiting for browser context"),
                attachments: vec![],
                client_message_id: None,
                context_files: vec![],
                suppress_auto_enrichment: false,
                skill_activation: None,
            });
            session.set_runtime_state(SessionState::WaitingUserInput, None);
            session
                .command_queue
                .push_back(abort_request("browser-stop"));
            session.queue_processor_running.clone()
        };
        processor_running.store(true, Ordering::SeqCst);
        let handle = tokio::spawn(process_command_queue(
            app,
            session_arc.clone(),
            processor_running,
        ));
        tokio::time::timeout(QUEUE_TEST_TIMEOUT, async {
            loop {
                if session_arc.lock().await.pending_browser_message.is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("abort did not cancel pending browser message");
        assert_eq!(session_arc.lock().await.runtime.state, SessionState::Idle);
        close_processor(&session_arc, handle).await;
    }

    #[test]
    fn answer_questions_retry_after_rollback_adds_single_message_and_answer() {
        let mut session = ChatSession::new("answer-retry".to_string());
        session
            .register_pending_questions(answer_question_set("ask-retry"))
            .unwrap();
        let answers = vec![QuestionAnswer {
            id: "proceed".into(),
            answer: serde_json::json!(true),
        }];
        session
            .answer_pending_questions("ask-retry", answers.clone(), "req-1".into())
            .unwrap();
        let staged = user_message_with_client_message_id(
            ChatContent::SimpleText(answer_questions_content("ask-retry", &answers)),
            Some("req-1".to_string()),
            None,
        );
        let staged_id = staged.message_id.clone();
        session.add_message(staged);
        assert!(session.rollback_answered_questions("ask-retry", "req-1", Some(&staged_id)));

        assert!(session
            .answer_pending_questions("ask-retry", answers.clone(), "req-2".into())
            .unwrap());
        session.add_message(user_message_with_client_message_id(
            ChatContent::SimpleText(answer_questions_content("ask-retry", &answers)),
            Some("req-2".to_string()),
            None,
        ));

        assert_eq!(session.messages.len(), 1);
        assert_eq!(
            session.pending_questions[0].resolution_id.as_deref(),
            Some("req-2")
        );
        assert!(!session
            .answer_pending_questions("ask-retry", answers, "req-3".into())
            .unwrap());
        assert_eq!(session.messages.len(), 1);
    }

    #[test]
    fn answer_questions_failure_release_when_not_generating_reports_error_only() {
        let mut session = ChatSession::new("answer-paused".to_string());
        session
            .register_pending_questions(answer_question_set("ask-paused"))
            .unwrap();

        release_answer_questions_failure(
            &mut session,
            "req-paused",
            "unknown question tool_call_id".to_string(),
            false,
        );

        assert_eq!(session.runtime.state, SessionState::Idle);
        assert_eq!(
            session.pending_questions[0].status,
            PendingQuestionStatus::Pending
        );
    }

    #[test]
    fn stale_question_instance_rejects_before_answering_or_changing_runtime() {
        let mut session = ChatSession::new("instance-guard".into());
        let mut set = answer_question_set("ask-instance");
        set.asked_at_ms = 20;
        session.register_pending_questions(set).unwrap();
        let before = session.pending_questions.clone();
        let answer = vec![QuestionAnswer {
            id: "proceed".into(),
            answer: json!(true),
        }];
        assert!(session
            .answer_pending_questions_at("ask-instance", answer.clone(), "stale".into(), Some(19))
            .is_err());
        assert_eq!(session.pending_questions, before);
        assert!(session.messages.is_empty());
        assert!(session
            .answer_pending_questions_at("ask-instance", answer, "current".into(), Some(20))
            .unwrap());
    }

    #[test]
    fn goal_budget_set_goal_command_installs_snapshot_and_runtime() {
        let mut session = ChatSession::new("goal-command".to_string());
        let mut rx = session.subscribe();

        let result =
            handle_set_goal_command(&mut session, "Ship the pond".to_string(), None, None, None)
                .unwrap();

        assert_eq!(result, json!({"version": 1, "supersedes": null}));
        let goal = session.goal.as_ref().unwrap();
        assert_eq!(goal.content, "Ship the pond");
        assert!(goal.active);
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.budget, GoalBudget::default());
        assert!(session.messages[0].extra["goal"]["budget"]
            .get("max_turns")
            .is_none());
        assert_eq!(goal.progress.turns_used, 0);
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        assert!(drain_events(&mut rx).into_iter().any(|event| matches!(
            event,
            ChatEvent::RuntimeUpdated {
                goal_active: true,
                goal_status: Some(GoalStatus::Active),
                ..
            }
        )));
    }

    #[test]
    fn goal_budget_set_goal_command_installs_explicit_budget() {
        let mut session = ChatSession::new("goal-command".to_string());
        let budget = GoalBudget {
            supervised: false,
            max_turns: Some(3),
            max_minutes: Some(4),
            max_tokens: Some(5),
            max_cost_cents: None,
            cooldown_ms: 1_500,
            no_progress_token_threshold: 50,
            no_progress_turns: Some(6),
            explicit: false,
        };

        handle_set_goal_command(
            &mut session,
            "Ship the pond".to_string(),
            Some(budget.clone()),
            None,
            None,
        )
        .unwrap();

        let expected = GoalBudget {
            explicit: true,
            ..budget
        };
        assert_eq!(session.goal.as_ref().unwrap().budget, expected);
        assert_eq!(
            session.messages[0].extra["goal"]["budget"]["max_turns"],
            json!(3)
        );
        assert_eq!(
            session.messages[0].extra["goal"]["budget"]["explicit"],
            json!(true)
        );
    }

    #[test]
    fn goal_budget_set_goal_command_rejects_when_exists() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "First".to_string(), None, None, None).unwrap();

        let error = handle_set_goal_command(&mut session, "Second".to_string(), None, None, None)
            .unwrap_err();

        assert_eq!(error, "goal already exists; use update_goal");
        assert_eq!(session.goal.as_ref().unwrap().content, "First");
    }

    fn branched_session_with_copied_goal() -> ChatSession {
        let mut source = ChatSession::new("source-chat".to_string());
        handle_set_goal_command(&mut source, "Source goal".to_string(), None, None, None).unwrap();
        let mut copied = source.messages.clone();
        crate::chat::trajectory_ops::demote_goal_ownership_for_branch(&mut copied);
        let mut branch = ChatSession::new("branch-chat".to_string());
        branch.thread.parent_id = Some("source-chat".to_string());
        branch.thread.link_type = Some("branch".to_string());
        for message in copied {
            branch.add_message(message);
        }
        let goal = branch.goal.as_ref().unwrap();
        assert!(!goal.active);
        assert_eq!(goal.status, GoalStatus::Paused);
        branch
    }

    #[test]
    fn goal_control_resume_refuses_copied_goal_and_names_owner() {
        let mut session = branched_session_with_copied_goal();
        let ledger_len = session.goal_ledger.len();

        let error = handle_goal_control_command(&mut session, "resume".to_string()).unwrap_err();

        assert!(error.contains("does not own the goal"), "{error}");
        assert!(error.contains("source-chat"), "{error}");
        assert!(error.contains("set_goal"), "{error}");
        assert_eq!(
            validate_goal_control(&session, "resume").unwrap_err(),
            error
        );
        let goal = session.goal.as_ref().unwrap();
        assert!(!goal.active);
        assert_eq!(goal.status, GoalStatus::Paused);
        assert_eq!(session.goal_ledger.len(), ledger_len);
    }

    #[test]
    fn set_goal_replaces_copied_goal_with_fresh_owned_goal() {
        let mut session = branched_session_with_copied_goal();
        let copied_id = session
            .messages
            .iter()
            .find(|message| message.role == internal_roles::GOAL_ROLE)
            .unwrap()
            .message_id
            .clone();

        let result =
            handle_set_goal_command(&mut session, "Branch goal".to_string(), None, None, None)
                .unwrap();

        assert_eq!(result, json!({"version": 2, "supersedes": copied_id}));
        let goal = session.goal.as_ref().unwrap();
        assert_eq!(goal.content, "Branch goal");
        assert_eq!(goal.version, 2);
        assert!(goal.active);
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|message| message.role == internal_roles::GOAL_ROLE)
                .count(),
            2
        );
        assert!(session.goal_ledger.iter().any(|entry| matches!(
            &entry.op,
            refact_chat_api::GoalLedgerOp::Installed {
                version: 2,
                active: true,
                ..
            }
        )));
        let error = handle_set_goal_command(&mut session, "Again".to_string(), None, None, None)
            .unwrap_err();
        assert_eq!(error, "goal already exists; use update_goal");
    }

    #[test]
    fn a_cleared_goal_stays_gone_after_a_reload_and_leaves_nothing_to_the_next_one() {
        use refact_chat_api::GoalOwner;
        let mut session = ChatSession::new("goal-clear".to_string());
        assert!(validate_goal_control(&session, "clear").is_err());
        let budget = GoalBudget {
            supervised: true,
            max_turns: Some(7),
            ..Default::default()
        };
        handle_set_goal_command(&mut session, "Old".to_string(), Some(budget), None, None).unwrap();
        session.goal.as_mut().unwrap().progress.turns_used = 5;
        session.delivery_wake_sources.insert("goal");

        let own = session.goal.as_ref().unwrap().owner.clone();
        session.goal.as_mut().unwrap().owner = Some(GoalOwner::Task {
            id: "task".into(),
        });
        assert!(handle_goal_control_command(&mut session, "clear".into()).is_err());
        assert!(session.goal.is_some());
        session.goal.as_mut().unwrap().owner = own;

        let mut events = session.subscribe();
        handle_goal_control_command(&mut session, "clear".into()).unwrap();
        let projections: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|raw| serde_json::from_str::<serde_json::Value>(&raw).unwrap())
            .filter_map(|event| event.get("goal_projection").cloned())
            .collect();
        assert_eq!(projections.last(), Some(&json!({"goal": null})));
        assert!(session.goal.is_none() && !session.goal_active);
        assert!(session.goal_ledger.is_empty());
        assert!(!session.delivery_wake_sources.contains("goal"));
        assert!(super::super::goal_snapshot_from_messages(&session.messages, None).is_none());
        assert!(handle_goal_control_command(&mut session, "resume".into()).is_err());

        handle_set_goal_command(&mut session, "New".to_string(), None, None, None).unwrap();
        let goal = session.goal.as_ref().unwrap();
        assert_eq!((goal.active, goal.progress.turns_used), (true, 0));
        assert_eq!(goal.budget.max_turns, None);
        let reloaded = super::super::goal_snapshot_from_messages(&session.messages, None).unwrap();
        assert_eq!(reloaded.version, goal.version);
    }

    #[tokio::test]
    async fn a_goal_or_branch_command_that_fails_later_is_refused_to_its_sender() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let open = |id: &str| {
            let (app, id) = (app.clone(), id.to_owned());
            async move {
                let session = Arc::new(AMutex::new(ChatSession::new(id.clone())));
                let mut sessions = app.chat.sessions.write().await;
                sessions.insert(id, session.clone());
                session
            }
        };
        let session = open("refused-command").await;
        open("branch-source").await;
        handle_set_goal_command(
            &mut *session.lock().await,
            "Held".to_string(),
            None,
            None,
            None,
        )
        .unwrap();
        for (name, command) in [
            (
                "set_goal",
                ChatCommand::SetGoal {
                    content: "Again".into(),
                    budget: None,
                    criteria: None,
                    plan: None,
                },
            ),
            (
                "goal_control",
                ChatCommand::GoalControl {
                    action: "resume".into(),
                    work: None,
                },
            ),
            (
                "branch without a message",
                ChatCommand::BranchFromChat {
                    source_chat_id: "branch-source".into(),
                    up_to_message_id: "missing".into(),
                    member_owner: None,
                },
            ),
            (
                "branch without a chat",
                ChatCommand::BranchFromChat {
                    source_chat_id: "../elsewhere".into(),
                    up_to_message_id: "missing".into(),
                    member_owner: None,
                },
            ),
        ] {
            let mut events = session.lock().await.subscribe();
            let mut request = make_request(command);
            request.client_request_id = name.into();
            run_command_for_test(app.clone(), session.clone(), request).await;
            let refused: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                .map(|raw| serde_json::from_str::<serde_json::Value>(&raw).unwrap())
                .filter(|event| event["type"] == "ack" && event["client_request_id"] == name)
                .collect();
            assert_eq!(refused.len(), 1, "{name}");
            assert_eq!(refused[0]["accepted"], false, "{name}");
            assert!(refused[0]["result"]["error"].is_string(), "{name}");
        }
    }

    #[test]
    fn goal_budget_set_goal_budget_command_replaces_budget_and_projection() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();
        let budget = GoalBudget {
            supervised: false,
            max_turns: Some(2),
            max_minutes: None,
            max_tokens: Some(1_000),
            max_cost_cents: None,
            cooldown_ms: 2_000,
            no_progress_token_threshold: 25,
            no_progress_turns: None,
            explicit: false,
        };

        let result = handle_set_goal_budget_command(&mut session, budget.clone()).unwrap();

        let expected = GoalBudget {
            explicit: true,
            ..budget.without_hard_limits()
        };
        assert_eq!(result, json!({"budget": expected.clone()}));
        assert_eq!(session.goal.as_ref().unwrap().budget, expected);
        assert_eq!(session.messages[0].extra["goal"]["budget"], json!(expected));
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
    }

    #[test]
    fn goal_budget_set_goal_budget_legacy_quad_is_stamped_explicit() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();

        handle_set_goal_budget_command(&mut session, GoalBudget::legacy_default_hard_limits())
            .unwrap();

        let goal_meta = session.messages[0].extra.get_mut("goal").unwrap();
        assert_eq!(goal_meta["budget"]["explicit"], json!(true));
        goal_meta["status"] = json!(GoalStatus::BudgetExhausted);
        goal_meta["progress"] = json!(GoalProgress {
            turns_used: 10,
            ..Default::default()
        });

        let reloaded = ChatSession::new_with_trajectory(
            "goal-command".to_string(),
            session.messages.clone(),
            ThreadParams::default(),
            "2024-01-01T00:00:00Z".to_string(),
            None,
            Vec::new(),
            None,
        );

        let goal = reloaded.goal.expect("goal projection");
        assert_eq!(goal.budget.max_turns, None);
        assert_eq!(goal.budget.max_minutes, None);
        assert_eq!(goal.budget.max_tokens, None);
        assert_eq!(goal.budget.no_progress_turns, None);
        assert!(goal.budget.explicit);
        assert_eq!(goal.status, GoalStatus::Active);
    }

    #[test]
    fn goal_budget_set_goal_budget_command_exhausts_when_already_over_limit() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();
        session.goal.as_mut().unwrap().progress.turns_used = 3;
        session.refresh_goal_runtime_mirror();
        let epoch = session.goal_ledger_last_seq();

        handle_set_goal_budget_command(
            &mut session,
            GoalBudget {
                supervised: false,
                max_turns: Some(2),
                max_minutes: None,
                max_tokens: None,
                max_cost_cents: None,
                cooldown_ms: 1_500,
                no_progress_token_threshold: 50,
                no_progress_turns: None,
                explicit: false,
            },
        )
        .unwrap();

        assert_eq!(session.goal.as_ref().unwrap().status, GoalStatus::Active);
        assert_eq!(session.goal.as_ref().unwrap().budget.max_turns, None);
        assert!(!session.goal_status_changed_since(epoch));
    }

    #[test]
    fn goal_budget_set_goal_budget_command_clears_limits_and_heals_terminal_status() {
        let mut session = ChatSession::new("goal-command".to_string());
        let budget = GoalBudget {
            supervised: false,
            max_turns: Some(1),
            max_minutes: None,
            max_tokens: None,
            max_cost_cents: None,
            cooldown_ms: 1_500,
            no_progress_token_threshold: 50,
            no_progress_turns: None,
            explicit: false,
        };
        handle_set_goal_command(&mut session, "Base".to_string(), Some(budget), None, None)
            .unwrap();
        session.goal.as_mut().unwrap().progress.turns_used = 1;
        session.goal_set_status(GoalStatus::BudgetExhausted);
        session.messages[0].extra["goal"]["progress"] =
            json!(session.goal.as_ref().unwrap().progress);
        session.messages[0].extra["goal"]["status"] = json!(GoalStatus::BudgetExhausted);

        handle_set_goal_budget_command(&mut session, GoalBudget::default()).unwrap();

        let goal = session.goal.as_ref().unwrap();
        let expected_budget = GoalBudget {
            explicit: true,
            ..GoalBudget::default()
        };
        assert_eq!(goal.budget, expected_budget);
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        assert!(session.messages[0].extra["goal"]["budget"]
            .get("max_turns")
            .is_none());
        assert_eq!(
            session.messages[0].extra["goal"]["budget"]["explicit"],
            json!(true)
        );
    }

    #[test]
    fn goal_budget_update_goal_command_appends_delta_and_emits_runtime() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();
        let mut rx = session.subscribe();

        let result =
            handle_update_goal_command(&mut session, Some("Add tests".to_string()), None, None)
                .unwrap();

        assert_eq!(result, json!({"seq": 1, "truncated": false}));
        assert_eq!(crate::chat::goal_role::goal_delta_events(&session).len(), 1);
        assert_eq!(
            session.goal.as_ref().unwrap().content,
            "Base\n\n---\n\n## Goal updates\n\nAdd tests"
        );
        assert!(drain_events(&mut rx).into_iter().any(|event| matches!(
            event,
            ChatEvent::RuntimeUpdated {
                goal_active: true,
                goal_status: Some(GoalStatus::Active),
                ..
            }
        )));
    }

    #[test]
    fn progress_updates_keep_the_last_result_and_do_not_resume_a_stopped_goal() {
        let mut session = ChatSession::new("progress-chat".into());
        handle_set_goal_command(&mut session, "Base".into(), None, None, None).unwrap();
        handle_goal_control_command(&mut session, "stop".into()).unwrap();
        let revision = session.goal.as_ref().unwrap().revision;
        let mut events = session.subscribe();

        let update = serde_json::from_value(json!({
            "position": {"stage": {"label": "Migrating callers"}}, "result": "Updated API"
        }))
        .unwrap();
        handle_update_goal_command(&mut session, None, None, Some(update)).unwrap();
        let last = session
            .goal
            .as_ref()
            .unwrap()
            .work_progress
            .as_ref()
            .unwrap()
            .last_meaningful_progress
            .clone()
            .unwrap();
        let update = serde_json::from_value(json!({
            "position": {"activity": "Checking integrated behavior"}
        }))
        .unwrap();
        handle_update_goal_command(&mut session, None, None, Some(update)).unwrap();

        let goal = session.goal.as_ref().unwrap();
        assert_eq!(goal.status, GoalStatus::Stopped);
        assert_eq!(goal.revision, revision);
        assert_eq!(goal.content, "Base");
        let progress = goal.work_progress.clone().unwrap();
        assert!(progress.position.stage.is_none());
        assert_eq!(progress.last_meaningful_progress.as_ref(), Some(&last));
        assert_eq!(last.chat_id, "progress-chat");
        assert!(session.delivery_wake_sources.is_empty());
        assert!(drain_events(&mut events).into_iter().any(|event| matches!(
            event,
            ChatEvent::RuntimeUpdated { goal_projection: Some(observed), .. }
                if observed.goal.as_ref().and_then(|goal| goal.work_progress.as_ref()) == Some(&progress)
        )));
    }

    #[test]
    fn goal_budget_goal_control_command_transitions_status() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();

        let paused = handle_goal_control_command(&mut session, "pause".to_string()).unwrap();
        assert_eq!(paused, json!({"action": "pause", "status": "paused"}));
        assert_eq!(session.goal_status, Some(GoalStatus::Paused));
        assert!(!session.goal_can_pursue());

        let resumed = handle_goal_control_command(&mut session, "resume".to_string()).unwrap();
        assert_eq!(resumed, json!({"action": "resume", "status": "active"}));
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
        assert!(session.goal_can_pursue());

        let stopped = handle_goal_control_command(&mut session, "stop".to_string()).unwrap();
        assert_eq!(stopped, json!({"action": "stop", "status": "stopped"}));
        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
        assert!(!session.goal_can_pursue());
    }

    #[test]
    fn explicit_goal_control_stop_is_not_reactivated_by_next_user_turn() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();

        handle_goal_control_command(&mut session, "stop".to_string()).unwrap();
        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));

        note_user_turn_resets_goal_pursuit(&mut session);

        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
    }

    #[test]
    fn goal_control_resume_requires_paused_or_stopped() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();

        let error = handle_goal_control_command(&mut session, "resume".to_string()).unwrap_err();
        assert!(error.contains("paused or stopped"));
        assert_eq!(session.goal_status, Some(GoalStatus::Active));

        session.goal_set_status(GoalStatus::Completed);
        assert!(handle_goal_control_command(&mut session, "resume".to_string()).is_err());
        assert_eq!(session.goal_status, Some(GoalStatus::Completed));

        session.goal_set_status(GoalStatus::Stopped);
        handle_goal_control_command(&mut session, "resume".to_string()).unwrap();
        assert_eq!(session.goal_status, Some(GoalStatus::Active));
    }

    #[test]
    fn goal_control_stop_purges_goal_generated_regenerates_and_records_event() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();
        session.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "goal-nudge-1".to_string(),
            priority: true,
            command: ChatCommand::Regenerate {},
        });
        session.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "goal-verifier-regenerate-1".to_string(),
            priority: true,
            command: ChatCommand::Regenerate {},
        });
        session.command_queue.push_back(CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard: None,
            client_request_id: "user-regenerate".to_string(),
            priority: false,
            command: ChatCommand::Regenerate {},
        });
        let now = std::time::Instant::now();
        session
            .command_enqueued_at
            .insert("goal-nudge-1".to_string(), now);
        session
            .command_enqueued_at
            .insert("goal-verifier-regenerate-1".to_string(), now);
        session
            .command_enqueued_at
            .insert("user-regenerate".to_string(), now);

        handle_goal_control_command(&mut session, "stop".to_string()).unwrap();

        assert_eq!(session.command_queue.len(), 1);
        assert_eq!(
            session.command_queue.front().unwrap().client_request_id,
            "user-regenerate"
        );
        assert!(!session.command_enqueued_at.contains_key("goal-nudge-1"));
        assert!(!session
            .command_enqueued_at
            .contains_key("goal-verifier-regenerate-1"));
        assert!(session.command_enqueued_at.contains_key("user-regenerate"));
        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
        let stop_events = session
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("event")
                    .and_then(|event| event.get("payload"))
                    .and_then(|payload| payload.get("trigger"))
                    .and_then(|trigger| trigger.as_str())
                    == Some("goal_control")
            })
            .count();
        assert_eq!(stop_events, 1);
    }

    #[test]
    fn goal_control_stop_survives_projection_rebuild() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();

        handle_goal_control_command(&mut session, "stop".to_string()).unwrap();
        session.rebuild_goal_projection_from_messages();

        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));
        assert!(!session.goal_can_pursue());
    }

    #[test]
    fn manual_abort_stop_is_reactivated_by_next_user_turn() {
        let mut session = ChatSession::new("goal-command".to_string());
        handle_set_goal_command(&mut session, "Base".to_string(), None, None, None).unwrap();

        assert!(session.stop_goal_on_manual_abort());
        assert_eq!(session.goal_status, Some(GoalStatus::Stopped));

        note_user_turn_resets_goal_pursuit(&mut session);

        assert_eq!(session.goal_status, Some(GoalStatus::Active));
    }

    #[test]
    fn branch_keeps_plan_and_plan_delta() {
        let plan = make_plan_message("base plan");
        let delta = make_plan_delta_event("update", 2);
        let other_event = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "test",
            json!({}),
            "skip",
        );

        assert!(is_allowed_for_branch(&plan));
        assert!(is_allowed_for_branch(&delta));
        assert!(!is_allowed_for_branch(&other_event));
        let branched_plan = sanitize_message_for_branch(&plan);
        let branched_delta = sanitize_message_for_branch(&delta);

        assert_eq!(branched_plan.role, "plan");
        assert_eq!(branched_plan.extra["plan"]["version"], json!(1));
        assert_eq!(branched_delta.role, "event");
        assert_eq!(
            branched_delta.extra["event"]["subkind"],
            json!("plan_delta")
        );
        assert_eq!(branched_delta.extra["event"]["payload"]["seq"], json!(2));
    }

    #[test]
    fn branch_keeps_goal_and_goal_events() {
        let goal = make_goal_message("base goal");
        let delta = make_goal_event("update", "goal_delta");
        let pursuit = make_goal_event("verifying", "goal_pursuit");
        let other_event = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            "test",
            json!({}),
            "skip",
        );

        assert!(is_allowed_for_branch(&goal));
        assert!(is_allowed_for_branch(&delta));
        assert!(is_allowed_for_branch(&pursuit));
        assert!(!is_allowed_for_branch(&other_event));
        let branched_goal = sanitize_message_for_branch(&goal);
        let branched_delta = sanitize_message_for_branch(&delta);
        let branched_pursuit = sanitize_message_for_branch(&pursuit);

        assert_eq!(branched_goal.role, "goal");
        assert_eq!(branched_goal.extra["goal"]["version"], json!(1));
        assert_eq!(
            branched_delta.extra["event"]["subkind"],
            json!("goal_delta")
        );
        assert_eq!(
            branched_pursuit.extra["event"]["subkind"],
            json!("goal_pursuit")
        );
    }
}
