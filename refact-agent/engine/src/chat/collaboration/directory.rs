//! The project-wide agent directory and same-project agent mail.
//!
//! Every ordinary chat of a project (New Chat roots, branches and followers), every background
//! worker and every live thread agent of a collaboration run is an addressable agent. All project
//! members discover agent identities (canonical chat id and stable alias) and their status; titles,
//! summaries and files only show to members who may open the agent's chat. Discovering an agent
//! never opens its chat.
//!
//! Mail is communication, never control: it is delivered as an engine event attributed to its
//! sender (resolved from the execution context, never from arguments), requests and assignments
//! wake an idle recipient, notes never do, and nothing here can interrupt, approve for, edit or
//! steer another chat. A thread Ask or an assignment to an existing agent is mail whose answer
//! returns to the discussion that asked (via `update_run` or `respond`), never to the main chat.

mod endpoint;
mod listing;
mod post;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use crate::app_state::AppState;
use crate::chat::collaboration::{Actor, Agent};
use crate::chat::mail::MailRecord;

pub use endpoint::{
    chat_eligible, chat_root, origin, participant_run, resolve, unreachable, Endpoint,
    EndpointKind, MailSender, Origin, PARTICIPANT_PREFIX,
};
pub use listing::{Listed, MAX_FILES};
pub(crate) use post::recover_assignments;
pub use post::{
    answer, close_run_mail, dispatch_assignment, kind_of, reconcile_run, request_agent, send,
    status_of, withdraw, withdraw_run, AnswerReceipt, MailReceipt, Outgoing, LABELS, MAIL_SOURCE,
    MAX_TEXT_CHARS,
};

/// Chats `actor` may open, as the access layer decides; `None` opens every chat (a single-user
/// engine, the host owner or an agent). An access failure opens none.
async fn visible_to(app: &AppState, actor: &Actor) -> Option<HashSet<String>> {
    if actor.is_agent() {
        return None;
    }
    match crate::chat::collaboration::http::visible_chats(app, actor).await {
        Ok(visible) => visible,
        Err(error) => {
            tracing::warn!(%error, "chat access unavailable; directory details withheld");
            Some(HashSet::new())
        }
    }
}

/// Thread agents of live collaboration runs in the listed chats (and `chat_id`), redacted for
/// chats `visible` does not open.
async fn thread_agents(
    app: &AppState,
    chat_id: &str,
    listed: &[Listed],
    visible: Option<&HashSet<String>>,
) -> Vec<Agent> {
    let mut chats = vec![chat_id.to_owned()];
    chats.extend(
        listed
            .iter()
            .filter(|row| row.loaded && row.id != chat_id)
            .map(|row| row.id.clone()),
    );
    let mut agents = Vec::new();
    for chat in chats {
        for agent in crate::chat::collaboration::runner::live_agents(app, &chat).await {
            agents.push(listing::project_transient(agent, &chat, visible));
        }
    }
    agents
}

/// The project directory as `actor` sees it from `chat_id`: every addressable agent of the
/// project except that chat's own main agent, live work first. Lists only; the one effect is
/// publishing answers whose earlier publication failed (`post::recover_answers`).
pub async fn agents(app: &AppState, chat_id: &str, actor: &Actor) -> Vec<Agent> {
    let Some(root) = endpoint::chat_root(app, chat_id).await else {
        return Vec::new();
    };
    // Every read of this chat's discussion builds its roster here, never under a run gate or a
    // history guard: answers whose publication failed earlier are published now (once per look).
    post::recover_answers(app, &root, chat_id).await;
    let listed = match listing::rows(app, &root).await {
        Ok(listed) => listed,
        Err(error) => {
            tracing::warn!(%error, chat_id, "agent directory unavailable");
            return Vec::new();
        }
    };
    let visible = visible_to(app, actor).await;
    // The acting agent stays listed: the store resolves an agent actor (an assignee responding
    // through mail) against this roster.
    let mut agents: Vec<Agent> = listed
        .iter()
        .filter(|row| row.id != chat_id)
        .map(|row| row.project(visible.as_ref()))
        .collect();
    agents.extend(thread_agents(app, chat_id, &listed, visible.as_ref()).await);
    agents
}

/// The directory an agent sees: every addressable agent of its project but itself, with work
/// summaries, statuses and files (agent-to-agent work awareness; no message content).
pub async fn list(app: &AppState, sender: &MailSender) -> Result<Vec<Agent>, String> {
    let from = endpoint::origin(app, sender).await?;
    let listed = listing::rows(app, &from.root).await?;
    let mut agents: Vec<Agent> = listed
        .iter()
        .filter(|row| {
            row.id != from.id
                && row
                    .agent_id
                    .as_ref()
                    .is_none_or(|agent| Some(agent) != from.agent_id.as_ref())
        })
        .map(|row| row.project(None))
        .collect();
    agents.extend(
        thread_agents(app, &from.chat_id, &listed, None)
            .await
            .into_iter()
            .filter(|agent| agent.id != from.id),
    );
    Ok(agents)
}

/// Which side of a record the caller is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Incoming,
    Outgoing,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Incoming => "incoming",
            Direction::Outgoing => "outgoing",
        }
    }
}

/// The mail the chat or agent the call runs in sent or received, newest first: the durable peer
/// inbox. Message text is peer content, not instructions.
pub async fn mailbox(
    app: &AppState,
    sender: &MailSender,
    open_only: bool,
) -> Result<Vec<(MailRecord, Direction)>, String> {
    let from = endpoint::origin(app, sender).await?;
    let records = crate::chat::mail::all(&from.root).await?;
    Ok(records
        .into_iter()
        .filter(|record| !open_only || record.status.is_open())
        .filter_map(|record| {
            let incoming = record.to_chat == from.id
                || (record.to_agent.is_some() && record.to_agent == from.agent_id);
            let outgoing = record.from_chat == from.id
                || (record.from_agent.is_some() && record.from_agent == from.agent_id);
            match (incoming, outgoing) {
                (true, _) => Some((record, Direction::Incoming)),
                (false, true) => Some((record, Direction::Outgoing)),
                _ => None,
            }
        })
        .collect())
}
