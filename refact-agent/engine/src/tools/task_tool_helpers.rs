use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::chat::types::TaskMeta;
use crate::global_context::{GlobalContext, try_load_caps_quickly_if_not_present};
use crate::tasks::storage;

/// Status prefix of the update `task_merge_agent` records on a card it merged (moved down from
/// `tool_task_merge_agent`; the verifier recognises merged cards by it).
pub const MERGE_AGENT_STATUS_PREFIX: &str = "Merged by planner";

pub fn required_string(args: &HashMap<String, Value>, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("Missing '{}'", key))
}

#[allow(dead_code)]
pub fn optional_string(args: &HashMap<String, Value>, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let take = max.saturating_sub(1);
    format!("{}…", s.chars().take(take).collect::<String>())
}

pub fn human_age_at(ts: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = now.signed_duration_since(ts).num_seconds().max(0);
    if seconds == 0 {
        "now".to_string()
    } else if seconds < 60 {
        format!("{}s ago", seconds)
    } else if seconds < 60 * 60 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 60 * 60 * 24 {
        format!("{}h ago", seconds / (60 * 60))
    } else {
        format!("{}d ago", seconds / (60 * 60 * 24))
    }
}

pub fn human_age(ts: DateTime<Utc>) -> String {
    human_age_at(ts, Utc::now())
}

pub fn matches_assigned_worker(
    thread: &refact_chat_api::ThreadParams,
    task_id: &str,
    card_id: &str,
    agent_id: &str,
    chat_id: &str,
) -> bool {
    thread.id == chat_id
        && thread.task_meta.as_ref().is_some_and(|meta| {
            matches!(meta.role.as_str(), "agents" | "agent")
                && meta.task_id == task_id
                && meta.card_id.as_deref() == Some(card_id)
                && meta.agent_id.as_deref() == Some(agent_id)
        })
}

pub async fn require_bound_planner_task(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    args: &HashMap<String, Value>,
) -> Result<String, String> {
    let requested_task_id = match args.get("task_id") {
        Some(value) if value.is_null() => None,
        Some(value) => Some(
            value
                .as_str()
                .ok_or_else(|| "task_id must be a string".to_string())?
                .trim()
                .to_string(),
        ),
        None => None,
    };

    let ccx_lock = ccx.lock().await;
    if let Some(meta) = &ccx_lock.task_meta {
        if meta.role != "planner" {
            return Err(
                "task observability tools can only be called by the task planner.".to_string(),
            );
        }
        if requested_task_id
            .as_deref()
            .is_some_and(|task_id| task_id != meta.task_id)
        {
            return Err("task_id override is not allowed from this planner chat".to_string());
        }
        return Ok(meta.task_id.clone());
    }

    let inferred_task_id = storage::infer_task_id_from_chat_id(&ccx_lock.chat_id);
    match (requested_task_id, inferred_task_id) {
        (Some(requested), Some(inferred)) if requested == inferred => Ok(inferred),
        (Some(_), _) => Err("task_id override is not allowed from this planner chat".to_string()),
        (None, Some(inferred)) => Ok(inferred),
        (None, None) => Err("Missing 'task_id' (and chat is not bound to a task)".to_string()),
    }
}

#[allow(dead_code)]
pub(crate) async fn require_agent_task_meta(
    ccx: &Arc<AMutex<AtCommandsContext>>,
) -> Result<TaskMeta, String> {
    let ccx_lock = ccx.lock().await;
    let meta = ccx_lock
        .task_meta
        .clone()
        .ok_or_else(|| "task agent context is required".to_string())?;
    if !matches!(meta.role.as_str(), "agent" | "agents") {
        return Err("task agent context is required".to_string());
    }
    Ok(meta)
}

pub async fn preflight_agent_model(
    gcx: Arc<GlobalContext>,
    model_name: &str,
) -> Result<(), String> {
    use futures::FutureExt;
    preflight_agent_model_body(gcx, model_name).boxed().await
}

async fn preflight_agent_model_body(
    gcx: Arc<GlobalContext>,
    model_name: &str,
) -> Result<(), String> {
    let caps = try_load_caps_quickly_if_not_present(gcx, 0)
        .await
        .map_err(|e| format!("Cannot spawn agent: failed to check model availability: {e}"))?;
    if caps.chat_models.contains_key(model_name) {
        return Ok(());
    }
    let available: Vec<&str> = caps
        .chat_models
        .keys()
        .map(|s| s.as_str())
        .take(5)
        .collect();
    let alternatives = if available.is_empty() {
        "no chat models configured".to_string()
    } else {
        available.join(", ")
    };
    Err(format!(
        "Cannot spawn agent: model '{model_name}' is not configured for chat. \
        Available chat models: {alternatives}. \
        Configure `task_planner_agent_model` in default models or pass a different model."
    ))
}

pub async fn wait_for_agent_abort(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
    timeout: std::time::Duration,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let attempt = crate::tasks::admission::current_attempt(chat_id);
    // A queued board run may have no session yet. Stop/join its setup first,
    // otherwise a late admission could create a worktree after cancellation.
    crate::tasks::admission::cancel_setup_and_wait(chat_id, timeout).await?;
    let session_arc = {
        let sessions = gcx.chat_sessions.read().await;
        sessions.get(chat_id).cloned()
    };
    let Some(session_arc) = session_arc else {
        if let Some(attempt) = &attempt {
            attempt.end();
        }
        return Ok(());
    };
    let (processor_running, state_changed) = {
        let mut session = session_arc.lock().await;
        session.apply_priority_abort();
        session.close_event_channel();
        session.queue_notify.notify_waiters();
        (session.queue_processor_running.clone(), session.state_changed.clone())
    };

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let changed = state_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let state = {
            let session = session_arc.lock().await;
            session.runtime.state
        };
        let state_stopped = !matches!(
            state,
            refact_runtime_api::SessionState::Generating
                | refact_runtime_api::SessionState::ExecutingTools
                | refact_runtime_api::SessionState::Paused
                | refact_runtime_api::SessionState::WaitingIde
                | refact_runtime_api::SessionState::WaitingUserInput
        );
        if state_stopped && !processor_running.load(Ordering::SeqCst) {
            if let Some(attempt) = &attempt {
                attempt.end();
            }
            return Ok(());
        }

        tokio::select! {
            _ = changed => {},
            _ = gcx.shutdown.cancelled() => return Err("Engine shutdown interrupted agent stop wait".into()),
            _ = tokio::time::sleep_until(deadline) => {
                return Err(format!("Timed out waiting for agent {} to stop after abort", chat_id));
            }
        }
    }
}

pub const AGENT_ABORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) const CANCEL_AGENT_STOP_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10);

pub struct AgentStopReport {
    pub chat_id: String,
    pub prior_state: refact_runtime_api::SessionState,
    pub result: Result<(), String>,
}

pub async fn stop_live_card_sessions(
    gcx: &GlobalContext,
    chat_facade: &dyn refact_runtime_api::ChatSessionFacade,
    task_id: &str,
    card_id: &str,
) -> Result<Vec<AgentStopReport>, String> {
    use refact_runtime_api::SessionState;

    let sessions: Vec<_> = gcx
        .chat_sessions
        .read()
        .await
        .iter()
        .map(|(id, session)| (id.clone(), session.clone()))
        .collect();
    let mut requested = Vec::new();
    for (chat_id, session) in sessions {
        let prior_state = {
            let session = session.lock().await;
            let matches_card = session.thread.task_meta.as_ref().is_some_and(|meta| {
                meta.task_id == task_id
                    && meta.card_id.as_deref() == Some(card_id)
                    && meta.role == "agents"
            });
            (matches_card
                && matches!(
                    session.runtime.state,
                    SessionState::Generating | SessionState::ExecutingTools
                ))
            .then_some(session.runtime.state)
        };
        if let Some(prior_state) = prior_state {
            chat_facade
                .push_priority_command(&chat_id, refact_chat_api::ChatCommand::Abort {})
                .await?;
            requested.push((chat_id, prior_state));
        }
    }
    Ok(futures::future::join_all(
        requested
            .into_iter()
            .map(|(chat_id, prior_state)| async move {
                let result = wait_for_agent_stop(chat_facade, &chat_id).await;
                AgentStopReport {
                    chat_id,
                    prior_state,
                    result,
                }
            }),
    )
    .await)
}

pub(crate) async fn wait_for_agent_stop(
    chat_facade: &dyn refact_runtime_api::ChatSessionFacade,
    chat_id: &str,
) -> Result<(), String> {
    tokio::time::timeout(CANCEL_AGENT_STOP_TIMEOUT, chat_facade.wait_for_session_not_running(chat_id))
        .await
        .map_err(|_| {
            format!(
                "abort requested; agent still running after {} s",
                CANCEL_AGENT_STOP_TIMEOUT.as_secs()
            )
        })?
}

pub async fn resolve_agent_model(
    gcx: Arc<GlobalContext>,
    current_model: &str,
) -> Result<String, String> {
    let caps = try_load_caps_quickly_if_not_present(gcx, 0)
        .await
        .map_err(|e| format!("Failed to load caps for model resolution: {}", e))?;

    let task_planner_model = caps.defaults.task_planner_agent_model.trim();
    if !task_planner_model.is_empty() {
        return Ok(task_planner_model.to_string());
    }

    if !current_model.is_empty() {
        return Ok(current_model.to_string());
    }

    let default_model = &caps.defaults.chat_default_model;
    if !default_model.is_empty() {
        return Ok(default_model.clone());
    }

    Err(
        "No model available: task_planner_agent_model, current_model, and global default are all empty"
            .to_string(),
    )
}

pub fn build_agent_thread_params(
    agent_chat_id: &str,
    card_title: &str,
    model: &str,
    task_id: &str,
    agent_id: &str,
    card_id: &str,
    planner_chat_id: &str,
    worktree: crate::worktrees::types::WorktreeMeta,
) -> refact_chat_api::ThreadParams {
    refact_chat_api::ThreadParams {
        recovery_policy: None,
        generation_baseline: None,
        admission_scope: None,
        id: agent_chat_id.to_string(),
        title: format!("Agent: {}", card_title),
        model: model.to_string(),
        mode: "task_agent".to_string(),
        tool_use: "agent".to_string(),
        boost_reasoning: Some(false),
        context_tokens_cap: None,
        auto_compression_cap: None,
        auto_compression_cap_pending: true,
        include_project_info: true,
        is_title_generated: true,
        auto_approve_editing_tools: true,
        auto_approve_dangerous_commands: false,
        autonomous_no_confirm: false,
        task_meta: Some(TaskMeta {
            task_id: task_id.to_string(),
            role: "agents".to_string(),
            agent_id: Some(agent_id.to_string()),
            card_id: Some(card_id.to_string()),
            planner_chat_id: Some(planner_chat_id.to_string()),
        }),
        worktree: Some(worktree),
        parent_id: Some(planner_chat_id.to_string()),
        link_type: Some("task_agent".to_string()),
        root_chat_id: Some(planner_chat_id.to_string()),
        reasoning_effort: None,
        thinking_budget: None,
        temperature: None,
        frequency_penalty: None,
        max_tokens: None,
        parallel_tool_calls: None,
        previous_response_id: None,
        sent_provider_history: None,
        codex_developer_instructions: true,
        browser_meta: None,
        active_skill: None,
        active_skills: None,
        skills_status: None,
        auto_enrichment_enabled: None,
        code_mode_enabled: Some(true),
        allow_mcp_tools: true,
        allow_skills_tools: true,
        model_contract_version: refact_chat_api::CURRENT_MODEL_CONTRACT_VERSION,
        buddy_meta: None,
        auto_compact_enabled: None,
        frozen_request_prefix: None,
        claude_code_identity: None,
        reactive_compact_attempts: None,
        app_workspace: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::AppState;
    use serde_json::json;

    fn args(items: &[(&str, Value)]) -> HashMap<String, Value> {
        items
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect()
    }

    async fn ccx_with_meta(
        meta: Option<TaskMeta>,
        chat_id: &str,
    ) -> Arc<AMutex<AtCommandsContext>> {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                AppState::from_gcx(gcx).await,
                4096,
                20,
                false,
                vec![],
                chat_id.to_string(),
                None,
                "model".to_string(),
                meta,
                None,
            )
            .await,
        ))
    }

    fn task_meta(role: &str) -> TaskMeta {
        TaskMeta {
            task_id: "task-1".to_string(),
            role: role.to_string(),
            agent_id: (role == "agents").then(|| "agent-1".to_string()),
            card_id: (role == "agents").then(|| "T-1".to_string()),
            planner_chat_id: Some("planner-chat".to_string()),
        }
    }

    #[test]
    fn task_tool_helpers_truncate_chars_is_unicode_safe() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("ab😀cd", 4), "ab😀…");
        assert_eq!(truncate_chars("abc", 0), "");
    }

    #[tokio::test]
    async fn task_tool_helpers_require_bound_planner_task_accepts_bound_task() {
        let ccx = ccx_with_meta(Some(task_meta("planner")), "planner-chat").await;

        let task_id = require_bound_planner_task(&ccx, &args(&[("task_id", json!("task-1"))]))
            .await
            .unwrap();

        assert_eq!(task_id, "task-1");
    }

    #[tokio::test]
    async fn task_tool_helpers_require_bound_planner_task_rejects_override() {
        let ccx = ccx_with_meta(Some(task_meta("planner")), "planner-chat").await;

        let err = require_bound_planner_task(&ccx, &args(&[("task_id", json!("task-2"))]))
            .await
            .unwrap_err();

        assert_eq!(
            err,
            "task_id override is not allowed from this planner chat"
        );
    }

    #[tokio::test]
    async fn task_tool_helpers_require_bound_planner_task_requires_planner_role() {
        let ccx = ccx_with_meta(Some(task_meta("agents")), "agent-chat").await;

        let err = require_bound_planner_task(&ccx, &HashMap::new())
            .await
            .unwrap_err();

        assert!(err.contains("task planner"));
    }

    async fn gcx_with_chat_models(
        model_names: &[&str],
    ) -> Arc<crate::global_context::GlobalContext> {
        use crate::caps::{ChatModelRecord, CodeAssistantCaps};
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut caps = CodeAssistantCaps::default();
        for &name in model_names {
            caps.chat_models
                .insert(name.to_string(), Arc::new(ChatModelRecord::default()));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        {
            crate::global_context::tests::install_stamped_caps(&gcx, Arc::new(caps), now).await;
        }
        gcx
    }

    #[tokio::test]
    async fn spawn_agent_fails_before_worktree_when_model_unavailable() {
        let gcx = gcx_with_chat_models(&[]).await;
        let cache_dir = gcx.cache_dir.clone();
        let err = preflight_agent_model(gcx, "unavailable/model")
            .await
            .unwrap_err();
        assert!(
            err.contains("'unavailable/model'"),
            "error should name the model: {err}"
        );
        assert!(
            err.contains("no chat models configured"),
            "error should indicate no models: {err}"
        );
        assert!(
            !cache_dir.join("worktrees").exists(),
            "no worktree directory should be created before preflight passes"
        );
    }
}
