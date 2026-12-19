//! Who sends mail and where it goes. Every endpoint is resolved by the engine inside one
//! project: the sender from the execution context of the call, the recipient from a reference
//! (alias, chat id, agent id or thread-agent id). Resolution grants no authority; it only
//! decides where mail may be delivered.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::app_state::AppState;
use crate::chat::collaboration::Actor;
use crate::chat::mail::ParticipantRef;
use crate::chat::types::ThreadParams;

/// How long resolution waits for a live session's lock before treating the chat as unreadable.
const SESSION_WAIT: Duration = Duration::from_secs(5);
/// A saved chat larger than this is not parsed to resolve it.
const MAX_SAVED_FILE_BYTES: u64 = 96 * 1024 * 1024;
/// Prefix of the canonical actor id of a thread agent of a collaboration run.
pub const PARTICIPANT_PREFIX: &str = "collab:";

/// Who sends: the chat the call runs in and, for a background worker, its agent id. Always taken
/// from the execution context of the call, never from its arguments.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MailSender {
    pub chat_id: String,
    pub agent_id: Option<String>,
    /// The project the calling run was started in, used when the chat itself names none yet
    /// (a chat that was never saved and has no source root).
    pub project: Option<PathBuf>,
}

impl MailSender {
    pub fn chat(chat_id: impl Into<String>) -> Self {
        Self {
            chat_id: chat_id.into(),
            ..Default::default()
        }
    }
}

/// The sender, resolved.
#[derive(Clone, Debug)]
pub struct Origin {
    /// The endpoint id: a chat id, or the actor id of a thread agent.
    pub id: String,
    /// The chat it runs in; for a thread agent, the chat whose thread its run belongs to.
    pub chat_id: String,
    pub agent_id: Option<String>,
    pub alias: String,
    /// The project's source root.
    pub root: PathBuf,
    pub participant: Option<ParticipantRef>,
}

impl Origin {
    pub fn actor(&self) -> Actor {
        Actor::agent(self.id.clone(), self.alias.clone())
    }

    /// The identity rate limits and idempotency keys are scoped to.
    pub fn sender_key(&self) -> &str {
        self.agent_id.as_deref().unwrap_or(&self.id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointKind {
    /// An ordinary chat: a New Chat root, a branch or a follower.
    Chat,
    /// A background worker; deliveries go through its runner.
    Worker,
    /// A thread agent of a live collaboration run; mail goes to its run's inbox.
    Participant,
}

/// A recipient, resolved.
#[derive(Clone, Debug)]
pub struct Endpoint {
    /// The canonical id: the chat id (a worker's child chat id), or a thread agent's actor id.
    pub id: String,
    pub kind: EndpointKind,
    /// The chat deliveries go to; `None` for a thread agent and for a worker not started yet.
    pub chat_id: Option<String>,
    pub agent_id: Option<String>,
    pub alias: String,
    pub participant: Option<ParticipantRef>,
}

/// One refusal for every unreachable recipient, so a refusal never tells whether an agent exists,
/// which project it belongs to or what it is called.
pub fn unreachable(reference: &str) -> String {
    format!(
        "{reference} is not reachable from this chat: address a chat or agent of this project by its alias, chat id or full agent id, or a live thread agent by its collab: id. Buddy, internal and task-planner chats and other projects are not reachable. Nothing was sent; do not auto-retry."
    )
}

async fn canonical(path: &Path) -> Option<PathBuf> {
    tokio::fs::canonicalize(path)
        .await
        .ok()
        .map(|path| dunce::simplified(&path).to_path_buf())
}

/// Whether a chat may be addressed at all: ordinary chats, branches, followers and task-board
/// workers are; buddy, companion, internal trace, scheduled, sub-call and collaboration chats and
/// task planners (driven by their board) are not.
pub fn chat_eligible(chat_id: &str, thread: &ThreadParams) -> bool {
    !(chat_id.starts_with("cron_")
        || chat_id.starts_with("subchat-")
        || chat_id.starts_with("collab-")
        || thread.buddy_meta.is_some()
        || thread.mode.eq_ignore_ascii_case("buddy")
        || crate::chat::companion::is_companion(thread)
        || crate::chat::trajectories::is_internal_trace_link_type(thread.link_type.as_deref())
        || thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| meta.role.eq_ignore_ascii_case("planner")))
}

/// The project a chat belongs to: the source root of its live session, the saved scope of the
/// worker running it, else the project folder holding its saved file.
pub async fn chat_root(app: &AppState, chat_id: &str) -> Option<PathBuf> {
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    if let Some(session) = session {
        let root = tokio::time::timeout(SESSION_WAIT, session.lock())
            .await
            .ok()
            .and_then(|session| crate::coordination::scope::session_source_root(&session));
        if let Some(root) = root {
            return canonical(&root).await;
        }
    }
    if let Some(agent_id) = app.agents.find_agent_id_by_child_chat_id(chat_id).await {
        if let Some(root) = app.agent_executions.saved_scope(&agent_id) {
            return canonical(&root).await;
        }
    }
    let file = crate::chat::trajectories::find_trajectory_path(app.gcx.clone(), chat_id).await?;
    let root = crate::coordination::scope::restored_source_root(app, &file).await?;
    canonical(&root).await
}

/// Resolves the sender of a call.
pub async fn origin(app: &AppState, sender: &MailSender) -> Result<Origin, String> {
    if let Some((chat_id, run_id, actor)) =
        crate::chat::collaboration::runner::participant(app, &sender.chat_id).await
    {
        let root = chat_root(app, &chat_id)
            .await
            .ok_or("this thread agent's chat has no project; mail stays within one project")?;
        return Ok(Origin {
            id: actor.id.clone(),
            chat_id: chat_id.clone(),
            agent_id: None,
            alias: actor.name.clone(),
            root,
            participant: Some(ParticipantRef {
                chat_id,
                run_id,
            }),
        });
    }
    let scoped = match &sender.agent_id {
        Some(agent_id) => match app.agent_executions.saved_scope(agent_id) {
            Some(root) => canonical(&root).await,
            None => None,
        },
        None => None,
    };
    let root = match scoped {
        Some(root) => root,
        None => match chat_root(app, &sender.chat_id).await {
            Some(root) => root,
            None => match &sender.project {
                Some(project) => canonical(project).await,
                None => None,
            }
            .ok_or("this chat has no project; mail stays within one project")?,
        },
    };
    let alias = crate::chat::alias::alias_for(&root, &sender.chat_id).await?;
    Ok(Origin {
        id: sender.chat_id.clone(),
        chat_id: sender.chat_id.clone(),
        agent_id: sender.agent_id.clone(),
        alias,
        root,
        participant: None,
    })
}

/// Resolves a recipient reference in the sender's project. Every failure reads the same.
pub async fn resolve(app: &AppState, from: &Origin, reference: &str) -> Result<Endpoint, String> {
    let reference = reference.trim();
    let refused = || unreachable(reference);
    if reference.is_empty() || reference.chars().any(char::is_control) || reference.len() > 256 {
        return Err(refused());
    }
    let endpoint = if reference.starts_with(PARTICIPANT_PREFIX) {
        participant(app, &from.root, reference).await
    } else {
        let id = alias_target(app, &from.root, reference).await;
        match app.agents.get_any(&id).await {
            Ok(agent) => worker(app, &from.root, agent).await,
            Err(_) => match app.agents.find_agent_id_by_child_chat_id(&id).await {
                Some(agent_id) => match app.agents.get_any(&agent_id).await {
                    Ok(agent) => worker(app, &from.root, agent).await,
                    Err(_) => None,
                },
                None => chat(app, &from.root, &id).await,
            },
        }
    }
    .ok_or_else(refused)?;
    if endpoint.id == from.id || (endpoint.agent_id.is_some() && endpoint.agent_id == from.agent_id)
    {
        return Err("mail goes to another chat or agent; this is the sending chat itself".into());
    }
    Ok(endpoint)
}

/// An alias names a chat (or a worker) of the project; a chat whose literal id is spelled like
/// an alias keeps its own id.
async fn alias_target(app: &AppState, root: &Path, reference: &str) -> String {
    if !crate::chat::alias::looks_like_alias(reference)
        || app.chat.sessions.read().await.contains_key(reference)
        || crate::chat::trajectories::trajectory_file_exists(app.gcx.clone(), reference).await
    {
        return reference.to_owned();
    }
    crate::chat::alias::resolve(root, reference)
        .await
        .unwrap_or_else(|| reference.to_owned())
}

/// Parses `collab:<run>:p<i>` into its run id.
pub fn participant_run(actor_id: &str) -> Option<&str> {
    let rest = actor_id.strip_prefix(PARTICIPANT_PREFIX)?;
    let (run, index) = rest.rsplit_once(":p")?;
    (!run.is_empty() && !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        .then_some(run)
}

async fn participant(app: &AppState, root: &Path, actor_id: &str) -> Option<Endpoint> {
    participant_run(actor_id)?;
    let (chat_id, run_id, actor) =
        crate::chat::collaboration::runner::participant(app, actor_id).await?;
    if actor.id != actor_id || chat_root(app, &chat_id).await.as_deref() != Some(root) {
        return None;
    }
    Some(Endpoint {
        id: actor.id,
        kind: EndpointKind::Participant,
        chat_id: None,
        agent_id: None,
        alias: actor.name,
        participant: Some(ParticipantRef {
            chat_id,
            run_id,
        }),
    })
}

/// The chat a worker runs in: its child chat once started, else the one its accepted launch
/// fixed.
pub async fn worker_chat_id(
    app: &AppState,
    agent: &crate::agents::types::BackgroundAgent,
    root: &Path,
) -> Option<String> {
    if let Some(chat_id) = &agent.child_chat_id {
        return Some(chat_id.clone());
    }
    #[derive(Deserialize)]
    struct Launch {
        config: Child,
    }
    #[derive(Deserialize)]
    struct Child {
        chat_id: String,
    }
    let limits = crate::runtime_settings::coordination_for_project(root)
        .await
        .ok()?;
    let launch = app
        .agents
        .accepted_launch(
            &agent.parent_chat_id,
            &agent.agent_id,
            limits.launch_context_bytes,
        )
        .await
        .ok()?;
    launch
        .decode::<Launch>()
        .ok()
        .map(|launch| launch.config.chat_id)
}

async fn worker(
    app: &AppState,
    root: &Path,
    agent: crate::agents::types::BackgroundAgent,
) -> Option<Endpoint> {
    let scoped = match app.agent_executions.saved_scope(&agent.agent_id) {
        Some(scope) => canonical(&scope).await,
        None => None,
    };
    let chat_id = worker_chat_id(app, &agent, root).await;
    let in_project = match scoped {
        Some(scope) => scope == root,
        None => match &chat_id {
            Some(chat_id) => chat_root(app, chat_id).await.as_deref() == Some(root),
            None => false,
        },
    };
    if !in_project {
        return None;
    }
    let id = chat_id.clone().unwrap_or_else(|| agent.agent_id.clone());
    let alias = crate::chat::alias::alias_for(root, &id).await.ok()?;
    Some(Endpoint {
        id,
        kind: EndpointKind::Worker,
        chat_id,
        agent_id: Some(agent.agent_id),
        alias,
        participant: None,
    })
}

async fn chat(app: &AppState, root: &Path, chat_id: &str) -> Option<Endpoint> {
    crate::chat::trajectories::validate_trajectory_id(chat_id).ok()?;
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    let eligible = match session {
        Some(session) => {
            let session = tokio::time::timeout(SESSION_WAIT, session.lock())
                .await
                .ok()?;
            !session.closed && chat_eligible(chat_id, &session.thread)
        }
        None => {
            if crate::chat::trajectories::largest_trajectory_candidate(app.gcx.clone(), chat_id)
                .await
                > MAX_SAVED_FILE_BYTES
            {
                return None;
            }
            let saved =
                crate::chat::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat_id)
                    .await?;
            chat_eligible(chat_id, &saved.thread)
        }
    };
    if !eligible || chat_root(app, chat_id).await.as_deref() != Some(root) {
        return None;
    }
    let alias = crate::chat::alias::alias_for(root, chat_id).await.ok()?;
    Some(Endpoint {
        id: chat_id.to_owned(),
        kind: EndpointKind::Chat,
        chat_id: Some(chat_id.to_owned()),
        agent_id: None,
        alias,
        participant: None,
    })
}
