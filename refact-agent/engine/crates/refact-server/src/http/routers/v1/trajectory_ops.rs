use std::sync::Arc;
use axum::extract::Path;
use axum::http::{Response, StatusCode};
use axum::extract::State;
use hyper::Body;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use serde_json::Value;

use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::chat::trajectory_ops::{CompressOptions, TransformStats, compress_in_place};
#[cfg(test)]
use crate::call_validation::ChatMessage;
use crate::agentic::mode_transition::{
    GoalTransferResult, ReconstructionOutcome, ReconstructionRequest,
    insert_goal_messages_before_plan,
};
#[cfg(test)]
use crate::agentic::mode_transition::transfer_goal_ownership;
use crate::chat::types::{ChatSession, SessionState};
use crate::chat::trajectories::transitioned_task_meta;
use crate::agentic::mode_transition_persistence::{
    persist_transition, transition_goal, transition_report, TransitionCommitError, TransitionPin,
};
use crate::agentic::mode_transition_persistence::transition_fingerprint;
// moved to crate::chat::transition_reservation
use crate::chat::transition_reservation::TransitionReservation;

use crate::chat::get_or_create_session_with_trajectory;
use crate::chat::context_rebuild::{
    ManualCompressionApplyResult, ManualCompressionPreview, apply_manual_context_rebuild,
    compression_attempt_active, live_tool_call_ids, preview_manual_context_rebuild,
};
use refact_chat_api::GoalSnapshot;
use refact_chat_history::trajectory_snapshot::TrajectorySnapshot;
use crate::custom_error::ScratchError;
use crate::yaml_configs::customization_registry::map_legacy_mode_to_id;

fn transition_source_goal(session: &crate::chat::types::ChatSession) -> Option<GoalSnapshot> {
    crate::agentic::mode_transition_persistence::transition_source_goal(session)
}

fn canonical_transition_mode(raw_mode: &str) -> String {
    map_legacy_mode_to_id(raw_mode.trim()).to_string()
}

fn reset_transition_snapshot_identity(snapshot: &mut TrajectorySnapshot) {
    snapshot.previous_response_id = None;
    snapshot.sent_provider_history = None;
    snapshot.codex_developer_instructions = true;
    snapshot.frozen_request_prefix = None;
    snapshot.claude_code_identity = None;
}

fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshToolsRequest {
    pub chat_id: String,
    pub expected_version: Option<u64>,
}

pub async fn handle_refresh_tools(
    State(app): State<AppState>,
    headers: axum::http::HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    if app
        .gcx
        .cmdline
        .daemon_auth_token
        .as_deref()
        .is_some_and(|token| !token.is_empty())
    {
        crate::chat::native_decisions::authenticated_operator_request(&app, &headers)
            .map_err(|error| ScratchError::new(StatusCode::FORBIDDEN, error))?;
    }
    let req: RefreshToolsRequest = serde_json::from_slice(&body_bytes)
        .map_err(|_| ScratchError::new(StatusCode::BAD_REQUEST, "Invalid JSON request".into()))?;
    crate::chat::trajectories::validate_trajectory_id(&req.chat_id)?;
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(&req.chat_id)
        .cloned()
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::NOT_FOUND,
                "Open this chat before refreshing tools".into(),
            )
        })?;
    refresh_session_tools(app.gcx.clone(), session, req.expected_version).await?;
    json_response(&serde_json::json!({
        "chat_id": req.chat_id,
        "refreshed": true,
        "effective_next_turn": true,
    }))
}

pub async fn refresh_session_tools(
    gcx: Arc<GlobalContext>,
    session_arc: Arc<tokio::sync::Mutex<ChatSession>>,
    expected_version: Option<u64>,
) -> Result<(), ScratchError> {
    let conflict = |message: String| ScratchError::new(StatusCode::CONFLICT, message);
    let _transition =
        crate::chat::worktree_lifecycle::try_transition_lock(&session_arc).map_err(conflict)?;
    let mut session = session_arc.lock().await;
    validate_tool_refresh(&session, expected_version).map_err(conflict)?;
    apply_tool_refresh(&mut session);
    drop(session);
    let app = AppState::from_gcx(gcx).await;
    crate::chat::trajectories::maybe_save_trajectory_background(app, session_arc);
    Ok(())
}

fn validate_tool_refresh(
    session: &ChatSession,
    expected_version: Option<u64>,
) -> Result<(), String> {
    if compression_attempt_active(session)
        || session.pending_mode_handoff.is_some()
        || session.pending_context_rebuild.is_some()
    {
        return Err(
            "Another context operation is pending. Refresh tools after it finishes.".into(),
        );
    }
    if !matches!(
        session.runtime.state,
        SessionState::Idle | SessionState::Completed | SessionState::Error
    ) || !crate::chat::context_rebuild::explicit_context_ready(session)
        || !session.command_queue.is_empty()
        || session
            .queue_processor_running
            .load(std::sync::atomic::Ordering::SeqCst)
        || session
            .native_commands_in_flight
            .load(std::sync::atomic::Ordering::SeqCst)
            != 0
    {
        return Err("The chat is busy. Refresh tools after the current work finishes.".into());
    }
    if !live_tool_call_ids(session).is_empty() || session.pending_browser_message.is_some() {
        return Err(
            "A tool call or browser decision is pending. Resolve it before refreshing tools."
                .into(),
        );
    }
    if session.external_reload_pending.is_some() {
        return Err(
            "The chat has a pending external reload. Resolve it before refreshing tools.".into(),
        );
    }
    if expected_version.is_some_and(|version| version != session.trajectory_version) {
        return Err("The chat changed before tools could be refreshed. Try again.".into());
    }
    Ok(())
}

fn apply_tool_refresh(session: &mut ChatSession) {
    session.thread.previous_response_id = None;
    session.thread.sent_provider_history = None;
    session.thread.codex_developer_instructions = true;
    session.thread.frozen_request_prefix = None;
    session.thread.claude_code_identity = None;
    session.openai_codex_websocket = Default::default();
    session.reset_cache_guard_snapshot();
    session.cache_guard_snapshot = None;
    session.release_turn_only_state();
    session.provider_usage_stale = true;
    session.increment_version();
    let event = session.snapshot();
    session.emit(event);
}

#[cfg(test)]
fn transfer_goal_into_transition_messages(
    source_messages: &[ChatMessage],
    source_goal: Option<&GoalSnapshot>,
    target_existing_messages: &[ChatMessage],
    source_chat_id: &str,
    target_chat_id: &str,
    target_mode: &str,
    target_messages: &mut Vec<ChatMessage>,
    at_ms: u64,
) -> GoalTransferResult {
    let transferred_goal = transfer_goal_ownership(
        source_messages,
        source_goal,
        target_existing_messages,
        source_chat_id,
        target_chat_id,
        target_mode,
        at_ms,
    );
    if transferred_goal.transferred() {
        insert_goal_messages_before_plan(target_messages, transferred_goal.target_messages.clone());
    }
    transferred_goal
}

#[cfg(test)]
async fn persist_live_source_goal_transfer(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    transferred_goal: &GoalTransferResult,
) -> Result<(), String> {
    if !transferred_goal.transferred() {
        return Ok(());
    }
    let session_arc = {
        let sessions = gcx.chat_sessions.read().await;
        sessions.get(chat_id).cloned()
    };
    if let Some(session_arc) = session_arc {
        {
            let mut session = session_arc.lock().await;
            session.replace_messages(transferred_goal.source_messages.clone());
            if let Some(target_chat_id) = transferred_goal
                .source_goal
                .as_ref()
                .and_then(|goal| goal.transferred_to.clone())
            {
                session.goal_ledger_append(refact_chat_api::GoalLedgerOp::TransferredOut {
                    target_chat_id,
                });
            }
            session.set_goal_projection(transferred_goal.source_goal.clone());
            session.emit_goal_status();
        }
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct TransformRequest {
    pub options: CompressOptions,
    #[serde(default)]
    pub expected_trajectory_version: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct LlmCompressOptions {
    #[serde(default)]
    pub summary_model: Option<String>,
    #[serde(default)]
    pub expected_trajectory_version: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct LlmCompressRequest {
    #[serde(default)]
    pub options: LlmCompressOptions,
}

#[derive(Debug, Serialize)]
pub struct LlmCompressApplyResponse {
    pub applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<usize>,
    pub source_messages: usize,
    pub approximate_source_tokens: usize,
    pub stats: TransformStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl From<ManualCompressionApplyResult> for LlmCompressApplyResponse {
    fn from(result: ManualCompressionApplyResult) -> Self {
        Self {
            applied: result.applied,
            resolved_model: result.resolved_model,
            context_window: result.context_window,
            source_messages: result.source_messages,
            approximate_source_tokens: result.approximate_source_tokens,
            stats: TransformStats {
                before_message_count: result.before_message_count,
                after_message_count: result.after_message_count,
                before_approx_tokens: result.before_approx_tokens,
                after_approx_tokens: result.after_approx_tokens,
                context_messages_modified: 0,
                tool_messages_modified: 0,
            },
            reason: result.reason,
        }
    }
}

impl LlmCompressRequest {
    fn requested_model(&self) -> Option<&str> {
        self.options
            .summary_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }
}

fn parse_llm_compress_request(
    body_bytes: &hyper::body::Bytes,
) -> Result<LlmCompressRequest, ScratchError> {
    if body_bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(LlmCompressRequest::default());
    }
    serde_json::from_slice(body_bytes)
        .map_err(|_| ScratchError::new(StatusCode::BAD_REQUEST, "Invalid JSON request".to_string()))
}

fn json_response<T: Serialize>(value: &T) -> Result<Response<Body>, ScratchError> {
    let body = serde_json::to_vec(value)
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

pub async fn handle_llm_compress_preview(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let req = parse_llm_compress_request(&body_bytes)?;
    let gcx = app.gcx.clone();
    let session_arc = get_or_create_session_with_trajectory(
        AppState::from_gcx(gcx.clone()).await,
        &gcx.chat_sessions,
        &chat_id,
    )
    .await?;
    let (state, active, messages, live_ids, thread, trajectory_version) = {
        let session = session_arc.lock().await;
        (
            if crate::chat::context_rebuild::explicit_context_ready(&session) {
                session.runtime.state
            } else {
                SessionState::Generating
            },
            compression_attempt_active(&session)
                || session.pending_mode_handoff.is_some()
                || session.pending_context_rebuild.is_some(),
            session.messages.clone(),
            crate::chat::context_rebuild::rebuild_live_tool_call_ids(&session),
            session.thread.clone(),
            session.trajectory_version,
        )
    };
    let mut preview: ManualCompressionPreview = preview_manual_context_rebuild(
        gcx,
        state,
        active,
        &messages,
        &live_ids,
        &thread,
        req.requested_model(),
    )
    .await;
    if preview.eligible {
        preview.trajectory_version = Some(trajectory_version);
    }
    json_response(&preview)
}

pub async fn handle_llm_compress_apply(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let req = parse_llm_compress_request(&body_bytes)?;
    let gcx = app.gcx.clone();
    let session_arc = get_or_create_session_with_trajectory(
        AppState::from_gcx(gcx.clone()).await,
        &gcx.chat_sessions,
        &chat_id,
    )
    .await?;
    let result: ManualCompressionApplyResult = apply_manual_context_rebuild(
        gcx.clone(),
        &session_arc,
        req.requested_model(),
        req.options.expected_trajectory_version,
    )
    .await;
    json_response(&LlmCompressApplyResponse::from(result))
}

#[derive(Serialize)]
pub struct TransformPreviewResponse {
    pub trajectory_version: u64,
    pub stats: TransformStats,
    pub actions: Vec<String>,
}

#[derive(Serialize)]
pub struct TransformApplyResponse {
    pub stats: TransformStats,
}

#[derive(Deserialize)]
pub struct ModeTransitionApplyRequest {
    pub target_mode: String,
    #[serde(default)]
    pub target_mode_description: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinueChatRequest {
    // Old clients send an empty body and still own their startup step.
    operation_id: Option<Uuid>,
}

#[derive(Serialize)]
struct ContinueChatResponse {
    #[serde(flatten)]
    transition: ModeTransitionApplyResponse,
    mode: String,
    keep_source_open: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_meta: Option<refact_chat_api::TaskMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_reply_error: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    recovered: bool,
}

// Derive an internal child ID, not a caller-selected chat ID. An uncertain retry
// can resolve the same durable child after reconnect without keeping server memory.
fn continuation_child_id(source: &str, operation: Uuid) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"refact/compression-continuation/v1\0");
    hash.update(operation.as_bytes());
    hash.update(source.as_bytes());
    Uuid::from_slice(&hash.finalize()[..16])
        .expect("16-byte UUID")
        .to_string()
}

#[derive(Serialize)]
pub struct ModeTransitionApplyResponse {
    pub new_chat_id: String,
    pub messages_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_chat_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub python_workspace_warning: Option<String>,
}

#[derive(Deserialize)]
pub struct PlannerFromTransitionRequest {
    pub source_chat_id: String,
    #[serde(default)]
    pub target_mode_description: String,
    #[serde(default)]
    pub target_mode: Option<String>,
}

fn transition_completed_input(
    messages: &[crate::call_validation::ChatMessage],
    live_ids: &std::collections::HashSet<String>,
) -> Result<Vec<crate::call_validation::ChatMessage>, String> {
    let active =
        refact_core::active_context::legacy_rebuild_input(messages).map_err(|e| e.to_string())?;
    let active: Vec<_> = active
        .into_iter()
        .filter(|message| {
            !refact_chat_api::diagnostics::is_never_model_visible(message)
                && !crate::ext::skill_activation::is_private_snapshot_update(message)
        })
        .collect();
    let (mut prefix, tail) = crate::chat::context_rebuild::split_live_suffix(&active, live_ids);
    if !tail.is_empty() {
        let detail = tail
            .iter()
            .map(|m| format!("{}: {}", m.role, m.content.content_text_only()))
            .collect::<Vec<_>>()
            .join("\n");
        prefix.push(crate::call_validation::ChatMessage::new("user".into(), format!("Source conversation has pending tools or questions. They remain executable only in the source chat; do not replay or answer them here. Pending source context:\n{detail}")));
    }
    Ok(prefix)
}

fn compress_preserving_live(
    messages: &[crate::call_validation::ChatMessage],
    live_ids: &std::collections::HashSet<String>,
    options: &CompressOptions,
) -> Result<(Vec<crate::call_validation::ChatMessage>, TransformStats), String> {
    let active = refact_core::active_context::active_context(messages)
        .map_err(|e| e.to_string())?
        .messages;
    let (mut prefix, tail) = crate::chat::context_rebuild::split_live_suffix(&active, live_ids);
    if tail.is_empty() {
        let mut output = messages.to_vec();
        let stats = compress_in_place(&mut output, options)?;
        return Ok((output, stats));
    }
    let mut stats = if prefix.is_empty() {
        TransformStats {
            before_message_count: 0,
            after_message_count: 0,
            before_approx_tokens: 0,
            after_approx_tokens: 0,
            context_messages_modified: 0,
            tool_messages_modified: 0,
        }
    } else {
        compress_in_place(&mut prefix, options)?
    };
    if prefix.is_empty() {
        return Ok((
            messages.to_vec(),
            TransformStats {
                before_message_count: active.len(),
                after_message_count: active.len(),
                before_approx_tokens: crate::chat::trajectory_ops::approx_token_count(&active),
                after_approx_tokens: crate::chat::trajectory_ops::approx_token_count(&active),
                context_messages_modified: 0,
                tool_messages_modified: 0,
            },
        ));
    }
    for message in &mut prefix {
        if message.message_id.is_empty() {
            message.message_id = Uuid::new_v4().to_string();
        }
    }
    let mut report =
        refact_core::active_context::make_reconstruction_report(prefix, Default::default())
            .map_err(|e| e.to_string())?;
    let at = crate::chat::context_rebuild::place_report_before_live_suffix(
        messages,
        live_ids,
        &mut report,
    )?;
    let mut output = messages.to_vec();
    output.insert(at, report);
    stats.before_message_count += tail.len();
    stats.after_message_count += tail.len();
    let tail_tokens = crate::chat::trajectory_ops::approx_token_count(&tail);
    stats.before_approx_tokens += tail_tokens;
    stats.after_approx_tokens += tail_tokens;
    Ok((output, stats))
}

fn describe_transform_actions(opts: &CompressOptions) -> Vec<String> {
    let mut actions = Vec::new();
    if opts.drop_all_context {
        actions.push("Drop all context_file messages".to_string());
    }
    if opts.drop_all_memories {
        actions.push("Drop all memory/knowledge context".to_string());
    }
    if opts.drop_project_information {
        actions.push("Drop project information from system messages".to_string());
    }
    if opts.strip_metering {
        actions.push("Strip metering information".to_string());
    }
    actions
}

pub async fn handle_transform_preview(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let req: TransformRequest = serde_json::from_slice(&body_bytes)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;

    let sessions = gcx.chat_sessions.clone();
    let session_arc = get_or_create_session_with_trajectory(
        AppState::from_gcx(gcx.clone()).await,
        &sessions,
        &chat_id,
    )
    .await?;

    let (messages, live_ids, trajectory_version) = {
        let session = session_arc.lock().await;
        if !crate::chat::context_rebuild::explicit_context_ready(&session) {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Source stream is not finished".into(),
            ));
        }
        (
            session.messages.clone(),
            live_tool_call_ids(&session),
            session.trajectory_version,
        )
    };

    let (_, stats) = compress_preserving_live(&messages, &live_ids, &req.options)
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let response = TransformPreviewResponse {
        trajectory_version,
        stats,
        actions: describe_transform_actions(&req.options),
    };

    let body = serde_json::to_vec(&response)
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

pub async fn handle_transform_apply(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let req: TransformRequest = serde_json::from_slice(&body_bytes)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;

    let sessions = gcx.chat_sessions.clone();
    let session_arc = get_or_create_session_with_trajectory(
        AppState::from_gcx(gcx.clone()).await,
        &sessions,
        &chat_id,
    )
    .await?;
    // Messages that anchor a discussion are immutable: take the history guard before the
    // session lock, read the locked set under it and hold it through the rewrite.
    let anchors = crate::chat::collaboration::history::EditLock::acquire(&app, &chat_id)
        .await
        .map_err(|error| ScratchError::new(StatusCode::SERVICE_UNAVAILABLE, error))?;

    let stats = {
        let mut session = session_arc.lock().await;

        if !crate::chat::context_rebuild::explicit_context_ready(&session) {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                format!(
                    "Session has an active stream, current state: {:?}",
                    session.runtime.state
                ),
            ));
        }

        if compression_attempt_active(&session)
            || session.pending_mode_handoff.is_some()
            || session.pending_context_rebuild.is_some()
            || req
                .expected_trajectory_version
                .is_some_and(|v| v != session.trajectory_version)
        {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Trajectory changed or compression is active".to_string(),
            ));
        }
        let live_ids = live_tool_call_ids(&session);
        let (messages, stats) =
            compress_preserving_live(&session.messages, &live_ids, &req.options)
                .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        if let Err(locked) = crate::chat::collaboration::history::rewrite_refusal(
            anchors.locked(),
            &session.messages,
            &messages,
        ) {
            return Response::builder()
                .status(StatusCode::CONFLICT)
                .header("Content-Type", "application/json")
                .body(Body::from(locked.to_json().to_string()))
                .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
        }
        let added_at = messages.iter().position(|m| {
            m.role == "compression_report"
                && !session
                    .messages
                    .iter()
                    .any(|old| old.message_id == m.message_id)
        });
        session.messages = messages;
        session.refresh_persistence_history();
        if let (Some(at), Some(index)) = (added_at, session.runtime.paused_message_index.as_mut()) {
            if *index >= at {
                *index += 1;
            }
        }

        session.thread.previous_response_id = None;
        session.thread.sent_provider_history = None;
        session.thread.codex_developer_instructions = true;
        session.thread.frozen_request_prefix = None;
        session.thread.claude_code_identity = None;
        session.openai_codex_websocket = Default::default();
        session.reset_cache_guard_snapshot();
        session.provider_usage_stale = true;
        session.increment_version();
        let snapshot = session.snapshot();
        session.emit(snapshot);

        stats
    };
    drop(anchors);

    crate::chat::trajectories::maybe_save_trajectory_background(
        AppState::from_gcx(gcx.clone()).await,
        session_arc,
    );

    let response = TransformApplyResponse {
        stats,
    };

    let body = serde_json::to_vec(&response)
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn commit_transition_snapshot(
    gcx: Arc<GlobalContext>,
    session_arc: Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
    source_version: u64,
    snapshot: TrajectorySnapshot,
    transferred_goal: &GoalTransferResult,
    reservation: Option<&TransitionReservation>,
) -> Result<Option<String>, TransitionCommitError> {
    let session = session_arc.lock().await;
    if session.trajectory_version != source_version
        || !crate::chat::context_rebuild::explicit_context_ready(&session)
        || compression_attempt_active(&session)
        || session.closed
        || session.pending_context_rebuild.is_some()
        || reservation.is_some_and(|r| {
            session.pending_mode_handoff.as_ref() != Some(&r.marker)
                || transition_fingerprint(&session) != r.fingerprint
                || r.abort.load(std::sync::atomic::Ordering::SeqCst)
        })
        || (reservation.is_none() && session.pending_mode_handoff.is_some())
    {
        return Err(TransitionCommitError::Failed(
            "Source trajectory changed during reconstruction".to_string(),
        ));
    }
    let source_id = session.chat_id.clone();
    let mut pin = TransitionPin::capture(&session);
    if let Some(reservation) = reservation.filter(|reservation| reservation.continuation) {
        pin = pin.for_continuation(reservation.first_reply);
    }
    drop(session);
    persist_transition(gcx.clone(), session_arc, pin, &snapshot, transferred_goal).await?;
    let app = AppState::from_gcx(gcx).await;
    let outcome =
        crate::python_tool::workspace::PythonWorkspace::fork(&app, &source_id, &snapshot.chat_id)
            .await
            .map_err(TransitionCommitError::Failed)?;
    let summary = outcome.summary();
    if let Some(summary) = &summary {
        tracing::warn!("Python workspace mode transition: {summary}");
    }
    Ok(summary.filter(|_| outcome.workspace_not_copied.is_some()))
}

fn transition_commit_failure(error: TransitionCommitError) -> ScratchError {
    match error {
        TransitionCommitError::PlannerOwnershipMoved(error) => {
            ScratchError::new(StatusCode::CONFLICT, error)
        }
        TransitionCommitError::Failed(error) => {
            ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, error)
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    static TRANSITION_RECONSTRUCTION: std::cell::RefCell<
        Option<futures::future::BoxFuture<'static, Result<ReconstructionOutcome, String>>>,
    >;
}

async fn reconstruct_transition_context(
    gcx: Arc<GlobalContext>,
    request: ReconstructionRequest<'_>,
    carried_skills: &[crate::call_validation::ChatMessage],
) -> Result<ReconstructionOutcome, String> {
    #[cfg(test)]
    if let Some(rebuilt) = TRANSITION_RECONSTRUCTION
        .try_with(|rebuilt| rebuilt.borrow_mut().take())
        .ok()
        .flatten()
    {
        return rebuilt.await;
    }
    crate::agentic::mode_transition::reconstruct_context_with_carried_skills(
        gcx,
        request,
        carried_skills,
    )
    .await
}

#[cfg(test)]
async fn save_trajectory_snapshot_with_parent(
    gcx: Arc<GlobalContext>,
    mut snapshot: TrajectorySnapshot,
    parent_id: &str,
    link_type: &str,
) -> Result<(), String> {
    snapshot.parent_id = Some(parent_id.to_string());
    snapshot.link_type = Some(link_type.to_string());
    let chat_id = snapshot.chat_id.clone();
    crate::chat::trajectories::save_trajectory_snapshot(gcx, snapshot).await?;

    tracing::info!(
        "Saved handoff trajectory {} (parent: {}, link: {})",
        chat_id,
        parent_id,
        link_type
    );

    Ok(())
}

pub async fn handle_mode_transition_apply(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let req: ModeTransitionApplyRequest = serde_json::from_slice(&body_bytes)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;
    let target_mode = canonical_transition_mode(&req.target_mode);
    if target_mode == "task_planner" {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Use /v1/tasks/:task_id/planner-chats/from-transition for task_planner transitions"
                .to_string(),
        ));
    }

    let response = continue_or_switch(
        app,
        chat_id,
        Some((target_mode, req.target_mode_description)),
        None,
    )
    .await?;
    json_response(&response.transition)
}

pub async fn handle_continue_chat(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    headers: axum::http::HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    super::work::authorize(&app, &headers).map_err(|_| {
        ScratchError::new(
            StatusCode::UNAUTHORIZED,
            "Daemon authorization required".into(),
        )
    })?;
    // No destination workflow or settings can be supplied by the client.
    let operation = if body_bytes.is_empty() {
        None
    } else {
        serde_json::from_slice::<ContinueChatRequest>(&body_bytes)
            .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {e}")))?
            .operation_id
    };
    let child = operation.map(|id| continuation_child_id(&chat_id, id));
    json_response(&continue_or_switch(app, chat_id, None, child).await?)
}

// Carry already-loaded instructions as text, never the command's tool/model overrides.
// Retain the startup marker so the new chat does not inject the same skill again.
fn continuation_skills(
    messages: &[crate::call_validation::ChatMessage],
    active_skill: Option<&str>,
) -> Vec<crate::call_validation::ChatMessage> {
    use crate::call_validation::{ChatContent, ChatMessage};
    use crate::ext::skills_context::SKILLS_CONTEXT_MARKER;
    use refact_core::chat_types::ContextFile;

    let mut seen = std::collections::HashSet::new();
    let mut files = Vec::new();
    for message in messages.iter().rev() {
        if message
            .extra
            .contains_key(crate::coordination::capsule::CAPSULE_MARKER_KEY)
        {
            continue;
        }
        match (&*message.role, &message.content) {
            ("context_file", ChatContent::ContextFiles(context))
                if message.tool_call_id == SKILLS_CONTEXT_MARKER =>
            {
                files.extend(
                    context
                        .iter()
                        .filter(|file| {
                            file.file_name.strip_prefix("skill://").is_some_and(|name| {
                                crate::ext::skills::validate_skill_id(name).is_ok()
                                    && seen.insert(file.file_name.clone())
                            })
                        })
                        .cloned(),
                );
            }
            ("cd_instruction", ChatContent::SimpleText(text)) => {
                let Some(name) = active_skill else { continue };
                let Some((header, rest)) = text
                    .strip_prefix("💿 SKILL_ACTIVATED ")
                    .and_then(|text| text.split_once("\n\n"))
                else {
                    continue;
                };
                let Ok(meta) = serde_json::from_str::<Value>(header) else {
                    continue;
                };
                if meta.get("name").and_then(Value::as_str) != Some(name)
                    || crate::ext::skills::validate_skill_id(name).is_err()
                {
                    continue;
                }
                let Some(body) = rest.splitn(3, "\n\n").nth(2) else {
                    continue;
                };
                let file_name = format!("skill://{name}");
                if seen.insert(file_name.clone()) {
                    files.push(ContextFile {
                        file_name,
                        file_content: body.to_string(),
                        line1: 1,
                        line2: body.lines().count().max(1),
                        file_rev: None,
                        symbols: Vec::new(),
                        gradient_type: 0,
                        usefulness: 95.0,
                        skip_pp: true,
                    });
                }
            }
            _ => {}
        }
    }
    if files.is_empty() {
        return Vec::new();
    }
    vec![ChatMessage {
        role: "context_file".into(),
        content: ChatContent::ContextFiles(files),
        tool_call_id: SKILLS_CONTEXT_MARKER.into(),
        ..Default::default()
    }]
}

fn keep_continuation_source_open(session: &ChatSession) -> bool {
    session.runtime.paused
        || matches!(
            session.runtime.state,
            SessionState::Paused | SessionState::WaitingIde | SessionState::WaitingUserInput
        )
        || session
            .pending_questions
            .iter()
            .any(|set| set.status == refact_chat_api::PendingQuestionStatus::Pending)
}

async fn saved_continuation(
    app: &AppState,
    source: &Arc<tokio::sync::Mutex<ChatSession>>,
    source_id: &str,
    child_id: &str,
) -> Result<Option<ContinueChatResponse>, ScratchError> {
    use crate::chat::trajectories::{find_trajectory_path, load_trajectory_for_chat};
    let Some(child) = load_trajectory_for_chat(app.gcx.clone(), child_id).await else {
        if find_trajectory_path(app.gcx.clone(), child_id)
            .await
            .is_some()
        {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "The saved continuation could not be read".into(),
            ));
        }
        return Ok(None);
    };
    if child.transition_inactive
        || child.thread.parent_id.as_deref() != Some(source_id)
        || child.thread.link_type.as_deref() != Some("mode_transition")
    {
        return Err(ScratchError::new(
            StatusCode::CONFLICT,
            "The saved continuation does not match this source".into(),
        ));
    }
    Ok(Some(ContinueChatResponse {
        transition: ModeTransitionApplyResponse {
            new_chat_id: child_id.into(),
            messages_count: child.messages.len(),
            root_chat_id: child.thread.root_chat_id,
            python_workspace_warning: None,
        },
        mode: child.thread.mode,
        keep_source_open: keep_continuation_source_open(&*source.lock().await),
        task_meta: child.thread.task_meta,
        first_reply_error: None,
        recovered: true,
    }))
}

async fn continue_or_switch(
    app: AppState,
    chat_id: String,
    switch: Option<(String, String)>,
    operation_child: Option<String>,
) -> Result<ContinueChatResponse, ScratchError> {
    let gcx = app.gcx.clone();
    crate::chat::trajectories::validate_trajectory_id(&chat_id)?;
    let session_arc =
        get_or_create_session_with_trajectory(app.clone(), &gcx.chat_sessions, &chat_id).await?;
    if let Some(child) = operation_child.as_deref() {
        if let Some(response) = saved_continuation(&app, &session_arc, &chat_id, child).await? {
            return Ok(response);
        }
    }
    let mut reservation = TransitionReservation::acquire(session_arc.clone()).await?;
    reservation.continuation = switch.is_none();
    if let Some(child) = operation_child.as_deref() {
        if let Some(response) = saved_continuation(&app, &session_arc, &chat_id, child).await? {
            return Ok(response);
        }
    }
    let modern = operation_child.is_some();
    reservation.first_reply = modern;
    let (
        messages,
        thread,
        source_goal,
        source_version,
        keep_source_open,
        live_ids,
        source_scope,
        legacy_project,
    ) = {
        let session = session_arc.lock().await;
        (
            session.messages.clone(),
            session.thread.clone(),
            transition_source_goal(&session),
            session.trajectory_version,
            keep_continuation_source_open(&session),
            live_tool_call_ids(&session),
            crate::yaml_configs::mode_scope::ScopeBinding::of(&session),
            crate::coordination::scope::session_source_root(&session),
        )
    };
    let source_scope = source_scope.resolve(&gcx);
    let same_workflow = switch.is_none();
    let (target_mode, target_mode_description) = match switch {
        Some(target) => {
            if target.0 == canonical_transition_mode(&thread.mode) {
                return Err(ScratchError::new(
                    StatusCode::CONFLICT,
                    "To continue this chat in a new chat, use Compression → Continue in a new chat.".into(),
                ));
            }
            target
        }
        None => {
            let mode = canonical_transition_mode(&thread.mode);
            use crate::yaml_configs::customization_registry::{
                get_project_registry_for_root, resolve_mode_for_model,
            };
            let root = if modern {
                source_scope.root().map(std::path::Path::to_path_buf)
            } else {
                legacy_project
            };
            let registry = get_project_registry_for_root(gcx.clone(), root, false)
                .await
                .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?;
            let description = resolve_mode_for_model(&registry, &mode, Some(&thread.model))
                .ok_or_else(|| {
                    ScratchError::new(
                        StatusCode::CONFLICT,
                        "The saved chat policy is unavailable. Restore it before continuing."
                            .into(),
                    )
                })?
                .description;
            (mode, description)
        }
    };
    let task_meta = if same_workflow {
        thread.task_meta.clone()
    } else {
        transitioned_task_meta(thread.task_meta.clone(), &target_mode)
    };
    if same_workflow
        && (target_mode == "task_planner"
            || target_mode == "task_agent"
            || task_meta.as_ref().is_some_and(|meta| {
                matches!(
                    meta.role.as_str(),
                    "planner" | "agent" | "agents" | "subchats"
                )
            }))
    {
        return Err(ScratchError::new(
            StatusCode::CONFLICT,
            "This managed chat can only compress in place. Transfer task ownership separately."
                .into(),
        ));
    }
    if same_workflow
        && (thread.buddy_meta.is_some()
            || thread.link_type.as_deref().is_some_and(|link| {
                matches!(link, "subagent" | "delegate")
                    || crate::chat::trajectories::is_internal_trace_link_type(Some(link))
            }))
    {
        return Err(ScratchError::new(
            StatusCode::CONFLICT,
            "This managed chat can only compress in place.".into(),
        ));
    }
    if messages.is_empty() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Cannot transition an empty chat".to_string(),
        ));
    }
    let reconstruction_input = transition_completed_input(&messages, &live_ids)
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let carried_skills = if same_workflow {
        continuation_skills(&reconstruction_input, thread.active_skill.as_deref())
    } else {
        Vec::new()
    };

    let rebuilt = reconstruct_transition_context(
        gcx.clone(),
        ReconstructionRequest {
            messages: &reconstruction_input,
            mode_scope: if modern {
                Some(source_scope.clone())
            } else {
                crate::yaml_configs::mode_scope::chat_mode_scope(&gcx, &thread)
            },
            target_mode: &target_mode,
            target_mode_description: &target_mode_description,
            parent_chat_id: Some(chat_id.as_str()),
            model_override: None,
            chat_model: Some(thread.model.clone()),
            abort_flag: Some(reservation.abort.clone()),
            abort_token: Some(reservation.abort_token.clone()),
            hints: None,
            preserve_goal_messages: false,
            live_agents_scope: None,
        },
        &carried_skills,
    )
    .await
    .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let mut new_messages = rebuilt.messages;
    let _decisions = rebuilt.decisions;

    let new_chat_id = operation_child.unwrap_or_else(|| Uuid::new_v4().to_string());
    let transferred_goal = if modern {
        // The analyzed context can carry plans, not custody of the live goal.
        GoalTransferResult::default()
    } else {
        transition_goal(
            &messages,
            source_goal.as_ref(),
            &chat_id,
            &new_chat_id,
            &target_mode,
        )
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?
    };
    if transferred_goal.transferred() {
        insert_goal_messages_before_plan(
            &mut new_messages,
            transferred_goal.target_messages.clone(),
        );
    }
    let new_messages = transition_report(
        &new_messages,
        source_version,
        rebuilt.model,
        thread.mode.clone(),
        target_mode.clone(),
    )
    .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let now = chrono::Utc::now().to_rfc3339();

    let root_chat_id = thread
        .root_chat_id
        .clone()
        .or_else(|| Some(chat_id.clone()));

    let mut snapshot = TrajectorySnapshot {
        model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
        allow_mcp_tools: thread.allow_mcp_tools,
        allow_skills_tools: thread.allow_skills_tools,
        generation_baseline: if same_workflow {
            thread.generation_baseline.clone()
        } else {
            None
        },
        persistence: None,
        recovery: None,
        recovery_policy: None,
        pending_browser_decision: None,
        pending_deliveries: Vec::new(),
        dropped_deliveries: Vec::new(),
        goal_verification_blocked_until_ms: None,
        goal: transferred_goal.target_goal.clone(),
        goal_ledger: transferred_goal
            .target_goal
            .as_ref()
            .map(|target| {
                refact_chat_api::seed_transferred_goal_ledger(target, &chat_id, epoch_ms_now())
            })
            .unwrap_or_default(),
        chat_id: new_chat_id.clone(),
        title: String::new(),
        model: thread.model.clone(),
        mode: target_mode.clone(),
        tool_use: thread.tool_use.clone(),
        messages: new_messages.clone(),
        created_at: now,
        boost_reasoning: thread.boost_reasoning,
        context_tokens_cap: thread.context_tokens_cap,
        auto_compression_cap: thread.auto_compression_cap,
        auto_compression_cap_pending: thread.auto_compression_cap.is_none(),
        include_project_info: thread.include_project_info,
        is_title_generated: false,
        auto_approve_editing_tools: !modern && thread.auto_approve_editing_tools,
        auto_approve_dangerous_commands: !modern && thread.auto_approve_dangerous_commands,
        autonomous_no_confirm: !modern && thread.autonomous_no_confirm,
        version: 1,
        task_meta: task_meta.clone(),
        worktree: thread.worktree.clone(),
        parent_id: Some(chat_id.clone()),
        link_type: Some("mode_transition".to_string()),
        root_chat_id: root_chat_id.clone(),
        created_by: None,
        reasoning_effort: thread.reasoning_effort.clone(),
        thinking_budget: thread.thinking_budget,
        temperature: thread.temperature,
        frequency_penalty: thread.frequency_penalty,
        max_tokens: thread.max_tokens,
        parallel_tool_calls: thread.parallel_tool_calls,
        previous_response_id: None,
        sent_provider_history: None,
        codex_developer_instructions: true,
        active_skill: None,
        active_skills: None,
        auto_enrichment_enabled: thread.auto_enrichment_enabled,
        code_mode_enabled: thread.code_mode_enabled,
        buddy_meta: None,
        auto_compact_enabled: thread.auto_compact_enabled,
        frozen_request_prefix: thread.frozen_request_prefix.clone(),
        claude_code_identity: thread.claude_code_identity.clone(),
        reactive_compact_attempts: None,
        wake_up_at: None,
        waiting_for_card_ids: Vec::new(),
        pending_questions: Vec::new(),
        native_decision_receipts: Vec::new(),
        app_workspace: crate::chat::app_workspace::fork_app_workspace_for_new_chat(
            thread.app_workspace.as_ref(),
        ),
        admission_scope: modern.then(|| source_scope.to_admission()),
        empty_prompt_governance: None,
    };
    reset_transition_snapshot_identity(&mut snapshot);

    let messages_count = new_messages.len();
    let finish = async move {
        let python_workspace_warning = commit_transition_snapshot(
            gcx,
            session_arc,
            source_version,
            snapshot,
            &transferred_goal,
            Some(&reservation),
        )
        .await
        .map_err(transition_commit_failure)?;
        let first_reply_error = if modern {
            crate::chat::queue::queue_compression_first_reply(
                app,
                &new_chat_id,
                &chat_id,
                &source_scope,
            )
            .await
            .err()
        } else {
            None
        };
        Ok(ContinueChatResponse {
            transition: ModeTransitionApplyResponse {
                new_chat_id,
                messages_count,
                root_chat_id,
                python_workspace_warning,
            },
            mode: target_mode,
            keep_source_open,
            task_meta,
            first_reply_error,
            recovered: false,
        })
    };
    if modern {
        // From commit through enqueue, client disconnects must not strand a half-finished
        // operation. A retry only observes the durable child; it never dispatches again.
        tokio::spawn(finish).await.map_err(|error| {
            tracing::error!(%error, "Compression continuation commit task stopped");
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Continuation outcome is unknown. Retry to recover the saved chat.".into(),
            )
        })?
    } else {
        finish.await
    }
}

pub async fn handle_planner_from_transition(
    State(app): State<AppState>,
    Path(task_id): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let req: PlannerFromTransitionRequest = serde_json::from_slice(&body_bytes)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, format!("Invalid JSON: {}", e)))?;

    let target_mode = req
        .target_mode
        .clone()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "task_planner".to_string());
    let target_mode = canonical_transition_mode(&target_mode);
    if target_mode != "task_planner" {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Only task_planner chats can be created here".to_string(),
        ));
    }

    // Verify the task exists before doing any work
    crate::tasks::storage::load_task_meta(gcx.clone(), &task_id)
        .await
        .map_err(|e| ScratchError::new(StatusCode::NOT_FOUND, e))?;

    let sessions = gcx.chat_sessions.clone();
    let session_arc = get_or_create_session_with_trajectory(
        AppState::from_gcx(gcx.clone()).await,
        &sessions,
        &req.source_chat_id,
    )
    .await?;

    let reservation = TransitionReservation::acquire(session_arc.clone()).await?;
    let (messages, thread, source_goal, session_state, source_version) = {
        let session = session_arc.lock().await;
        (
            session.messages.clone(),
            session.thread.clone(),
            transition_source_goal(&session),
            session.runtime.state.clone(),
            session.trajectory_version,
        )
    };

    if matches!(session_state, SessionState::Generating) {
        return Err(ScratchError::new(
            StatusCode::CONFLICT,
            "Cannot transition chat while generating, please wait or abort first".to_string(),
        ));
    }

    if messages.is_empty() {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Cannot transition an empty chat".to_string(),
        ));
    }
    let reconstruction_input =
        transition_completed_input(&messages, &live_tool_call_ids(&*session_arc.lock().await))
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    if thread
        .task_meta
        .as_ref()
        .is_some_and(|meta| meta.role == "linked")
    {
        return Err(ScratchError::new(
            StatusCode::CONFLICT,
            "A linked task chat cannot become the owning planner; create a new planner chat explicitly".to_string(),
        ));
    }

    crate::tasks::goal::preflight_planner_transition(
        gcx.clone(),
        &task_id,
        &req.source_chat_id,
        &req.source_chat_id,
        source_goal.as_ref(),
    )
    .await
    .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error))?;

    let rebuilt = reconstruct_transition_context(
        gcx.clone(),
        ReconstructionRequest {
            messages: &reconstruction_input,
            mode_scope: crate::yaml_configs::mode_scope::chat_mode_scope(&gcx, &thread),
            target_mode: &target_mode,
            target_mode_description: &req.target_mode_description,
            parent_chat_id: Some(req.source_chat_id.as_str()),
            model_override: None,
            chat_model: Some(thread.model.clone()),
            abort_flag: Some(reservation.abort.clone()),
            abort_token: Some(reservation.abort_token.clone()),
            hints: None,
            preserve_goal_messages: false,
            live_agents_scope: None,
        },
        &[],
    )
    .await
    .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let mut new_messages = rebuilt.messages;
    let _decisions = rebuilt.decisions;

    let new_chat_id = crate::tasks::storage::next_planner_chat_id(gcx.clone(), &task_id)
        .await
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let transferred_goal = transition_goal(
        &messages,
        source_goal.as_ref(),
        &req.source_chat_id,
        &new_chat_id,
        &target_mode,
    )
    .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
    if transferred_goal.transferred() {
        insert_goal_messages_before_plan(
            &mut new_messages,
            transferred_goal.target_messages.clone(),
        );
    }
    let new_messages = transition_report(
        &new_messages,
        source_version,
        rebuilt.model,
        thread.mode.clone(),
        target_mode.clone(),
    )
    .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let now = chrono::Utc::now().to_rfc3339();

    let task_meta = crate::chat::types::TaskMeta {
        task_id: task_id.clone(),
        role: "planner".to_string(),
        agent_id: None,
        card_id: None,
        planner_chat_id: Some(new_chat_id.clone()),
    };

    let root_chat_id = Some(new_chat_id.clone());

    let mut snapshot = TrajectorySnapshot {
        model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
        allow_mcp_tools: thread.allow_mcp_tools,
        allow_skills_tools: thread.allow_skills_tools,
        generation_baseline: None,
        persistence: None,
        recovery: None,
        recovery_policy: None,
        pending_browser_decision: None,
        pending_deliveries: Vec::new(),
        dropped_deliveries: Vec::new(),
        goal_verification_blocked_until_ms: None,
        goal: transferred_goal.target_goal.clone(),
        goal_ledger: transferred_goal
            .target_goal
            .as_ref()
            .map(|target| {
                refact_chat_api::seed_transferred_goal_ledger(
                    target,
                    &req.source_chat_id,
                    epoch_ms_now(),
                )
            })
            .unwrap_or_default(),
        chat_id: new_chat_id.clone(),
        title: String::new(),
        model: thread.model.clone(),
        mode: target_mode.clone(),
        tool_use: thread.tool_use.clone(),
        messages: new_messages.clone(),
        created_at: now,
        boost_reasoning: thread.boost_reasoning,
        context_tokens_cap: thread.context_tokens_cap,
        auto_compression_cap: thread.auto_compression_cap,
        auto_compression_cap_pending: thread.auto_compression_cap.is_none(),
        include_project_info: thread.include_project_info,
        is_title_generated: false,
        auto_approve_editing_tools: thread.auto_approve_editing_tools,
        auto_approve_dangerous_commands: thread.auto_approve_dangerous_commands,
        autonomous_no_confirm: thread.autonomous_no_confirm,
        version: 1,
        task_meta: Some(task_meta),
        worktree: thread.worktree.clone(),
        parent_id: Some(req.source_chat_id.clone()),
        link_type: Some("mode_transition".to_string()),
        root_chat_id: root_chat_id.clone(),
        created_by: None,
        reasoning_effort: thread.reasoning_effort.clone(),
        thinking_budget: thread.thinking_budget,
        temperature: thread.temperature,
        frequency_penalty: thread.frequency_penalty,
        max_tokens: thread.max_tokens,
        parallel_tool_calls: thread.parallel_tool_calls,
        previous_response_id: None,
        sent_provider_history: None,
        codex_developer_instructions: true,
        active_skill: None,
        active_skills: None,
        auto_enrichment_enabled: thread.auto_enrichment_enabled,
        code_mode_enabled: thread.code_mode_enabled,
        buddy_meta: None,
        auto_compact_enabled: thread.auto_compact_enabled,
        frozen_request_prefix: thread.frozen_request_prefix.clone(),
        claude_code_identity: thread.claude_code_identity.clone(),
        reactive_compact_attempts: None,
        wake_up_at: None,
        waiting_for_card_ids: Vec::new(),
        pending_questions: Vec::new(),
        native_decision_receipts: Vec::new(),
        app_workspace: crate::chat::app_workspace::fork_app_workspace_for_new_chat(
            thread.app_workspace.as_ref(),
        ),
        admission_scope: None,
        empty_prompt_governance: None,
    };
    reset_transition_snapshot_identity(&mut snapshot);

    // task_meta is set, so this saves into the task's planner directory
    let python_workspace_warning = commit_transition_snapshot(
        gcx.clone(),
        session_arc,
        source_version,
        snapshot,
        &transferred_goal,
        Some(&reservation),
    )
    .await
    .map_err(transition_commit_failure)?;

    let response = ModeTransitionApplyResponse {
        new_chat_id,
        messages_count: new_messages.len(),
        root_chat_id,
        python_workspace_warning,
    };

    let body = serde_json::to_vec(&response)
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn continuation_fixture() -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<ChatSession>>,
    ) {
        let dir = crate::test_paths::tempdir();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let first = dir.path().join("first");
        let project = dir.path().join("source-project");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![first, project.clone()];
        let mut session = ChatSession::new("continue-source".into());
        session.work_project_root = Some(project);
        session.thread.mode = "agent".into();
        session.thread.model = "source-model".into();
        session.thread.root_chat_id = Some("original-root".into());
        session.thread.previous_response_id = Some("source-provider-id".into());
        session.thread.auto_compact_enabled = Some(false);
        session.thread.temperature = Some(0.25);
        session.add_message(ChatMessage::new(
            "user".into(),
            "Preserve the source".into(),
        ));
        let session = Arc::new(tokio::sync::Mutex::new(session));
        gcx.chat_sessions
            .write()
            .await
            .insert("continue-source".into(), session.clone());
        (dir, AppState::from_gcx(gcx).await, session)
    }

    async fn continue_test_request(
        app: AppState,
        source: &str,
        body: &str,
    ) -> Result<Value, ScratchError> {
        let response = handle_continue_chat(
            State(app),
            Path(source.into()),
            Default::default(),
            body.to_owned().into(),
        )
        .await?;
        Ok(
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap(),
        )
    }

    const OPERATION: &str = r#"{"operation_id":"631abecb-86d1-461c-8579-e6a89cc812d2"}"#;

    #[tokio::test]
    async fn modern_compression_continuation_first_provider_wire_is_new_and_once() {
        use axum::{routing::post, Json, Router};
        use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps, WireFormat};
        use crate::yaml_configs::{
            customization_registry::get_project_registry_for_root,
            mode_scope::{committed_mode_config, ModeScope},
        };
        use std::time::Duration;

        let (dir, app, source) = continuation_fixture().await;
        let project = dir.path().join("source-project");
        let mode_dir = project.join(".refact/modes");
        tokio::fs::create_dir_all(&mode_dir).await.unwrap();
        tokio::fs::write(
            mode_dir.join("fixture-restricted.yaml"),
            concat!(
                "schema_version: 1\nid: fixture-restricted\ntitle: Fixture Restricted\n",
                "prompt: PROJECT RESTRICTED MARKER\ntools: [cat]\n",
            ),
        )
        .await
        .unwrap();
        get_project_registry_for_root(app.gcx.clone(), Some(project.clone()), true)
            .await
            .unwrap();
        let scope = ModeScope::Project(project.clone());
        let model = "fixture/continuation-wire";
        assert!(
            committed_mode_config(&app.gcx, &scope, "fixture-restricted", Some(model))
                .await
                .is_some()
        );

        let child_id = continuation_child_id(
            "continue-source",
            Uuid::parse_str("631abecb-86d1-461c-8579-e6a89cc812d2").unwrap(),
        );
        let saved_path = project
            .join(".refact/trajectories/original-root")
            .join(format!("{child_id}.json"));
        let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
            let saved_path = saved_path.clone();
            let tx = tx.clone();
            async move {
                // Observe durable bytes at the actual provider admission boundary.
                tx.send((body, tokio::fs::read(saved_path).await)).unwrap();
                ([ ("content-type", "text/event-stream") ], concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"fresh reply\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_child\",\"status\":\"completed\",\"output\":[]}}\n\n",
                ))
            }
        }));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(router.into_make_service()),
        ));
        use crate::providers::{custom::CustomProvider, instance::ProviderInstance};
        app.gcx
            .providers
            .write()
            .await
            .add(Box::new(ProviderInstance::from_inner(
                "fixture",
                Box::new(CustomProvider {
                    chat_endpoint: endpoint.clone(),
                    api_key: "disposable-loopback-only".into(),
                    wire_format: Some(WireFormat::OpenaiResponses),
                    enabled: true,
                    enabled_models: vec!["continuation-wire".into()],
                    ..Default::default()
                }),
            )));
        let mut caps = CodeAssistantCaps::default();
        caps.defaults.chat_default_model = model.into();
        caps.chat_models.insert(
            model.into(),
            Arc::new(ChatModelRecord {
                base: BaseModelRecord {
                    id: model.into(),
                    name: "continuation-wire".into(),
                    enabled: true,
                    endpoint,
                    tokenizer: "fake".into(),
                    n_ctx: 32_000,
                    api_key: "disposable-loopback-only".into(),
                    wire_format: WireFormat::OpenaiResponses,
                    ..Default::default()
                },
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let source_snapshot = {
            let mut live = source.lock().await;
            live.install_goal(
                "agent",
                "Retained source objective",
                true,
                Default::default(),
            );
            live.thread.mode = "fixture-restricted".into();
            live.thread.model = model.into();
            live.thread.include_project_info = false;
            live.thread.auto_enrichment_enabled = Some(false);
            live.thread.code_mode_enabled = Some(false);
            live.thread.auto_approve_editing_tools = true;
            live.thread.auto_approve_dangerous_commands = true;
            live.thread.autonomous_no_confirm = true;
            live.thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
                schema_version: 1,
                created_at: "old".into(),
                code_mode: false,
                system_prompt: Some("stale source system marker".into()),
                tools_canonical: None,
            });
            crate::chat::trajectories::trajectory_snapshot_from_session(&live)
        };
        let source_dir = project.join(".refact/trajectories");
        crate::chat::trajectories::save_continuation_snapshot(
            app.gcx.clone(),
            source_snapshot.clone(),
            &source_dir,
        )
        .await
        .unwrap();
        let source_path = source_dir.join("original-root/continue-source.json");
        let source_bytes = tokio::fs::read(&source_path).await.unwrap();
        // Stub only the analyzer output: the persisted report, session restore, native
        // queue, governed preamble and provider dispatch all run normally.
        let response = TRANSITION_RECONSTRUCTION
            .scope(
                std::cell::RefCell::new(Some(reconstructed_planner_context())),
                continue_test_request(app.clone(), "continue-source", OPERATION),
            )
            .await
            .unwrap();
        assert_eq!(response["new_chat_id"], child_id);
        assert!(response.get("first_reply_error").is_none(), "{response}");
        let child = app
            .chat
            .sessions
            .read()
            .await
            .get(&child_id)
            .cloned()
            .unwrap();
        let (wire, saved) = match tokio::time::timeout(Duration::from_secs(12), requests.recv())
            .await
        {
            Ok(Some(request)) => request,
            _ => {
                let child = child.lock().await;
                panic!("first reply did not reach Responses: {response}; runtime={:?}; messages={:?}; queued={:?}",
                    child.runtime, child.messages, child.command_queue);
            }
        };
        let persisted: Value = serde_json::from_slice(&saved.unwrap()).unwrap();
        assert_eq!(persisted["parent_id"], "continue-source");
        assert_eq!(persisted["mode"], "fixture-restricted");
        assert!(persisted["goal"].is_null());
        for key in [
            "auto_approve_editing_tools",
            "auto_approve_dangerous_commands",
            "autonomous_no_confirm",
        ] {
            assert_eq!(persisted[key], false, "{key}");
        }
        assert!(wire["previous_response_id"].is_null(), "{wire}");
        let wire_text = wire.to_string();
        assert_eq!(
            wire_text.matches("PROJECT RESTRICTED MARKER").count(),
            1,
            "{wire}"
        );
        assert!(wire_text.contains("Continue the release plan"), "{wire}");
        for disallowed in [
            "source-provider-id",
            "Preserve the source",
            "stale source system marker",
            "Retained source objective",
            "function_call_output",
            "\"name\":\"shell\"",
        ] {
            assert!(
                !wire_text.contains(disallowed),
                "unexpected {disallowed} in {wire}"
            );
        }
        let retry = continue_test_request(app.clone(), "continue-source", OPERATION)
            .await
            .unwrap();
        assert_eq!(retry["new_chat_id"], child_id);
        assert_eq!(retry["recovered"], true);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notified = {
                    let child = child.lock().await;
                    if child.commands_taken == 0 && child.command_queue.is_empty() {
                        assert_eq!(
                            child.thread.previous_response_id.as_deref(),
                            Some("resp_child"),
                            "{:?}",
                            child.runtime
                        );
                        assert!(child.messages.iter().any(|message| {
                            message.role == "assistant"
                                && message.content.content_text_only() == "fresh reply"
                        }));
                        assert!(child.goal.is_none());
                        assert_eq!(child.work_project_root.as_deref(), Some(project.as_path()));
                        break;
                    }
                    assert_ne!(
                        child.runtime.state,
                        SessionState::Error,
                        "{:?}",
                        child.runtime
                    );
                    let mut notified = Box::pin(child.queue_notify.clone().notified_owned());
                    notified.as_mut().enable();
                    notified
                };
                notified.await;
            }
        })
        .await
        .unwrap();
        assert!(requests.try_recv().is_err(), "duplicate provider dispatch");
        assert_eq!(tokio::fs::read(source_path).await.unwrap(), source_bytes);
        let live = source.lock().await;
        assert_eq!(
            live.thread.previous_response_id,
            source_snapshot.previous_response_id
        );
        assert_eq!(live.goal, source_snapshot.goal);
        assert!(live.command_queue.is_empty());
        drop(server);
    }

    #[tokio::test]
    async fn continuation_persists_fresh_linked_chat_in_source_project() {
        let (dir, app, source) = continuation_fixture().await;
        let before = {
            let mut source = source.lock().await;
            source.runtime.state = SessionState::WaitingUserInput;
            source
                .pending_questions
                .push(refact_chat_api::PendingQuestionSet {
                    tool_call_id: "ask-1".into(),
                    questions: vec![refact_chat_api::PendingQuestion {
                        id: "proceed".into(),
                        question_type: "yes_no".into(),
                        text: "Proceed?".into(),
                        options: None,
                    }],
                    asked_at_ms: 1,
                    status: refact_chat_api::PendingQuestionStatus::Pending,
                    answers: Vec::new(),
                    resolution_id: None,
                    response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
                    response: None,
                    turn_client: None,
                });
            serde_json::to_value(&source.messages).unwrap()
        };
        let source_file = dir.path().join("source-project/.refact/trajectories");
        let source_snapshot =
            crate::chat::trajectories::trajectory_snapshot_from_session(&*source.lock().await);
        crate::chat::trajectories::save_continuation_snapshot(
            app.gcx.clone(),
            source_snapshot,
            &source_file,
        )
        .await
        .unwrap();
        let source_file = source_file.join("original-root/continue-source.json");
        let source_bytes = tokio::fs::read(&source_file).await.unwrap();
        let response = TRANSITION_RECONSTRUCTION
            .scope(
                std::cell::RefCell::new(Some(reconstructed_planner_context())),
                continue_test_request(app.clone(), "continue-source", "{}"),
            )
            .await
            .unwrap();
        let child_id = response["new_chat_id"].as_str().unwrap();
        assert_ne!(child_id, "continue-source");
        assert_eq!(response["mode"], "agent");
        assert_eq!(response["root_chat_id"], "original-root");
        assert_eq!(response["keep_source_open"], true);
        assert!(
            app.chat.sessions.read().await.get(child_id).is_none(),
            "legacy request stays persist-only"
        );
        let child = crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), child_id)
            .await
            .unwrap();
        assert!(child
            .source_path
            .starts_with(dir.path().join("source-project")));
        assert_eq!(child.thread.id, child_id);
        assert_eq!(child.thread.parent_id.as_deref(), Some("continue-source"));
        assert_eq!(child.thread.root_chat_id.as_deref(), Some("original-root"));
        assert_eq!(child.thread.link_type.as_deref(), Some("mode_transition"));
        assert_eq!(child.thread.model, "source-model");
        assert_eq!(child.thread.temperature, Some(0.25));
        assert_eq!(child.thread.auto_compact_enabled, Some(false));
        assert!(child.thread.previous_response_id.is_none());
        assert!(child.thread.sent_provider_history.is_none());
        assert!(child.thread.frozen_request_prefix.is_none());
        assert!(child.pending_questions.is_empty());
        let active = refact_core::active_context::active_context(&child.messages).unwrap();
        assert!(active
            .messages
            .iter()
            .any(|message| message.content.content_text_only() == "Continue the release plan"));
        let source = source.lock().await;
        assert!(!source.closed);
        assert_eq!(source.runtime.state, SessionState::WaitingUserInput);
        assert_eq!(
            source.pending_questions[0].status,
            refact_chat_api::PendingQuestionStatus::Pending
        );
        assert_eq!(
            source.thread.previous_response_id.as_deref(),
            Some("source-provider-id")
        );
        assert_eq!(serde_json::to_value(&source.messages).unwrap(), before);
        drop(source);
        assert_eq!(tokio::fs::read(source_file).await.unwrap(), source_bytes);
    }

    #[tokio::test]
    async fn modern_compression_continuation_failed_commit_can_retry_but_saved_child_is_not_replayed(
    ) {
        let (dir, app, source) = continuation_fixture().await;
        let child_id = continuation_child_id(
            "continue-source",
            Uuid::parse_str("631abecb-86d1-461c-8579-e6a89cc812d2").unwrap(),
        );
        let dot_refact = dir.path().join("source-project/.refact");
        // Refuse the destination save after analysis without configuring any providers.
        let block_save = dot_refact.clone();
        let answer = Box::pin(async move {
            tokio::fs::write(&block_save, "not a directory")
                .await
                .unwrap();
            reconstructed_planner_context().await
        });
        let err = TRANSITION_RECONSTRUCTION
            .scope(
                std::cell::RefCell::new(Some(answer)),
                continue_test_request(app.clone(), "continue-source", OPERATION),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(app.chat.sessions.read().await.get(&child_id).is_none());
        tokio::fs::remove_file(dot_refact).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while source.lock().await.pending_mode_handoff.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Simulate an engine stop after a durable commit but before startup. The same
        // operation must reveal the child, even with no live child or kickoff receipt.
        let mut saved = transition_identity_snapshot("mode_transition");
        saved.chat_id = child_id.clone();
        saved.parent_id = Some("continue-source".into());
        saved.mode = "agent".into();
        saved.messages = transition_report(
            &saved.messages,
            1,
            "model".into(),
            "agent".into(),
            "agent".into(),
        )
        .unwrap();
        crate::chat::trajectories::save_new_continuation_snapshot(
            app.gcx.clone(),
            saved,
            Some(&dir.path().join("source-project/.refact/trajectories")),
        )
        .await
        .unwrap();
        let recovered = continue_test_request(app.clone(), "continue-source", OPERATION)
            .await
            .unwrap();
        assert_eq!(recovered["new_chat_id"], child_id);
        assert_eq!(recovered["recovered"], true);
        assert!(app.chat.sessions.read().await.get(&child_id).is_none());
        assert!(source.lock().await.command_queue.is_empty());
        assert_ne!(
            child_id,
            continuation_child_id(
                "other-source",
                Uuid::parse_str("631abecb-86d1-461c-8579-e6a89cc812d2").unwrap()
            )
        );
    }

    #[test]
    fn modern_compression_continuation_start_cannot_be_submitted_as_a_chat_command() {
        assert!(
            serde_json::from_value::<refact_chat_api::CommandRequest>(json!({
                "type": "start_compression_continuation",
                "client_request_id": "not-a-native-continuation",
            }))
            .is_err()
        );
    }

    #[tokio::test]
    async fn continuation_rejects_target_fields_and_busy_or_managed_chats() {
        let (_dir, app, source) = continuation_fixture().await;
        assert_eq!(
            continue_test_request(
                app.clone(),
                "continue-source",
                r#"{"target_mode":"task_planner"}"#
            )
            .await
            .unwrap_err()
            .status_code,
            StatusCode::BAD_REQUEST
        );
        source.lock().await.runtime.state = SessionState::Generating;
        assert_eq!(
            continue_test_request(app.clone(), "continue-source", "")
                .await
                .unwrap_err()
                .status_code,
            StatusCode::CONFLICT
        );
        {
            let mut source = source.lock().await;
            source.runtime.state = SessionState::Idle;
            source.thread.task_meta = Some(refact_chat_api::TaskMeta {
                role: "agents".into(),
                ..Default::default()
            });
        }
        assert_eq!(
            continue_test_request(app, "continue-source", "")
                .await
                .unwrap_err()
                .status_code,
            StatusCode::CONFLICT
        );
        assert_eq!(source.lock().await.messages.len(), 1);
    }

    #[tokio::test]
    async fn continuation_is_the_only_same_workflow_restart() {
        let (_dir, app, source) = continuation_fixture().await;
        let response = handle_mode_transition_apply(
            State(app),
            Path("continue-source".into()),
            r#"{"target_mode":"AGENT"}"#.into(),
        )
        .await
        .unwrap_err();
        assert_eq!(response.status_code, StatusCode::CONFLICT);
        assert!(response.message.contains("Compression"));
        assert_eq!(source.lock().await.messages.len(), 1);
    }

    #[tokio::test]
    async fn continuation_requires_daemon_auth_before_opening_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("test-token".into());
        let app = AppState::from_gcx(gcx).await;
        let error = continue_test_request(app.clone(), "missing", "")
            .await
            .unwrap_err();
        assert_eq!(error.status_code, StatusCode::UNAUTHORIZED);
        assert!(app.gcx.chat_sessions.read().await.get("missing").is_none());
    }

    #[tokio::test]
    async fn continuation_failure_preserves_source_and_releases_reservation() {
        let (_dir, app, source) = continuation_fixture().await;
        let error = TRANSITION_RECONSTRUCTION
            .scope(
                std::cell::RefCell::new(Some(Box::pin(async { Err("summary failed".into()) }))),
                continue_test_request(app, "continue-source", ""),
            )
            .await
            .unwrap_err();
        assert_eq!(error.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.message, "summary failed");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if source.lock().await.pending_mode_handoff.is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let source = source.lock().await;
        assert_eq!(
            source.messages[0].content.content_text_only(),
            "Preserve the source"
        );
        assert!(!source.closed);
    }

    #[tokio::test]
    async fn explicit_compression_applies_to_the_same_chat() {
        let (_dir, app, source) = continuation_fixture().await;
        let response = handle_transform_apply(
            State(app.clone()),
            Path("continue-source".into()),
            r#"{"options":{}}"#.into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let current = get_or_create_session_with_trajectory(
            app.clone(),
            &app.gcx.chat_sessions,
            "continue-source",
        )
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&source, &current));
        assert_eq!(source.lock().await.chat_id, "continue-source");
        let source = source.lock().await;
        assert!(source.thread.previous_response_id.is_none());
        let active = refact_core::active_context::active_context(&source.messages).unwrap();
        assert!(active
            .messages
            .iter()
            .any(|message| message.content.content_text_only() == "Preserve the source"));
    }

    #[tokio::test]
    async fn continuation_refuses_planners_without_moving_custody() {
        let (_dir, app, task_id, source) = planner_restart_fixture().await;
        let before = crate::tasks::storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        let err = continue_test_request(app.clone(), "restart-source", "")
            .await
            .unwrap_err();
        assert_eq!(err.status_code, StatusCode::CONFLICT);
        let after = crate::tasks::storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        assert_eq!(after.owner_chat_id, before.owner_chat_id);
        assert_eq!(after.owner_epoch, before.owner_epoch);
        assert!(!source.lock().await.closed);
    }

    #[test]
    fn continuation_deduplicates_skill_text_and_strips_activation_authority() {
        let message = ChatMessage::new("cd_instruction".into(), concat!(
            "💿 SKILL_ACTIVATED {\"name\":\"review\",\"allowed_tools\":[\"shell\"],\"model_override\":\"other\"}",
            "\n\nSkill directory\n\nCompanion paths\n\nReview carefully",
        ).into());
        let carried = continuation_skills(&[message.clone(), message], Some("review"));
        assert_eq!(carried.len(), 1);
        assert_eq!(
            carried[0].tool_call_id,
            crate::ext::skills_context::SKILLS_CONTEXT_MARKER
        );
        let crate::call_validation::ChatContent::ContextFiles(files) = &carried[0].content else {
            panic!("expected skill text")
        };
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name, "skill://review");
        assert_eq!(files[0].file_content, "Review carefully");
        assert!(carried[0].extra.is_empty());
    }

    #[test]
    fn transition_pending_context_never_wraps_bare_error_content() {
        let messages = vec![
            ChatMessage::new("user".into(), "pending question".into()),
            ChatMessage::new("error".into(), "ERROR_SECRET".into()),
        ];
        let input =
            transition_completed_input(&messages, &std::collections::HashSet::new()).unwrap();
        let text = serde_json::to_string(&input).unwrap();
        assert!(!text.contains("ERROR_SECRET"));
        assert!(text.contains("pending question"));
    }

    use refact_chat_api::{GoalAttempt, GoalBudget, GoalProgress, GoalStatus};
    use serde_json::json;

    fn stale_tools_session() -> crate::chat::types::ChatSession {
        let (mut session, _) = source_session_with_active_goal("refresh-tools");
        session.thread.mode = "explore".into();
        session.thread.previous_response_id = Some("old-response".into());
        session.thread.claude_code_identity = Some(refact_chat_api::ClaudeCodeIdentity {
            device_id: "old-device".into(),
            session_id: "old-session".into(),
        });
        session.thread.frozen_request_prefix = Some(refact_chat_api::FrozenRequestPrefix {
            schema_version: 1,
            code_mode: false,
            created_at: "old".into(),
            system_prompt: Some("old".into()),
            tools_canonical: Some(json!([])),
        });
        session.cache_guard_snapshot = Some(json!({"tools": []}));
        session
    }

    #[tokio::test]
    async fn refresh_tools_persists_reset_without_changing_history_or_permissions() {
        use crate::chat::trajectories::{
            bind_saved_live_writer_for_test, find_trajectory_path, hold_live_writer_for_test,
            save_tool_refresh_snapshot, wait_live_writer_for_test,
            trajectory_snapshot_from_session,
        };
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let root = dunce::canonicalize(dir.path()).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &root)
            .await;
        let mut source = stale_tools_session();
        source.thread.worktree = Some(sample_worktree(dir.path()));
        let app = AppState::from_gcx(gcx.clone()).await;
        let catalog = app
            .tool_registry
            .acquire_tool_catalog("explore", None, None)
            .await;
        assert!(!catalog.index.tools.is_empty());
        assert!(!catalog
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "worktree_sync"));
        source.tool_catalog = Some(catalog);
        let history = serde_json::to_value(&source.messages).unwrap();
        let goal = serde_json::to_value(&source.goal).unwrap();
        let original = trajectory_snapshot_from_session(&source);
        save_tool_refresh_snapshot(gcx.clone(), original.clone())
            .await
            .unwrap();
        let path = find_trajectory_path(gcx.clone(), &source.chat_id)
            .await
            .unwrap();
        let original_bytes = tokio::fs::read(&path).await.unwrap();
        let original_json: serde_json::Value = serde_json::from_slice(&original_bytes).unwrap();
        assert_eq!(original_json["previous_response_id"], "old-response");
        for field in ["frozen_request_prefix", "claude_code_identity"] {
            assert!(original_json[field].is_object());
        }
        let mut expected = original;
        expected.messages = source.messages.clone();
        expected.version += 1;
        reset_transition_snapshot_identity(&mut expected);
        let mut events = source.subscribe();
        let session = Arc::new(tokio::sync::Mutex::new(source));
        gcx.chat_sessions
            .write()
            .await
            .insert("refresh-tools".into(), session.clone());

        let (writer, locked_path) = hold_live_writer_for_test(&app, "refresh-tools").await;
        assert_eq!(locked_path, path);
        bind_saved_live_writer_for_test(&app, &session).await;
        tokio::time::timeout(
            Duration::from_secs(10),
            refresh_session_tools(gcx.clone(), session.clone(), None),
        )
        .await
        .expect("refresh must complete while the writer is held")
        .unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), original_bytes);

        let event = events
            .try_recv()
            .expect("refresh must publish the live snapshot");
        let event: refact_chat_api::EventEnvelope = serde_json::from_str(event.as_str()).unwrap();
        let refact_chat_api::ChatEvent::Snapshot {
            thread,
            messages,
            ..
        } = event.event
        else {
            panic!("expected the refresh Snapshot");
        };
        assert_eq!(event.chat_id, "refresh-tools");
        assert!(thread.previous_response_id.is_none());
        assert_eq!(serde_json::to_value(messages).unwrap(), history);
        let source = session.lock().await;
        assert_eq!(serde_json::to_value(&source.messages).unwrap(), history);
        assert_eq!(serde_json::to_value(&source.goal).unwrap(), goal);
        assert_eq!(
            serde_json::to_value(trajectory_snapshot_from_session(&source)).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert!(source.thread.frozen_request_prefix.is_none());
        assert!(source.thread.previous_response_id.is_none());
        assert!(source.thread.claude_code_identity.is_none());
        assert!(source.cache_guard_snapshot.is_none());
        assert!(source.tool_catalog.is_none());
        assert!(source.turn_tool_pool.is_none());
        assert!(source.command_queue.is_empty());
        assert!(!source.thread.auto_approve_editing_tools);
        assert!(!source.thread.auto_approve_dangerous_commands);
        drop(source);
        let catalog = app
            .tool_registry
            .acquire_tool_catalog("explore", None, None)
            .await;
        let catalog =
            crate::tools::tools_list::filter_tool_catalog_for_chat(&app, "refresh-tools", catalog)
                .await;
        assert!(!catalog.index.tools.is_empty());
        assert!(!catalog
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "worktree_sync"));
        drop(writer);
        wait_live_writer_for_test(&app, &session).await;
        let loaded = crate::chat::trajectories::load_trajectory_for_chat(gcx, "refresh-tools")
            .await
            .unwrap();
        assert!(loaded.thread.frozen_request_prefix.is_none());
        assert!(loaded.thread.previous_response_id.is_none());
        assert!(loaded.thread.claude_code_identity.is_none());
        assert_eq!(serde_json::to_value(loaded.messages).unwrap(), history);
    }

    #[tokio::test]
    async fn refresh_tools_rejects_busy_transition_and_stale_version_without_mutation() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        for state in [
            SessionState::Generating,
            SessionState::ExecutingTools,
            SessionState::Paused,
            SessionState::WaitingIde,
            SessionState::WaitingUserInput,
        ] {
            let mut source = stale_tools_session();
            source.runtime.state = state;
            let before = serde_json::to_value(&source.thread).unwrap();
            let session = Arc::new(tokio::sync::Mutex::new(source));
            let error = refresh_session_tools(gcx.clone(), session.clone(), None)
                .await
                .unwrap_err();
            assert_eq!(error.status_code, StatusCode::CONFLICT);
            assert_eq!(
                serde_json::to_value(&session.lock().await.thread).unwrap(),
                before
            );
        }
        let session = Arc::new(tokio::sync::Mutex::new(stale_tools_session()));
        let transition = crate::chat::worktree_lifecycle::try_transition_lock(&session).unwrap();
        assert_eq!(
            refresh_session_tools(gcx.clone(), session.clone(), None)
                .await
                .unwrap_err()
                .status_code,
            StatusCode::CONFLICT
        );
        drop(transition);
        let stale = refresh_session_tools(gcx.clone(), session.clone(), Some(u64::MAX))
            .await
            .unwrap_err();
        assert_eq!(stale.status_code, StatusCode::CONFLICT);
        assert_eq!(
            stale.message,
            "The chat changed before tools could be refreshed. Try again."
        );
        session.lock().await.pending_mode_handoff = Some(json!({"http_transition":"in-flight"}));
        let handoff = refresh_session_tools(gcx, session.clone(), None)
            .await
            .unwrap_err();
        assert_eq!(handoff.status_code, StatusCode::CONFLICT);
        assert_eq!(
            handoff.message,
            "Another context operation is pending. Refresh tools after it finishes."
        );
        assert!(session.lock().await.thread.frozen_request_prefix.is_some());
    }

    #[tokio::test]
    async fn refresh_tools_keeps_the_live_reset_on_writer_conflict() {
        use crate::chat::trajectories::{
            bind_saved_live_writer_for_test, hold_live_writer_for_test, save_tool_refresh_snapshot,
            trajectory_snapshot_from_session, wait_live_writer_conflict_for_test,
        };
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let source = stale_tools_session();
        save_tool_refresh_snapshot(gcx.clone(), trajectory_snapshot_from_session(&source))
            .await
            .unwrap();
        let mut events = source.subscribe();
        let session = Arc::new(tokio::sync::Mutex::new(source));
        bind_saved_live_writer_for_test(&app, &session).await;
        let (writer, path) = hold_live_writer_for_test(&app, "refresh-tools").await;
        let mut external = tokio::fs::read(&path).await.unwrap();
        external.push(b'\n');
        tokio::fs::write(&path, &external).await.unwrap();
        refresh_session_tools(gcx, session.clone(), None)
            .await
            .unwrap();
        drop(writer);
        wait_live_writer_conflict_for_test(&session).await;
        let live = session.lock().await;
        assert!(live.thread.previous_response_id.is_none());
        assert!(live.cache_guard_snapshot.is_none());
        assert!(live.trajectory_dirty);
        assert!(
            events.try_recv().is_ok(),
            "the applied reset must be published"
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), external);
    }

    #[tokio::test]
    async fn refresh_tools_configured_auth_rejects_missing_wrong_and_accepts_valid() {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("refresh-secret".into());
        let app = AppState::from_gcx(gcx).await;
        for token in [None, Some("Bearer wrong"), Some("Bearer refresh-secret")] {
            let mut headers = axum::http::HeaderMap::new();
            if let Some(token) = token {
                headers.insert("authorization", token.parse().unwrap());
            }
            let error = handle_refresh_tools(
                State(app.clone()),
                headers,
                hyper::body::Bytes::from_static(br#"{"chat_id":"missing"}"#),
            )
            .await
            .unwrap_err();
            assert_eq!(
                error.status_code,
                if token == Some("Bearer refresh-secret") {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::FORBIDDEN
                }
            );
        }
    }

    #[test]
    fn planner_mode_transition_retains_task_without_planner_authority() {
        let planner = crate::chat::types::TaskMeta {
            task_id: "task-1".into(),
            role: "planner".into(),
            planner_chat_id: Some("owning-planner".into()),
            ..Default::default()
        };
        for role in ["agents", "subchats"] {
            let meta = crate::chat::types::TaskMeta {
                role: role.into(),
                ..planner.clone()
            };
            assert_eq!(
                transitioned_task_meta(Some(meta.clone()), "solo"),
                Some(meta)
            );
        }
        let linked = transitioned_task_meta(Some(planner.clone()), "solo").unwrap();
        assert_eq!(linked.role, "linked");
        assert_eq!(linked.task_id, planner.task_id);
        assert_eq!(linked.planner_chat_id, planner.planner_chat_id);
        assert_eq!(
            transitioned_task_meta(Some(planner.clone()), "task_planner"),
            Some(planner)
        );
        assert_eq!(
            transitioned_task_meta(Some(linked.clone()), "task_planner"),
            Some(linked)
        );
    }

    async fn persist_transition_fixture(
        gcx: Arc<GlobalContext>,
        source: &mut ChatSession,
        snapshot: &TrajectorySnapshot,
        transfer: &GoalTransferResult,
    ) -> Result<(), TransitionCommitError> {
        let id = source.chat_id.clone();
        let owner = Arc::new(tokio::sync::Mutex::new(std::mem::replace(
            source,
            ChatSession::new(id.clone()),
        )));
        gcx.chat_sessions
            .write()
            .await
            .insert(id.clone(), owner.clone());
        let pin = TransitionPin::capture(&*owner.lock().await);
        let result = persist_transition(gcx.clone(), owner.clone(), pin, snapshot, transfer).await;
        gcx.chat_sessions.write().await.remove(&id);
        *source = std::mem::replace(&mut *owner.lock().await, ChatSession::new(id));
        result
    }

    #[tokio::test]
    async fn linked_transition_is_persisted_and_listed_without_planner_binding() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let task = crate::tasks::storage::create_task(gcx.clone(), "Linked task")
            .await
            .unwrap();
        let mut snapshot = transition_identity_snapshot("mode_transition");
        snapshot.mode = "solo".into();
        snapshot.task_meta = Some(crate::chat::types::TaskMeta {
            task_id: task.id.clone(),
            role: "linked".into(),
            planner_chat_id: Some("owning-planner".into()),
            ..Default::default()
        });
        let chat_id = snapshot.chat_id.clone();
        let (mut source, _) = source_session_with_active_goal("owning-planner");
        source.goal.as_mut().unwrap().owner = Some(refact_chat_api::GoalOwner::Task {
            id: task.id.clone(),
        });
        let before =
            serde_json::to_value((&source.goal, &source.goal_ledger, &source.messages)).unwrap();
        let transfer = transition_goal(
            &source.messages,
            source.goal.as_ref(),
            &source.chat_id,
            &chat_id,
            "solo",
        )
        .unwrap();
        assert!(!transfer.transferred());
        assert!(transfer.target_goal.is_none());
        assert!(transfer.target_messages.is_empty());
        persist_transition_fixture(gcx.clone(), &mut source, &snapshot, &transfer)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value((&source.goal, &source.goal_ledger, &source.messages)).unwrap(),
            before
        );
        let task_dir = crate::tasks::storage::find_task_dir(gcx.clone(), &task.id)
            .await
            .unwrap();
        assert!(task_dir
            .join("trajectories/linked")
            .join(format!("{chat_id}.json"))
            .is_file());
        assert!(!task_dir
            .join("trajectories/planner")
            .join(format!("{chat_id}.json"))
            .exists());
        let internal = crate::tasks::storage::list_task_trajectories_for(
            gcx.clone(),
            &task.id,
            "planner",
            None,
            crate::chat::trajectory_index::TrajectoryIndexListingCaller::TaskPlannerIdAllocation,
        )
        .await
        .unwrap();
        assert!(
            internal.is_empty(),
            "linked history cannot be selected as a planner"
        );
        let listed =
            crate::tasks::storage::list_task_trajectories(gcx.clone(), &task.id, "planner", None)
                .await
                .unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![chat_id.as_str()]
        );
        let loaded = crate::chat::trajectories::load_trajectory_for_chat(gcx.clone(), &chat_id)
            .await
            .unwrap();
        assert!(loaded.goal.is_none());
        assert_eq!(loaded.thread.task_meta.as_ref().unwrap().role, "linked");
        assert!(
            !crate::chat::trajectories::chat_id_is_planner_for_task(
                gcx.clone(),
                &chat_id,
                &task.id
            )
            .await
        );
    }

    #[tokio::test]
    async fn reservation_preserves_every_nonstreaming_state_and_never_aborts_source() {
        for state in [
            SessionState::Idle,
            SessionState::Error,
            SessionState::Completed,
            SessionState::Paused,
            SessionState::WaitingUserInput,
            SessionState::WaitingIde,
            SessionState::ExecutingTools,
        ] {
            let mut session = crate::chat::types::ChatSession::new("source".into());
            session.runtime.state = state;
            let source = Arc::new(tokio::sync::Mutex::new(session));
            let reservation = TransitionReservation::acquire(source.clone())
                .await
                .unwrap();
            assert_eq!(source.lock().await.runtime.state, state);
            assert!(!Arc::ptr_eq(
                &reservation.abort,
                &source.lock().await.abort_flag
            ));
            drop(reservation);
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while source.lock().await.pending_mode_handoff.is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("reservation cleanup must complete");
            let session = source.lock().await;
            assert_eq!(session.runtime.state, state);
            assert!(!session.abort_flag.load(std::sync::atomic::Ordering::SeqCst));
            assert!(session.pending_mode_handoff.is_none());
        }
    }

    #[test]
    fn static_compression_and_transition_do_not_consume_live_calls() {
        use crate::call_validation::{ChatToolCall, ChatToolFunction};
        let mut call = ChatMessage::new("assistant".into(), "question".into());
        call.message_id = "pending-batch".into();
        call.tool_calls = Some(vec![ChatToolCall {
            id: "live".into(),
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
        let messages = vec![
            ChatMessage::new("user".into(), "history".into()),
            call.clone(),
        ];
        let live = std::collections::HashSet::from(["live".to_string()]);
        let (output, _) =
            compress_preserving_live(&messages, &live, &CompressOptions::default()).unwrap();
        assert_eq!(
            serde_json::to_value(output.last().unwrap()).unwrap(),
            serde_json::to_value(&call).unwrap()
        );
        let active = refact_core::active_context::active_context(&output)
            .unwrap()
            .messages;
        assert_eq!(
            active
                .iter()
                .flat_map(|m| m.tool_calls.iter().flatten())
                .filter(|c| c.id == "live")
                .count(),
            1
        );
        let input = transition_completed_input(&messages, &live).unwrap();
        assert!(input.iter().all(|m| m.tool_calls.is_none()));
        assert!(input
            .last()
            .unwrap()
            .content
            .content_text_only()
            .contains("only in the source chat"));
    }

    #[tokio::test]
    async fn transition_commit_rejects_stale_source_before_destination_save() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let session = Arc::new(tokio::sync::Mutex::new(
            crate::chat::types::ChatSession::new("source".to_string()),
        ));
        let version = session.lock().await.trajectory_version;
        let transferred = transfer_goal_ownership(&[], None, &[], "source", "target", "agent", 1);
        let snapshot = transition_identity_snapshot("mode_transition");
        let TransitionCommitError::Failed(error) =
            commit_transition_snapshot(gcx, session, version + 1, snapshot, &transferred, None)
                .await
                .unwrap_err()
        else {
            panic!("a stale source is not a planner ownership conflict");
        };
        assert!(error.contains("Source trajectory changed"));
    }

    #[tokio::test]
    async fn failed_destination_persistence_leaves_source_goal_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        std::fs::write(dir.path().join(".refact"), "not a directory").unwrap();
        let (source, _) = source_session_with_active_goal("source");
        let before = serde_json::to_value(&source.messages).unwrap();
        let version = source.trajectory_version;
        let transfer = transfer_goal_ownership(
            &source.messages,
            source.goal.as_ref(),
            &[],
            "source",
            "target",
            "agent",
            1,
        );
        let session = Arc::new(tokio::sync::Mutex::new(source));
        let result = commit_transition_snapshot(
            gcx,
            session.clone(),
            version,
            transition_identity_snapshot("mode_transition"),
            &transfer,
            None,
        )
        .await;
        assert!(result.is_err());
        let source = session.lock().await;
        assert_eq!(serde_json::to_value(&source.messages).unwrap(), before);
        assert!(source.goal.as_ref().unwrap().active);
    }

    #[tokio::test]
    async fn staged_destination_is_goal_free_when_source_save_fails() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let (mut source, _) = source_session_with_active_goal("invalid/source");
        let before = serde_json::to_vec(&source.messages).unwrap();
        let transfer = transition_goal(
            &source.messages,
            source.goal.as_ref(),
            "invalid/source",
            "staged-target",
            "agent",
        )
        .unwrap();
        let mut snapshot = transition_identity_snapshot("mode_transition");
        snapshot.chat_id = "staged-target".into();
        snapshot.parent_id = None;
        snapshot.root_chat_id = None;
        snapshot.goal = transfer.target_goal.clone();
        snapshot.goal_ledger = refact_chat_api::seed_transferred_goal_ledger(
            snapshot.goal.as_ref().unwrap(),
            "invalid/source",
            1,
        );
        insert_goal_messages_before_plan(&mut snapshot.messages, transfer.target_messages.clone());
        snapshot.messages = transition_report(
            &snapshot.messages,
            1,
            "model".into(),
            "agent".into(),
            "agent".into(),
        )
        .unwrap();
        let TransitionCommitError::Failed(error) =
            persist_transition_fixture(gcx.clone(), &mut source, &snapshot, &transfer)
                .await
                .unwrap_err()
        else {
            panic!("a source save failure is not a planner ownership conflict");
        };
        assert!(error.contains("inactive destination staged-target"));
        assert_eq!(serde_json::to_vec(&source.messages).unwrap(), before);
        assert!(source.goal.as_ref().unwrap().active);
        let saved: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(
                crate::chat::trajectories::find_trajectory_path(gcx.clone(), "staged-target")
                    .await
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(saved.get("goal").is_none_or(serde_json::Value::is_null));
        let messages: Vec<ChatMessage> = serde_json::from_value(saved["messages"].clone()).unwrap();
        assert_eq!(messages.len(), 1);
        let active = refact_core::active_context::active_context(&messages).unwrap();
        assert!(!active.messages.iter().any(|m| m.role == "goal"));
    }

    #[tokio::test]
    async fn reservation_rejects_concurrent_rebuild_and_settings_change() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let source = Arc::new(tokio::sync::Mutex::new(
            crate::chat::types::ChatSession::new("source".into()),
        ));
        let reservation = TransitionReservation::acquire(source.clone())
            .await
            .unwrap();
        assert!(TransitionReservation::acquire(source.clone())
            .await
            .is_err());
        let version = source.lock().await.trajectory_version;
        source.lock().await.thread.model = "changed".into();
        let transferred = transfer_goal_ownership(&[], None, &[], "source", "target", "agent", 1);
        let result = commit_transition_snapshot(
            gcx,
            source,
            version,
            transition_identity_snapshot("mode_transition"),
            &transferred,
            Some(&reservation),
        )
        .await;
        assert!(matches!(
            result,
            Err(TransitionCommitError::Failed(error)) if error.contains("Source trajectory changed")
        ));
    }

    #[tokio::test]
    async fn staged_commit_saves_single_owner_and_archive_without_source_lock() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let (mut session, _) = source_session_with_active_goal("durable-source");
        let mut raw = vec![ChatMessage::new("user".into(), "archive".into())];
        raw.extend(
            transition_report(
                &session.messages,
                1,
                "model".into(),
                "agent".into(),
                "agent".into(),
            )
            .unwrap(),
        );
        session.messages = raw;
        let before = serde_json::to_vec(&session.messages).unwrap();
        let transfer = transition_goal(
            &session.messages,
            session.goal.as_ref(),
            "durable-source",
            "durable-target",
            "agent",
        )
        .unwrap();
        let mut snapshot = transition_identity_snapshot("mode_transition");
        snapshot.chat_id = "durable-target".into();
        snapshot.parent_id = None;
        snapshot.root_chat_id = None;
        snapshot.goal = transfer.target_goal.clone();
        snapshot.goal_ledger = refact_chat_api::seed_transferred_goal_ledger(
            snapshot.goal.as_ref().unwrap(),
            "durable-source",
            1,
        );
        insert_goal_messages_before_plan(&mut snapshot.messages, transfer.target_messages.clone());
        snapshot.messages = transition_report(
            &snapshot.messages,
            1,
            "model".into(),
            "agent".into(),
            "agent".into(),
        )
        .unwrap();
        let session = Arc::new(tokio::sync::Mutex::new(session));
        gcx.chat_sessions
            .write()
            .await
            .insert("durable-source".into(), session.clone());
        let pin = TransitionPin::capture(&*session.lock().await);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            persist_transition(gcx.clone(), session.clone(), pin, &snapshot, &transfer),
        )
        .await
        .expect("source lock must not deadlock persistence")
        .unwrap();
        let source = session.lock().await;
        assert_eq!(serde_json::to_vec(&source.messages).unwrap(), before);
        assert_eq!(
            source.goal.as_ref().unwrap().status,
            GoalStatus::Transferred
        );
        for (id, active) in [("durable-source", false), ("durable-target", true)] {
            let saved: serde_json::Value = serde_json::from_slice(
                &tokio::fs::read(
                    crate::chat::trajectories::find_trajectory_path(gcx.clone(), id)
                        .await
                        .unwrap(),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            assert_eq!(saved["goal"]["active"], active);
            let messages: Vec<ChatMessage> =
                serde_json::from_value(saved["messages"].clone()).unwrap();
            if !active {
                assert_eq!(serde_json::to_vec(&messages).unwrap(), before);
            } else {
                assert_eq!(messages.len(), 1);
                assert_eq!(messages[0].role, "compression_report");
            }
        }
    }

    #[test]
    fn static_transform_request_accepts_expected_version() {
        let req: TransformRequest =
            serde_json::from_value(json!({"options": {}, "expected_trajectory_version": 42}))
                .unwrap();
        assert_eq!(req.expected_trajectory_version, Some(42));
    }

    #[test]
    fn llm_compress_request_parse_error_is_redacted() {
        let error = parse_llm_compress_request(&hyper::body::Bytes::from_static(
            br#"{"options":{"summary_model":"sk-secret""#,
        ))
        .unwrap_err();
        assert_eq!(error.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(error.message, "Invalid JSON request");
        assert!(!error.message.contains("sk-secret"));
    }

    fn sample_worktree(root: &std::path::Path) -> crate::worktrees::types::WorktreeMeta {
        crate::worktrees::types::WorktreeMeta {
            id: "wt-transition".to_string(),
            kind: "chat".to_string(),
            root: root.join("worktree"),
            source_workspace_root: root.to_path_buf(),
            repo_root: root.to_path_buf(),
            branch: Some("refact/chat/preserve".to_string()),
            base_branch: Some("dev".to_string()),
            base_commit: Some("abc123".to_string()),
            task_id: None,
            card_id: None,
            agent_id: None,
            enforce: true,
        }
    }

    fn transition_identity_snapshot(link_type: &str) -> TrajectorySnapshot {
        let mut snapshot = TrajectorySnapshot {
            model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
            allow_mcp_tools: true,
            allow_skills_tools: true,
            generation_baseline: None,
            persistence: None,
            recovery: None,
            recovery_policy: None,
            pending_browser_decision: None,
            pending_deliveries: Vec::new(),
            dropped_deliveries: Vec::new(),
            goal: None,
            goal_ledger: Vec::new(),
            goal_verification_blocked_until_ms: None,
            chat_id: "transition-identity".to_string(),
            title: String::new(),
            model: "gpt-4".to_string(),
            mode: "task_planner".to_string(),
            tool_use: "agent".to_string(),
            messages: vec![crate::call_validation::ChatMessage::new(
                "user".to_string(),
                "hello".to_string(),
            )],
            created_at: chrono::Utc::now().to_rfc3339(),
            boost_reasoning: Some(false),
            context_tokens_cap: None,
            auto_compression_cap: None,
            auto_compression_cap_pending: true,
            include_project_info: true,
            is_title_generated: false,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            autonomous_no_confirm: false,
            version: 1,
            task_meta: None,
            worktree: None,
            parent_id: Some("source-chat".to_string()),
            link_type: Some(link_type.to_string()),
            root_chat_id: Some("source-chat".to_string()),
            created_by: None,
            reasoning_effort: None,
            thinking_budget: None,
            temperature: None,
            frequency_penalty: None,
            max_tokens: None,
            parallel_tool_calls: None,
            previous_response_id: Some("resp_source".to_string()),
            sent_provider_history: None,
            codex_developer_instructions: true,
            active_skill: None,
            active_skills: None,
            auto_enrichment_enabled: None,
            code_mode_enabled: None,
            buddy_meta: None,
            auto_compact_enabled: None,
            frozen_request_prefix: Some(refact_chat_api::FrozenRequestPrefix {
                schema_version: 1,
                code_mode: false,
                created_at: "2026-05-29T00:00:00Z".to_string(),
                system_prompt: Some("source system".to_string()),
                tools_canonical: Some(
                    json!([{"type":"function","function":{"name":"source_tool"}}]),
                ),
            }),
            claude_code_identity: Some(refact_chat_api::ClaudeCodeIdentity {
                device_id: "source-device".to_string(),
                session_id: "source-session".to_string(),
            }),
            reactive_compact_attempts: None,
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            app_workspace: None,
            admission_scope: None,
            empty_prompt_governance: None,
        };
        reset_transition_snapshot_identity(&mut snapshot);
        snapshot
    }

    fn plan_message(content: &str) -> ChatMessage {
        crate::chat::internal_roles::plan("task_agent", 1, content, None)
    }

    fn source_session_with_active_goal(
        chat_id: &str,
    ) -> (crate::chat::types::ChatSession, GoalBudget) {
        let mut session = crate::chat::types::ChatSession::new(chat_id.to_string());
        session.thread.mode = "agent".to_string();
        session.thread.tool_use = "agent".to_string();
        session.thread.model = "model".to_string();
        session.add_message(ChatMessage::new(
            "user".to_string(),
            "Please pursue this goal".to_string(),
        ));
        let budget = GoalBudget {
            supervised: true,
            max_turns: Some(7),
            max_minutes: Some(11),
            max_tokens: Some(13_000),
            max_cost_cents: None,
            cooldown_ms: 1_234,
            no_progress_token_threshold: 55,
            no_progress_turns: Some(3),
            explicit: false,
        };
        session.install_goal("agent", "Ship the HTTP goal transfer", true, budget.clone());
        let goal = session.goal.as_mut().expect("goal installed");
        goal.progress = GoalProgress {
            turns_used: 4,
            tokens_used: 9_999,
            started_at_ms: 42,
            no_progress_turns: 2,
            last_nudge_at_ms: 77,
            cost_used_cents: 0,
        };
        goal.attempts.push(GoalAttempt {
            at_ms: 100,
            trigger: "finish".to_string(),
            verdict: "retry".to_string(),
            gaps: vec!["missing verification".to_string()],
            verifier_reply: "Run tests".to_string(),
            criteria_verdicts: Vec::new(),
        });
        (session, budget)
    }

    #[tokio::test]
    async fn http_mode_transition_goal_transfer_deactivates_source_and_preserves_progress() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        }

        let source_chat_id = "http-source-goal";
        let target_chat_id = "http-target-goal";
        let (mut source_session, budget) = source_session_with_active_goal(source_chat_id);
        source_session.install_plan("plan", "Approved execution plan");
        let original_goal = source_session.goal.clone().unwrap();
        source_session.set_goal_ledger(refact_chat_api::seed_transferred_goal_ledger(
            &original_goal,
            "prior-owner",
            100,
        ));
        source_session.goal_ledger_append(refact_chat_api::GoalLedgerOp::AttemptPushed {
            attempt: original_goal.attempts[0].clone(),
        });
        source_session.goal_set_status_reason(GoalStatus::Paused, "awaiting user approval");
        let source_messages = source_session.messages.clone();
        let source_goal = transition_source_goal(&source_session);
        gcx.chat_sessions.write().await.insert(
            source_chat_id.to_string(),
            Arc::new(tokio::sync::Mutex::new(source_session)),
        );

        let at_ms = 123_456_789;
        let mut target_messages = vec![plan_message("Target plan")];
        let transferred_goal = transfer_goal_into_transition_messages(
            &source_messages,
            source_goal.as_ref(),
            &[],
            source_chat_id,
            target_chat_id,
            "task_planner",
            &mut target_messages,
            at_ms,
        );

        assert!(transferred_goal.transferred());
        let target_goal = transferred_goal.target_goal.as_ref().unwrap();
        assert!(target_goal.active);
        assert_eq!(target_goal.status, GoalStatus::Paused);
        assert_eq!(
            target_goal.plan.as_ref().unwrap().content,
            "Approved execution plan"
        );
        let target_ledger =
            refact_chat_api::seed_transferred_goal_ledger(target_goal, source_chat_id, at_ms);
        assert_eq!(
            refact_chat_api::reduce_goal_ledger(&target_ledger)
                .unwrap()
                .status,
            GoalStatus::Paused
        );
        assert_eq!(
            target_goal.transferred_from.as_deref(),
            Some(source_chat_id)
        );
        assert_eq!(target_goal.transferred_to, None);
        assert_eq!(target_goal.budget, budget);
        assert_eq!(target_goal.progress.started_at_ms, 42);
        assert_eq!(target_goal.progress.turns_used, 4);
        assert_eq!(target_goal.progress.tokens_used, 9_999);
        assert_eq!(target_goal.progress.no_progress_turns, 2);
        assert_eq!(target_goal.progress.last_nudge_at_ms, 77);
        assert_eq!(target_goal.attempts.len(), 1);
        assert_eq!(target_messages[0].role, "goal");
        assert_eq!(target_messages[1].role, "event");
        assert_eq!(target_messages[2].role, "event");
        assert_eq!(target_messages[3].role, "plan");

        persist_live_source_goal_transfer(gcx.clone(), source_chat_id, &transferred_goal)
            .await
            .unwrap();

        let session_arc = gcx
            .chat_sessions
            .read()
            .await
            .get(source_chat_id)
            .cloned()
            .unwrap();
        let session = session_arc.lock().await;
        let source_goal = session.goal.as_ref().unwrap();
        assert!(!source_goal.active);
        assert_eq!(source_goal.status, GoalStatus::Transferred);
        assert_eq!(source_goal.transferred_to.as_deref(), Some(target_chat_id));
        let source_goal_message = session
            .messages
            .iter()
            .find(|message| message.role == "goal")
            .unwrap();
        assert_eq!(source_goal_message.extra["goal"]["active"], json!(false));
        assert_eq!(
            source_goal_message.extra["goal"]["status"],
            json!("transferred")
        );
        assert_eq!(
            source_goal_message.extra["goal"]["transferred_to"],
            json!(target_chat_id)
        );
    }

    #[test]
    fn http_mode_transition_goal_transfer_only_active_goals_transfer() {
        for status in [
            GoalStatus::Paused,
            GoalStatus::Stopped,
            GoalStatus::Completed,
            GoalStatus::BudgetExhausted,
            GoalStatus::NoProgress,
            GoalStatus::Verifying,
            GoalStatus::Transferred,
        ] {
            let (mut session, _) = source_session_with_active_goal("gate-source");
            session.goal.as_mut().unwrap().status = status;
            let mut target_messages = vec![plan_message("Target plan")];

            let transferred_goal = transfer_goal_into_transition_messages(
                &session.messages,
                session.goal.as_ref(),
                &[],
                "gate-source",
                "gate-target",
                "task_agent",
                &mut target_messages,
                1,
            );

            assert!(
                !transferred_goal.transferred(),
                "status {status:?} must not transfer"
            );
            assert!(transferred_goal.target_goal.is_none());
            assert_eq!(target_messages.len(), 1);
        }

        let (session, _) = source_session_with_active_goal("gate-source-active");
        let mut target_messages = vec![plan_message("Target plan")];
        let transferred_goal = transfer_goal_into_transition_messages(
            &session.messages,
            session.goal.as_ref(),
            &[],
            "gate-source-active",
            "gate-target",
            "task_agent",
            &mut target_messages,
            1,
        );
        assert!(transferred_goal.transferred());
    }

    #[test]
    fn http_mode_transition_goal_transfer_respects_live_stop_over_pinned_meta() {
        let (mut session, _) = source_session_with_active_goal("gate-live-stop");
        {
            let index = session
                .messages
                .iter()
                .position(|message| message.role == "goal")
                .unwrap();
            let meta = session.messages[index]
                .extra
                .get_mut("goal")
                .unwrap()
                .as_object_mut()
                .unwrap();
            meta.insert("status".to_string(), json!("active"));
            meta.insert("active".to_string(), json!(true));
        }
        session.goal.as_mut().unwrap().status = GoalStatus::Stopped;
        let mut target_messages = vec![plan_message("Target plan")];

        let transferred_goal = transfer_goal_into_transition_messages(
            &session.messages,
            session.goal.as_ref(),
            &[],
            "gate-live-stop",
            "gate-target",
            "task_agent",
            &mut target_messages,
            1,
        );

        assert!(!transferred_goal.transferred());
    }

    #[test]
    fn trajectory_ops_mode_transition_snapshot_does_not_copy_source_identity() {
        let snapshot = transition_identity_snapshot("mode_transition");

        assert_eq!(snapshot.link_type.as_deref(), Some("mode_transition"));
        assert!(snapshot.previous_response_id.is_none());
        assert!(snapshot.frozen_request_prefix.is_none());
        assert!(snapshot.claude_code_identity.is_none());
    }

    #[test]
    fn mode_transition_response_serializes_optional_planner_metadata() {
        let response = ModeTransitionApplyResponse {
            new_chat_id: "planner-chat".to_string(),
            messages_count: 3,
            root_chat_id: Some("planner-chat".to_string()),
            python_workspace_warning: None,
        };

        let raw = serde_json::to_value(response).unwrap();
        assert_eq!(raw["new_chat_id"], "planner-chat");
        assert_eq!(raw["messages_count"], 3);
        assert_eq!(raw["root_chat_id"], "planner-chat");
        assert!(raw.get("python_workspace_warning").is_none());
    }

    #[tokio::test]
    async fn generic_mode_transition_rejects_task_planner_target_before_session_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        let app = AppState::from_gcx(gcx).await;
        let body = hyper::body::Bytes::from_static(br#"{"target_mode":" TASK_PLANNER "}"#);

        let err = handle_mode_transition_apply(State(app), Path("missing-chat".to_string()), body)
            .await
            .unwrap_err();

        assert_eq!(err.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(
            err.message,
            "Use /v1/tasks/:task_id/planner-chats/from-transition for task_planner transitions"
        );
    }

    #[tokio::test]
    async fn planner_from_transition_rejects_non_planner_target_before_task_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        let app = AppState::from_gcx(gcx).await;
        let body = hyper::body::Bytes::from_static(
            br#"{"source_chat_id":"source-chat","target_mode":"agent"}"#,
        );

        let err =
            handle_planner_from_transition(State(app), Path("missing-task".to_string()), body)
                .await
                .unwrap_err();

        assert_eq!(err.status_code, StatusCode::BAD_REQUEST);
        assert_eq!(err.message, "Only task_planner chats can be created here");
    }

    async fn planner_restart_fixture() -> (
        tempfile::TempDir,
        AppState,
        String,
        Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let task = crate::tasks::storage::create_task(gcx.clone(), "Planner restart race")
            .await
            .unwrap();
        crate::tasks::storage::update_board_atomic(gcx.clone(), &task.id, |board| {
            board.authorize_owner("restart-source")
        })
        .await
        .unwrap();
        let mut source = crate::chat::types::ChatSession::new("restart-source".into());
        source.thread.mode = "task_planner".into();
        source.thread.model = "model".into();
        source.thread.task_meta = Some(crate::chat::types::TaskMeta {
            task_id: task.id.clone(),
            role: "planner".into(),
            planner_chat_id: Some("restart-source".into()),
            ..Default::default()
        });
        source.add_message(ChatMessage::new("user".into(), "Plan the release".into()));
        let source = Arc::new(tokio::sync::Mutex::new(source));
        gcx.chat_sessions
            .write()
            .await
            .insert("restart-source".into(), source.clone());
        (dir, AppState::from_gcx(gcx).await, task.id, source)
    }

    fn reconstructed_planner_context(
    ) -> futures::future::BoxFuture<'static, Result<ReconstructionOutcome, String>> {
        Box::pin(async {
            Ok::<_, String>(ReconstructionOutcome {
                messages: vec![ChatMessage::new(
                    "user".into(),
                    "Continue the release plan".into(),
                )],
                decisions: Default::default(),
                model: "model".into(),
                budget: crate::agentic::mode_transition::TransitionContextBudget {
                    previous_symbols: 0,
                    total_symbols: 0,
                    files_symbols: 0,
                    messages_symbols: 0,
                    max_images: 0,
                },
                reread_paths: Vec::new(),
            })
        })
    }

    async fn transfer_to_concurrent_planner(app: AppState, task_id: String) -> String {
        let created = crate::http::routers::v1::tasks::handle_create_planner_chat(
            State(app.clone()),
            Path(task_id.clone()),
            hyper::body::Bytes::new(),
        )
        .await
        .unwrap();
        let target = created.0["chat_id"].as_str().unwrap().to_string();
        let before = crate::tasks::storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        assert_eq!(before.owner_chat_id.as_deref(), Some("restart-source"));
        crate::tasks::goal::move_planner_controller(
            app.gcx.clone(),
            &task_id,
            "restart-source",
            &target,
        )
        .await
        .unwrap();
        let after = crate::tasks::storage::load_board(app.gcx, &task_id)
            .await
            .unwrap();
        assert_eq!(after.owner_chat_id.as_deref(), Some(target.as_str()));
        assert_eq!(after.owner_epoch, before.owner_epoch + 1);
        target
    }

    async fn restart_planner(app: AppState, task_id: String) -> ScratchError {
        handle_planner_from_transition(
            State(app),
            Path(task_id),
            hyper::body::Bytes::from_static(br#"{"source_chat_id":"restart-source"}"#),
        )
        .await
        .unwrap_err()
    }

    async fn assert_restart_source_released(
        source: &Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
        messages: &serde_json::Value,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while source.lock().await.pending_mode_handoff.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restart reservation must be released");
        let source = source.lock().await;
        assert_eq!(&serde_json::to_value(&source.messages).unwrap(), messages);
        assert!(source.goal.is_none());
    }

    #[tokio::test]
    async fn planner_restart_conflicts_when_new_planner_takes_board_during_reconstruction() {
        let (_dir, app, task, source) = planner_restart_fixture().await;
        let messages = serde_json::to_value(&source.lock().await.messages).unwrap();
        let (owner_tx, owner_rx) = tokio::sync::oneshot::channel();
        let (race_app, race_task) = (app.clone(), task.clone());
        let reconstruction: futures::future::BoxFuture<'static, _> = Box::pin(async move {
            owner_tx
                .send(transfer_to_concurrent_planner(race_app, race_task).await)
                .unwrap();
            reconstructed_planner_context().await
        });
        let error = TRANSITION_RECONSTRUCTION
            .scope(
                std::cell::RefCell::new(Some(reconstruction)),
                restart_planner(app.clone(), task.clone()),
            )
            .await;
        let new_owner = owner_rx.await.unwrap();

        assert_eq!(error.status_code, StatusCode::CONFLICT);
        assert_eq!(
            error.message,
            "task board mutation requires the owning planner chat"
        );
        let board = crate::tasks::storage::load_board(app.gcx.clone(), &task)
            .await
            .unwrap();
        assert_eq!(board.owner_chat_id.as_deref(), Some(new_owner.as_str()));
        let planners =
            crate::tasks::storage::list_task_trajectories(app.gcx.clone(), &task, "planner", None)
                .await
                .unwrap();
        assert_eq!(
            planners
                .iter()
                .map(|planner| planner.id.as_str())
                .collect::<Vec<_>>(),
            vec![new_owner.as_str()]
        );
        assert_eq!(
            app.gcx
                .chat_sessions
                .read()
                .await
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["restart-source".to_string()]
        );
        assert_restart_source_released(&source, &messages).await;
    }

    #[tokio::test]
    async fn planner_restart_conflicts_when_new_planner_takes_board_after_staging() {
        let (_dir, app, task, source) = planner_restart_fixture().await;
        let messages = serde_json::to_value(&source.lock().await.messages).unwrap();
        let (owner_tx, owner_rx) = tokio::sync::oneshot::channel();
        let (race_app, race_task, race_source) = (app.clone(), task.clone(), source.clone());
        let staged_race: futures::future::BoxFuture<'static, ()> = Box::pin(async move {
            assert!(
                race_source.try_lock().is_ok(),
                "staging must not hold the live chat lock"
            );
            let planners = crate::tasks::storage::list_task_trajectories(
                race_app.gcx.clone(),
                &race_task,
                "planner",
                None,
            )
            .await
            .unwrap();
            assert_eq!(planners.len(), 1);
            let staged = &planners[0].id;
            let board = crate::tasks::storage::load_board(race_app.gcx.clone(), &race_task)
                .await
                .unwrap();
            assert!(board.require_owner("restart-source").is_ok());
            assert!(board.require_owner(staged).is_err());
            assert!(
                crate::chat::session_runtime::get_or_create_session_with_trajectory(
                    race_app.clone(),
                    &race_app.chat.sessions,
                    staged,
                )
                .await
                .is_err()
            );
            owner_tx
                .send(transfer_to_concurrent_planner(race_app, race_task).await)
                .unwrap();
        });
        let error = crate::agentic::mode_transition_persistence::AFTER_PLANNER_STAGED
            .scope(
                std::cell::RefCell::new(Some(staged_race)),
                TRANSITION_RECONSTRUCTION.scope(
                    std::cell::RefCell::new(Some(reconstructed_planner_context())),
                    restart_planner(app.clone(), task.clone()),
                ),
            )
            .await;
        let new_owner = owner_rx.await.unwrap();

        assert_eq!(error.status_code, StatusCode::CONFLICT);
        assert_eq!(
            error.message,
            format!(
                "This chat no longer owns task board {task}; the current planner chat is {new_owner}. Continue there or transfer ownership."
            )
        );
        let board = crate::tasks::storage::load_board(app.gcx.clone(), &task)
            .await
            .unwrap();
        assert_eq!(board.owner_chat_id.as_deref(), Some(new_owner.as_str()));
        let planners =
            crate::tasks::storage::list_task_trajectories(app.gcx.clone(), &task, "planner", None)
                .await
                .unwrap();
        let retained = planners
            .iter()
            .filter(|planner| planner.id != new_owner)
            .collect::<Vec<_>>();
        assert_eq!(retained.len(), 1);
        let staged =
            crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), &retained[0].id)
                .await
                .unwrap();
        assert!(staged.transition_inactive);
        assert!(board.require_owner("restart-source").is_err());
        assert!(board.require_owner(&retained[0].id).is_err());
        assert!(board.require_owner(&new_owner).is_ok());
        assert!(staged.goal.is_none());
        assert_restart_source_released(&source, &messages).await;
    }

    #[tokio::test]
    async fn planner_restart_keeps_server_error_for_unrelated_commit_preflight_failure() {
        let (_dir, app, task, source) = planner_restart_fixture().await;
        let messages = serde_json::to_value(&source.lock().await.messages).unwrap();
        let task_dir = crate::tasks::storage::find_task_dir(app.gcx.clone(), &task)
            .await
            .unwrap();
        let reconstruction: futures::future::BoxFuture<'static, _> = Box::pin(async move {
            tokio::fs::write(task_dir.join("goal.json"), b"not a task goal")
                .await
                .unwrap();
            reconstructed_planner_context().await
        });
        let error = TRANSITION_RECONSTRUCTION
            .scope(
                std::cell::RefCell::new(Some(reconstruction)),
                restart_planner(app.clone(), task.clone()),
            )
            .await;

        assert_eq!(error.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(error.message.starts_with("Invalid task goal"));
        let board = crate::tasks::storage::load_board(app.gcx.clone(), &task)
            .await
            .unwrap();
        assert_eq!(board.owner_chat_id.as_deref(), Some("restart-source"));
        assert!(crate::tasks::storage::list_task_trajectories(
            app.gcx.clone(),
            &task,
            "planner",
            None
        )
        .await
        .unwrap()
        .is_empty());
        assert_restart_source_released(&source, &messages).await;
    }

    #[tokio::test]
    async fn save_transition_snapshot_preserves_worktree_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            crate::test_tmp::scratch_dir("cfg"),
        )
        .await;
        {
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        }
        let snapshot = TrajectorySnapshot {
            model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
            allow_mcp_tools: true,
            allow_skills_tools: true,
            generation_baseline: None,
            persistence: None,
            recovery: None,
            recovery_policy: None,
            pending_browser_decision: None,
            pending_deliveries: Vec::new(),
            dropped_deliveries: Vec::new(),
            goal: None,
            goal_ledger: Vec::new(),
            goal_verification_blocked_until_ms: None,
            chat_id: "transition-chat".to_string(),
            title: String::new(),
            model: "gpt-4".to_string(),
            mode: "agent".to_string(),
            tool_use: "agent".to_string(),
            messages: vec![crate::call_validation::ChatMessage::new(
                "user".to_string(),
                "hello".to_string(),
            )],
            created_at: chrono::Utc::now().to_rfc3339(),
            boost_reasoning: Some(false),
            context_tokens_cap: None,
            auto_compression_cap: None,
            auto_compression_cap_pending: true,
            include_project_info: true,
            is_title_generated: false,
            auto_approve_editing_tools: false,
            auto_approve_dangerous_commands: false,
            autonomous_no_confirm: false,
            version: 1,
            task_meta: None,
            worktree: Some(sample_worktree(dir.path())),
            parent_id: None,
            link_type: None,
            root_chat_id: Some("source-chat".to_string()),
            created_by: None,
            reasoning_effort: None,
            thinking_budget: None,
            temperature: None,
            frequency_penalty: None,
            max_tokens: None,
            parallel_tool_calls: None,
            previous_response_id: None,
            sent_provider_history: None,
            codex_developer_instructions: true,
            active_skill: None,
            active_skills: None,
            auto_enrichment_enabled: None,
            code_mode_enabled: None,
            buddy_meta: None,
            auto_compact_enabled: None,
            frozen_request_prefix: None,
            claude_code_identity: None,
            reactive_compact_attempts: None,
            wake_up_at: None,
            waiting_for_card_ids: Vec::new(),
            pending_questions: Vec::new(),
            native_decision_receipts: Vec::new(),
            app_workspace: None,
            admission_scope: None,
            empty_prompt_governance: None,
        };

        save_trajectory_snapshot_with_parent(gcx, snapshot, "source-chat", "mode_transition")
            .await
            .unwrap();

        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join("source-chat")
            .join("transition-chat.json");
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(raw["parent_id"], "source-chat");
        assert_eq!(raw["link_type"], "mode_transition");
        assert_eq!(raw["worktree"]["id"], "wt-transition");
        assert_eq!(
            raw["worktree"]["root"],
            dir.path().join("worktree").display().to_string()
        );
    }
}

#[cfg(test)]
mod anchor_transform_tests {
    use super::*;
    use crate::chat::collaboration::history::test_locks;

    #[tokio::test]
    async fn transform_refuses_to_rewrite_a_locked_row_and_keeps_anchors_otherwise() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let chat_id = format!("transform-anchor-{}", Uuid::new_v4());
        let mut live = ChatSession::new(chat_id.clone());
        for (id, role, text) in [
            ("u1", "user", "question"),
            ("ctx", "context_file", "file body"),
            ("a1", "assistant", "answer"),
        ] {
            live.add_message(ChatMessage {
                message_id: id.into(),
                ..ChatMessage::new(role.into(), text.into())
            });
        }
        let live = Arc::new(tokio::sync::Mutex::new(live));
        app.gcx
            .chat_sessions
            .write()
            .await
            .insert(chat_id.clone(), live.clone());
        let before = serde_json::to_value(&live.lock().await.messages).unwrap();
        let apply = || {
            handle_transform_apply(
                State(app.clone()),
                Path(chat_id.clone()),
                r#"{"options":{"drop_all_context":true}}"#.into(),
            )
        };

        test_locks::set(&chat_id, ["ctx"]);
        let response = apply().await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: Value =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(body["code"], "message_locked");
        assert_eq!(body["message_id"], "ctx");
        assert_eq!(
            serde_json::to_value(&live.lock().await.messages).unwrap(),
            before
        );

        test_locks::set(&chat_id, ["u1", "a1"]);
        let response = apply().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session = live.lock().await;
        for (id, text) in [("u1", "question"), ("a1", "answer")] {
            assert!(session
                .messages
                .iter()
                .any(|m| m.message_id == id && m.content.content_text_only() == text));
        }
    }
}
