//! The project's chats as a list of sessions.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures::future::join_all;
use futures::stream::{self, BoxStream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::time::Instant;
use uuid::Uuid;

use super::{first_snapshot, read_topic};
use crate::backend::{
    Backend, BackendError, EngineCall, EngineReply, Frame, Project, Subscription, Topic,
};
use crate::engine::Engine;
use crate::ids::SessionId;
use crate::update::Role;

const DEFAULT_PAGE: usize = 50;
const MAX_PAGE: usize = 200;
/// The engine copies within a second; a huge chat on a busy machine may need longer.
const COPY_WAIT: Duration = Duration::from_secs(60);
/// How long the projects are the same for whoever reads one chat after the other.
const PROJECTS_KEPT: Duration = Duration::from_secs(1);

pub struct Sessions {
    backend: Arc<dyn Backend>,
    /// Those that `transcript` saw last. To ask for them costs more than to read a chat.
    projects: tokio::sync::Mutex<Option<(Instant, Vec<Project>)>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionRow {
    pub id: SessionId,
    /// Where the chat works: its worktree, else the project root.
    pub cwd: PathBuf,
    pub title: Option<String>,
    /// RFC 3339.
    pub updated_at: String,
    pub model: Option<String>,
    pub archived: bool,
    pub state: RowState,
    pub forked_from: Option<SessionId>,
    /// Refact made a worktree for it.
    pub own_worktree: bool,
    pub cost_usd: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowState {
    Idle,
    Running,
    RequiresAction,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveFilter {
    #[default]
    Unarchived,
    Archived,
    All,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListQuery {
    pub cwd: Option<PathBuf>,
    /// Opaque: from the previous page of the same query.
    pub cursor: Option<String>,
    pub limit: Option<usize>,
    /// Also the chats in other worktrees of the repository.
    pub worktrees: bool,
    pub archived: ArchiveFilter,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListPage {
    pub rows: Vec<SessionRow>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListChange {
    pub changed: Vec<SessionRow>,
    pub removed: Vec<SessionId>,
}

/// What was said in a chat, as far as it is saved.
#[derive(Clone, Debug, PartialEq)]
pub struct Transcript {
    /// Opaque. The same one stands for the same messages.
    pub revision: String,
    /// Unless only the revision was asked for.
    pub said: Option<Said>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Said {
    pub messages: Vec<(Role, String)>,
    /// Something is missing.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionsError {
    #[error("{0}")]
    Invalid(String),
    #[error("Refact has no chat {0}")]
    NotFound(SessionId),
    /// The engine refused, and nothing changed.
    #[error("{0}")]
    Refused(String),
    /// Asking again helps.
    #[error("The chat changed while it was read")]
    Changed,
    #[error(transparent)]
    Backend(#[from] BackendError),
}

/// The engine's `TrajectoryMeta`, or what its events have told about one so far.
type RawRow = Map<String, Value>;

/// The position after a row: later pages hold the rows that sort behind it.
#[derive(Debug, Serialize, Deserialize)]
struct Cursor {
    query: String,
    at: i64,
    id: String,
}

impl ListQuery {
    fn fingerprint(&self) -> String {
        let cwd = self.cwd.as_deref().map(Path::as_os_str);
        let mut hash = Sha256::new();
        hash.update([
            u8::from(cwd.is_some()),
            u8::from(self.worktrees),
            self.archived as u8,
        ]);
        hash.update(cwd.unwrap_or_default().as_encoded_bytes());
        URL_SAFE_NO_PAD.encode(&hash.finalize()[..12])
    }

    fn after(&self) -> Result<Option<Cursor>, SessionsError> {
        let Some(cursor) = &self.cursor else {
            return Ok(None);
        };
        URL_SAFE_NO_PAD
            .decode(cursor)
            .ok()
            .and_then(|json| serde_json::from_slice::<Cursor>(&json).ok())
            .filter(|cursor| cursor.query == self.fingerprint())
            .map(Some)
            .ok_or_else(|| {
                SessionsError::Invalid("the cursor does not belong to this session list".into())
            })
    }
}

impl SessionRow {
    /// Latest first.
    fn position(&self) -> (Reverse<i64>, String) {
        let at = chrono::DateTime::parse_from_rfc3339(&self.updated_at)
            .map_or(i64::MIN, |at| at.timestamp_micros());
        (Reverse(at), self.id.to_string())
    }

    fn read(raw: &RawRow, project: &Project) -> Option<Self> {
        let text = |name: &str| {
            raw.get(name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        let worktree = raw
            .get("worktree")
            .filter(|worktree| worktree["root"].is_string());
        let root = worktree.and_then(|worktree| worktree["root"].as_str());
        Some(Self {
            id: SessionId::new(text("id")?, &project.id).ok()?,
            cwd: root.map_or_else(|| project.root.clone(), PathBuf::from),
            title: text("title")
                .filter(|title| *title != "New Chat")
                .map(str::to_owned),
            updated_at: text("updated_at")?.to_owned(),
            model: text("model").map(str::to_owned),
            archived: raw
                .get("archived")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            state: match text("session_state") {
                Some("generating" | "executing_tools") => RowState::Running,
                Some("paused" | "waiting_ide" | "waiting_user_input") => RowState::RequiresAction,
                Some("error") => RowState::Error,
                _ => RowState::Idle,
            },
            forked_from: (text("link_type") == Some("branch"))
                .then(|| SessionId::new(text("parent_id")?, &project.id).ok())
                .flatten(),
            own_worktree: worktree.is_some_and(|worktree| worktree["kind"] != "adopted"),
            cost_usd: raw.get("total_cost_usd").and_then(Value::as_f64),
        })
    }

    /// The row for a list, which leaves out chats that nobody has used: editors open one before the
    /// user has written anything. A goal counts as use, for it is a message.
    fn listed(raw: &RawRow, project: &Project) -> Option<Self> {
        let row = Self::read(raw, project)?;
        let empty = raw.get("message_count").and_then(Value::as_u64) == Some(0)
            || raw.get("unused").and_then(Value::as_bool) == Some(true);
        let works = matches!(row.state, RowState::Running | RowState::RequiresAction);
        (works || !empty).then_some(row)
    }

    /// Equal in everything a list shows, apart from the time.
    fn looks_like(&self, other: &Self) -> bool {
        let same_time = Self {
            updated_at: self.updated_at.clone(),
            ..other.clone()
        };
        *self == same_time
    }
}

fn stopped(project: &Project) -> BackendError {
    BackendError::ProjectStopped(format!(
        "The project {} is stopped in Refact. Start it there first.",
        project.name
    ))
}

fn raw_rows(rows: &mut Value) -> Vec<RawRow> {
    let Value::Array(rows) = rows.take() else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|row| match row {
            Value::Object(row) => Some(row),
            _ => None,
        })
        .collect()
}

impl Transcript {
    fn read(body: &Value, with_text: bool) -> Option<Self> {
        let message = |row: &Value| {
            let role = match row["role"].as_str()? {
                "user" => Role::User,
                "assistant" => Role::Agent,
                _ => return None,
            };
            Some((role, row["text"].as_str()?.to_owned()))
        };
        let said = || {
            Some(Said {
                messages: body["messages"]
                    .as_array()?
                    .iter()
                    .filter_map(message)
                    .collect(),
                truncated: body["truncated"].as_bool()?,
            })
        };
        Some(Self {
            revision: body["revision"].as_str()?.to_owned(),
            said: if with_text { Some(said()?) } else { None },
        })
    }
}

/// Asks for the chats that Refact's own list has, so not for those of child agents.
fn listed_rows() -> EngineCall {
    EngineCall::get("/trajectories/all").query("displayable_only", "true")
}

/// Every chat of the project, or those that are `listed`.
async fn fetch_rows(engine: &Engine, listed: bool) -> Result<Vec<RawRow>, BackendError> {
    let call = match listed {
        true => listed_rows(),
        false => EngineCall::get("/trajectories/all"),
    };
    fetch(engine, call).await
}

async fn fetch(engine: &Engine, call: EngineCall) -> Result<Vec<RawRow>, BackendError> {
    let mut reply = engine.call(call).await?;
    if !reply.is_success() || !reply.body.is_array() {
        return Err(BackendError::Unavailable(format!(
            "Refact could not list its chats: {}",
            reply.error_text()
        )));
    }
    Ok(raw_rows(&mut reply.body))
}

impl Sessions {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Self {
            backend,
            projects: tokio::sync::Mutex::default(),
        }
    }

    fn engine(&self, project: &Project) -> Engine {
        Engine::new(self.backend.clone(), &project.id)
    }

    /// The project a session id names.
    pub async fn project(&self, id: &SessionId) -> Result<Project, SessionsError> {
        self.backend
            .projects()
            .await?
            .into_iter()
            .find(|project| id.in_project(&project.id))
            .ok_or_else(|| SessionsError::NotFound(id.clone()))
    }

    /// The engine of a project, started if it sleeps.
    async fn wake(&self, project: Project) -> Result<(Project, Engine), BackendError> {
        if project.stopped {
            return Err(stopped(&project));
        }
        let project = if project.awake {
            project
        } else {
            self.backend.open_workspace(&project.root).await?.project
        };
        let engine = self.engine(&project);
        Ok((project, engine))
    }

    async fn engine_of(&self, id: &SessionId) -> Result<(Project, Engine), SessionsError> {
        Ok(self.wake(self.project(id).await?).await?)
    }

    /// Loads the chat. The engine would create an unknown one on its first command.
    async fn open(&self, id: &SessionId) -> Result<(Project, Engine), SessionsError> {
        let (project, engine) = self.engine_of(id).await?;
        match self.backend.open_chat(&project.id, id.chat_id()).await {
            Ok(_) => Ok((project, engine)),
            Err(BackendError::ChatNotFound(_)) => Err(SessionsError::NotFound(id.clone())),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn list(&self, query: ListQuery) -> Result<ListPage, SessionsError> {
        let after = query.after()?;
        let mut rows = match &query.cwd {
            Some(cwd) => self.rows_in(cwd, query.worktrees).await?,
            None => self.rows_everywhere().await?,
        };
        rows.retain(|row| match query.archived {
            ArchiveFilter::Unarchived => !row.archived,
            ArchiveFilter::Archived => row.archived,
            ArchiveFilter::All => true,
        });
        rows.sort_by_cached_key(SessionRow::position);
        rows.dedup_by(|a, b| a.id == b.id);
        if let Some(after) = after {
            let after = (Reverse(after.at), after.id);
            rows.retain(|row| row.position() > after);
        }
        let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next_cursor = rows.last().filter(|_| more).map(|last| {
            let (Reverse(at), id) = last.position();
            let cursor = json!(Cursor {
                query: query.fingerprint(),
                at,
                id,
            });
            URL_SAFE_NO_PAD.encode(cursor.to_string())
        });
        Ok(ListPage {
            rows,
            next_cursor,
        })
    }

    async fn rows_in(&self, cwd: &Path, worktrees: bool) -> Result<Vec<SessionRow>, SessionsError> {
        let Some(workspace) = self.backend.find_workspace(cwd).await? else {
            return Ok(Vec::new());
        };
        let root = workspace
            .worktree
            .map_or_else(|| workspace.project.root.clone(), |worktree| worktree.root);
        let (project, engine) = self.wake(workspace.project).await?;
        let rows = fetch_rows(&engine, true).await?;
        Ok(rows
            .iter()
            .filter_map(|raw| SessionRow::listed(raw, &project))
            .filter(|row| worktrees || row.cwd == root)
            .collect())
    }

    async fn rows_everywhere(&self) -> Result<Vec<SessionRow>, SessionsError> {
        let projects = self.backend.projects().await?;
        let known = projects.len();
        let awake: Vec<_> = projects
            .into_iter()
            .filter(|project| project.awake && !project.stopped)
            .collect();
        if awake.len() < known {
            tracing::info!(
                left_out = known - awake.len(),
                "the session list leaves out projects whose engine is not running"
            );
        }
        let lists = join_all(awake.iter().map(|project| async move {
            (project, fetch_rows(&self.engine(project), true).await)
        }))
        .await;
        let mut rows = Vec::new();
        let mut failed = None;
        let mut answered = false;
        for (project, list) in lists {
            match list {
                Ok(list) => {
                    answered = true;
                    rows.extend(
                        list.iter()
                            .filter_map(|raw| SessionRow::listed(raw, project)),
                    );
                }
                Err(error) => {
                    tracing::warn!(project = %project.id, %error, "a project's chats are missing from the session list");
                    failed = Some(error);
                }
            }
        }
        match failed {
            Some(error) if !answered => Err(error.into()),
            _ => Ok(rows),
        }
    }

    /// Rows of known ids, in the given order, without those that do not exist.
    pub async fn get(&self, ids: &[SessionId]) -> Result<Vec<SessionRow>, SessionsError> {
        let mut found: HashMap<SessionId, SessionRow> = HashMap::new();
        for project in self.backend.projects().await? {
            if !ids.iter().any(|id| id.in_project(&project.id)) {
                continue;
            }
            if project.stopped {
                tracing::info!(project = %project.id, "sessions of a stopped project are left out");
                continue;
            }
            let (project, engine) = self.wake(project).await?;
            let rows = fetch_rows(&engine, false).await?;
            found.extend(
                rows.iter()
                    .filter_map(|raw| SessionRow::read(raw, &project))
                    .filter(|row| ids.contains(&row.id))
                    .map(|row| (row.id.clone(), row)),
            );
        }
        Ok(ids.iter().filter_map(|id| found.get(id).cloned()).collect())
    }

    /// Whoever asks meanwhile gets the same answer.
    async fn recent_projects(&self) -> Result<Vec<Project>, BackendError> {
        let mut kept = self.projects.lock().await;
        if let Some((at, projects)) = &*kept {
            if at.elapsed() < PROJECTS_KEPT {
                return Ok(projects.clone());
            }
        }
        let projects = self.backend.projects().await?;
        *kept = Some((Instant::now(), projects.clone()));
        Ok(projects)
    }

    /// What was said in a chat, with its row, if it exists and `wanted` accepts the row. Neither wakes
    /// an engine nor loads the chat. Without the text it costs the engine a look at the file.
    pub async fn transcript(
        &self,
        id: &SessionId,
        with_text: bool,
        wanted: impl Fn(&SessionRow) -> bool,
    ) -> Result<Option<(SessionRow, Transcript)>, SessionsError> {
        let projects = self.recent_projects().await?;
        let mut projects = projects.into_iter();
        let Some(project) = projects.find(|project| id.in_project(&project.id)) else {
            return Ok(None);
        };
        if project.stopped {
            return Err(stopped(&project).into());
        }
        if !project.awake {
            let reason = format!("Refact has not opened the project {}", project.name);
            return Err(BackendError::Unavailable(reason).into());
        }
        let engine = self.engine(&project);
        let one = listed_rows().query("id", id.chat_id());
        let rows = fetch(&engine, one).await?;
        let mut rows = rows
            .iter()
            .filter_map(|raw| SessionRow::read(raw, &project));
        let Some(row) = rows.find(|row| row.id == *id).filter(wanted) else {
            return Ok(None);
        };
        let part = if with_text { "text" } else { "revision" };
        let path = format!("/trajectories/{}", id.chat_id());
        let call = EngineCall::get(path).query("transcript", part);
        let reply = engine.call(call).await?;
        match reply.status {
            404 => return Ok(None),
            409 => return Err(SessionsError::Changed),
            _ => accepted(id, &reply)?,
        }
        let transcript = Transcript::read(&reply.body, with_text).ok_or_else(|| {
            let reason = "The running Refact cannot search in chats. Restart it to update it.";
            BackendError::Incompatible(reason.into())
        })?;
        Ok(Some((row, transcript)))
    }

    /// Rows of the directory and its worktrees as they change, starting now. Ends at once for a
    /// directory Refact does not know.
    pub async fn watch(&self, cwd: &Path) -> Result<BoxStream<'static, ListChange>, SessionsError> {
        let Some(workspace) = self.backend.find_workspace(cwd).await? else {
            return Ok(stream::empty().boxed());
        };
        let (project, engine) = self.wake(workspace.project).await?;
        // The list is read after the first snapshot, so nothing between the two can be missed.
        let mut frames = engine.subscribe(Topic::project("history.list"));
        let first = first_snapshot(&mut frames).await?;
        let mut watch = Watch {
            project,
            engine,
            frames,
            raw: BTreeMap::new(),
            shown: BTreeMap::new(),
        };
        watch.replace(first, fetch_rows(&watch.engine, true).await?);
        Ok(stream::unfold(watch, |mut watch| async {
            let change = watch.next().await?;
            Some((change, watch))
        })
        .boxed())
    }

    pub async fn rename(&self, id: &SessionId, title: &str) -> Result<String, SessionsError> {
        // The way the engine shows it in lists.
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() {
            return Err(SessionsError::Invalid("a title cannot be empty".into()));
        }
        let (_, engine) = self.open(id).await?;
        let call = EngineCall::post(
            format!("/chats/{}/commands", id.chat_id()),
            json!({
                "type": "set_params",
                "client_request_id": Uuid::new_v4(),
                "patch": {"title": title, "is_title_generated": false},
            }),
        );
        match engine.call(call).await {
            Ok(reply) => accepted(id, &reply)?,
            Err(error @ BackendError::OutcomeUnknown(_)) => {
                let topic = Topic::chat("chat.settings", id.chat_id());
                let renamed = read_topic(&engine, topic)
                    .await
                    .is_ok_and(|state| state["thread"]["title"] == title.as_str());
                if !renamed {
                    return Err(error.into());
                }
            }
            Err(error) => return Err(error.into()),
        }
        Ok(title)
    }

    pub async fn set_archived(&self, id: &SessionId, archived: bool) -> Result<(), SessionsError> {
        let (_, engine) = self.engine_of(id).await?;
        let call = EngineCall::post(
            format!("/trajectories/{}/archive", id.chat_id()),
            json!({"archived": archived}),
        );
        self.confirm(id, engine.call(call).await, |row| {
            row.is_some_and(|row| row.archived == archived)
        })
        .await
    }

    /// Deletes the chat and keeps its worktree and unfinished goal work.
    pub async fn delete(&self, id: &SessionId) -> Result<(), SessionsError> {
        let (_, engine) = self.engine_of(id).await?;
        let call = EngineCall::delete(format!("/trajectories/{}", id.chat_id()))
            .query("mode", "keep_work");
        self.confirm(id, engine.call(call).await, |row| row.is_none())
            .await
    }

    /// Deletes a chat that nobody has used. False when it has been used, and so stays.
    pub async fn delete_if_empty(&self, id: &SessionId) -> Result<bool, SessionsError> {
        let (_, engine) = self.engine_of(id).await?;
        let call = EngineCall::delete(format!("/trajectories/{}", id.chat_id()))
            .query("mode", "keep_work")
            .query("if_empty", "true");
        let reply = engine.call(call).await?;
        if reply.status == 409 && reply.body["code"] == "chat_not_empty" {
            return Ok(false);
        }
        match accepted(id, &reply) {
            Ok(()) | Err(SessionsError::NotFound(_)) => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Reads the engine's answer, or, when it was lost, whether the chat's row shows the change.
    async fn confirm(
        &self,
        id: &SessionId,
        answer: Result<EngineReply, BackendError>,
        happened: impl Fn(Option<&SessionRow>) -> bool,
    ) -> Result<(), SessionsError> {
        match answer {
            Ok(reply) => accepted(id, &reply),
            Err(error @ BackendError::OutcomeUnknown(_)) => {
                match self.get(std::slice::from_ref(id)).await {
                    Ok(rows) if happened(rows.first()) => Ok(()),
                    _ => Err(error.into()),
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Copies the chat into a new one, up to and including `last_message`, or whole. `created` hears
    /// of the new chat before anything is in it.
    pub async fn fork(
        &self,
        id: &SessionId,
        last_message: Option<&str>,
        created: impl FnOnce(&SessionId),
    ) -> Result<SessionId, SessionsError> {
        let (project, engine) = self.open(id).await?;
        let source = read_topic(&engine, Topic::chat("chat.thread", id.chat_id())).await?;
        let copied = CopiedPart::choose(&engine, id, &source, last_message).await?;

        let setting = |name: &str| {
            source["thread"][name]
                .as_str()
                .filter(|text| !text.is_empty())
        };
        let mut seed = Map::new();
        for name in ["model", "mode"] {
            if let Some(value) = setting(name) {
                seed.insert(name.into(), value.into());
            }
        }
        let reply = engine
            .call(EngineCall::post(
                "/chats",
                json!({"client_request_id": Uuid::new_v4(), "seed": seed}),
            ))
            .await?;
        accepted(id, &reply)?;
        let fork = reply.body["chat_id"]
            .as_str()
            .and_then(|chat_id| SessionId::new(chat_id, &project.id).ok())
            .ok_or_else(|| {
                BackendError::OutcomeUnknown("Refact did not name the chat it created".into())
            })?;
        created(&fork);

        // Following it before the command, so that a refusal cannot be missed.
        let mut frames = engine.subscribe(Topic::chat("chat.thread", fork.chat_id()));
        first_snapshot(&mut frames).await?;
        let request_id = Uuid::new_v4().to_string();
        let reply = engine
            .call(EngineCall::post(
                format!("/chats/{}/commands", fork.chat_id()),
                json!({
                    "type": "branch_from_chat",
                    "client_request_id": request_id,
                    "source_chat_id": id.chat_id(),
                    "up_to_message_id": copied.up_to,
                }),
            ))
            .await;
        match reply {
            Ok(reply) => accepted(&fork, &reply)?,
            // The new chat tells whether it arrived.
            Err(BackendError::OutcomeUnknown(_)) => {}
            Err(error) => return Err(error.into()),
        }
        tokio::time::timeout(COPY_WAIT, copied.arrived(&mut frames, &request_id))
            .await
            .unwrap_or_else(|_| {
                Err(BackendError::OutcomeUnknown(
                    "Refact did not confirm the copy. Look for it in the session list.".into(),
                )
                .into())
            })?;
        Ok(fork)
    }
}

/// Turns a refusal into an error.
fn accepted(id: &SessionId, reply: &EngineReply) -> Result<(), SessionsError> {
    match reply.status {
        200..=299 => Ok(()),
        404 => Err(SessionsError::NotFound(id.clone())),
        400..=499 | 503 => Err(SessionsError::Refused(reply.error_text())),
        // An engine that fails halfway may have done a part of it.
        _ => Err(BackendError::OutcomeUnknown(reply.error_text()).into()),
    }
}

/// The part of a chat that a fork copies.
struct CopiedPart {
    /// The id of its last message.
    up_to: String,
    /// Its last message from the conversation proper. The engine gives the copies new ids and adds
    /// them in order, so the copy is whole once this one is there.
    tail: Option<Value>,
}

fn is_conversation(message: &Value) -> bool {
    matches!(
        message["role"].as_str(),
        Some("user" | "assistant" | "tool")
    )
}

fn message_id(message: &Value) -> Option<&str> {
    message["message_id"].as_str().filter(|id| !id.is_empty())
}

impl CopiedPart {
    async fn choose(
        engine: &Engine,
        chat: &SessionId,
        source: &Value,
        last_message: Option<&str>,
    ) -> Result<Self, SessionsError> {
        let messages = source["messages"].as_array().map_or(&[][..], Vec::as_slice);
        // The answer being written is not a recorded message yet.
        let recorded = match messages {
            [recorded @ .., draft]
                if source["runtime"]["state"] == "generating" && draft["role"] == "assistant" =>
            {
                recorded
            }
            _ => messages,
        };
        let up_to = last_message
            .or_else(|| recorded.iter().rev().find_map(message_id))
            .ok_or_else(|| SessionsError::Invalid("the chat has no messages to copy yet".into()))?;
        // The snapshot holds recent messages only, and long ones without their text.
        let tail_id = match messages.iter().rposition(|m| message_id(m) == Some(up_to)) {
            Some(position) => messages[..=position]
                .iter()
                .rev()
                .find(|message| is_conversation(message))
                .and_then(message_id),
            None => Some(up_to),
        };
        let tail = match tail_id {
            Some(message) => read_message(engine, chat, message).await?,
            None => Value::Null,
        };
        Ok(Self {
            up_to: up_to.to_owned(),
            tail: Some(tail).filter(is_conversation),
        })
    }

    fn ends_with(&self, message: &Value) -> bool {
        let Some(tail) = &self.tail else {
            return true;
        };
        let call_id = |message: &Value| message["tool_call_id"].as_str().map(str::to_owned);
        message["role"] == tail["role"]
            && call_id(message).unwrap_or_default() == call_id(tail).unwrap_or_default()
            && (message["content"] == tail["content"] || message["deferred_output"] == true)
    }

    async fn arrived(
        &self,
        frames: &mut Subscription,
        request_id: &str,
    ) -> Result<(), SessionsError> {
        loop {
            let state = match frames.next().await {
                Some(Frame::Snapshot(state) | Frame::Delta(state)) => state,
                Some(Frame::Stale(_)) => continue,
                Some(Frame::Closed(_)) | None => return Err(BackendError::OutcomeUnknown(
                    "Refact stopped before it confirmed the copy. Look for it in the session list."
                        .into(),
                )
                .into()),
            };
            let is_there = match state["type"].as_str() {
                Some("ack")
                    if state["client_request_id"] == request_id && state["accepted"] == false =>
                {
                    let result = EngineReply {
                        status: 409,
                        body: state["result"].clone(),
                    };
                    return Err(SessionsError::Refused(result.error_text()));
                }
                Some("message_added") => self.ends_with(&state["message"]),
                // All messages come at once, and behind them what the engine says of open calls.
                _ => state["messages"]
                    .as_array()
                    .is_some_and(|messages| messages.iter().any(|it| self.ends_with(it))),
            };
            if is_there {
                return Ok(());
            }
        }
    }
}

async fn read_message(
    engine: &Engine,
    chat: &SessionId,
    message: &str,
) -> Result<Value, SessionsError> {
    let mut path = url::Url::parse("engine:/chats").expect("a constant URL");
    path.path_segments_mut()
        .expect("a hierarchical URL")
        .extend([chat.chat_id(), "messages", message]);
    let reply = engine.call(EngineCall::get(path.path())).await?;
    if reply.status == 404 {
        return Err(SessionsError::Invalid(format!(
            "the chat has no message {message}"
        )));
    }
    accepted(chat, &reply)?;
    Ok(reply.body)
}

struct Watch {
    project: Project,
    engine: Engine,
    frames: Subscription,
    raw: BTreeMap<String, RawRow>,
    /// What the client knows.
    shown: BTreeMap<String, SessionRow>,
}

impl Watch {
    async fn next(&mut self) -> Option<ListChange> {
        loop {
            let change = match self.frames.next().await? {
                Frame::Snapshot(state) => self.resync(state).await,
                Frame::Delta(event) => self.apply(event),
                Frame::Stale(_) => continue,
                Frame::Closed(reason) => {
                    tracing::warn!(?reason, "the session list is no longer updated");
                    return None;
                }
            };
            if change != ListChange::default() {
                return Some(change);
            }
        }
    }

    /// Changes may have been missed, and the snapshot holds only the latest chats.
    async fn resync(&mut self, state: Value) -> ListChange {
        match fetch_rows(&self.engine, true).await {
            Ok(rows) => self.replace(state, rows),
            Err(error) => {
                tracing::warn!(%error, "the session list may show deleted chats");
                self.merge(latest(state))
            }
        }
    }

    /// `snapshot` also has chats that are not saved yet, which `rows` lacks.
    fn replace(&mut self, snapshot: Value, rows: Vec<RawRow>) -> ListChange {
        let all: BTreeMap<_, _> = latest(snapshot).chain(rows).filter_map(with_id).collect();
        // An engine that just started may not have found its chats yet.
        if all.is_empty() {
            return ListChange::default();
        }
        let gone: Vec<_> = self
            .shown
            .keys()
            .filter(|id| !all.contains_key(*id))
            .cloned()
            .collect();
        self.raw.clear();
        let mut change = self.merge(all.into_values());
        let gone = gone.iter().filter_map(|id| self.shown.remove(id));
        change.removed.extend(gone.map(|row| row.id));
        change
    }

    fn merge(&mut self, rows: impl Iterator<Item = RawRow>) -> ListChange {
        let mut change = ListChange::default();
        for (id, row) in rows.filter_map(with_id) {
            self.raw.insert(id.clone(), row);
            self.show(&id, &mut change);
        }
        change
    }

    /// Applies a `TrajectoryEvent`, which carries only what its sender knew.
    fn apply(&mut self, event: Value) -> ListChange {
        let mut change = ListChange::default();
        let Value::Object(event) = event else {
            return change;
        };
        let Some((id, mut event)) = with_id(event) else {
            return change;
        };
        if event.remove("type").is_some_and(|kind| kind == "deleted") {
            self.raw.remove(&id);
            change
                .removed
                .extend(self.shown.remove(&id).map(|row| row.id));
            return change;
        }
        let raw = self.raw.entry(id.clone()).or_default();
        // Events that describe the chat name its worktree whenever it has one.
        if event.contains_key("mode") {
            raw.remove("worktree");
        }
        raw.extend(event.into_iter().filter(|(_, value)| !value.is_null()));
        self.show(&id, &mut change);
        change
    }

    /// Compares the chat with what the client knows of it.
    fn show(&mut self, id: &str, change: &mut ListChange) {
        let Some(row) = self
            .raw
            .get(id)
            .and_then(|raw| SessionRow::listed(raw, &self.project))
        else {
            change
                .removed
                .extend(self.shown.remove(id).map(|row| row.id));
            return;
        };
        if self
            .shown
            .get(id)
            .is_some_and(|shown| shown.looks_like(&row))
        {
            return;
        }
        self.shown.insert(id.to_owned(), row.clone());
        change.changed.push(row);
    }
}

fn latest(mut snapshot: Value) -> impl Iterator<Item = RawRow> {
    raw_rows(&mut snapshot["trajectories"]).into_iter()
}

fn with_id(row: RawRow) -> Option<(String, RawRow)> {
    let id = row.get("id")?.as_str()?.to_owned();
    Some((id, row))
}

#[cfg(test)]
mod tests;
