// Task agent failure detection and automatic cleanup
//
// This module monitors task agents and automatically marks them as failed when:
// - Streaming errors occur (network, model, timeout)
// - Agent becomes stuck (no activity beyond threshold)
// - Session ends in Error state without calling agent_finish

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex as AMutex;

use chrono::Utc;
use serde_json::json;
use tokio::time::{Instant, sleep_until};

use crate::app_state::AppState;
use crate::tasks::storage;
use crate::tasks::types::{BoardCard, CardAttention, StatusUpdate};
use crate::call_validation::{ChatMessage, ChatUsage};
use crate::chat::internal_roles::{event, EventSubkind};
use crate::chat::retry_policy::{
    RetryDecision, UserErrorCategory, classify_llm_error_for_retry, classify_user_error,
    user_error_info,
};
use crate::chat::types::{ChatSession, SessionState, TaskMeta};
use crate::chat::get_or_create_session_with_trajectory;
use crate::chat::delivery::deliver_to_chat;
use refact_core::chat_types::{DeliveryOutcome, PendingDelivery, PushMode};
use crate::worktrees::service::WorktreeService;
use crate::buddy::actor::make_runtime_event;

/// Timeout for agent inactivity before considering it stuck (20 minutes)
const AGENT_STUCK_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// Timeout for in-flight stream stall (Generating with no token activity)
const STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(4 * 60);

const TOOL_STALL_TIMEOUT: Duration = Duration::from_secs(8 * 60);

const MAX_STALL_PLANNER_NOTIFICATIONS_PER_CARD: usize = 2;
const STALL_PLANNER_NOTIFY_GRACE: Duration = Duration::from_secs(60);
const STALL_PLANNER_NOTIFY_COOLDOWN_SECONDS: i64 = 5 * 60;
const STALL_PLANNER_NOTIFY_STATUS_PREFIX: &str = "Planner notified about stall:";
const TASK_AGENT_MONITOR_SOURCE: &str = "chat.task_agent_monitor";

fn task_agent_monitor_notice(payload: serde_json::Value, content: String) -> ChatMessage {
    event(
        EventSubkind::SystemNotice,
        TASK_AGENT_MONITOR_SOURCE,
        payload,
        content,
    )
}

async fn current_owner(app: &AppState, task_id: &str) -> Result<String, String> {
    let board = storage::load_board(app.gcx.clone(), task_id).await?;
    if let Some(owner) = crate::tasks::custody::current_planner_chat_id(&board) {
        return Ok(owner);
    }
    let sessions = app
        .chat
        .sessions
        .read()
        .await
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for session in sessions {
        let Ok(session) = session.try_lock() else {
            continue;
        };
        if session
            .thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| meta.task_id == task_id && meta.role == "planner")
        {
            return Ok(session.chat_id.clone());
        }
    }
    Err("Task has no locally known owning planner".to_string())
}

/// A legitimate planner session can come back without `task_meta` when its first
/// trajectory write raced a restart/eviction, or when the stored `task_meta` JSON
/// failed to deserialize after a schema change; both load the trajectory fine
/// otherwise. Every caller here already knows the planner chat id and task id, so
/// re-verify against durable task storage and self-heal the metadata instead of
/// silently dropping the notification. When the chat id is not a known planner
/// trajectory for the task, record a durable trace on the card (when known) so the
/// failure is visible to the planner via task_list rather than only in logs.
async fn ensure_planner_task_meta(
    app: AppState,
    planner_session: &Arc<AMutex<ChatSession>>,
    task_id: &str,
    planner_chat_id: &str,
    card_id: Option<&str>,
    notification_kind: &str,
) -> Result<(), String> {
    let _transition = super::worktree_lifecycle::try_transition_lock(planner_session)?;
    let (before, source, version) = {
        let session = planner_session.lock().await;
        if let Some(meta) = session.thread.task_meta.as_ref() {
            return if session.chat_id == planner_chat_id
                && meta.task_id == task_id
                && meta.role == "planner"
            {
                Ok(())
            } else {
                Err("Planner notification scope changed; retain current ownership".into())
            };
        }
        if session.chat_id != planner_chat_id
            || session.thread.id != planner_chat_id
            || session.closed
        {
            return Err("Planner notification session is no longer current".into());
        }
        (
            session.thread.clone(),
            session.work_project_root.clone(),
            session.trajectory_version,
        )
    };
    let known_planner = storage::list_task_trajectories_for(
        app.gcx.clone(),
        task_id,
        "planner",
        None,
        crate::chat::trajectory_index::TrajectoryIndexListingCaller::TaskAgentMonitor,
    )
    .await
    .map(|trajectories| {
        trajectories
            .iter()
            .any(|trajectory| trajectory.id == planner_chat_id)
    })
    .unwrap_or(false);
    if known_planner || planner_chat_id.starts_with(&format!("planner-{}-", task_id)) {
        tracing::error!(
            "Planner session {} for task {} lost its task_meta (missing trajectory or schema drift); self-healing planner metadata before '{}' notification",
            planner_chat_id,
            task_id,
            notification_kind
        );
        let sessions = app
            .chat
            .sessions
            .try_read()
            .map_err(|_| "Planner registry busy; notification deferred")?;
        if !sessions
            .get(planner_chat_id)
            .is_some_and(|current| Arc::ptr_eq(current, planner_session))
        {
            return Err("Planner session changed; notification deferred".into());
        }
        let mut session = planner_session
            .try_lock()
            .map_err(|_| "Planner session busy; notification deferred")?;
        super::worktree_lifecycle::check_unchanged_attachment(&session, &before)?;
        if session.work_project_root != source
            || session.trajectory_version != version
            || session.thread.task_meta.is_some()
        {
            return Err(
                "Planner scope changed; notification deferred without replacing ownership".into(),
            );
        }
        session.thread.task_meta = Some(TaskMeta {
            task_id: task_id.to_string(),
            role: "planner".to_string(),
            agent_id: None,
            card_id: None,
            planner_chat_id: Some(planner_chat_id.to_string()),
        });
        return Ok(());
    }
    let error = format!(
        "Cannot notify task planner {} for task {}: chat is not a known planner trajectory; '{}' notification dropped",
        planner_chat_id, task_id, notification_kind
    );
    tracing::error!("{}", error);
    if let Some(card_id) = card_id {
        let card_id = card_id.to_string();
        let trace = format!(
            "[NOTIFY-FAILED:{}] planner {} unreachable (no planner metadata); notification dropped",
            notification_kind, planner_chat_id
        );
        let _ = storage::update_board_atomic(app.gcx.clone(), task_id, move |board| {
            if let Some(card) = board.get_card_mut(&card_id) {
                card.status_updates.push(StatusUpdate {
                    timestamp: Utc::now().to_rfc3339(),
                    message: trace,
                });
            }
            Ok(())
        })
        .await;
    }
    Err(error)
}

/// Wake the planner for a blocking question raised via `agent_ask_planner`.
/// The question itself is already durably recorded on the card as an `[ASK:...]`
/// status update; the chosen push mode controls when the notice lands, while
/// wake=true resumes an idle planner instead of relying on its next poll.
pub(crate) async fn notify_planner_blocking_question(
    app: AppState,
    task_id: &str,
    card_id: &str,
    _planner_chat_id: &str,
    question_id: &str,
    question: &str,
    push: PushMode,
) -> Result<DeliveryOutcome, String> {
    let owner = current_owner(&app, task_id).await?;
    let planner_chat_id = owner.as_str();
    let notice = task_agent_monitor_notice(
        json!({
            "kind": "blocking_question",
            "task_id": task_id,
            "card_id": card_id,
            "question_id": question_id,
        }),
        format!(
            "Task agent raised a BLOCKING question on card {} (question {}). Answer it with planner_reply(card_id=\"{}\", question_id=\"{}\", answer=\"...\").\n\nQuestion:\n{}",
            card_id, question_id, card_id, question_id, question
        ),
    );

    let sessions = app.chat.sessions.clone();
    let planner_session =
        get_or_create_session_with_trajectory(app.clone(), &sessions, planner_chat_id)
            .await
            .map_err(|error| error.to_string())?;

    ensure_planner_task_meta(
        app.clone(),
        &planner_session,
        task_id,
        planner_chat_id,
        Some(card_id),
        "blocking_question",
    )
    .await?;

    deliver_to_chat(
        app,
        planner_chat_id,
        PendingDelivery::with_id(
            format!("task-agent-blocking-question:{task_id}:{card_id}:{question_id}"),
            vec![notice],
            push,
            TASK_AGENT_MONITOR_SOURCE,
            true,
        ),
    )
    .await
}

async fn record_agent_attention(
    app: AppState,
    task_id: &str,
    card_id: &str,
    expected_agent_id: Option<&str>,
    _planner_chat_id: Option<&str>,
    kind: &str,
    reason: &str,
) -> Result<(), String> {
    record_agent_attention_for_claim(app, task_id, card_id, expected_agent_id, None, kind, reason)
        .await
}

pub(super) async fn record_paused_agent_attention(
    app: AppState,
    meta: &TaskMeta,
    chat_id: &str,
) -> Result<(), String> {
    let (Some(card_id), Some(agent_id)) = (meta.card_id.as_deref(), meta.agent_id.as_deref())
    else {
        return Ok(());
    };
    record_agent_attention_for_claim(
        app,
        &meta.task_id,
        card_id,
        Some(agent_id),
        Some(chat_id),
        "no_session",
        "agent paused: session busy after bounded retries; resume the agent",
    )
    .await
}

async fn record_agent_attention_for_claim(
    app: AppState,
    task_id: &str,
    card_id: &str,
    expected_agent_id: Option<&str>,
    expected_chat_id: Option<&str>,
    kind: &str,
    reason: &str,
) -> Result<(), String> {
    let session_arcs: Vec<_> = {
        let sessions = app.chat.sessions.read().await;
        sessions.values().cloned().collect()
    };
    for session_arc in session_arcs {
        let session = session_arc.lock().await;
        if session.runtime.pause_reasons.is_empty() {
            continue;
        }
        let is_card_session = session.thread.task_meta.as_ref().is_some_and(|meta| {
            meta.task_id == task_id && meta.card_id.as_deref() == Some(card_id)
        });
        if is_card_session {
            return Ok(());
        }
    }

    let card_id_owned = card_id.to_string();
    let expected_agent_id_owned = expected_agent_id.map(str::to_string);
    let expected_chat_id_owned = expected_chat_id.map(str::to_string);
    let reason_owned = reason.to_string();
    let kind_owned = kind.to_string();
    let timestamp = Utc::now().to_rfc3339();
    let (_, attention_update) =
        storage::update_board_atomic(app.gcx.clone(), task_id, move |board| {
            // The paused attempt must still own the claim when the board is locked.
            if let Some(chat_id) = expected_chat_id_owned.as_deref() {
                let current = board.get_card(&card_id_owned).is_some_and(|card| {
                    if let Some(variants) = &card.ab_variants {
                        variants.winner.is_none()
                            && [&variants.a, &variants.b].iter().any(|variant| {
                                variant.chat_id == chat_id
                                    && Some(variant.agent_id.as_str())
                                        == expected_agent_id_owned.as_deref()
                                    && variant.finish.is_none()
                            })
                    } else if !card.team_members.is_empty() {
                        card.team_members
                            .iter()
                            .any(|member| member.agent_chat_id.as_deref() == Some(chat_id))
                    } else {
                        card.agent_chat_id.as_deref() == Some(chat_id)
                            && board
                                .card_claim(&card_id_owned)
                                .is_none_or(|claim| claim.claimant_chat_id == chat_id)
                    }
                });
                if !current {
                    return Ok(None);
                }
            }
            let Some(card) = board.get_card_mut(&card_id_owned) else {
                return Err(format!("Card {} not found", card_id_owned));
            };
            if card.column != "doing"
                || card.paused_at.is_some()
                || (expected_chat_id_owned.is_none()
                    || (card.ab_variants.is_none() && card.team_members.is_empty()))
                    && expected_agent_id_owned
                        .as_ref()
                        .is_some_and(|expected| card.assignee.as_ref() != Some(expected))
            {
                return Ok(None);
            }
            let attention = card_attention_update(
                card.attention.as_ref(),
                &reason_owned,
                &kind_owned,
                &timestamp,
            );
            let new_episode = card.attention.is_none();
            card.attention = Some(attention.clone());
            card.last_heartbeat_at = Some(timestamp.clone());
            card.status_updates.push(StatusUpdate {
                timestamp: timestamp.clone(),
                message: format!("Needs attention: {}", reason_owned),
            });
            Ok(Some((attention, new_episode)))
        })
        .await?;
    let Some((attention, new_episode)) = attention_update else {
        return Ok(());
    };
    if !new_episode {
        return Ok(());
    }

    let planner_chat_id = current_owner(&app, task_id).await?;
    let notice = task_agent_monitor_notice(
        json!({
            "kind": "card_attention",
            "task_id": task_id,
            "card_id": card_id,
            "attention_kind": attention.kind,
            "count": attention.count,
        }),
        format!(
            "Task agent for card {card_id} needs attention: {}",
            attention.reason
        ),
    );
    let sessions = app.chat.sessions.clone();
    let planner_session =
        get_or_create_session_with_trajectory(app.clone(), &sessions, &planner_chat_id)
            .await
            .map_err(|error| error.to_string())?;
    ensure_planner_task_meta(
        app.clone(),
        &planner_session,
        task_id,
        &planner_chat_id,
        Some(card_id),
        "card_attention",
    )
    .await?;
    deliver_to_chat(
        app,
        &planner_chat_id,
        PendingDelivery::with_id(
            format!(
                "task-agent-attention:{task_id}:{card_id}:{}",
                attention.since
            ),
            vec![notice],
            PushMode::Append,
            TASK_AGENT_MONITOR_SOURCE,
            true,
        ),
    )
    .await?;
    Ok(())
}

fn card_attention_update(
    previous: Option<&CardAttention>,
    reason: &str,
    kind: &str,
    timestamp: &str,
) -> CardAttention {
    CardAttention {
        reason: reason.to_string(),
        kind: kind.to_string(),
        since: previous
            .map(|attention| attention.since.clone())
            .unwrap_or_else(|| timestamp.to_string()),
        count: previous
            .map(|attention| attention.count.saturating_add(1))
            .unwrap_or(1),
    }
}

pub(super) async fn clear_agent_attention(
    app: AppState,
    task_id: &str,
    card_id: &str,
    expected_agent_id: Option<&str>,
) -> Result<(), String> {
    let card_id = card_id.to_string();
    let expected_agent_id = expected_agent_id.map(str::to_string);
    storage::update_board_atomic(app.gcx.clone(), task_id, move |board| {
        if let Some(card) = board.get_card_mut(&card_id) {
            if card.column == "doing"
                && card.paused_at.is_none()
                && expected_agent_id
                    .as_ref()
                    .is_none_or(|expected| card.assignee.as_ref() == Some(expected))
            {
                card.attention = None;
            }
        }
        Ok(())
    })
    .await
    .map(|_| ())
}

fn stall_planner_notifications(card: &BoardCard) -> (usize, Option<chrono::DateTime<Utc>>) {
    let mut count = 0usize;
    let mut latest = None;

    for update in &card.status_updates {
        if !update
            .message
            .starts_with(STALL_PLANNER_NOTIFY_STATUS_PREFIX)
        {
            continue;
        }
        count += 1;
        if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&update.timestamp) {
            let parsed = parsed.with_timezone(&Utc);
            latest = Some(match latest {
                Some(existing) if existing > parsed => existing,
                _ => parsed,
            });
        }
    }

    (count, latest)
}

fn stall_planner_notify_allowed(card: &BoardCard, now: chrono::DateTime<Utc>) -> bool {
    let (count, latest) = stall_planner_notifications(card);
    if count >= MAX_STALL_PLANNER_NOTIFICATIONS_PER_CARD {
        return false;
    }
    if let Some(latest) = latest {
        let since = now.signed_duration_since(latest).num_seconds();
        if since < STALL_PLANNER_NOTIFY_COOLDOWN_SECONDS {
            return false;
        }
    }
    true
}

pub(super) fn agent_failure_attention_kind(failure_kind: AgentFailureKind) -> Option<&'static str> {
    match failure_kind {
        AgentFailureKind::TransientExhausted => Some("transient"),
        AgentFailureKind::ContextLimit => Some("transient"),
        AgentFailureKind::Unknown => Some("unknown"),
        AgentFailureKind::Permanent | AgentFailureKind::Cancelled => None,
    }
}

fn linked_agent_session_matches(session: &ChatSession, task_id: &str, card: &BoardCard) -> bool {
    let Some(meta) = session.thread.task_meta.as_ref() else {
        return false;
    };

    if meta.role != "agents" || meta.task_id != task_id {
        return false;
    }
    if meta.card_id.as_deref() != Some(card.id.as_str()) {
        return false;
    }
    if card.assignee.as_deref() != meta.agent_id.as_deref() {
        return false;
    }
    true
}

fn agent_session_idle_stall_eligible(
    session: &ChatSession,
    task_id: &str,
    card: &BoardCard,
    has_open_question: bool,
) -> bool {
    if card.column != "doing" || card.paused_at.is_some() || card.agent_chat_id.is_none() {
        return false;
    }
    if has_open_question {
        return false;
    }
    if !linked_agent_session_matches(session, task_id, card) {
        return false;
    }
    if !matches!(
        session.runtime.state,
        SessionState::Idle | SessionState::Completed
    ) {
        return false;
    }
    if session.closed
        || session.draft_message.is_some()
        || session.pending_browser_message.is_some()
        || !session.command_queue.is_empty()
        || !session.pending_deliveries.is_empty()
        || !session.runtime.pause_reasons.is_empty()
    {
        return false;
    }
    if session
        .user_interrupt_flag
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return false;
    }
    true
}

#[cfg(test)]
fn agent_session_idle_stall_ready(session: &ChatSession, task_id: &str, card: &BoardCard, has_open_question: bool) -> bool {
    agent_session_idle_stall_eligible(session, task_id, card, has_open_question)
        && session.last_activity.elapsed() >= STALL_PLANNER_NOTIFY_GRACE
}

fn usage_summary(usage: Option<&ChatUsage>) -> String {
    usage
        .map(|usage| {
            let mut parts = vec![
                format!("prompt={}", usage.prompt_tokens),
                format!("completion={}", usage.completion_tokens),
                format!("total={}", usage.total_tokens),
            ];
            if let Some(cache_read) = usage.cache_read_tokens {
                parts.push(format!("cache_read={cache_read}"));
            }
            if let Some(cache_creation) = usage.cache_creation_tokens {
                parts.push(format!("cache_creation={cache_creation}"));
            }
            parts.join(", ")
        })
        .unwrap_or_else(|| "unavailable".to_string())
}

fn reasoning_token_limit_resume_prompt(
    card_id: &str,
    finish_reason: &str,
    usage: Option<&ChatUsage>,
) -> String {
    format!(
        "Agent `{card_id}` stopped while reasoning before producing an answer or tool call. \
Finish reason: `{finish_reason}`. Token usage: {}.\n\n\
Please inspect this agent, compact its chat if needed, then resume it with a short concrete message. \
A good recovery path is: run `agent_pulse(card_id=\"{card_id}\")`, use `agent_steer` with a concise continuation prompt, or cancel/mark the card failed if it cannot continue.",
        usage_summary(usage)
    )
}

async fn notify_planner_about_reasoning_token_limit(
    app: AppState,
    task_id: &str,
    card_id: &str,
    agent_chat_id: &str,
    _planner_chat_id: &str,
    prompt: String,
    finish_reason: &str,
    usage: Option<&ChatUsage>,
    message_id: &str,
) -> Result<bool, String> {
    let owner = current_owner(&app, task_id).await?;
    let planner_chat_id = owner.as_str();
    let notice = task_agent_monitor_notice(
        json!({
            "kind": "reasoning_token_limit",
            "task_id": task_id,
            "card_id": card_id,
            "agent_chat_id": agent_chat_id,
            "finish_reason": finish_reason,
            "usage": usage.map(|usage| json!({
                "prompt_tokens": usage.prompt_tokens,
                "completion_tokens": usage.completion_tokens,
                "total_tokens": usage.total_tokens,
                "cache_read_tokens": usage.cache_read_tokens,
                "cache_creation_tokens": usage.cache_creation_tokens,
            })),
            "message_id": message_id,
        }),
        prompt,
    );

    let sessions = app.chat.sessions.clone();
    let planner_session =
        get_or_create_session_with_trajectory(app.clone(), &sessions, planner_chat_id)
            .await
            .map_err(|error| error.to_string())?;

    if ensure_planner_task_meta(
        app.clone(),
        &planner_session,
        task_id,
        planner_chat_id,
        Some(card_id),
        "reasoning_token_limit",
    )
    .await
    .is_err()
    {
        return Ok(false);
    }

    if !record_stall_planner_notification(
        app.clone(),
        task_id,
        card_id,
        agent_chat_id,
        "reasoning_token_limit",
    )
    .await?
    {
        return Ok(false);
    }

    deliver_to_chat(
        app.clone(),
        planner_chat_id,
        PendingDelivery::new(
            vec![notice],
            PushMode::Append,
            TASK_AGENT_MONITOR_SOURCE,
            true,
        ),
    )
    .await?;

    Ok(true)
}

pub async fn handle_agent_reasoning_token_limit_stop(
    app: AppState,
    task_meta: TaskMeta,
    finish_reason: String,
    usage: Option<ChatUsage>,
    message_id: String,
    agent_chat_id: String,
) -> Result<(), String> {
    if task_meta.role != "agents" {
        return Ok(());
    }
    let Some(card_id) = task_meta.card_id.clone() else {
        return Ok(());
    };
    let Some(planner_chat_id) = task_meta.planner_chat_id.clone() else {
        return Ok(());
    };

    let prompt = reasoning_token_limit_resume_prompt(&card_id, &finish_reason, usage.as_ref());
    let planner_notified = notify_planner_about_reasoning_token_limit(
        app.clone(),
        &task_meta.task_id,
        &card_id,
        &agent_chat_id,
        &planner_chat_id,
        prompt,
        &finish_reason,
        usage.as_ref(),
        &message_id,
    )
    .await?;

    let notification_status = if planner_notified {
        "Planner notified for compaction/resume."
    } else {
        "Planner notification skipped because the card/session changed or a duplicate notice was already sent."
    };
    let update_message = format!(
        "Agent stopped while reasoning before producing an answer/tool call (finish_reason={finish_reason}, usage={}). {notification_status} message_id={message_id}",
        usage_summary(usage.as_ref())
    );
    let _ = storage::update_board_atomic(app.gcx.clone(), &task_meta.task_id, move |board| {
        if let Some(card) = board.get_card_mut(&card_id) {
            card.status_updates.push(StatusUpdate {
                timestamp: Utc::now().to_rfc3339(),
                message: update_message.clone(),
            });
        }
        Ok(())
    })
    .await;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StallKind {
    IdleNoFinish,
    Completed,
    GeneratingNoTokens,
    ExecutingToolsNoProgress,
}

impl StallKind {
    fn short_reason(self) -> &'static str {
        match self {
            StallKind::IdleNoFinish => "idle, stream finished without agent_finish",
            StallKind::Completed => "Completed state but card still in doing",
            StallKind::GeneratingNoTokens => "stream appears stalled, no token activity",
            StallKind::ExecutingToolsNoProgress => "tool execution stalled, no tool progress",
        }
    }
}

async fn record_stall_planner_notification(
    app: AppState,
    task_id: &str,
    card_id: &str,
    agent_chat_id: &str,
    reason: &str,
) -> Result<bool, String> {
    let card_id_owned = card_id.to_string();
    let agent_chat_id_owned = agent_chat_id.to_string();
    let now = Utc::now();
    let timestamp = now.to_rfc3339();
    let message = format!(
        "{} {} ({})",
        STALL_PLANNER_NOTIFY_STATUS_PREFIX, agent_chat_id, reason
    );

    storage::update_board_atomic(app.gcx.clone(), task_id, move |board| {
        let card = board
            .get_card_mut(&card_id_owned)
            .ok_or_else(|| format!("Card {} not found", card_id_owned))?;
        if card.column != "doing"
            || card.paused_at.is_some()
            || card.agent_chat_id.as_deref() != Some(agent_chat_id_owned.as_str())
            || card.assignee.is_none()
            || !stall_planner_notify_allowed(card, now)
        {
            return Ok(false);
        }
        card.last_heartbeat_at = Some(timestamp.clone());
        card.attention = Some(card_attention_update(
            card.attention.as_ref(),
            reason,
            "stall",
            &timestamp,
        ));
        card.status_updates.push(StatusUpdate {
            timestamp: timestamp.clone(),
            message: message.clone(),
        });
        Ok(true)
    })
    .await
    .map(|(_, recorded)| recorded)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentFailureKind {
    TransientExhausted,
    ContextLimit,
    Unknown,
    Permanent,
    Cancelled,
}

impl AgentFailureKind {
    pub(super) fn from_error(error_message: &str) -> Self {
        if error_message == "Unknown error" {
            return AgentFailureKind::Unknown;
        }
        match classify_llm_error_for_retry(error_message) {
            RetryDecision::Retry {
                ..
            } => AgentFailureKind::TransientExhausted,
            RetryDecision::ContextLimit {
                ..
            } => AgentFailureKind::ContextLimit,
            RetryDecision::DoNotRetry {
                ..
            } => AgentFailureKind::Permanent,
            RetryDecision::UserCancelled {
                ..
            } => AgentFailureKind::Cancelled,
        }
    }

    fn should_cleanup_worktree(self) -> bool {
        matches!(self, AgentFailureKind::Cancelled)
    }

    fn final_report_reason(self, error_message: &str) -> String {
        let category = match self {
            AgentFailureKind::Cancelled => UserErrorCategory::Unknown,
            _ => classify_user_error(error_message),
        };
        let info = user_error_info(category);
        let retry_note = if info.is_retryable {
            "This error is usually retryable."
        } else {
            "This error is not expected to succeed by retrying unchanged."
        };
        let retention_note = match self {
            AgentFailureKind::TransientExhausted => {
                "Retries were exhausted; worktree retained for inspection or retry."
            }
            AgentFailureKind::ContextLimit => {
                "Provider context limit was reached; worktree retained so the task can be retried after compaction or with a smaller history."
            }
            AgentFailureKind::Unknown => "The agent error could not be classified; worktree retained for inspection or retry.",
            AgentFailureKind::Permanent => "Worktree retained for inspection or retry via restart_agent.",
            AgentFailureKind::Cancelled => "The task was cancelled before the agent finished.",
        };

        format!(
            "{}\n\n{}\n\nSuggested action: {}\n{}\n{}\n\nRaw error: {}",
            info.title,
            info.explanation,
            format_user_error_action(info.suggested_action),
            retry_note,
            retention_note,
            error_message
        )
    }
}

fn format_user_error_action(action: &str) -> &'static str {
    match action {
        "retry" => "Retry the task or wait for the provider/network to recover.",
        "compact" => {
            "Compact the chat, reduce attached context, or switch to a larger-context model."
        }
        "check_auth" => {
            "Check provider credentials, OAuth login, token scope, and provider configuration."
        }
        "switch_model" => "Select an available model or update the provider route configuration.",
        "check_billing" => "Check provider billing, credits, quota, and usage limits.",
        _ => "Review the raw provider error and adjust the request or task before retrying.",
    }
}

/// Detect if a session error should cause task agent failure
pub async fn handle_agent_streaming_error(
    app: AppState,
    task_meta: &TaskMeta,
    error_message: &str,
) {
    let Some(ref card_id) = task_meta.card_id else {
        tracing::warn!("Agent has no card_id in task_meta, cannot mark as failed");
        return;
    };

    tracing::error!(
        "Task agent streaming error detected for card {}: {}",
        card_id,
        error_message
    );

    let failure_kind = AgentFailureKind::from_error(error_message);
    let failure_reason = failure_kind.final_report_reason(error_message);

    if let Err(e) = mark_agent_as_failed(
        app.clone(),
        &task_meta.task_id,
        card_id,
        task_meta.agent_id.as_deref(),
        task_meta.planner_chat_id.as_deref(),
        &failure_reason,
        failure_kind,
    )
    .await
    {
        tracing::error!("Failed to mark agent as failed: {}", e);
    }
}

/// Mark a task card as failed and notify planner
async fn mark_agent_as_failed(
    app: AppState,
    task_id: &str,
    card_id: &str,
    expected_agent_id: Option<&str>,
    planner_chat_id: Option<&str>,
    reason: &str,
    failure_kind: AgentFailureKind,
) -> Result<(), String> {
    if let Some(kind) = agent_failure_attention_kind(failure_kind) {
        return record_agent_attention(
            app,
            task_id,
            card_id,
            expected_agent_id,
            planner_chat_id,
            kind,
            reason,
        )
        .await;
    }

    let _ = update_card_heartbeat(app.clone(), task_id, card_id).await;

    let card_id_owned = card_id.to_string();
    let reason_clone = reason.to_string();
    let expected_agent_id_owned = expected_agent_id.map(|s| s.to_string());

    // The closure returns (card_title, actually_failed, all_finished).
    // actually_failed is true only when the card transitioned from "doing" to "failed".
    let (board, (card_title, actually_failed, all_finished)) =
        storage::update_board_atomic(app.gcx.clone(), task_id, move |board| {
            let card = board
                .get_card_mut(&card_id_owned)
                .ok_or(format!("Card {} not found", card_id_owned))?;

            if card.column == "done" || card.column == "failed" {
                let card_title = card.title.clone();
                return Ok((card_title, false, false));
            }

            if card.column != "doing" || card.paused_at.is_some() {
                let card_title = card.title.clone();
                return Ok((card_title, false, false));
            }

            if let Some(ref expected_id) = expected_agent_id_owned {
                if card.assignee.as_ref() != Some(expected_id) {
                    tracing::warn!(
                        "Card {} assignee mismatch: expected {}, got {:?}. Skipping auto-fail.",
                        card_id_owned,
                        expected_id,
                        card.assignee
                    );
                    let card_title = card.title.clone();
                    return Ok((card_title, false, false));
                }
            }

            let card_title = card.title.clone();

            card.final_report = Some(format!("FAILED (automatic): {}", reason_clone));
            card.final_report_structured = None;
            card.column = "failed".to_string();
            card.completed_at = Some(Utc::now().to_rfc3339());
            card.status_updates.push(StatusUpdate {
                timestamp: Utc::now().to_rfc3339(),
                message: format!("Automatic failure detection: {}", reason_clone),
            });

            let _ = card;

            let agents_active_after = storage::active_agent_count(&board.cards);
            let all_finished = agents_active_after == 0;

            Ok((card_title, true, all_finished))
        })
        .await?;

    if !actually_failed {
        return Ok(());
    }

    storage::update_task_stats(app.gcx.clone(), task_id).await?;

    tracing::info!("Marked agent for card {} as failed: {}", card_id, reason);

    {
        let ev = make_runtime_event(
            "task_failed",
            &format!("Agent failed: {}", card_title),
            "task_agent",
            &format!("task_agent_{}", card_id),
            "failed",
            Some("high"),
        );
        app.buddy_event_sink.enqueue_event(ev).await;
    }

    {
        let (worktree, branch, worktree_name) = if let Some(card) = board.get_card(card_id) {
            (
                card.agent_worktree.clone(),
                card.agent_branch.clone(),
                card.agent_worktree_name.clone(),
            )
        } else {
            (None, None, None)
        };
        let diff_report = if let (Some(wt), Some(card)) =
            (worktree.as_deref(), board.get_card(card_id))
        {
            capture_failed_agent_diff(wt, card.base_commit.as_deref(), card.base_branch.as_deref())
                .await
                .unwrap_or_else(|error| format!("\n\nNo diff captured: {error}"))
        } else {
            String::new()
        };
        let cleanup_result = if failure_kind.should_cleanup_worktree() {
            if let (Some(ref wt), Some(ref br)) = (&worktree, &branch) {
                let result = remove_agent_worktree_and_branch(
                    app.clone(),
                    task_id,
                    card_id,
                    wt,
                    br,
                    worktree_name.as_deref(),
                )
                .await;
                tracing::info!(
                    "Automatic cleanup for failed agent card {}: worktree_removed={}, branch_deleted={}",
                    card_id,
                    result.0,
                    result.1
                );
                Some(result)
            } else {
                Some((false, false))
            }
        } else {
            None
        };
        let retention_or_cleanup_note = match cleanup_result {
            Some((worktree_removed, branch_deleted)) => {
                let worktree_note = if worktree_removed {
                    "worktree removed"
                } else if worktree.is_some() {
                    "worktree removal not confirmed"
                } else {
                    "no worktree recorded"
                };
                let branch_note = if branch_deleted {
                    "branch deleted"
                } else if branch.is_some() {
                    "branch deletion not confirmed"
                } else {
                    "no branch recorded"
                };
                format!(
                    "\n\nAutomatic cleanup attempted: {}; {}.",
                    worktree_note, branch_note
                )
            }
            None => "\n\nWorktree and branch retained for inspection or retry via `restart_agent`."
                .to_string(),
        };
        let card_id_for_report = card_id.to_string();
        let clear_worktree_fields = cleanup_result
            .map(|(worktree_removed, _)| worktree_removed)
            .unwrap_or(false);
        let clear_branch_field = cleanup_result
            .map(|(_, branch_deleted)| branch_deleted)
            .unwrap_or(false);
        if let Err(e) = storage::update_board_atomic(app.gcx.clone(), task_id, move |board| {
            if let Some(c) = board.get_card_mut(&card_id_for_report) {
                if let Some(ref mut report) = c.final_report {
                    if !diff_report.is_empty() {
                        report.push_str(&diff_report);
                    }
                    report.push_str(&retention_or_cleanup_note);
                }
                if clear_worktree_fields {
                    c.agent_worktree = None;
                    c.agent_worktree_name = None;
                }
                if clear_branch_field {
                    c.agent_branch = None;
                }
            } else {
                tracing::warn!(
                    "Cannot update final report for failed agent card {}: card disappeared",
                    card_id_for_report
                );
            }
            Ok(())
        })
        .await
        {
            tracing::warn!(
                "Failed to update final report for failed agent card {}: {}",
                card_id,
                e
            );
        }
    }

    let notification_board = storage::load_board(app.gcx.clone(), task_id)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(
                "Failed to reload task board {} before planner notification: {}",
                task_id,
                e
            );
            board.clone()
        });

    if let Err(e) = notify_planner_agents_finished(
        app.clone(),
        task_id,
        &notification_board,
        all_finished,
        planner_chat_id,
    )
    .await
    {
        tracing::warn!(
            "Marked agent for card {} as failed, but planner notification failed: {}",
            card_id,
            e
        );
    }

    Ok(())
}

pub(crate) async fn notify_planner_verification_result(
    app: AppState,
    task_id: &str,
    card_id: &str,
    report: &crate::tasks::types::VerifierReport,
) -> Result<(), String> {
    let planner_chat_id = current_owner(&app, task_id).await?;
    let planner_session =
        get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, &planner_chat_id)
            .await
            .map_err(|error| error.to_string())?;
    ensure_planner_task_meta(
        app.clone(),
        &planner_session,
        task_id,
        &planner_chat_id,
        Some(card_id),
        "verification_result",
    )
    .await?;
    let verdict = serde_json::to_value(&report.classification).unwrap_or_default();
    let concern = report
        .concerns
        .first()
        .map(String::as_str)
        .unwrap_or("no concerns");
    let notice = task_agent_monitor_notice(
        json!({"kind": "verification_result", "task_id": task_id,
            "card_id": card_id, "verdict": verdict, "top_concern": concern}),
        format!(
            "Card {card_id} verification: {verdict} — {}",
            concern.chars().take(300).collect::<String>()
        ),
    );
    deliver_to_chat(
        app,
        &planner_chat_id,
        PendingDelivery::new(
            vec![notice],
            PushMode::Append,
            TASK_AGENT_MONITOR_SOURCE,
            true,
        ),
    )
    .await?;
    Ok(())
}

/// Notify planner about newly finished agents without waiting for the full batch to end.
pub(crate) async fn notify_planner_agents_finished(
    app: AppState,
    task_id: &str,
    board: &crate::tasks::types::TaskBoard,
    all_finished: bool,
    _planner_chat_id: Option<&str>,
) -> Result<(), String> {
    let since = match storage::load_task_meta(app.gcx.clone(), task_id).await {
        Ok(meta) => meta
            .last_agents_summary_at
            .as_deref()
            .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.with_timezone(&Utc)),
        Err(_) => None,
    };

    let mut results = Vec::new();
    for card in &board.cards {
        if let Some(variants) = card.ab_variants.as_ref() {
            for (variant_key, variant) in [("a", &variants.a), ("b", &variants.b)] {
                let Some(finish) = variant.finish.as_ref() else {
                    continue;
                };
                if let Some(ref since_dt) = since {
                    let Some(completed_at) =
                        chrono::DateTime::parse_from_rfc3339(&finish.completed_at)
                            .ok()
                            .map(|dt| dt.with_timezone(&Utc))
                    else {
                        continue;
                    };
                    if completed_at < *since_dt {
                        continue;
                    }
                }
                let status = if finish.success {
                    "✅ done"
                } else {
                    "❌ failed"
                };
                let report_preview: String = finish.final_report.chars().take(200).collect();
                results.push(format!(
                    "**{}/{} ({} [A/B {}])**: {}\n{}",
                    card.id,
                    variant_key,
                    card.title,
                    variant_key.to_ascii_uppercase(),
                    status,
                    report_preview
                ));
            }
            if card.agent_chat_id.is_none() {
                continue;
            }
        }
        if card.agent_chat_id.is_none() {
            continue;
        }
        if let Some(ref since_dt) = since {
            let Some(completed_at) = card
                .completed_at
                .as_deref()
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .map(|dt| dt.with_timezone(&Utc))
            else {
                continue;
            };
            if completed_at < *since_dt {
                continue;
            }
        }
        let status = if card.column == "done" {
            "✅ done"
        } else if card.column == "failed" {
            "❌ failed"
        } else {
            continue;
        };
        let report_preview: String = card
            .final_report
            .as_deref()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        results.push(format!(
            "**{} ({})**: {}\n{}",
            card.id, card.title, status, report_preview
        ));
    }

    let heading = if all_finished {
        "**All agents have completed.**"
    } else {
        "**Task agent finished.**"
    };
    let footer = if all_finished {
        "Run `board_get(card_id)` to see full details for any card."
    } else {
        "Other agents may still be running. Run `check_agents` to see live status or `board_get(card_id)` for full details."
    };

    let planner_message = format!(
        "{}\n\n{}\n\n{}",
        heading,
        if results.is_empty() {
            let note = since
                .as_ref()
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| "(unknown)".to_string());
            format!("_(No newly-finished cards detected since {}.)_", note)
        } else {
            results.join("\n\n")
        },
        footer
    );
    let notice = task_agent_monitor_notice(
        json!({
            "kind": "agents_finished",
            "task_id": task_id,
            "all_finished": all_finished,
            "results": results,
            "since": since.as_ref().map(|dt| dt.to_rfc3339()),
        }),
        planner_message,
    );

    let sessions = app.chat.sessions.clone();

    let planner_chat_id = current_owner(&app, task_id).await?;
    let planner_session =
        get_or_create_session_with_trajectory(app.clone(), &sessions, &planner_chat_id)
            .await
            .map_err(|error| error.to_string())?;
    ensure_planner_task_meta(
        app.clone(),
        &planner_session,
        task_id,
        &planner_chat_id,
        None,
        "agents_finished",
    )
    .await?;

    deliver_to_chat(
        app.clone(),
        &planner_chat_id,
        PendingDelivery::new(
            vec![notice],
            PushMode::Append,
            TASK_AGENT_MONITOR_SOURCE,
            true,
        ),
    )
    .await?;

    // Best-effort: mark summary as emitted.
    if let Ok(mut meta) = storage::load_task_meta(app.gcx.clone(), task_id).await {
        meta.last_agents_summary_at = Some(Utc::now().to_rfc3339());
        let _ = storage::save_task_meta(app.gcx.clone(), task_id, &meta).await;
    }

    Ok(())
}

pub(crate) async fn remove_agent_worktree_and_branch(
    app: AppState,
    task_id: &str,
    card_id: &str,
    agent_worktree: &str,
    agent_branch: &str,
    agent_worktree_name: Option<&str>,
) -> (bool, bool) {
    let cache_dir = app.paths.cache_dir.clone();
    let project_dirs = crate::files_correction::get_project_dirs(app.gcx.clone()).await;
    let Some(workspace_root) = project_dirs.first().cloned() else {
        tracing::warn!(
            "Cannot cleanup failed agent worktree for card {}: no workspace folder found",
            card_id
        );
        return (false, false);
    };

    // A raw path from a board is not sufficient to identify a job domain.
    // Refuse both registered and fallback cleanup unless we can pin an exact
    // registered task checkout, and keep its barrier through the fallback.
    let Some(id) = agent_worktree_name else {
        tracing::warn!(%card_id, "Worktree cleanup deferred: no registered identity");
        return (false, false);
    };
    let Ok(service) = WorktreeService::new_async(cache_dir.clone(), workspace_root.clone()).await
    else {
        return (false, false);
    };
    let Ok(view) = service.get_worktree(id).await else {
        tracing::warn!(%card_id, "Worktree cleanup deferred: registered identity unavailable");
        return (false, false);
    };
    let meta = view.meta;
    if meta.kind != "task_agent"
        || meta.task_id.as_deref() != Some(task_id)
        || meta.card_id.as_deref() != Some(card_id)
        || meta.root != Path::new(agent_worktree)
        || meta.branch.as_deref() != Some(agent_branch)
    {
        tracing::warn!(%card_id, "Worktree cleanup deferred: registered identity mismatch");
        return (false, false);
    }
    let service =
        crate::worktrees::service::fenced_service(service, app.runtime.tool_jobs.scopes.clone());
    let service = match service.fence_worktrees(&[id.to_string()], false).await {
        Ok(service) => service,
        Err(error) => {
            tracing::warn!(?error, %card_id, "Worktree cleanup deferred by job lifecycle barrier");
            return (false, false);
        }
    };
    if !matches!(service.validate_worktree_meta_strict(&meta).await, Ok(current) if current == meta)
    {
        tracing::warn!(%card_id, "Worktree cleanup deferred: registered identity changed during drain");
        return (false, false);
    }

    let mut worktree_removed = !tokio::fs::try_exists(agent_worktree).await.unwrap_or(true);
    let mut branch_deleted = false;

    if let Some(worktree_id) = agent_worktree_name {
        match service.delete_worktree(worktree_id, true, true).await {
            Ok(deleted) => {
                worktree_removed =
                    deleted.deleted && !tokio::fs::try_exists(agent_worktree).await.unwrap_or(true);
                branch_deleted = deleted.branch_deleted;
                for warning in deleted.warnings {
                    tracing::warn!(
                        "Registered agent worktree cleanup warning for '{}': {}",
                        worktree_id,
                        warning
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to delete registered worktree '{}': {}",
                    worktree_id,
                    e
                );
            }
        }
    }

    (worktree_removed, branch_deleted)
}

pub(crate) async fn capture_failed_agent_diff(
    agent_worktree: &str,
    base_commit: Option<&str>,
    base_branch: Option<&str>,
) -> Result<String, String> {
    let worktree = agent_worktree.to_string();
    let branch_only = base_commit.is_none();
    let base = base_commit
        .or(base_branch)
        .ok_or("Cannot capture diff: card has no recorded base commit or branch")?
        .to_string();
    tokio::task::spawn_blocking(move || {
        let repo = git2::Repository::open(&worktree)
            .map_err(|error| format!("Cannot open worktree '{worktree}': {error}"))?;
        let base_object = repo
            .revparse_single(&base)
            .map_err(|error| format!("Cannot resolve card base '{base}': {error}"))?;
        let mut base_tree = base_object
            .peel_to_tree()
            .map_err(|error| format!("Cannot resolve card base '{base}': {error}"))?;
        let head = repo
            .head()
            .and_then(|head| head.peel_to_commit())
            .map_err(|error| format!("Cannot resolve worktree HEAD: {error}"))?;
        let head_tree = head
            .tree()
            .map_err(|error| format!("Cannot resolve worktree HEAD: {error}"))?;
        let mut base_note = String::new();
        if branch_only {
            let base_tip = base_object
                .peel_to_commit()
                .map_err(|error| format!("Cannot resolve card base '{base}': {error}"))?;
            match repo.merge_base(base_tip.id(), head.id()) {
                Ok(merge_base) => {
                    base_tree = repo
                        .find_commit(merge_base)
                        .and_then(|commit| commit.tree())
                        .map_err(|error| format!("Cannot resolve card merge base: {error}"))?;
                }
                Err(error) if error.code() == git2::ErrorCode::NotFound => {
                    base_note = format!("base: {base} tip (no merge base found)\n\n");
                }
                Err(error) => return Err(format!("Cannot find card merge base: {error}")),
            }
        }
        let committed = repo
            .diff_tree_to_tree(Some(&base_tree), Some(&head_tree), None)
            .map_err(|error| format!("Cannot capture committed diff: {error}"))?;
        let mut options = git2::DiffOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .show_untracked_content(true);
        let uncommitted = repo
            .diff_tree_to_workdir_with_index(Some(&head_tree), Some(&mut options))
            .map_err(|error| format!("Cannot capture uncommitted diff: {error}"))?;
        let mut report = String::new();
        for (title, diff) in [
            ("Committed changes", committed),
            ("Uncommitted changes", uncommitted),
        ] {
            let mut patch = String::new();
            let mut chars = 0;
            let mut truncated = false;
            diff.print(git2::DiffFormat::Patch, |_, _, line| {
                let prefix = match line.origin() {
                    '+' => "+",
                    '-' => "-",
                    ' ' => " ",
                    _ => "",
                };
                for ch in prefix
                    .chars()
                    .chain(String::from_utf8_lossy(line.content()).chars())
                {
                    if chars < 2000 {
                        patch.push(ch);
                        chars += 1;
                    } else {
                        truncated = true;
                        break;
                    }
                }
                true
            })
            .map_err(|error| format!("Cannot render {title}: {error}"))?;
            if !patch.is_empty() {
                report.push_str(&format!("### {title}\n```diff\n{patch}"));
                if truncated {
                    report.push_str("\n... (truncated)");
                }
                report.push_str("\n```\n");
            }
        }
        if report.is_empty() && base_note.is_empty() {
            Ok("\n\nNo changes in previous worktree.".to_string())
        } else {
            if report.is_empty() {
                report.push_str("No changes in previous worktree.");
            }
            Ok(format!(
                "\n\n## Changes made before failure\n\n{base_note}{report}"
            ))
        }
    })
    .await
    .map_err(|error| format!("Diff capture task failed: {error}"))?
}

pub async fn update_card_heartbeat(
    app: AppState,
    task_id: &str,
    card_id: &str,
) -> Result<(), String> {
    let card_id_owned = card_id.to_string();
    let heartbeat = Utc::now().to_rfc3339();
    storage::update_board_atomic(app.gcx.clone(), task_id, move |board| {
        let card = board
            .get_card_mut(&card_id_owned)
            .ok_or_else(|| format!("Card {} not found", card_id_owned))?;
        card.last_heartbeat_at = Some(heartbeat.clone());
        Ok(())
    })
    .await
    .map(|_| ())
}

pub fn git_diff_name_only(worktree_path: &Path, base_ref: &str, head_ref: &str) -> Vec<String> {
    let range = format!("{}..{}", base_ref, head_ref);
    let output = Command::new("git")
        .args(["diff", "--name-only", &range])
        .current_dir(worktree_path)
        .output();
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Ok(output) => {
            tracing::warn!(
                "git diff --name-only failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            vec![]
        }
        Err(err) => {
            tracing::warn!("git diff --name-only failed: {}", err);
            vec![]
        }
    }
}

pub async fn append_card_target_files(
    app: AppState,
    task_id: &str,
    card_id: &str,
    files: Vec<String>,
) -> Result<(), String> {
    if files.is_empty() {
        return Ok(());
    }
    let card_id_owned = card_id.to_string();
    storage::update_board_atomic(app.gcx.clone(), task_id, move |board| {
        let card = board
            .get_card_mut(&card_id_owned)
            .ok_or_else(|| format!("Card {} not found", card_id_owned))?;
        for file in &files {
            if !card.target_files.contains(file) {
                card.target_files.push(file.clone());
            }
        }
        Ok(())
    })
    .await
    .map(|_| ())
}

/// Return the wall-clock timestamp of the last recorded activity for the
/// given agent chat session. Returns `None` when the session no longer exists.
pub async fn get_last_agent_heartbeat(
    app: AppState,
    agent_chat_id: &str,
) -> Option<chrono::DateTime<Utc>> {
    let sessions = app.chat.sessions.clone();
    let sessions_read = sessions.read().await;
    let session_arc = sessions_read.get(agent_chat_id)?.clone();
    drop(sessions_read);
    let session = session_arc.lock().await;
    let elapsed = session.last_activity.elapsed();
    drop(session);
    let heartbeat = Utc::now() - chrono::Duration::from_std(elapsed).ok()?;
    Some(heartbeat)
}

tokio::task_local! {
    static MONITOR_SWEEP: ();
}

#[cfg(test)]
tokio::task_local! {
    static BEFORE_CUSTODY_REBIND: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

pub(crate) fn signal(changed: &tokio::sync::Notify) {
    if MONITOR_SWEEP.try_with(|_| ()).is_err() {
        changed.notify_one();
    }
}

struct MonitorClock {
    utc: chrono::DateTime<Utc>,
    monotonic: Instant,
}

impl MonitorClock {
    fn new() -> Self {
        Self { utc: Utc::now(), monotonic: Instant::now() }
    }
}

#[derive(Default)]
struct Deadline(Option<Instant>);

impl Deadline {
    fn ready(&mut self, at: Instant) -> bool {
        if at <= Instant::now() {
            true
        } else {
            self.0 = Some(self.0.map_or(at, |old| old.min(at)));
            false
        }
    }

    fn wall_ready(&mut self, clock: &MonitorClock, at: chrono::DateTime<Utc>) -> bool {
        match at.signed_duration_since(clock.utc).to_std() {
            Ok(offset) => self.ready(clock.monotonic + offset),
            Err(_) => true,
        }
    }

    async fn wait(self) {
        if let Some(at) = self.0 {
            sleep_until(at).await;
        } else {
            std::future::pending::<()>().await;
        }
    }
}

pub async fn start_agent_monitor(app: AppState) {
    run_monitor(app, |_| {}).await;
}

async fn run_monitor(app: AppState, mut reconciled: impl FnMut(Option<Instant>)) {
    let clock = MonitorClock::new();
    let questions = app.gcx.attention.questions().change_notifier();
    loop {
        let mut next = Deadline::default();
        let changed = app.gcx.task_monitor_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let questions_changed = questions.notified();
        tokio::pin!(questions_changed);
        questions_changed.as_mut().enable();
        let result = tokio::select! {
            _ = app.gcx.shutdown.cancelled() => return,
            result = MONITOR_SWEEP.scope((), reconcile_monitor(&app, &clock, &mut next)) => result,
        };
        if let Err(error) = result {
            tracing::error!(%error, "Task agent monitor sweep failed");
        }
        reconciled(next.0);
        tokio::select! {
            _ = app.gcx.shutdown.cancelled() => return,
            _ = changed => {},
            _ = questions_changed => {},
            _ = next.wait() => {},
        }
    }
}

async fn sweep_planner_wake_ups(
    app: &AppState,
    task_metas: &[crate::tasks::types::TaskMeta],
    clock: &MonitorClock,
    next: &mut Deadline,
) -> Result<(), String> {
    let all_session_arcs: Vec<_> = app.chat.sessions.read().await.values().cloned().collect();
    for session_arc in all_session_arcs {
        let (task_id, chat_id) = {
            let mut session = session_arc.lock().await;
            let Some(meta) = session.thread.task_meta.as_ref().filter(|m| m.role == "planner") else {
                continue;
            };
            if session.runtime.state != SessionState::WaitingUserInput
                || !task_metas.iter().any(|task| task.id == meta.task_id)
                || !session.wake_up_at.is_some_and(|at| next.wall_ready(clock, at))
            {
                continue;
            }
            let task_id = meta.task_id.clone();
            session.wake_up_at = None;
            session.mark_persisted_runtime_changed();
            (task_id, session.chat_id.clone())
        };

        let statuses = crate::tools::tool_task_check_agents::get_agent_statuses(
            app.gcx.clone(),
            app.chat.facade.clone(),
            &task_id,
        )
        .await
        .unwrap_or_default();

        let empty_args: std::collections::HashMap<String, serde_json::Value> =
            std::collections::HashMap::new();
        let query = crate::tools::tool_task_check_agents::parse_agent_status_query(&empty_args)
            .unwrap_or_else(|_| {
                crate::tools::tool_task_check_agents::parse_agent_status_query(
                    &std::collections::HashMap::new(),
                )
                .unwrap()
            });
        let status_text =
            crate::tools::tool_task_check_agents::format_agent_statuses(&statuses, &query)
                .unwrap_or_else(|_| "(status unavailable)".to_string());

        let message = format!(
            "[AUTO WAKE] Your requested wait window expired. Current agent status:\n\n{}\n\nDecide whether to continue waiting, merge ready cards, or move on.",
            status_text
        );
        let notice = task_agent_monitor_notice(
            json!({
                "kind": "planner_auto_wake",
                "task_id": task_id,
                "planner_chat_id": chat_id,
                "status_text": status_text,
            }),
            message,
        );

        deliver_to_chat(
            app.clone(),
            &chat_id,
            PendingDelivery::new(
                vec![notice],
                PushMode::Append,
                TASK_AGENT_MONITOR_SOURCE,
                true,
            ),
        )
        .await?;

        tracing::info!(
            "Auto-woke planner {} for task {} (wake_up_at deadline passed)",
            chat_id,
            task_id
        );
    }

    Ok(())
}

/// Check all active tasks for stuck agents
pub(crate) fn session_is_failure(session: &super::types::ChatSession) -> bool {
    session.runtime.state == SessionState::Error
}

#[cfg(test)]
pub(crate) async fn check_for_stuck_agents(app: AppState) -> Result<(), String> {
    MONITOR_SWEEP.scope((), reconcile_monitor(&app, &MonitorClock::new(), &mut Deadline::default())).await
}

async fn reconcile_monitor(
    app: &AppState,
    clock: &MonitorClock,
    next: &mut Deadline,
) -> Result<(), String> {
    let task_metas = storage::list_tasks(app.gcx.clone()).await?.into_iter()
        .filter(|task| task.status == crate::tasks::types::TaskStatus::Active)
        .collect::<Vec<_>>();
    sweep_planner_wake_ups(app, &task_metas, clock, next).await?;

    for task_meta in &task_metas {
        let task_id = &task_meta.id;
        let board = storage::load_board(app.gcx.clone(), task_id).await?;
        if let Some(owner) = board.owner_chat_id.as_deref() {
            let live = app.chat.sessions.read().await.contains_key(owner);
            if !live
                && crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), owner)
                    .await
                    .is_none()
            {
                continue;
            }
        }
        #[cfg(test)]
        if let Ok((entered, resume)) = BEFORE_CUSTODY_REBIND.try_with(Clone::clone) {
            entered.notify_one();
            resume.notified().await;
        }
        if crate::tasks::custody::rebind_task_agents_with_status(app.gcx.clone(), task_id)
            .await
            .is_ok_and(|result| result.busy)
        {
            next.ready(Instant::now() + Duration::from_secs(1));
        }
        let sessions = app.chat.sessions.clone();

        for card in &board.cards {
            if card.column != "doing" || card.paused_at.is_some() || card.assignee.is_none() {
                continue;
            }
            if card.ab_variants.is_some() && card.agent_chat_id.is_none() {
                continue;
            }

            let last_activity_timestamp = card
                .status_updates
                .iter()
                .rev()
                .find(|update| !update.message.starts_with("Needs attention: "))
                .map(|u| u.timestamp.as_str())
                .or(card.started_at.as_deref())
                .unwrap_or(&card.created_at);
            let missing_session_deadline = chrono::DateTime::parse_from_rfc3339(last_activity_timestamp)
                .ok()
                .and_then(|last| last.with_timezone(&Utc).checked_add_signed(chrono::Duration::seconds(AGENT_STUCK_TIMEOUT.as_secs() as i64)));

            let agent_chat_id = match &card.agent_chat_id {
                Some(id) => id,
                None => {
                    if !attention_is(card, "no_session")
                        && missing_session_deadline.is_some_and(|at| next.wall_ready(clock, at))
                    {
                        record_agent_attention(
                            app.clone(), task_id, &card.id, card.assignee.as_deref(), None,
                            "no_session", &format!("Agent appears stuck (no agent_chat_id, no activity for {})", humantime::format_duration(AGENT_STUCK_TIMEOUT)),
                        ).await?;
                    }
                    continue;
                }
            };

            if crate::tasks::admission::is_queued(agent_chat_id).await
                || app
                    .agent_executions
                    .get(agent_chat_id)
                    .is_some_and(|execution| {
                        matches!(
                            execution.state(),
                            crate::agents::execution::ExecutionState::Parked
                                | crate::agents::execution::ExecutionState::Acquiring
                                | crate::agents::execution::ExecutionState::Suspending
                        )
                    })
            {
                continue;
            }
            let session_arc = {
                let sessions_read = sessions.read().await;
                sessions_read.get(agent_chat_id).cloned()
            };

            let Some(session_arc) = session_arc else {
                let local_owner = if let Some(owner) = board.owner_chat_id.as_deref() {
                    app.chat.sessions.read().await.contains_key(owner)
                } else {
                    false
                };
                if local_owner
                    && !crate::tasks::admission::is_tracked(agent_chat_id).await
                    && app.agent_executions.get(agent_chat_id).is_none()
                    && !attention_is(card, "no_session")
                    && missing_session_deadline.is_some_and(|at| next.wall_ready(clock, at))
                {
                    record_agent_attention(
                        app.clone(), task_id, &card.id, card.assignee.as_deref(),
                        Some(agent_chat_id), "no_session",
                        "Agent setup has no local session or admission; inspect and restart from the owning planner",
                    ).await?;
                }
                continue;
            };

            let session = session_arc.lock().await;
            if !session.runtime.pause_reasons.is_empty() {
                continue;
            }

            if let Some(interruption) = session.runtime.interruption.as_ref() {
                if attention_is(card, "interrupted") {
                    continue;
                }
                let reason = format!(
                    "Interrupted ({}); restart_agent(card_id=\"{}\", mode=\"resume\")",
                    interruption.condition, card.id
                );
                drop(session);
                record_agent_attention(
                    app.clone(),
                    task_id,
                    &card.id,
                    card.assignee.as_deref(),
                    None,
                    "interrupted",
                    &reason,
                )
                .await?;
                continue;
            }

            // Check if session is in Error state
            if session_is_failure(&session) {
                let error_msg = session
                    .runtime
                    .error
                    .as_deref()
                    .unwrap_or("Unknown error")
                    .to_string();
                let planner_chat_id = session
                    .thread
                    .task_meta
                    .as_ref()
                    .and_then(|meta| meta.planner_chat_id.clone());

                drop(session);

                tracing::warn!(
                    "Agent for card {} is in Error state: {}",
                    card.id,
                    error_msg
                );

                let failure_kind = AgentFailureKind::from_error(&error_msg);
                let failure_reason = failure_kind.final_report_reason(&error_msg);
                if agent_failure_attention_kind(failure_kind).is_some_and(|kind| attention_is(card, kind)) {
                    continue;
                }
                mark_agent_as_failed(
                    app.clone(),
                    task_id,
                    &card.id,
                    card.assignee.as_deref(),
                    planner_chat_id.as_deref(),
                    &failure_reason,
                    failure_kind,
                )
                .await?;
                continue;
            }

            let activity = Instant::from_std(session.last_activity);
            let planner_chat_id = session.thread.task_meta.as_ref().and_then(|meta| meta.planner_chat_id.clone());
            let card_asker = crate::questions::board_card_asker(task_id, &card.id);
            let waiting_on_question = crate::questions::has_open_question(
                app,
                &[session.chat_id.as_str(), card_asker.as_str()],
            );
            let stall = match session.runtime.state {
                SessionState::Completed => Some((StallKind::Completed, activity, Duration::ZERO)),
                SessionState::Idle if agent_session_idle_stall_eligible(&session, task_id, card, waiting_on_question) => {
                    Some((StallKind::IdleNoFinish, activity, STALL_PLANNER_NOTIFY_GRACE))
                }
                SessionState::Generating => Some((
                    StallKind::GeneratingNoTokens,
                    session.last_stream_delta_at.map(Instant::from_std).unwrap_or(activity),
                    STREAM_STALL_TIMEOUT,
                )),
                SessionState::ExecutingTools => session.last_tool_progress_at.or(session.last_tool_started_at)
                    .map(|at| (StallKind::ExecutingToolsNoProgress, Instant::from_std(at), TOOL_STALL_TIMEOUT)),
                _ => None,
            };
            let stall_info = stall.and_then(|(kind, at, timeout)| {
                next.ready(at + timeout).then(|| (kind, at.elapsed()))
            });

            if let Some((kind, stall_elapsed)) = stall_info {
                if attention_is(card, "stall") {
                    continue;
                }
                drop(session);
                record_agent_attention(
                    app.clone(),
                    task_id,
                    &card.id,
                    card.assignee.as_deref(),
                    planner_chat_id.as_deref(),
                    "stall",
                    &format!(
                        "{} for {}",
                        kind.short_reason(),
                        humantime::format_duration(stall_elapsed)
                    ),
                )
                .await?;
                continue;
            }

            if session.runtime.state == SessionState::Paused || card.attention.is_none() {
                continue;
            }
            drop(session);
            clear_agent_attention(app.clone(), task_id, &card.id, card.assignee.as_deref()).await?;
        }
    }

    Ok(())
}

fn attention_is(card: &BoardCard, kind: &str) -> bool {
    card.attention.as_ref().is_some_and(|attention| attention.kind == kind)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Drive an admitted worker up to the first generation's thread-snapshot barrier.
    pub(crate) async fn run_worker_generation_at_stream_claim<T>(
        app: AppState,
        session: Arc<AMutex<ChatSession>>,
        at_claim: impl std::future::Future<Output = T>,
    ) -> T {
        use super::super::generation::{start_generation, STREAM_CLAIM_GATE};

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let generation = STREAM_CLAIM_GATE.scope(
            (entered.clone(), release.clone()),
            start_generation(app, session.clone()),
        );
        tokio::pin!(generation);
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = entered.notified() => {},
                _ = &mut generation => panic!(
                    "Worker did not reach stream claim: {:?}", session.lock().await.runtime
                ),
            }
            let result = at_claim.await;
            release.notify_one();
            generation.await;
            result
        })
        .await
        .expect("worker generation barrier timed out")
    }

    pub(crate) async fn run_worker_queue_at_stream_claims(
        app: AppState,
        session: Arc<AMutex<ChatSession>>,
        at_first_claim: impl std::future::Future<Output = ()>,
        at_goal_claim: impl std::future::Future<Output = ()>,
    ) {
        use super::super::generation::STREAM_CLAIM_GATE;
        use crate::chat::queue::process_command_queue;

        let running = session.lock().await.queue_processor_running.clone();
        assert!(!running.swap(true, Ordering::SeqCst));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let queue = STREAM_CLAIM_GATE.scope(
            (entered.clone(), release.clone()),
            process_command_queue(app, session.clone(), running),
        );
        tokio::pin!(queue);
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = entered.notified() => {},
                _ = &mut queue => panic!("queue exited before first stream claim"),
            }
            at_first_claim.await;
            release.notify_one();
            tokio::select! {
                _ = entered.notified() => {},
                _ = &mut queue => panic!("queue exited before goal wake stream claim"),
            }
            assert!(session.lock().await.goal_wake_turn);
            at_goal_claim.await;
            release.notify_one();

            // Drive the processor through completion of the selected wake,
            // without starting a second runner for its session.
            let completed = async {
                loop {
                    let live = session.lock().await;
                    if live.commands_taken == 0 {
                        break;
                    }
                    let mut changed = Box::pin(live.state_changed.clone().notified_owned());
                    changed.as_mut().enable();
                    drop(live);
                    changed.await;
                }
            };
            tokio::select! {
                _ = completed => {},
                _ = &mut queue => panic!("queue exited before completing the selected goal wake"),
                _ = entered.notified() => panic!("an unexpected third generation reached the stream claim"),
            }
        })
        .await
        .expect("worker queue stream barriers timed out");
    }

    #[tokio::test]
    async fn first_worker_launch_ignores_the_retired_code_mode_patch() {
        use axum::extract::{Path, State};
        use refact_chat_api::{ChatCommand, ThreadParams};
        use refact_runtime_api::{ChatSessionFacade, ChatSessionSnapshot, ChatSessionUpdate,
            CreateSessionRequest, RuntimeTrajectorySnapshot};
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::{io::AsyncWriteExt, sync::Notify, time::timeout};

        // Let the real facade publish/save and enqueue the first Regenerate. The
        // test owns the real queue processor so its stream-claim gate can run in
        // task-local scope rather than inside a detached spawn.
        struct GatedQueue {
            engine: crate::app_state::EngineChatSessionFacade,
            sessions: crate::chat::SessionsMap,
            enqueued: Notify,
        }

        #[async_trait::async_trait]
        impl ChatSessionFacade for GatedQueue {
            async fn session_snapshot(&self, id: &str) -> Result<ChatSessionSnapshot, String> {
                self.engine.session_snapshot(id).await
            }
            async fn update_session(&self, id: &str, update: ChatSessionUpdate) -> Result<(), String> {
                self.engine.update_session(id, update).await
            }
            async fn create_session(&self, request: CreateSessionRequest) -> Result<(), String> {
                let id = request.chat_id.clone();
                self.engine.create_session(request).await?;
                let owner = self.sessions.committed_session(&id).unwrap();
                owner.lock().await.queue_processor_running.store(true, Ordering::SeqCst);
                Ok(())
            }
            async fn push_command(&self, id: &str, command: ChatCommand) -> Result<(), String> {
                self.engine.push_command(id, command).await
            }
            async fn push_priority_command(&self, id: &str, command: ChatCommand) -> Result<(), String> {
                assert!(matches!(command, ChatCommand::Regenerate {}));
                self.engine.push_priority_command(id, command).await?;
                self.enqueued.notify_one();
                Ok(())
            }
            async fn session_state(&self, id: &str) -> Result<Option<SessionState>, String> {
                self.engine.session_state(id).await
            }
            async fn maybe_save_session(&self, id: &str) -> Result<(), String> {
                self.engine.maybe_save_session(id).await
            }
            async fn save_trajectory_snapshot(&self, snapshot: RuntimeTrajectorySnapshot) -> Result<(), String> {
                self.engine.save_trajectory_snapshot(snapshot).await
            }
        }

        async fn patch_code_mode(app: &AppState, id: &str, enabled: bool) -> hyper::StatusCode {
            let session = app.chat.sessions.committed_session(id).unwrap();
            let revision = session.lock().await.settings_revision();
            let response = super::super::handlers::handle_v1_chat_command(
                State(app.clone()), Path(id.into()), json!({
                    "type": "set_params_versioned",
                    "client_request_id": uuid::Uuid::new_v4().to_string(),
                    "mutation": {
                        "expected_revision": revision,
                        "mutation_id": uuid::Uuid::new_v4(),
                        "patch": {"code_mode_enabled": enabled},
                    },
                }).to_string().into(),
            ).await.unwrap();
            response.status()
        }

        let (gcx, _temp, _source) = crate::tools::tool_spawn_ab::tests::setup_repo_task().await;
        storage::update_board_atomic(gcx.clone(), "task-1", |board| {
            board.try_transfer_owner("planner", crate::agents::approval::now_ms())
                .map_err(|error| error.to_string())
        }).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
        crate::global_context::tests::configure_local_test_models(&gcx, endpoint).await;
        crate::global_context::publish_startup_local_chat_caps(&gcx).await;
        let mut app = AppState::from_gcx(gcx.clone()).await;
        let facade = Arc::new(GatedQueue {
            engine: crate::app_state::EngineChatSessionFacade::new(gcx.clone()),
            sessions: app.chat.sessions.clone(),
            enqueued: Notify::new(),
        });
        app.chat.facade = facade.clone();
        let planner_meta = TaskMeta {
            task_id: "task-1".into(), role: "planner".into(), agent_id: None,
            card_id: None, planner_chat_id: Some("planner".into()),
        };
        let mut planner = ChatSession::new("planner".into());
        planner.thread = ThreadParams {
            id: "planner".into(), model: "test/first".into(), mode: "task_planner".into(),
            task_meta: Some(planner_meta.clone()), ..planner.thread
        };
        app.chat.sessions.write().await.insert("planner".into(), Arc::new(AMutex::new(planner)));
        assert_eq!(patch_code_mode(&app, "planner", false).await, hyper::StatusCode::OK);

        let worker_hit = Arc::new(AtomicBool::new(false));
        let hit = worker_hit.clone();
        let provider = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = super::super::generation_retry_tests::read_provider_request(&mut socket).await;
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"worker started\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            hit.store(true, Ordering::SeqCst);
            socket.write_all(response.as_bytes()).await.unwrap();
            request
        }));
        let ccx = Arc::new(AMutex::new(crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            app.clone(), 4096, 20, false, vec![], "planner".into(), Some("planner".into()),
            "test/first".into(), Some(planner_meta), None,
        ).await));
        use crate::tools::tools_description::Tool;
        crate::tools::tool_task_spawn_agent::ToolTaskSpawnAgent::new().tool_execute(
            ccx, &"spawn-first-worker".into(), &[("card_id".into(), json!("T-1"))].into(),
        ).await.unwrap();

        let deadline = Duration::from_secs(15);
        timeout(deadline, facade.enqueued.notified()).await.expect("worker auto-Regenerate queued");
        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        let card = board.get_card("T-1").unwrap();
        assert!(card.started_at.is_some());
        let id = card.agent_chat_id.as_deref().unwrap();
        let published = super::super::trajectories::load_trajectory_for_chat(gcx.clone(), id)
            .await.unwrap().thread.code_mode_enabled;
        let worker = app.chat.sessions.committed_session(id).unwrap();
        let command = super::super::queue::take_test_command(&worker)
            .await.expect("the auto-dispatched command is queued");
        assert!(command.priority && matches!(command.command, ChatCommand::Regenerate {}));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let dispatch = super::super::generation::STREAM_CLAIM_GATE.scope(
            (entered.clone(), release.clone()),
            super::super::queue::run_command_for_test(app.clone(), worker.clone(), command),
        );
        tokio::pin!(dispatch);
        timeout(deadline, async {
            tokio::select! {
                _ = entered.notified() => {}, // Regenerate has captured the worker thread.
                result = &mut dispatch => {
                    let worker = worker.lock().await;
                    panic!("Regenerate left before the stream gate: finished={result}, error={:?}, interruption={:?}",
                        worker.runtime.error, worker.runtime.interruption);
                }
            }
        }).await.expect("Regenerate reaches stream claim");
        let before = worker.lock().await.thread.code_mode_enabled;
        assert_eq!(patch_code_mode(&app, id, false).await, hyper::StatusCode::OK);
        assert_eq!(worker.lock().await.thread.code_mode_enabled, before);
        release.notify_one();
        assert!(timeout(deadline, dispatch).await.expect("gated generation completes"));

        let error = worker.lock().await.runtime.error.clone();
        let board = storage::load_board(gcx.clone(), "task-1").await.unwrap();
        let column = board.get_card("T-1").unwrap().column.as_str();
        assert_eq!(
            (
                error.as_deref(),
                worker_hit.load(Ordering::SeqCst),
                column,
                published
            ),
            (None, true, "doing", Some(true)),
            "first launch must reach the provider without a settings refusal"
        );
        let request = timeout(deadline, provider).await.unwrap().unwrap();
        assert_eq!(request["model"], "first");
    }

    #[tokio::test]
    async fn agent_monitor_retries_busy_worker_custody_without_another_board_event() {
        let (_temp, app, task_id, _, agent, planner) =
            setup_monitor_case("doing", SessionState::WaitingUserInput, Duration::ZERO, vec![]).await;
        app.chat.sessions.write().await.insert("successor".into(), Arc::new(AMutex::new(ChatSession::new("successor".into()))));
        assert_eq!(planner.lock().await.chat_id, "planner-test");
        storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
            board.try_transfer_owner("planner-test", 1).unwrap();
            board.try_transfer_owner("successor", 2).unwrap();
            board.get_card_mut("T-1").unwrap().paused_at = Some(Utc::now().to_rfc3339());
            Ok(())
        }).await.unwrap();
        tokio::time::pause();
        let _ = futures::FutureExt::now_or_never(app.gcx.task_monitor_changed.notified());
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let (tx, mut sweeps) = tokio::sync::mpsc::unbounded_channel();
        let monitor = tokio::spawn(BEFORE_CUSTODY_REBIND.scope((entered.clone(), resume.clone()),
            run_monitor(app.clone(), move |deadline| { tx.send(deadline).unwrap(); })));
        entered.notified().await;
        let held = agent.lock().await;
        let before = tokio::time::Instant::now();
        resume.notify_one();
        let deadline = sweeps.recv().await.unwrap().expect("busy custody must schedule a retry");
        assert!(deadline >= before + Duration::from_secs(1));
        assert_eq!(held.thread.task_meta.as_ref().unwrap().planner_chat_id.as_deref(), Some("planner-test"));
        drop(held);
        tokio::time::advance(deadline.saturating_duration_since(tokio::time::Instant::now())).await;
        entered.notified().await;
        resume.notify_one();
        assert_eq!(sweeps.recv().await.unwrap(), None);
        assert_eq!(agent.lock().await.thread.task_meta.as_ref().unwrap().planner_chat_id.as_deref(), Some("successor"));
        app.gcx.shutdown.cancel();
        monitor.await.unwrap();
    }

    #[tokio::test]
    async fn agent_monitor_sleeps_until_event_then_detects_stall_at_deadline() {
        let (_temp, app, task_id, _, agent, _) =
            setup_monitor_case("doing", SessionState::WaitingUserInput, Duration::ZERO, vec![]).await;
        tokio::time::pause();
        let _ = futures::FutureExt::now_or_never(app.gcx.task_monitor_changed.notified());
        let (tx, mut sweeps) = tokio::sync::mpsc::unbounded_channel();
        let monitor_app = app.clone();
        let monitor = tokio::spawn(run_monitor(monitor_app, move |deadline| {
            tx.send(deadline).unwrap();
        }));
        assert_eq!(sweeps.recv().await.unwrap(), None);
        tokio::time::advance(Duration::from_secs(1200)).await;
        tokio::task::yield_now().await;
        assert!(sweeps.try_recv().is_err());

        let started = tokio::time::Instant::now();
        {
            let mut session = agent.lock().await;
            session.task_monitor_changed = Some(app.gcx.task_monitor_changed.clone());
            session.set_runtime_state(SessionState::Generating, None);
            session.last_activity = started.into_std();
        }
        assert_eq!(sweeps.recv().await.unwrap(), Some(started + STREAM_STALL_TIMEOUT));
        tokio::time::advance(STREAM_STALL_TIMEOUT - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(sweeps.try_recv().is_err());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(sweeps.recv().await.unwrap(), None);
        let board = storage::load_board(app.gcx.clone(), &task_id).await.unwrap();
        assert_eq!(board.get_card("T-1").unwrap().attention.as_ref().unwrap().kind, "stall");
        tokio::time::advance(Duration::from_secs(1200)).await;
        tokio::task::yield_now().await;
        assert!(sweeps.try_recv().is_err());
        app.gcx.shutdown.cancel();
        monitor.await.unwrap();
    }

    #[tokio::test]
    async fn missing_local_agent_session_is_unknown_not_attention() {
        let (_temp, app, task_id, chat, _agent, planner) = setup_monitor_case(
            "doing",
            SessionState::Idle,
            AGENT_STUCK_TIMEOUT + Duration::from_secs(1),
            vec![],
        )
        .await;
        storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
            let card = board.get_card_mut("T-1").unwrap();
            card.started_at = Some((Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
            Ok(())
        })
        .await
        .unwrap();
        assert!(app.chat.sessions.write().await.remove(&chat).is_some());
        check_for_stuck_agents(app.clone()).await.unwrap();
        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        assert!(board.get_card("T-1").unwrap().attention.is_none());
        assert!(planner.lock().await.pending_deliveries.is_empty());
    }

    #[tokio::test]
    async fn orphan_setup_with_local_owner_gets_attention_after_grace() {
        let (_temp, app, task_id, chat, _agent, _planner) =
            setup_monitor_case("doing", SessionState::Idle, Duration::from_secs(1), vec![]).await;
        storage::update_board_atomic(app.gcx.clone(), &task_id, |board| {
            board.transfer_owner("planner-test", 1);
            let card = board.get_card_mut("T-1").unwrap();
            card.started_at = Some((Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
            Ok(())
        })
        .await
        .unwrap();
        app.chat.sessions.write().await.remove(&chat).unwrap();
        check_for_stuck_agents(app.clone()).await.unwrap();
        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        assert_eq!(
            board
                .get_card("T-1")
                .unwrap()
                .attention
                .as_ref()
                .unwrap()
                .kind,
            "no_session"
        );
        assert_eq!(board.get_card("T-1").unwrap().column, "doing");
    }
    use crate::tasks::types::{
        BoardCard, StatusUpdate, TaskBoard, TaskMeta as StoredTaskMeta, TaskStatus,
    };
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    fn create_test_card(id: &str, column: &str, assignee: Option<String>) -> BoardCard {
        let agent_chat_id = assignee.as_ref().map(|a| format!("agent-{}", a));
        BoardCard {
            id: id.to_string(),
            title: format!("Card {}", id),
            column: column.to_string(),
            priority: "P1".to_string(),
            depends_on: vec![],
            instructions: "Test instructions".to_string(),
            assignee,
            agent_chat_id,
            status_updates: vec![],
            comments: vec![],
            final_report: None,
            final_report_structured: None,
            verifier_report: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            started_at: Some(chrono::Utc::now().to_rfc3339()),
            last_heartbeat_at: None,
            paused_at: None,
            paused_by: None,
            completed_at: None,
            agent_branch: None,
            agent_worktree: None,
            agent_worktree_name: None,
            base_branch: None,
            base_commit: None,
            ab_variants: None,
            team_members: vec![],
            target_files: vec![],
            scope_guard_mode: Default::default(),
            attention: None,
            deliverable: None,
            verification: Vec::new(),
        }
    }

    fn make_test_agent_session(
        task_id: &str,
        card_id: &str,
        agent_id: &str,
        agent_chat_id: &str,
        state: SessionState,
        idle_for: Duration,
    ) -> ChatSession {
        let mut session = ChatSession::new(agent_chat_id.to_string());
        session.thread.task_meta = Some(TaskMeta {
            task_id: task_id.to_string(),
            role: "agents".to_string(),
            agent_id: Some(agent_id.to_string()),
            card_id: Some(card_id.to_string()),
            planner_chat_id: Some("planner-test".to_string()),
        });
        session.runtime.state = state;
        let activity_at = Instant::now()
            .checked_sub(idle_for)
            .unwrap_or_else(Instant::now);
        session.last_activity = activity_at;
        match state {
            SessionState::Generating => session.last_stream_delta_at = Some(activity_at),
            SessionState::ExecutingTools => session.last_tool_started_at = Some(activity_at),
            _ => {}
        }
        session
            .queue_processor_running
            .store(true, Ordering::SeqCst);
        session
    }

    #[test]
    fn an_agent_waiting_on_a_question_is_never_flagged_as_stalled() {
        let card = create_test_card("T-1", "doing", Some("agent-1".to_string()));
        let session = make_test_agent_session(
            "task-1",
            "T-1",
            "agent-1",
            card.agent_chat_id.as_deref().unwrap(),
            SessionState::Idle,
            STALL_PLANNER_NOTIFY_GRACE + Duration::from_secs(60),
        );
        assert!(agent_session_idle_stall_ready(
            &session, "task-1", &card, false
        ));
        assert!(!agent_session_idle_stall_ready(
            &session, "task-1", &card, true
        ));
    }

    pub(crate) async fn setup_monitor_case(
        column: &str,
        state: SessionState,
        idle_for: Duration,
        status_updates: Vec<StatusUpdate>,
    ) -> (
        tempfile::TempDir,
        AppState,
        String,
        String,
        Arc<tokio::sync::Mutex<ChatSession>>,
        Arc<tokio::sync::Mutex<ChatSession>>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![temp.path().to_path_buf()];
        let task = crate::tasks::storage::create_task(gcx.clone(), "Stall task")
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();
        let meta = StoredTaskMeta {
            schema_version: 1,
            id: task.id.clone(),
            name: task.name.clone(),
            status: TaskStatus::Active,
            created_at: now.clone(),
            updated_at: now,
            cards_total: 1,
            cards_done: 0,
            cards_failed: 0,
            agents_active: if column == "doing" { 1 } else { 0 },
            base_branch: None,
            base_commit: None,
            default_agent_model: None,
            is_name_generated: true,
            last_agents_summary_at: None,
            planner_session_state: None,
        };
        crate::tasks::storage::save_task_meta(gcx.clone(), &task.id, &meta)
            .await
            .unwrap();

        let card_id = "T-1".to_string();
        let agent_id = "agent-1".to_string();
        let agent_chat_id = "agent-T-1".to_string();
        let mut card = create_test_card(&card_id, column, Some(agent_id.clone()));
        card.agent_chat_id = Some(agent_chat_id.clone());
        card.status_updates = status_updates;
        crate::tasks::storage::save_board(
            gcx.clone(),
            &task.id,
            &TaskBoard {
                cards: vec![card],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let mut session = make_test_agent_session(
            &task.id,
            &card_id,
            &agent_id,
            &agent_chat_id,
            state,
            idle_for,
        );
        session.work_project_root = Some(dunce::canonicalize(temp.path()).unwrap());
        let session_arc = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(agent_chat_id.clone(), session_arc.clone());

        let planner_chat_id = "planner-test".to_string();
        let mut planner_session = ChatSession::new(planner_chat_id.clone());
        planner_session.thread.task_meta = Some(TaskMeta {
            task_id: task.id.clone(),
            role: "planner".to_string(),
            agent_id: None,
            card_id: None,
            planner_chat_id: None,
        });
        planner_session.runtime.state = SessionState::Generating;
        planner_session.draft_message = Some(ChatMessage {
            role: "assistant".to_string(),
            content: crate::call_validation::ChatContent::SimpleText(
                "Unfinished planner draft".to_string(),
            ),
            ..Default::default()
        });
        planner_session
            .queue_processor_running
            .store(true, Ordering::SeqCst);
        let planner_arc = Arc::new(tokio::sync::Mutex::new(planner_session));
        app.chat
            .sessions
            .write()
            .await
            .insert(planner_chat_id, planner_arc.clone());

        (temp, app, task.id, agent_chat_id, session_arc, planner_arc)
    }

    #[tokio::test]
    async fn idle_doing_agent_without_finish_notifies_planner() {
        let (_temp, app, task_id, agent_chat_id, agent_arc, planner_arc) =
            setup_monitor_case("doing", SessionState::Idle, Duration::from_secs(90), vec![]).await;

        check_for_stuck_agents(app.clone()).await.unwrap();

        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        let card = board.get_card("T-1").unwrap();
        assert_eq!(card.column, "doing");
        assert_eq!(
            card.attention
                .as_ref()
                .map(|attention| attention.kind.as_str()),
            Some("stall")
        );
        assert!(card
            .status_updates
            .iter()
            .any(|update| { update.message.starts_with("Needs attention:") }));

        assert!(
            agent_arc.lock().await.command_queue.is_empty(),
            "agent itself should NOT receive a message"
        );

        let planner = planner_arc.lock().await;
        assert_eq!(planner.pending_deliveries.len(), 1);
        assert!(planner.command_queue.is_empty());
        let queued = planner.pending_deliveries.front().unwrap();
        assert_eq!(queued.push, PushMode::Append);
        assert!(queued.wake);
        let notice = queued.messages.last().unwrap();
        assert_eq!(notice.role, "event");
        assert_eq!(
            notice.extra["event"]["source"],
            json!(TASK_AGENT_MONITOR_SOURCE)
        );
        assert_eq!(
            notice.extra["event"]["payload"]["kind"],
            json!("card_attention")
        );
        let text = notice.content.content_text_only();
        assert!(text.contains("needs attention"));
        assert!(text.contains("idle, stream finished without agent_finish"));

        drop(planner);
        let saved_meta = planner_arc.lock().await.thread.task_meta.take().unwrap();
        assert_eq!(saved_meta.task_id, task_id);
        let transition =
            super::super::worktree_lifecycle::try_transition_lock(&planner_arc).unwrap();
        let error = ensure_planner_task_meta(
            app.clone(),
            &planner_arc,
            &task_id,
            "planner-test",
            Some("T-1"),
            "test-fence",
        )
        .await
        .unwrap_err();
        assert!(error.contains("transition in progress"));
        assert!(planner_arc.lock().await.thread.task_meta.is_none());
        drop(transition);
        planner_arc.lock().await.thread.task_meta = Some(saved_meta.clone());
        ensure_planner_task_meta(
            app.clone(),
            &planner_arc,
            &task_id,
            "planner-test",
            Some("T-1"),
            "test-current",
        )
        .await
        .unwrap();
        let error = ensure_planner_task_meta(
            app,
            &planner_arc,
            "foreign-task",
            "planner-test",
            Some("T-1"),
            "test-foreign",
        )
        .await
        .unwrap_err();
        assert!(error.contains("scope changed"));
        assert_eq!(planner_arc.lock().await.thread.task_meta, Some(saved_meta));
    }

    #[tokio::test]
    async fn blocking_question_append_preserves_busy_draft_and_deduplicates() {
        let (_temp, app, task_id, _agent_chat_id, _agent_arc, planner_arc) =
            setup_monitor_case("doing", SessionState::Idle, Duration::from_secs(90), vec![]).await;
        let (draft, messages) = {
            let planner = planner_arc.lock().await;
            (
                serde_json::to_value(&planner.draft_message).unwrap(),
                serde_json::to_value(&planner.messages).unwrap(),
            )
        };
        for expected in [DeliveryOutcome::Queued, DeliveryOutcome::Duplicate] {
            assert_eq!(
                notify_planner_blocking_question(
                    app.clone(),
                    &task_id,
                    "T-1",
                    "planner-test",
                    "q-1",
                    "Which approach?",
                    PushMode::Append,
                )
                .await
                .unwrap(),
                expected
            );
        }
        let mut planner = planner_arc.lock().await;
        assert_eq!(serde_json::to_value(&planner.draft_message).unwrap(), draft);
        assert_eq!(serde_json::to_value(&planner.messages).unwrap(), messages);
        assert_eq!(planner.runtime.state, SessionState::Generating);
        assert!(!planner.user_interrupt_flag.load(Ordering::SeqCst));
        assert!(planner.command_queue.is_empty());
        assert_eq!(planner.pending_deliveries.len(), 1);
        let delivery = planner.pending_deliveries.front().unwrap();
        assert_eq!(delivery.push, PushMode::Append);
        assert!(delivery.wake);
        assert_eq!(
            delivery.id,
            format!("task-agent-blocking-question:{task_id}:T-1:q-1")
        );
        let draft = planner.draft_message.take().unwrap();
        planner.add_message(draft);
        let (delivered, wake) = planner.drain_pending_deliveries();
        assert_eq!(delivered.len(), 1);
        assert!(wake);
        assert!(planner.pending_deliveries.is_empty());
        assert_eq!(planner.messages.len(), 2);
        assert_eq!(planner.messages[0].role, "assistant");
        assert_eq!(
            planner.messages[1].extra["event"]["payload"]["kind"],
            json!("blocking_question")
        );
    }

    #[tokio::test]
    async fn active_agent_does_not_notify_planner() {
        for state in [SessionState::WaitingUserInput, SessionState::WaitingIde] {
            let (_temp, app, task_id, _agent_chat_id, _agent_arc, planner_arc) =
                setup_monitor_case("doing", state, Duration::from_secs(90), vec![]).await;

            check_for_stuck_agents(app.clone()).await.unwrap();

            let board = storage::load_board(app.gcx.clone(), &task_id)
                .await
                .unwrap();
            let card = board.get_card("T-1").unwrap();
            assert!(card.status_updates.iter().all(|update| {
                !update
                    .message
                    .starts_with(STALL_PLANNER_NOTIFY_STATUS_PREFIX)
            }));
            assert!(planner_arc.lock().await.pending_deliveries.is_empty());
        }
    }

    #[tokio::test]
    async fn done_or_failed_card_does_not_notify_planner() {
        for column in ["done", "failed"] {
            let (_temp, app, task_id, _agent_chat_id, _agent_arc, planner_arc) =
                setup_monitor_case(column, SessionState::Idle, Duration::from_secs(90), vec![])
                    .await;

            check_for_stuck_agents(app.clone()).await.unwrap();

            let board = storage::load_board(app.gcx.clone(), &task_id)
                .await
                .unwrap();
            let card = board.get_card("T-1").unwrap();
            assert!(card.status_updates.iter().all(|update| {
                !update
                    .message
                    .starts_with(STALL_PLANNER_NOTIFY_STATUS_PREFIX)
            }));
            assert!(planner_arc.lock().await.pending_deliveries.is_empty());
        }
    }

    #[tokio::test]
    async fn completed_state_on_doing_card_notifies_planner() {
        let (_temp, app, task_id, _agent_chat_id, _agent_arc, planner_arc) = setup_monitor_case(
            "doing",
            SessionState::Completed,
            Duration::from_secs(90),
            vec![],
        )
        .await;
        check_for_stuck_agents(app.clone()).await.unwrap();

        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        assert_eq!(board.get_card("T-1").unwrap().column, "doing");
        assert_eq!(
            board
                .get_card("T-1")
                .unwrap()
                .attention
                .as_ref()
                .map(|attention| attention.kind.as_str()),
            Some("stall")
        );
        let planner = planner_arc.lock().await;
        assert_eq!(planner.pending_deliveries.len(), 1);
        assert!(planner.command_queue.is_empty());
        assert_eq!(
            planner.pending_deliveries.front().unwrap().push,
            PushMode::Append
        );
        let text = planner
            .pending_deliveries
            .front()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .content
            .content_text_only();
        assert!(text.contains("needs attention"));
        assert!(text.contains("Completed state but card still in doing"));
    }

    #[test]
    fn failure_policy_keeps_only_permanent_and_cancelled_as_terminal() {
        assert_eq!(
            agent_failure_attention_kind(AgentFailureKind::TransientExhausted),
            Some("transient")
        );
        assert_eq!(
            agent_failure_attention_kind(AgentFailureKind::ContextLimit),
            Some("transient")
        );
        assert_eq!(
            agent_failure_attention_kind(AgentFailureKind::Permanent),
            None
        );
        assert_eq!(
            agent_failure_attention_kind(AgentFailureKind::Cancelled),
            None
        );
    }

    #[test]
    fn task_agent_monitor_transient_exhaustion_retains_worktree() {
        let kind = AgentFailureKind::from_error("LLM error (503 Service Unavailable): overloaded");
        let report = kind.final_report_reason("LLM error (503 Service Unavailable): overloaded");

        assert_eq!(kind, AgentFailureKind::TransientExhausted);
        assert!(!kind.should_cleanup_worktree());
        assert!(report.contains("worktree retained"));
        assert!(report.contains("Provider temporarily unavailable"));
        assert!(report.contains("Suggested action: Retry"));
    }

    #[test]
    fn task_agent_monitor_permanent_failure_retains_worktree() {
        let kind = AgentFailureKind::from_error("LLM error (401 Unauthorized): invalid api key");
        let report = kind.final_report_reason("LLM error (401 Unauthorized): invalid api key");

        assert_eq!(kind, AgentFailureKind::Permanent);
        assert!(!kind.should_cleanup_worktree());
        assert!(report.contains("retained"));
    }

    #[test]
    fn task_agent_monitor_only_cancelled_failure_cleans_up_worktree() {
        for kind in [
            AgentFailureKind::TransientExhausted,
            AgentFailureKind::ContextLimit,
            AgentFailureKind::Permanent,
        ] {
            assert!(
                !kind.should_cleanup_worktree(),
                "{:?} should retain worktree",
                kind
            );
        }
        assert!(AgentFailureKind::Cancelled.should_cleanup_worktree());
    }

    #[test]
    fn task_agent_monitor_context_limit_is_distinct_from_transient() {
        let kind = AgentFailureKind::from_error(
            "LLM error (413 Payload Too Large): context length exceeded",
        );
        let report =
            kind.final_report_reason("LLM error (413 Payload Too Large): context length exceeded");

        assert_eq!(kind, AgentFailureKind::ContextLimit);
        assert!(!kind.should_cleanup_worktree());
        assert!(report.contains("context limit"));
        assert!(report.contains("Context too large"));
        assert!(report.contains("Suggested action: Compact the chat"));
    }

    #[tokio::test]
    async fn cancelled_agent_failure_attempts_cleanup() {
        let (_temp, app, task_id, _agent_chat_id, _agent_arc, _planner_arc) =
            setup_monitor_case("doing", SessionState::Idle, Duration::from_secs(90), vec![]).await;

        mark_agent_as_failed(
            app.clone(),
            &task_id,
            "T-1",
            Some("agent-1"),
            None,
            "cancelled by user",
            AgentFailureKind::Cancelled,
        )
        .await
        .unwrap();

        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        let card = board.get_card("T-1").unwrap();
        assert_eq!(card.column, "failed");
        let report = card.final_report.as_deref().unwrap_or("");
        assert!(report.contains("Automatic cleanup attempted"));
        assert!(report.contains("no worktree recorded"));
        assert!(report.contains("no branch recorded"));
        assert!(!report.contains("retained for inspection or retry"));
    }

    #[tokio::test]
    async fn stream_stall_notifies_planner() {
        let (_temp, app, task_id, agent_chat_id, agent_arc, planner_arc) = setup_monitor_case(
            "doing",
            SessionState::Generating,
            STREAM_STALL_TIMEOUT + Duration::from_secs(10),
            vec![],
        )
        .await;

        check_for_stuck_agents(app.clone()).await.unwrap();

        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        let card = board.get_card("T-1").unwrap();
        assert_eq!(card.column, "doing");
        assert_eq!(
            card.attention
                .as_ref()
                .map(|attention| attention.kind.as_str()),
            Some("stall")
        );
        assert!(
            card.status_updates.iter().any(|u| {
                u.message.starts_with("Needs attention:")
                    && u.message.contains("stream appears stalled")
            }),
            "expected attention status update"
        );

        assert!(
            agent_arc.lock().await.command_queue.is_empty(),
            "agent itself should NOT receive a message"
        );

        let planner = planner_arc.lock().await;
        assert_eq!(
            planner.pending_deliveries.len(),
            1,
            "planner should be notified"
        );
        assert!(planner.command_queue.is_empty());
        assert_eq!(
            planner.pending_deliveries.front().unwrap().push,
            PushMode::Append
        );
        let text = planner
            .pending_deliveries
            .front()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .content
            .content_text_only();
        assert!(text.contains("needs attention"));
        assert!(text.contains("stream appears stalled"));
    }

    #[tokio::test]
    async fn tool_stall_notifies_planner() {
        let (_temp, app, task_id, agent_chat_id, agent_arc, planner_arc) = setup_monitor_case(
            "doing",
            SessionState::ExecutingTools,
            TOOL_STALL_TIMEOUT + Duration::from_secs(10),
            vec![],
        )
        .await;

        check_for_stuck_agents(app.clone()).await.unwrap();

        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        let card = board.get_card("T-1").unwrap();
        assert_eq!(card.column, "doing");
        assert_eq!(
            card.attention
                .as_ref()
                .map(|attention| attention.kind.as_str()),
            Some("stall")
        );
        assert!(
            card.status_updates.iter().any(|u| {
                u.message.starts_with("Needs attention:")
                    && u.message.contains("tool execution stalled")
            }),
            "expected attention status update"
        );

        assert!(agent_arc.lock().await.command_queue.is_empty());
        let planner = planner_arc.lock().await;
        assert_eq!(planner.pending_deliveries.len(), 1);
        assert!(planner.command_queue.is_empty());
        assert_eq!(
            planner.pending_deliveries.front().unwrap().push,
            PushMode::Append
        );
        let text = planner
            .pending_deliveries
            .front()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .content
            .content_text_only();
        assert!(text.contains("needs attention"));
        assert!(text.contains("tool execution stalled"));
    }

    #[tokio::test]
    async fn tool_state_with_recent_progress_is_not_notified() {
        let (_temp, app, task_id, _agent_chat_id, agent_arc, planner_arc) = setup_monitor_case(
            "doing",
            SessionState::ExecutingTools,
            TOOL_STALL_TIMEOUT + Duration::from_secs(10),
            vec![],
        )
        .await;
        {
            let mut session = agent_arc.lock().await;
            session.last_tool_progress_at = Some(Instant::now());
        }

        check_for_stuck_agents(app.clone()).await.unwrap();

        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        let card = board.get_card("T-1").unwrap();
        assert!(card
            .status_updates
            .iter()
            .all(|u| { !u.message.starts_with(STALL_PLANNER_NOTIFY_STATUS_PREFIX) }));
        assert!(planner_arc.lock().await.pending_deliveries.is_empty());
    }

    #[tokio::test]
    async fn stream_stall_after_max_planner_notifications_keeps_doing_with_attention() {
        let old_ts = (Utc::now() - chrono::Duration::seconds(600)).to_rfc3339();
        let maxed = (0..MAX_STALL_PLANNER_NOTIFICATIONS_PER_CARD)
            .map(|_| StatusUpdate {
                timestamp: old_ts.clone(),
                message: format!(
                    "{} agent-T-1 (stream appears stalled, no token activity)",
                    STALL_PLANNER_NOTIFY_STATUS_PREFIX
                ),
            })
            .collect::<Vec<_>>();

        let (_temp, app, task_id, _agent_chat_id, _agent_arc, planner_arc) = setup_monitor_case(
            "doing",
            SessionState::Generating,
            STREAM_STALL_TIMEOUT + Duration::from_secs(10),
            maxed,
        )
        .await;

        check_for_stuck_agents(app.clone()).await.unwrap();

        let board = storage::load_board(app.gcx.clone(), &task_id)
            .await
            .unwrap();
        let card = board.get_card("T-1").unwrap();
        assert_eq!(
            card.column, "doing",
            "recoverable stall should remain doing"
        );
        assert_eq!(
            card.attention
                .as_ref()
                .map(|attention| attention.kind.as_str()),
            Some("stall")
        );

        // Failure path goes through notify_planner_agents_finished which posts
        // the standard "agent finished" planner summary message.
        let planner = planner_arc.lock().await;
        assert!(
            !planner.pending_deliveries.is_empty(),
            "planner should receive a failure summary, not a stall notification"
        );
    }

    async fn setup_planner_wake_case(
        state: SessionState,
        wake_up_at: Option<chrono::DateTime<Utc>>,
        with_agent_card: bool,
    ) -> (
        tempfile::TempDir,
        AppState,
        String,
        Arc<tokio::sync::Mutex<ChatSession>>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![temp.path().to_path_buf()];

        let task = crate::tasks::storage::create_task(gcx.clone(), "Planner wake task")
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();
        let meta = crate::tasks::types::TaskMeta {
            schema_version: 1,
            id: task.id.clone(),
            name: task.name.clone(),
            status: crate::tasks::types::TaskStatus::Active,
            created_at: now.clone(),
            updated_at: now,
            cards_total: if with_agent_card { 1 } else { 0 },
            cards_done: 0,
            cards_failed: 0,
            agents_active: if with_agent_card { 1 } else { 0 },
            base_branch: None,
            base_commit: None,
            default_agent_model: None,
            is_name_generated: true,
            last_agents_summary_at: None,
            planner_session_state: None,
        };
        crate::tasks::storage::save_task_meta(gcx.clone(), &task.id, &meta)
            .await
            .unwrap();

        let cards = if with_agent_card {
            let mut c = create_test_card("T-1", "doing", Some("agent-1".to_string()));
            c.agent_chat_id = Some("agent-T-1".to_string());
            vec![c]
        } else {
            vec![]
        };
        crate::tasks::storage::save_board(
            gcx.clone(),
            &task.id,
            &crate::tasks::types::TaskBoard {
                cards,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let planner_chat_id = "planner-wake-chat".to_string();
        let mut planner_session = ChatSession::new(planner_chat_id.clone());
        planner_session.thread.task_meta = Some(TaskMeta {
            task_id: task.id.clone(),
            role: "planner".to_string(),
            agent_id: None,
            card_id: None,
            planner_chat_id: None,
        });
        planner_session.runtime.state = state;
        planner_session.wake_up_at = wake_up_at;
        planner_session
            .queue_processor_running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let planner_arc = Arc::new(tokio::sync::Mutex::new(planner_session));
        app.chat
            .sessions
            .write()
            .await
            .insert(planner_chat_id.clone(), planner_arc.clone());

        (temp, app, task.id, planner_arc)
    }

    #[tokio::test]
    async fn planner_wake_up_fires_when_deadline_passes() {
        let past = Utc::now() - chrono::Duration::seconds(10);
        let (_temp, app, _task_id, planner_arc) =
            setup_planner_wake_case(SessionState::WaitingUserInput, Some(past), false).await;

        check_for_stuck_agents(app.clone()).await.unwrap();

        let session = planner_arc.lock().await;
        assert_eq!(
            session.messages.len(),
            1,
            "wake-up message should be queued"
        );
        assert!(
            session.wake_up_at.is_none(),
            "wake_up_at cleared after fire"
        );
        assert!(session.command_queue.is_empty());
        assert!(session.pending_deliveries.is_empty());
        assert_eq!(
            session.messages.last().unwrap().extra["delivery"]["push"],
            json!("append")
        );
        assert!(
            session
                .messages
                .last()
                .unwrap()
                .content
                .content_text_only()
                .contains("[AUTO WAKE]"),
            "message should contain AUTO WAKE"
        );
    }

    #[tokio::test]
    async fn planner_wake_up_does_not_double_fire() {
        let past = Utc::now() - chrono::Duration::seconds(10);
        let (_temp, app, _task_id, planner_arc) =
            setup_planner_wake_case(SessionState::WaitingUserInput, Some(past), false).await;

        check_for_stuck_agents(app.clone()).await.unwrap();
        check_for_stuck_agents(app.clone()).await.unwrap();

        let session = planner_arc.lock().await;
        assert_eq!(
            session.messages.len(),
            1,
            "only one wake-up message after two sweeps"
        );
    }
}
