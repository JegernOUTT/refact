pub use refact_chat_api::SealReason;

use crate::app_state::AppState;
use crate::tasks::storage;

pub async fn is_sealed(app: &AppState, chat_id: &str) -> bool {
    seal_reason(app, chat_id).await.is_some()
}

/// The child's agent accepted a run that has not started yet: a launch,
/// resume or continued turn still queued for admission. Accepting the run
/// lifts the terminal seal, but its runner leases the idle session only when
/// it starts, so until then the session looks unowned. Automation that would
/// drive or edit the chat (goal nudges) must leave it alone: the queued run
/// validated this history and is the child's next turn.
pub async fn run_pending(app: &AppState, chat_id: &str) -> bool {
    matches!(
        app.agents.child_chat_status(chat_id).await,
        Some((_, crate::agents::types::BgAgentStatus::Queued, _))
    )
}

pub async fn seal_reason(app: &AppState, chat_id: &str) -> Option<SealReason> {
    if let Some((agent_id, status, run_generation)) = app.agents.child_chat_status(chat_id).await {
        return status.is_terminal().then(|| SealReason::AgentTerminal {
            agent_id,
            status: status.as_str().to_string(),
            run_generation,
        });
    }

    let session = app.chat.sessions.committed_session(chat_id)?;
    let (task_meta, source) = {
        let session = session.lock().await;
        (session.thread.task_meta.clone()?, crate::coordination::scope::session_source_root(&session))
    };
    if task_meta.role != "agents" {
        return None;
    }
    let card_id = task_meta.card_id?;
    let Some(board) = app.gcx.task_card_states.execution_board(&app.gcx.config_dir, source.as_deref(), &task_meta.task_id) else {
        return Some(SealReason::TaskAuthorityUnavailable { task_id: task_meta.task_id });
    };
    let column = match board.get_card(&card_id) {
        None => "deleted".to_owned(),
        Some(card) if card.column != "doing" || card.agent_chat_id.as_deref().is_some_and(|owner| owner != chat_id) => card.column.clone(),
        Some(_) => return None,
    };
    Some(SealReason::TaskCardLeftDoing { task_id: task_meta.task_id, card_id, column })
}

pub(crate) async fn task_card_seal_reason(
    app: &AppState,
    chat_id: &str,
    task_id: &str,
    card_id: &str,
) -> Option<SealReason> {
    let card = match storage::card_seal_state(app.gcx.clone(), task_id, card_id).await {
        Ok(card) => card,
        Err(error) => {
            tracing::warn!(chat_id, task_id = %task_id, %error, "Failed to read task board for chat seal");
            return None;
        }
    };
    let column = match card {
        None => "deleted".to_string(),
        Some(card)
            if card.column != "doing"
                || card
                    .agent_chat_id
                    .as_deref()
                    .is_some_and(|owner| owner != chat_id) =>
        {
            card.column.clone()
        }
        Some(_) => return None,
    };
    Some(SealReason::TaskCardLeftDoing {
        task_id: task_id.to_string(),
        card_id: card_id.to_string(),
        column,
    })
}
