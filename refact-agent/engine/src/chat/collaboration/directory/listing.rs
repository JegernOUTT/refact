//! The project directory: every addressable agent of a project, discovered from the work
//! catalog (ordinary chats, branches and followers, task-board workers, background workers) and
//! from the live collaboration runs (thread agents). Identities are visible to every project
//! member; titles, summaries and files only to members whose chat access opens the agent's own
//! chat. Nothing is dropped for age: an old chat stays listed and addressable.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::app_state::AppState;
use crate::chat::collaboration::Agent;
use crate::coordination::types::{Freshness, WorkKindTag, WorkRow, WorkStateTag};

/// Files shown per agent.
pub const MAX_FILES: usize = 20;
/// A finished worker stays listed this long after its last update.
const FINISHED_WORKER_WINDOW_MS: u64 = 60 * 60 * 1000;
/// How long one project's catalog-derived rows are reused between snapshot polls.
const CACHE_TTL: Duration = Duration::from_secs(2);
/// How long the eligibility check waits for a loaded chat's lock; a chat it cannot read in time
/// is left out (never listed on a guess).
const SESSION_WAIT: Duration = Duration::from_millis(50);

/// One addressable agent before it is projected for a viewer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listed {
    /// The canonical id: the chat id (a worker's child chat).
    pub id: String,
    pub alias: String,
    pub agent_id: Option<String>,
    /// The agent's own chat: only access to it opens the details (never a parent or root, which
    /// may be another resource).
    pub access: String,
    pub status: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub files: Vec<String>,
    pub active: bool,
    /// Loaded in this engine, so it may have live thread agents.
    pub loaded: bool,
    pub updated_at_ms: u64,
}

impl Listed {
    /// The directory row a viewer sees: the identity and status always, details only when
    /// `visible` allows one of the chats the agent works in (`None` allows every chat).
    pub fn project(&self, visible: Option<&HashSet<String>>) -> Agent {
        let open = visible.is_none_or(|visible| visible.contains(&self.access));
        let summary = open
            .then(|| {
                let parts = [self.title.as_deref(), self.summary.as_deref()]
                    .into_iter()
                    .flatten()
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>();
                (!parts.is_empty()).then(|| parts.join(" · "))
            })
            .flatten();
        Agent {
            id: self.id.clone(),
            name: self.alias.clone(),
            kind: crate::chat::collaboration::ACTOR_AGENT.to_owned(),
            status: self.status.clone(),
            summary,
            files: (open && !self.files.is_empty()).then(|| self.files.clone()),
        }
    }
}

/// A thread agent row from the runner, redacted for a viewer who may not open its chat.
pub fn project_transient(agent: Agent, chat_id: &str, visible: Option<&HashSet<String>>) -> Agent {
    if visible.is_none_or(|visible| visible.contains(chat_id)) {
        agent
    } else {
        Agent {
            summary: None,
            files: None,
            ..agent
        }
    }
}

fn status(state: WorkStateTag) -> String {
    match state {
        WorkStateTag::Unknown => "saved".to_owned(),
        state => state.as_str().to_owned(),
    }
}

fn files(row: &WorkRow) -> Vec<String> {
    let mut seen = HashSet::new();
    row.declared_files
        .iter()
        .chain(row.observed_files.iter())
        .filter(|file| seen.insert(file.as_str()))
        .take(MAX_FILES)
        .cloned()
        .collect()
}

fn now_ms() -> u64 {
    crate::agents::approval::now_ms()
}

/// Turns catalog rows into directory rows (aliases not yet assigned), live work first, then the
/// most recently active. `excluded` names loaded chats that may not be addressed (buddy,
/// companion, internal, closed) or whose thread could not be read.
pub fn rows_from_catalog(
    rows: Vec<WorkRow>,
    worker_chats: &HashMap<String, String>,
    excluded: &HashSet<String>,
    now: u64,
) -> Vec<Listed> {
    let mut listed = Vec::new();
    for row in rows {
        let (id, agent_id) = match row.kind {
            WorkKindTag::Chat | WorkKindTag::BoardAgent => {
                let Some(chat_id) = row.chat_id.clone() else {
                    continue;
                };
                if row.state == WorkStateTag::Completed
                    || row.state == WorkStateTag::Closed
                    || excluded.contains(&chat_id)
                    || chat_id.starts_with("cron_")
                    || chat_id.starts_with("subchat-")
                    || chat_id.starts_with("collab-")
                {
                    continue;
                }
                (chat_id, None)
            }
            WorkKindTag::Subagent => {
                if row.state.is_terminal()
                    && now.saturating_sub(row.updated_at_ms) > FINISHED_WORKER_WINDOW_MS
                {
                    continue;
                }
                let agent_id = row.key.id.clone();
                let Some(chat_id) = row
                    .chat_id
                    .clone()
                    .or_else(|| worker_chats.get(&agent_id).cloned())
                else {
                    continue;
                };
                (chat_id, Some(agent_id))
            }
            WorkKindTag::TaskPlanner => continue,
        };
        listed.push(Listed {
            alias: String::new(),
            access: id.clone(),
            status: status(row.state),
            title: row.title.clone(),
            summary: row
                .summary
                .clone()
                .into_iter()
                .chain(row.current_tool.clone().map(|tool| format!("using {tool}")))
                .reduce(|a, b| format!("{a} · {b}")),
            files: files(&row),
            active: row.state.is_active() || row.state == WorkStateTag::WaitingApproval,
            loaded: row.metadata.freshness == Freshness::Live && agent_id.is_none(),
            updated_at_ms: row.updated_at_ms,
            id,
            agent_id,
        });
    }
    listed.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then(b.updated_at_ms.cmp(&a.updated_at_ms))
            .then(a.id.cmp(&b.id))
    });
    let mut seen = HashSet::new();
    listed.retain(|row| seen.insert(row.id.clone()));
    listed
}

struct CachedRows {
    at: Instant,
    sessions: Weak<crate::coordination::catalog_cache::SessionPublications>,
    revision: u64,
    rows: Arc<Vec<Listed>>,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, CachedRows>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedRows>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Loaded chats that may not be listed: closed or ineligible ones, and any whose lock could not
/// be taken in time, so a busy internal or buddy chat is never listed on a guess.
async fn loaded_excluded(app: &AppState) -> HashSet<String> {
    let sessions: Vec<_> = app
        .chat
        .sessions
        .read()
        .await
        .iter()
        .map(|(id, session)| (id.clone(), session.clone()))
        .collect();
    let mut excluded = HashSet::new();
    for (id, session) in sessions {
        let keep = match tokio::time::timeout(SESSION_WAIT, session.lock()).await {
            Ok(session) => !session.closed && super::endpoint::chat_eligible(&id, &session.thread),
            Err(_) => false,
        };
        if !keep {
            excluded.insert(id);
        }
    }
    excluded
}

/// The directory rows of the project at `root`, with aliases, reused for [`CACHE_TTL`].
pub async fn rows(app: &AppState, root: &Path) -> Result<Arc<Vec<Listed>>, String> {
    let sessions = Arc::downgrade(&app.chat.sessions.1);
    let revision = app.chat.sessions.access_revision();
    if let Some(cached) = cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(root)
    {
        if cached.revision == revision
            && cached.sessions.ptr_eq(&sessions)
            && cached.at.elapsed() < CACHE_TTL
        {
            return Ok(cached.rows.clone());
        }
    }
    let catalog = crate::coordination::catalog::build_catalog(
        app,
        Some(
            root.to_str()
                .ok_or("the project folder name is not valid text")?,
        ),
    )
    .await?;
    let all = catalog.all_rows();
    let mut worker_chats = HashMap::new();
    for row in all
        .iter()
        .filter(|row| row.kind == WorkKindTag::Subagent && row.chat_id.is_none())
    {
        if let Ok(agent) = app.agents.get_any(&row.key.id).await {
            if let Some(chat_id) = super::endpoint::worker_chat_id(app, &agent, root).await {
                worker_chats.insert(row.key.id.clone(), chat_id);
            }
        }
    }
    let excluded = loaded_excluded(app).await;
    let mut listed = rows_from_catalog(all, &worker_chats, &excluded, now_ms());
    let ids = listed.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
    let aliases = crate::chat::alias::aliases_for(root, &ids).await?;
    listed.retain_mut(|row| match aliases.get(&row.id) {
        Some(alias) => {
            row.alias = alias.clone();
            true
        }
        None => false,
    });
    let listed = Arc::new(listed);
    cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(
            root.to_path_buf(),
            CachedRows {
                at: Instant::now(),
                sessions,
                revision,
                rows: listed.clone(),
            },
        );
    Ok(listed)
}
