//! What the ACP agent needs from Refact. `refact-app` implements it over the daemon's loopback
//! HTTP API and event bus; `testing::FakeBackend` scripts it for tests.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::Stream;
use serde_json::Value;

#[async_trait]
pub trait Backend: Send + Sync + 'static {
    /// Refact's version, for `agentInfo`.
    fn version(&self) -> &str;

    /// Starts Refact if it does not run and the agent may start it. Only for what the user does on
    /// purpose, because it undoes a stop. A running daemon is never replaced.
    ///
    /// Everything else here fails while Refact does not run, except that whatever comes first may
    /// start it, once.
    async fn start(&self) -> Result<(), BackendError>;

    /// The project that owns `cwd`, opened and with a running engine. Refuses a project that the user
    /// stopped.
    async fn open_workspace(&self, cwd: &Path) -> Result<Workspace, BackendError>;

    /// Keeps Refact's records below `root` out of Git's sight, for an editor that undoes whatever Git
    /// says has changed. A failure only goes to the log.
    async fn hide_records(&self, _root: &Path) {}

    /// Like [`Backend::open_workspace`] for a directory Refact already knows. Registers nothing.
    async fn find_workspace(&self, cwd: &Path) -> Result<Option<Workspace>, BackendError>;

    /// Every project the daemon knows. Wakes none of them.
    async fn projects(&self) -> Result<Vec<Project>, BackendError>;

    /// Loads an existing chat into the project's engine. An unknown chat is
    /// [`BackendError::ChatNotFound`]; it is never created.
    async fn open_chat(&self, project_id: &str, chat_id: &str) -> Result<OpenedChat, BackendError>;

    /// One request to the project's engine. Sent at most once, whatever happens to the answer.
    async fn call(&self, project_id: &str, call: EngineCall) -> Result<EngineReply, BackendError>;

    /// A request answered by an event stream (`.../subscribe`), one JSON value per event. Dropping
    /// the stream ends it on the engine's side too.
    async fn open_stream(
        &self,
        project_id: &str,
        call: EngineCall,
    ) -> Result<BoxStream<'static, Result<Value, BackendError>>, BackendError>;

    /// Follows one topic of the project's event bus until dropped. Reconnects by itself.
    fn subscribe(&self, project_id: &str, topic: Topic) -> Subscription;

    /// Where the chat opens in Refact's own UI. Carries no credentials.
    fn chat_url(&self, project_id: &str, chat_id: &str) -> Option<String>;

    /// Opens Refact's provider setup for the user, who may have to finish it in a browser.
    async fn show_setup(&self) -> Result<(), BackendError>;

    /// Where the agent may keep small files between its runs. It notes there what each editor has
    /// seen of its chats: ids, sizes and digests, no content. Without it, an editor that comes back
    /// does not hear what it missed.
    fn state_dir(&self) -> Option<PathBuf> {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub root: PathBuf,
    pub name: String,
    /// The user stopped it in Refact.
    pub stopped: bool,
    /// Its engine is running.
    pub awake: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub project: Project,
    /// The directory the client asked for, canonical.
    pub cwd: PathBuf,
    /// The Refact worktree that contains `cwd`. A chat for this workspace must be attached to it
    /// before its first message, or it would edit the project's main checkout.
    pub worktree: Option<Worktree>,
}

impl Workspace {
    /// Where the tools of a chat for this workspace have to work.
    pub fn root(&self) -> &Path {
        match &self.worktree {
            Some(worktree) => &worktree.root,
            None => &self.project.root,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub id: String,
    pub root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedChat {
    pub settings_revision: Option<String>,
    pub incarnation: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

/// A request below the project's `/v1`, such as `/chats/abc/commands`. `Debug` leaves out the body:
/// it can hold credentials that the client lends.
#[derive(Clone, PartialEq)]
pub struct EngineCall {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Option<Value>,
    /// The backend's default when absent.
    pub timeout: Option<Duration>,
}

impl std::fmt::Debug for EngineCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineCall")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("query", &self.query)
            .finish_non_exhaustive()
    }
}

impl EngineCall {
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        Self {
            method,
            path: path.into(),
            query: Vec::new(),
            body: None,
            timeout: None,
        }
    }

    pub fn get(path: impl Into<String>) -> Self {
        Self::new(Method::Get, path)
    }

    pub fn post(path: impl Into<String>, body: Value) -> Self {
        Self::new(Method::Post, path).body(body)
    }

    pub fn delete(path: impl Into<String>) -> Self {
        Self::new(Method::Delete, path)
    }

    pub fn body(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    pub fn query(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.push((name.into(), value.into()));
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// The engine's answer, whatever its status.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineReply {
    pub status: u16,
    /// `Null` for an empty body, a string for one that is not JSON.
    pub body: Value,
}

impl EngineReply {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The engine's own description of a failure, for people.
    pub fn error_text(&self) -> String {
        ["error", "message", "detail", "reason", "code"]
            .iter()
            .find_map(|key| self.body.get(key).and_then(Value::as_str))
            .or_else(|| self.body.as_str())
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Refact's engine answered with status {}", self.status))
    }
}

/// Messages are shown to the user as they are: no tokens, URLs with credentials or stack traces.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    /// The daemon cannot be reached or started.
    #[error("{0}")]
    Unavailable(String),
    /// The running Refact lacks something editor sessions need.
    #[error("{0}")]
    Incompatible(String),
    #[error("{0}")]
    ProjectStopped(String),
    #[error("{0}")]
    InvalidDirectory(String),
    #[error("Refact has no chat {0}")]
    ChatNotFound(String),
    /// The request never reached the engine, so nothing happened.
    #[error("{0}")]
    NotSent(String),
    /// The request may have taken effect. Never repeat it; look at the state instead.
    #[error("{0}")]
    OutcomeUnknown(String),
}

/// An event-bus topic within a project, such as `chat.thread` with a chat id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Topic {
    pub name: String,
    pub chat_id: Option<String>,
    pub resource_id: Option<String>,
    pub variant: Option<String>,
}

impl Topic {
    pub fn project(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            chat_id: None,
            resource_id: None,
            variant: None,
        }
    }

    pub fn chat(name: impl Into<String>, chat_id: impl Into<String>) -> Self {
        Self {
            chat_id: Some(chat_id.into()),
            ..Self::project(name)
        }
    }

    pub fn resource(name: impl Into<String>, resource_id: impl Into<String>) -> Self {
        Self {
            resource_id: Some(resource_id.into()),
            ..Self::project(name)
        }
    }

    pub fn variant(mut self, variant: impl Into<String>) -> Self {
        self.variant = Some(variant.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    /// The whole state. Replaces everything known so far.
    Snapshot(Value),
    /// The next change, with none missing in between.
    Delta(Value),
    /// Changes were lost. What is known may be old until the next `Snapshot`. Never read this as
    /// idle or finished.
    Stale(String),
    /// The last frame.
    Closed(Closed),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Closed {
    /// The engine has no such chat or resource loaded. For a chat: `open_chat`, then subscribe again.
    NotFound,
    /// The topic is refused, or the daemon is gone for good.
    Ended(String),
}

/// Frames of one topic. Dropping it ends the subscription.
pub struct Subscription {
    frames: BoxStream<'static, Frame>,
}

impl Subscription {
    pub fn new(frames: impl Stream<Item = Frame> + Send + 'static) -> Self {
        Self {
            frames: Box::pin(frames),
        }
    }
}

impl Stream for Subscription {
    type Item = Frame;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Frame>> {
        self.frames.as_mut().poll_next(cx)
    }
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Subscription")
    }
}
