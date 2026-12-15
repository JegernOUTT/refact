//! Publishing a background agent's record: subagent hooks, coordination observers and the parent
//! sessions' agent lists. Moved down from `agents::spawn` (now in `refact-agents-rt`): approvals
//! and the background-agent HTTP routes publish through it too.

use crate::agents::types::BackgroundAgent;
use crate::app_state::AppState;
use crate::chat::types::ChatEvent;
use crate::ext::hooks::HookEvent;
use crate::ext::hooks_runner::{HookPayload, get_project_dir_string, run_observation_hooks};

pub async fn emit_subagent_hook(
    app: &AppState,
    event: HookEvent,
    record: &BackgroundAgent,
    resumed: bool,
) {
    if !app.gcx.hooks_config.enabled {
        return;
    }
    let project_dir = get_project_dir_string(app.clone()).await;
    let child_chat_id = record
        .child_chat_id
        .clone()
        .unwrap_or_else(|| record.agent_id.clone());
    let mut payload = HookPayload::new(&event, child_chat_id, project_dir);
    payload
        .extra
        .insert("agent_id".into(), serde_json::json!(record.agent_id));
    payload.extra.insert(
        "run_generation".into(),
        serde_json::json!(record.run_generation),
    );
    payload.extra.insert(
        "parent_chat_id".into(),
        serde_json::json!(record.parent_chat_id),
    );
    payload.extra.insert(
        "child_chat_id".into(),
        serde_json::json!(record.child_chat_id),
    );
    payload
        .extra
        .insert("profile".into(), serde_json::json!(record.profile_name));
    if event == HookEvent::SubagentStop {
        payload
            .extra
            .insert("status".into(), serde_json::json!(record.status.as_str()));
        payload
            .extra
            .insert("steps_used".into(), serde_json::json!(record.step_count));
    } else {
        payload
            .extra
            .insert("resumed".into(), serde_json::json!(resumed));
    }
    run_observation_hooks(app.clone(), event, payload).await;
}

pub async fn emit_background_agent_update(app: AppState, record: &BackgroundAgent) {
    if record.status.is_terminal() {
        if let Some(chat_id) = record.child_chat_id.as_deref() {
            if let Some(cleanup) = crate::chat::notifications::prepare_sealed_chat_process_cleanup(
                &app,
                chat_id,
                crate::chat::notifications::ProcessCleanupOwner::AgentTerminal {
                    agent_id: &record.agent_id,
                    run_generation: record.run_generation,
                },
            )
            .await
            {
                crate::chat::notifications::stop_chat_processes(&app.gcx, cleanup).await;
            }
        }
    }
    if app.gcx.hooks_config.enabled
        && record.status.is_terminal()
        && app
            .agents
            .claim_stop_hook(&record.agent_id, record.run_generation)
            .await
    {
        emit_subagent_hook(
            &app,
            HookEvent::SubagentStop,
            record,
            record.run_generation > 1,
        )
        .await;
    }
    crate::coordination::decomposition::observe_agent_outcome(&app, record).await;
    if record.status.is_terminal() {
        crate::coordination::causal::record_completion(
            &app,
            &record.agent_id,
            record.child_chat_id.as_deref(),
        )
        .await;
    }
    let mut destinations = vec![record.parent_chat_id.clone()];
    if let Some(root_chat_id) = record.parent_root_chat_id.as_ref() {
        if root_chat_id != &record.parent_chat_id {
            destinations.push(root_chat_id.clone());
        }
    }
    for chat_id in destinations {
        emit_background_agent_update_to_session(&app, record, &chat_id).await;
    }
}

async fn emit_background_agent_update_to_session(
    app: &AppState,
    record: &BackgroundAgent,
    chat_id: &str,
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
    let agent = crate::agents::types::BackgroundAgentSummary::from(record);
    session.upsert_background_agent(agent.clone());
    session.emit(ChatEvent::BackgroundAgentUpdated {
        agent,
    });
}
