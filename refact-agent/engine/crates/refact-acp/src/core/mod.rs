//! Sessions: opening chats, prompts, approvals and questions, for either protocol version.

mod approvals;
mod asks;
mod briefing;
mod children;
mod commands;
mod compact;
mod content;
mod files;
mod goals;
mod loans;
mod memory;
mod mentions;
mod open;
mod outcome;
mod output;
mod paths;
mod questions;
mod replaced;
mod session;
mod sources;
mod tasks;
mod turns;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::stream::BoxStream;
use futures::StreamExt;
use tokio::sync::{oneshot, watch, OnceCell};
use tokio_util::sync::CancellationToken;

use crate::backend::{Backend, BackendError};
use crate::client::Client;
use crate::engine::Engine;
use crate::features::Features;
use crate::ids::SessionId;
use crate::update::{
    Block, ChangedFiles, ConfigOption, ConfigValue, Failure, SessionInfo, TurnEnd, Update,
};

use crate::components::catalog::{Catalog, SettingError};
use crate::components::seen::SeenStore;
use crate::components::sessions::Sessions;
use session::{Command, Ending, Handle, Setting};

pub use open::Cancelled;

pub use crate::components::mcp::McpServer;
pub use crate::components::sessions::{
    ArchiveFilter, ListChange, ListPage, ListQuery, RowState, SessionRow, SessionsError, Transcript,
};

/// How long the engine may take to confirm that a closed session's work stopped.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// One client's sessions.
pub struct Core {
    backend: Arc<dyn Backend>,
    client: Arc<dyn Client>,
    rows: Arc<Sessions>,
    slots: Mutex<HashMap<SessionId, Arc<Slot>>>,
    children: Children,
    projects: Mutex<HashMap<String, Arc<Project>>>,
    /// Counts the sessions that were started: with the first one Refact learns of a directory.
    started: watch::Sender<u64>,
    /// What this client has seen, unless nothing may be kept.
    seen: Option<Arc<SeenStore>>,
}

/// The place of one session, so that it is opened once however often the client asks, and never beside
/// an earlier one that still closes.
#[derive(Default)]
struct Slot {
    opening: tokio::sync::Mutex<()>,
    state: Mutex<SlotState>,
}

#[derive(Default)]
struct SlotState {
    /// The latest session. It stays here when it is closed.
    handle: Option<Handle>,
    /// Ends every opening that the client asked for before it closed the session.
    closed: CancellationToken,
}

impl Slot {
    fn handle(&self) -> Option<Handle> {
        lock(&self.state).handle.clone()
    }

    fn live(&self) -> Option<Handle> {
        self.handle().filter(|handle| !handle.is_closing())
    }

    fn close(&self, ending: Ending) -> Option<Handle> {
        let mut state = lock(&self.state);
        std::mem::take(&mut state.closed).cancel();
        let handle = state.handle.clone()?;
        handle.close(ending);
        Some(handle)
    }
}

/// What the sessions of a project share.
#[derive(Default)]
struct Project {
    catalog: OnceCell<Arc<Catalog>>,
    watched: std::sync::atomic::AtomicBool,
}

/// The child sessions announced to the client, with the session each belongs to.
#[derive(Clone, Default)]
pub(crate) struct Children(Arc<Mutex<HashMap<SessionId, SessionId>>>);

impl Children {
    fn insert(&self, child: SessionId, root: SessionId) {
        lock(&self.0).insert(child, root);
    }

    fn root(&self, child: &SessionId) -> Option<SessionId> {
        lock(&self.0).get(child).cloned()
    }

    fn forget(&self, root: &SessionId) {
        lock(&self.0).retain(|_, owner| owner != root);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// A session that is ready for its first prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct Opened {
    pub id: SessionId,
    pub project_id: String,
    pub options: Vec<ConfigOption>,
    /// Where the chat opens in Refact.
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    #[error("Refact has no such session")]
    SessionNotFound(SessionId),
    /// The request names a child agent's session, which only its parent directs.
    #[error("a child agent's session cannot be used directly")]
    ChildSession,
    #[error("{0}")]
    Invalid(String),
    /// Refact has no model to work with.
    #[error("Set up a model provider in Refact first")]
    NoModel,
    #[error("the request was cancelled")]
    Cancelled,
    /// Asking again helps.
    #[error("The chat changed while it was read")]
    Changed,
    #[error("{0}")]
    Failed(String),
}

impl From<BackendError> for CoreError {
    fn from(error: BackendError) -> Self {
        match error {
            BackendError::InvalidDirectory(message) => Self::Invalid(message),
            other => Self::Failed(other.to_string()),
        }
    }
}

impl From<SessionsError> for CoreError {
    fn from(error: SessionsError) -> Self {
        match error {
            SessionsError::Invalid(message) => Self::Invalid(message),
            SessionsError::NotFound(id) => Self::SessionNotFound(id),
            SessionsError::Refused(message) => Self::Failed(message),
            SessionsError::Changed => Self::Changed,
            SessionsError::Backend(error) => error.into(),
        }
    }
}

impl From<SettingError> for CoreError {
    fn from(error: SettingError) -> Self {
        match error {
            SettingError::Invalid(message) => Self::Invalid(message),
            SettingError::Refused(message) => Self::Failed(message),
            SettingError::Backend(error) => error.into(),
        }
    }
}

/// Called in place, so that what it sends arrives between the updates before and after it.
pub type Reply<T> = Box<dyn FnOnce(T) + Send>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptEvent {
    /// Refact has the message.
    Accepted,
    /// The message is in the conversation.
    Inserted { message_id: String },
    /// The last event. Everything that belongs to the prompt has been sent.
    Ended {
        end: TurnEnd,
        /// The record of it, for clients that have some. Without one the end is an error.
        failure: Option<Failure>,
        /// In the session's directory.
        files: ChangedFiles,
    },
}

/// Called in place, like [`Reply`].
pub type PromptEvents = Box<dyn FnMut(PromptEvent) + Send>;

/// Names a prompt of this client, to cancel it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PromptTicket(u64);

/// Where a message for the running turn went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Steered {
    /// Into the turn, at its next step.
    Injected,
    /// Nothing ran, so it started a turn.
    Started,
    /// Nothing ran, and nothing was sent.
    NoTurn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoalChange {
    Set(String),
    Pause,
    Resume,
    Clear,
}

impl Core {
    pub fn new(backend: Arc<dyn Backend>, client: Arc<dyn Client>) -> Arc<Self> {
        let state_dir = backend.state_dir();
        let seen = state_dir.map(|dir| SeenStore::new(&dir, &client.features().client_id));
        if let Some(seen) = &seen {
            tokio::spawn(seen.clone().clean_up());
        }
        Arc::new(Self {
            seen,
            rows: Arc::new(Sessions::new(backend.clone())),
            backend,
            client,
            slots: Mutex::default(),
            children: Children::default(),
            projects: Mutex::default(),
            started: watch::Sender::default(),
        })
    }

    pub fn features(&self) -> &Features {
        self.client.features()
    }

    fn handle(&self, id: &SessionId) -> Result<Handle, CoreError> {
        if self.children.root(id).is_some() {
            return Err(CoreError::ChildSession);
        }
        lock(&self.slots)
            .get(id)
            .and_then(|slot| slot.live())
            .ok_or_else(|| CoreError::SessionNotFound(id.clone()))
    }

    fn known(&self, id: &SessionId) -> Result<(), CoreError> {
        match self.children.root(id) {
            Some(_) => Err(CoreError::ChildSession),
            None => Ok(()),
        }
    }

    /// Sends the prompt once. On an error nothing was sent and `events` is not called.
    pub fn prompt(
        &self,
        id: &SessionId,
        blocks: Vec<Block>,
        skill_roots: Option<Vec<PathBuf>>,
        events: PromptEvents,
    ) -> Result<PromptTicket, CoreError> {
        let handle = self.handle(id)?;
        if content::Message::new(&blocks).is_empty() {
            return Err(CoreError::Invalid("The prompt is empty".into()));
        }
        let ticket = PromptTicket(handle.next_ticket());
        handle.send(Command::Prompt {
            ticket,
            blocks,
            skill_roots,
            events,
        });
        Ok(ticket)
    }

    /// Sends a message for the running turn, once. Nothing tells the client how that turn ends, apart
    /// from the prompt it belongs to. Without a turn the message starts one if `may_start`.
    ///
    /// The message is on its way when this returns; the future waits for Refact to take it.
    pub fn steer(
        &self,
        id: &SessionId,
        blocks: Vec<Block>,
        may_start: bool,
    ) -> impl Future<Output = Result<Steered, CoreError>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self.handle(id).and_then(|handle| {
            if content::Message::new(&blocks).is_empty() {
                return Err(CoreError::Invalid("The message is empty".into()));
            }
            handle.send(Command::Steer {
                ticket: PromptTicket(handle.next_ticket()),
                blocks,
                may_start,
                reply,
            });
            Ok(())
        });
        async move {
            sent?;
            answer.await.unwrap_or(Err(CoreError::Cancelled))
        }
    }

    /// Returns once the chat shows the change. A goal that starts work keeps its place among prompts
    /// and settings.
    pub fn change_goal(
        &self,
        id: &SessionId,
        change: GoalChange,
    ) -> impl Future<Output = Result<(), CoreError>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self.handle(id).map(|handle| {
            handle.send(Command::ChangeGoal {
                ticket: PromptTicket(handle.next_ticket()),
                change,
                reply,
            });
        });
        async move {
            sent?;
            answer.await.unwrap_or(Err(CoreError::Cancelled))
        }
    }

    /// Stops a task that the client was told of, in the session or in one of its child agents. False
    /// when it does not run.
    pub async fn stop_task(&self, id: &SessionId, task: &str) -> Result<bool, CoreError> {
        let owner = self.children.root(id).unwrap_or_else(|| id.clone());
        let (reply, answer) = oneshot::channel();
        self.handle(&owner)?.send(Command::StopTask {
            task: task.to_owned(),
            reply,
        });
        answer.await.unwrap_or(Err(CoreError::Cancelled))
    }

    pub fn cancel_prompt(&self, id: &SessionId, ticket: PromptTicket) {
        if let Ok(handle) = self.handle(id) {
            handle.send(Command::CancelPrompt(ticket));
        }
    }

    /// Stops what this client started in the session. For a child agent's session: that child.
    pub fn cancel(&self, id: &SessionId) {
        let (owner, command) = match self.children.root(id) {
            Some(root) => (root, Command::CancelChild(id.clone())),
            None => (id.clone(), Command::Cancel),
        };
        if let Ok(handle) = self.handle(&owner) {
            handle.send(command);
        }
    }

    /// Returns every option once the change is confirmed. Prompts that come after this call wait for
    /// the change, and are not sent if it fails.
    pub fn set_option(
        &self,
        id: &SessionId,
        option: &str,
        value: ConfigValue,
    ) -> impl Future<Output = Result<Vec<ConfigOption>, CoreError>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let sent = self.handle(id).map(|handle| {
            handle.send(Command::SetOption(Setting {
                ticket: handle.next_ticket(),
                option: option.to_owned(),
                value,
                reply,
                sent: false,
                again: true,
                confirmed: false,
            }));
        });
        async move {
            sent?;
            answer.await.unwrap_or(Err(CoreError::Cancelled))
        }
    }

    /// Completes once the client was told everything that this call finds waiting. That is at once
    /// for a session that is not open.
    pub fn fence(&self, id: &SessionId) -> impl Future<Output = ()> + Send + 'static {
        let owner = self.children.root(id).unwrap_or_else(|| id.clone());
        let (reply, answer) = oneshot::channel();
        if let Ok(handle) = self.handle(&owner) {
            handle.send(Command::Fence(reply));
        }
        async move {
            let _ = answer.await;
        }
    }

    /// The session's options as the client last saw them.
    pub async fn options(&self, id: &SessionId) -> Result<Vec<ConfigOption>, CoreError> {
        let (reply, answer) = oneshot::channel();
        self.handle(id)?.send(Command::Options(reply));
        answer.await.map_err(|_| CoreError::Cancelled)
    }

    /// The session takes nothing more once this is called. The future waits until nothing of it is
    /// left. Closing a session that is not open succeeds.
    pub fn close(
        &self,
        id: &SessionId,
    ) -> impl Future<Output = Result<(), CoreError>> + Send + 'static {
        let closing = self.known(id).map(|()| {
            let slot = lock(&self.slots).get(id).cloned();
            slot.and_then(|slot| slot.close(Ending::Closed))
        });
        async move {
            if let Some(handle) = closing? {
                handle.over().await;
            }
            Ok(())
        }
    }

    /// Closes the session first. A chat that nobody used goes with that, and then it is no error that
    /// there is nothing left to delete.
    pub async fn delete(&self, id: &SessionId) -> Result<(), CoreError> {
        let was_open = self.handle(id).is_ok();
        self.close(id).await?;
        let deleted = self.rows.delete(id).await;
        let is_gone = matches!(deleted, Ok(()) | Err(SessionsError::NotFound(_)));
        if let Some(seen) = self.seen.as_ref().filter(|_| is_gone) {
            seen.forget(id).await;
        }
        match deleted {
            Err(SessionsError::NotFound(_)) if was_open => Ok(()),
            deleted => Ok(deleted?),
        }
    }

    pub async fn rename(&self, id: &SessionId, title: &str) -> Result<String, CoreError> {
        self.known(id)?;
        Ok(self.rows.rename(id, title).await?)
    }

    /// Archiving closes the session first, so that nothing goes on in it unseen.
    pub async fn set_archived(&self, id: &SessionId, archived: bool) -> Result<(), CoreError> {
        self.known(id)?;
        let is_open = self.handle(id).is_ok();
        if archived {
            self.close(id).await?;
        }
        self.rows.set_archived(id, archived).await?;
        if is_open {
            let info = SessionInfo {
                archived: Some(archived),
                ..SessionInfo::default()
            };
            self.client.update(id, Update::Info(info));
        }
        Ok(())
    }

    /// Rows of the asked directory carry it as the client named it.
    pub async fn list(&self, query: ListQuery) -> Result<ListPage, CoreError> {
        let cwd = query.cwd.clone();
        let mut page = self.rows.list(query).await?;
        if let Some(cwd) = cwd {
            name_as_asked(&mut page.rows, &cwd);
        }
        Ok(page)
    }

    /// The rows of known sessions, in the asked order and without those that do not exist.
    pub async fn find_rows(&self, ids: &[SessionId]) -> Result<Vec<SessionRow>, CoreError> {
        Ok(self.rows.get(ids).await?)
    }

    /// What was said in a chat, as far as it is saved, with its row. `None` if no such chat works in
    /// `cwd`. Changes nothing and starts nothing.
    pub async fn transcript(
        &self,
        id: &SessionId,
        cwd: &Path,
        with_text: bool,
    ) -> Result<Option<(SessionRow, Transcript)>, CoreError> {
        let works_there = |row: &SessionRow| paths::is_same(&row.cwd, cwd);
        let mut found = self.rows.transcript(id, with_text, works_there).await?;
        if let Some((row, _)) = &mut found {
            cwd.clone_into(&mut row.cwd);
        }
        Ok(found)
    }

    /// Rows of the directory and its worktrees as they change. A directory that Refact does not know
    /// yet is followed from its first session on.
    pub fn watch(&self, cwd: PathBuf) -> BoxStream<'static, ListChange> {
        let watching = Watching {
            rows: self.rows.clone(),
            cwd,
            started: self.started.subscribe(),
            changes: None,
        };
        let next = |mut watching: Watching| async {
            let change = watching.next().await?;
            Some((change, watching))
        };
        futures::stream::unfold(watching, next).boxed()
    }

    /// The editor is gone. Chats that pursue a goal go on; everything else this client started
    /// stops, and what it lent is taken back.
    pub async fn disconnect(&self) {
        let slots: Vec<_> = lock(&self.slots).values().cloned().collect();
        let close = |slot: &Arc<Slot>| slot.close(Ending::Disconnected);
        let closing: Vec<_> = slots.iter().filter_map(close).collect();
        futures::future::join_all(closing.iter().map(Handle::over)).await;
    }

    async fn catalog(&self, engine: &Engine) -> Result<Arc<Catalog>, BackendError> {
        let project = self.project(engine.project_id());
        project
            .catalog
            .get_or_try_init(|| Catalog::connect(engine.clone()))
            .await
            .cloned()
    }

    fn project(&self, id: &str) -> Arc<Project> {
        lock(&self.projects)
            .entry(id.to_owned())
            .or_default()
            .clone()
    }

    /// Tells open sessions about their new titles.
    fn watch_rows(self: &Arc<Self>, project: &crate::backend::Project) {
        let shared = self.project(&project.id);
        if shared
            .watched
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let core = Arc::downgrade(self);
        let (rows, root) = (self.rows.clone(), project.root.clone());
        tokio::spawn(async move {
            match rows.watch(&root).await {
                Ok(mut changes) => {
                    while let Some(change) = changes.next().await {
                        let Some(core) = core.upgrade() else {
                            return;
                        };
                        for row in change.changed {
                            if let Ok(handle) = core.handle(&row.id) {
                                handle.send(Command::Row(Box::new(row)));
                            }
                        }
                    }
                }
                Err(error) => tracing::warn!("cannot follow the session list: {error}"),
            }
            shared
                .watched
                .store(false, std::sync::atomic::Ordering::Release);
        });
    }

    /// Opens Refact's provider setup and returns once some project has a usable model. With one
    /// already there, it opens only for a user who wants it: a login may have expired.
    pub async fn set_up_provider(&self, wanted: bool) -> Result<(), CoreError> {
        self.backend.start().await?;
        let catalogs = self.catalogs().await?;
        let usable = |catalogs: &[Arc<Catalog>]| catalogs.iter().any(|c| c.has_usable_model());
        if usable(&catalogs) && !wanted {
            return Ok(());
        }
        self.backend.show_setup().await?;
        if catalogs.is_empty() {
            return Err(CoreError::Failed(
                "Finish the setup in Refact, then start a session".into(),
            ));
        }
        let mut changes: futures::stream::SelectAll<_> = catalogs
            .iter()
            .map(|catalog| tokio_stream(catalog.watch()))
            .collect();
        while !usable(&catalogs) {
            if changes.next().await.is_none() {
                return Err(CoreError::Failed(
                    "Refact stopped before the setup was finished".into(),
                ));
            }
        }
        Ok(())
    }

    /// The catalogs in use, or those of the projects that run now.
    async fn catalogs(&self) -> Result<Vec<Arc<Catalog>>, CoreError> {
        let known: Vec<_> = lock(&self.projects)
            .values()
            .filter_map(|project| project.catalog.get().cloned())
            .collect();
        if !known.is_empty() {
            return Ok(known);
        }
        let mut catalogs = Vec::new();
        for project in self.backend.projects().await? {
            if project.awake && !project.stopped {
                let engine = Engine::new(self.backend.clone(), project.id);
                catalogs.push(self.catalog(&engine).await?);
            }
        }
        Ok(catalogs)
    }
}

fn name_as_asked(rows: &mut [SessionRow], cwd: &Path) {
    for row in rows {
        if paths::is_same(&row.cwd, cwd) {
            cwd.clone_into(&mut row.cwd);
        }
    }
}

struct Watching {
    rows: Arc<Sessions>,
    cwd: PathBuf,
    started: watch::Receiver<u64>,
    changes: Option<BoxStream<'static, ListChange>>,
}

impl Watching {
    /// `None` once the core is gone.
    async fn next(&mut self) -> Option<ListChange> {
        loop {
            if let Some(changes) = &mut self.changes {
                if let Some(mut change) = changes.next().await {
                    name_as_asked(&mut change.changed, &self.cwd);
                    return Some(change);
                }
                self.changes = None;
                self.started.changed().await.ok()?;
            }
            self.started.borrow_and_update();
            match self.rows.watch(&self.cwd).await {
                Ok(changes) => self.changes = Some(changes),
                Err(error) => {
                    tracing::warn!("cannot follow the session list: {error}");
                    self.started.changed().await.ok()?;
                }
            }
        }
    }
}

/// Every change of a watched value, starting with the current one.
fn tokio_stream(
    receiver: tokio::sync::watch::Receiver<u64>,
) -> futures::stream::BoxStream<'static, ()> {
    futures::stream::unfold(receiver, |mut receiver| async {
        receiver.changed().await.ok().map(|()| ((), receiver))
    })
    .boxed()
}

/// A request to open a session.
#[derive(Clone, Debug)]
pub struct OpenRequest {
    pub cwd: PathBuf,
    pub servers: Vec<McpServer>,
    /// How long the reply may wait for the servers. They go on starting after that, and the first
    /// prompt waits for them, up to a limit.
    pub servers_wait: Duration,
    /// Folders whose skills the chat may use while the client is connected. `None` leaves them as
    /// they are.
    pub skill_roots: Option<Vec<PathBuf>>,
}

/// For clients that do not say how long they want to wait for their servers.
pub const SERVERS_WAIT: Duration = Duration::from_secs(10);
