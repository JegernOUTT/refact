//! A scripted Refact for tests: it answers with what the test routed and records every call.

pub mod engine;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::backend::{
    Backend, BackendError, Closed, EngineCall, EngineReply, Frame, Method, OpenedChat, Project,
    Subscription, Topic, Workspace,
};

pub const PROJECT: &str = "a5ef23b532caf0f6c1d2e3f4a5b6c7d8a5ef23b532caf0f6c1d2e3f4a5b6c7d8";
const WAIT: Duration = Duration::from_secs(5);

type Handler = Arc<dyn Fn(&EngineCall) -> Result<EngineReply, BackendError> + Send + Sync>;
type Condition = Box<dyn Fn(&EngineCall) -> bool + Send + Sync>;
type EventStream = BoxStream<'static, Result<Value, BackendError>>;
type StreamHandler = Arc<dyn Fn(&EngineCall) -> Result<EventStream, BackendError> + Send + Sync>;

pub struct FakeBackend {
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    workspaces: Vec<Workspace>,
    chats: BTreeMap<String, OpenedChat>,
    routes: Vec<(Method, String, Handler)>,
    streams: Vec<(Method, String, StreamHandler)>,
    holds: Vec<(Method, String, Condition, CancellationToken)>,
    calls: Vec<EngineCall>,
    topics: HashMap<Topic, FakeTopic>,
    setups_shown: usize,
    hidden_records: Vec<PathBuf>,
    any_directory: bool,
    outage: Option<Outage>,
    start: Option<Start>,
    starts: usize,
    state_dir: Option<PathBuf>,
}

/// What happens when Refact is started.
#[derive(Clone, Debug)]
pub enum Start {
    AtOnce,
    /// It takes until the token is cancelled.
    When(CancellationToken),
    Fails(&'static str),
}

impl State {
    /// The engine shows a process only to whoever names the chat that it belongs to.
    fn refusal(&self, topic: &Topic) -> Option<Closed> {
        if topic.name != "exec.process" {
            return None;
        }
        let started = self.topics.iter().filter(|(_, entry)| entry.last.is_some());
        let mut keys = started
            .map(|(known, _)| known)
            .filter(|known| known.name == topic.name && known.resource_id == topic.resource_id)
            .peekable();
        if keys.peek().is_none() {
            return Some(Closed::NotFound);
        }
        let is_known = keys.any(|known| known == topic);
        (!is_known).then(|| Closed::Ended("Refact refused exec.process: unauthorized".into()))
    }
}

/// Why Refact does not answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outage {
    NotRunning,
    /// The user stopped the project.
    ProjectStopped,
}

impl Outage {
    /// The answer to a request.
    fn error(self) -> BackendError {
        match self {
            Self::NotRunning => BackendError::NotSent("Refact is not running".into()),
            Self::ProjectStopped => {
                BackendError::ProjectStopped("You stopped the project. Open it again.".into())
            }
        }
    }

    /// What the followers of a topic learn. Only a chat ends with its project: the project's own
    /// topics go on once the user opens it again.
    fn frames(self, topic: &Topic) -> Vec<Frame> {
        let mut frames = vec![Frame::Stale("Refact's engine is not available".into())];
        if self == Self::ProjectStopped && topic.chat_id.is_some() {
            let reason = self.error().to_string();
            frames.push(Frame::Closed(Closed::Ended(reason)));
        }
        frames
    }
}

#[derive(Default)]
struct FakeTopic {
    last: Option<Frame>,
    subscribers: Vec<Subscriber>,
}

/// Gets what the bus client would pass on: after a loss nothing but a snapshot or the end.
struct Subscriber {
    frames: mpsc::UnboundedSender<Frame>,
    stale: bool,
}

impl Subscriber {
    fn is_open(&self) -> bool {
        !self.frames.is_closed()
    }

    fn send(&mut self, frame: &Frame) {
        match frame {
            Frame::Delta(_) | Frame::Stale(_) if self.stale => return,
            Frame::Stale(_) => self.stale = true,
            Frame::Snapshot(_) => self.stale = false,
            Frame::Delta(_) | Frame::Closed(_) => {}
        }
        let _ = self.frames.send(frame.clone());
    }
}

impl FakeTopic {
    fn send(&mut self, frame: &Frame) {
        self.subscribers.retain(Subscriber::is_open);
        for subscriber in &mut self.subscribers {
            subscriber.send(frame);
        }
        if matches!(frame, Frame::Closed(_)) {
            self.subscribers.clear();
        }
    }
}

/// An empty folder, removed in the end.
pub struct TempFolder(pub PathBuf);

impl TempFolder {
    pub fn new() -> Self {
        let name = format!("refact-acp-{}", uuid::Uuid::new_v4());
        let folder = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&folder).expect("a temporary folder");
        Self(folder)
    }
}

impl Default for TempFolder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn reply(status: u16, body: Value) -> Result<EngineReply, BackendError> {
    Ok(EngineReply {
        status,
        body,
    })
}

/// The workspace of a project at `root`, asked for by its root.
pub fn workspace(project_id: &str, root: impl Into<PathBuf>) -> Workspace {
    let root = root.into();
    Workspace {
        project: Project {
            id: project_id.to_owned(),
            name: root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            root: root.clone(),
            stopped: false,
            awake: true,
        },
        cwd: root,
        worktree: None,
    }
}

/// Directories of tests need not exist.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

/// `*` in a pattern stands for one path segment.
fn matches(pattern: &str, path: &str) -> bool {
    let (mut pattern, mut path) = (pattern.split('/'), path.split('/'));
    loop {
        match (pattern.next(), path.next()) {
            (None, None) => return true,
            (Some(expected), Some(actual)) if expected == "*" || expected == actual => {}
            _ => return false,
        }
    }
}

impl FakeBackend {
    /// One project, [`PROJECT`], at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Arc<Self> {
        let backend = Self {
            state: Mutex::default(),
            changed: Notify::new(),
        };
        backend.add_workspace(workspace(PROJECT, root));
        Arc::new(backend)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn add_workspace(&self, workspace: Workspace) {
        self.state().workspaces.push(workspace);
    }

    /// Makes a project of every existing directory that a session is opened in.
    pub fn open_any_directory(&self) {
        self.state().any_directory = true;
    }

    fn roots(&self) -> Vec<PathBuf> {
        let state = self.state();
        let workspaces = state.workspaces.iter();
        workspaces.map(|known| known.project.root.clone()).collect()
    }

    fn open_root(&self, root: &Path) {
        let mut state = self.state();
        if !state.workspaces.iter().any(|known| known.cwd == root) {
            // The same in every run.
            let id = Sha256::digest(root.to_string_lossy().as_bytes());
            let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
            state.workspaces.push(workspace(&id, root));
        }
    }

    /// Lets the agent keep files there.
    pub fn keep_state_in(&self, folder: &Path) {
        self.state().state_dir = Some(folder.to_owned());
    }

    /// Makes `open_chat` find the chat.
    pub fn add_chat(&self, chat_id: &str, settings_revision: Option<&str>) {
        self.state().chats.insert(
            chat_id.to_owned(),
            OpenedChat {
                settings_revision: settings_revision.map(str::to_owned),
                incarnation: Some("1".into()),
            },
        );
    }

    /// Answers matching calls. A later route wins over an earlier one.
    pub fn route(
        &self,
        method: Method,
        pattern: &str,
        handler: impl Fn(&EngineCall) -> Result<EngineReply, BackendError> + Send + Sync + 'static,
    ) {
        self.state()
            .routes
            .push((method, pattern.to_owned(), Arc::new(handler)));
    }

    pub fn route_stream(
        &self,
        method: Method,
        pattern: &str,
        handler: impl Fn(&EngineCall) -> Result<EventStream, BackendError> + Send + Sync + 'static,
    ) {
        self.state()
            .streams
            .push((method, pattern.to_owned(), Arc::new(handler)));
    }

    /// Matching calls get their answer, and take effect, when the token is cancelled.
    pub fn hold(&self, method: Method, pattern: &str) -> CancellationToken {
        self.hold_if(method, pattern, |_| true)
    }

    /// Holds only the calls for which `condition` is true.
    pub fn hold_if(
        &self,
        method: Method,
        pattern: &str,
        condition: impl Fn(&EngineCall) -> bool + Send + Sync + 'static,
    ) -> CancellationToken {
        let released = CancellationToken::new();
        self.state().holds.push((
            method,
            pattern.to_owned(),
            Box::new(condition),
            released.clone(),
        ));
        released
    }

    pub fn calls(&self) -> Vec<EngineCall> {
        self.state().calls.clone()
    }

    pub fn calls_to(&self, method: Method, pattern: &str) -> Vec<EngineCall> {
        self.state()
            .calls
            .iter()
            .filter(|call| call.method == method && matches(pattern, &call.path))
            .cloned()
            .collect()
    }

    /// The `index`-th matching call, waiting for it if needed.
    pub async fn wait_for_call(&self, method: Method, pattern: &str, index: usize) -> EngineCall {
        self.wait(&format!("call {index} to {method:?} {pattern}"), || {
            self.calls_to(method, pattern).into_iter().nth(index)
        })
        .await
    }

    /// Sends a frame to the topic's subscribers. Later subscribers get the last snapshot first.
    pub fn publish(&self, topic: Topic, frame: Frame) {
        let mut state = self.state();
        let entry = state.topics.entry(topic).or_default();
        entry.send(&frame);
        match &frame {
            Frame::Snapshot(_) => entry.last = Some(frame),
            Frame::Closed(_) => entry.last = None,
            Frame::Delta(_) | Frame::Stale(_) => {}
        }
    }

    /// Sends a change. Later subscribers start with `now`, the state that includes it.
    pub fn publish_change(&self, topic: Topic, change: Value, now: Value) {
        let mut state = self.state();
        let entry = state.topics.entry(topic).or_default();
        entry.send(&Frame::Delta(change));
        entry.last = Some(Frame::Snapshot(now));
    }

    /// Nothing answers any more, until [`FakeBackend::bring_back`].
    pub fn take_down(&self, outage: Outage) {
        let mut state = self.state();
        state.outage = Some(outage);
        for (topic, entry) in &mut state.topics {
            for frame in outage.frames(topic) {
                entry.send(&frame);
            }
        }
    }

    /// The engine wakes when it is needed. Until then nobody hears from it.
    pub fn bring_back(&self) {
        self.state().outage = None;
    }

    /// Lets the agent start Refact when it does not run, as without `--no-start`.
    pub fn allow_start(&self, start: Start) {
        self.state().start = Some(start);
    }

    /// How often the agent has started it.
    pub fn starts(&self) -> usize {
        self.state().starts
    }

    fn check(&self) -> Result<(), BackendError> {
        self.state()
            .outage
            .map_or(Ok(()), |outage| Err(outage.error()))
    }

    /// The same for opening something.
    fn check_open(&self) -> Result<(), BackendError> {
        self.check().map_err(|error| match error {
            BackendError::NotSent(reason) => BackendError::Unavailable(reason),
            other => other,
        })
    }

    /// What the daemon knows, also of a project that the user stopped.
    fn known(&self) -> Result<Vec<Workspace>, BackendError> {
        let state = self.state();
        if state.outage == Some(Outage::NotRunning) {
            return Err(BackendError::Unavailable("Refact is not running".into()));
        }
        let mut known = state.workspaces.clone();
        if state.outage == Some(Outage::ProjectStopped) {
            for workspace in &mut known {
                workspace.project.stopped = true;
                workspace.project.awake = false;
            }
        }
        Ok(known)
    }

    pub fn remove_chat(&self, chat_id: &str) {
        self.state().chats.remove(chat_id);
    }

    pub fn setups_shown(&self) -> usize {
        self.state().setups_shown
    }

    pub fn hidden_records(&self) -> Vec<PathBuf> {
        self.state().hidden_records.clone()
    }

    pub fn subscribers(&self, topic: &Topic) -> usize {
        self.state().topics.get(topic).map_or(0, |entry| {
            let subscribers = entry.subscribers.iter();
            subscribers
                .filter(|subscriber| subscriber.is_open())
                .count()
        })
    }

    pub async fn wait_for_subscriber(&self, topic: &Topic) {
        self.wait(&format!("a subscriber of {topic:?}"), || {
            (self.subscribers(topic) > 0).then_some(())
        })
        .await
    }

    async fn wait<T>(&self, what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
        let found = tokio::time::timeout(WAIT, async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if let Some(value) = ready() {
                    return value;
                }
                changed.await;
            }
        })
        .await;
        found.unwrap_or_else(|_| panic!("timed out waiting for {what}; calls: {:#?}", self.calls()))
    }
}

#[async_trait]
impl Backend for FakeBackend {
    fn version(&self) -> &str {
        "0.0.0-test"
    }

    async fn start(&self) -> Result<(), BackendError> {
        let start = {
            let mut state = self.state();
            match state.start.clone() {
                Some(start) if state.outage == Some(Outage::NotRunning) => {
                    state.starts += 1;
                    start
                }
                _ => return Ok(()),
            }
        };
        match start {
            Start::AtOnce => {}
            Start::When(runs) => runs.cancelled().await,
            Start::Fails(reason) => return Err(BackendError::Unavailable(reason.into())),
        }
        self.bring_back();
        Ok(())
    }

    async fn open_workspace(&self, cwd: &Path) -> Result<Workspace, BackendError> {
        self.check_open()?;
        let cwd = canonical(cwd);
        let cwd = cwd.as_path();
        let any_directory = self.state().any_directory;
        if any_directory && cwd.is_dir() {
            self.open_root(cwd);
        }
        match self.find_workspace(cwd).await? {
            Some(found) if found.project.stopped => Err(BackendError::ProjectStopped(
                "the project is stopped".into(),
            )),
            Some(found) => Ok(found),
            None => Err(BackendError::InvalidDirectory(format!(
                "no project at {}",
                cwd.display()
            ))),
        }
    }

    async fn hide_records(&self, root: &Path) {
        self.state().hidden_records.push(root.to_owned());
    }

    async fn find_workspace(&self, cwd: &Path) -> Result<Option<Workspace>, BackendError> {
        let cwd = canonical(cwd);
        let mut known = self.known()?.into_iter();
        Ok(known.find(|workspace| workspace.cwd == cwd))
    }

    async fn projects(&self) -> Result<Vec<Project>, BackendError> {
        let mut projects: Vec<Project> = Vec::new();
        for workspace in self.known()? {
            if !projects
                .iter()
                .any(|known| known.id == workspace.project.id)
            {
                projects.push(workspace.project);
            }
        }
        Ok(projects)
    }

    async fn open_chat(
        &self,
        _project_id: &str,
        chat_id: &str,
    ) -> Result<OpenedChat, BackendError> {
        self.check_open()?;
        self.state()
            .chats
            .get(chat_id)
            .cloned()
            .ok_or_else(|| BackendError::ChatNotFound(chat_id.to_owned()))
    }

    async fn call(&self, _project_id: &str, call: EngineCall) -> Result<EngineReply, BackendError> {
        // Nobody receives it.
        self.check()?;
        let hold = {
            let mut state = self.state();
            state.calls.push(call.clone());
            let mut holds = state.holds.iter().rev();
            holds
                .find(|(method, pattern, condition, _)| {
                    *method == call.method && matches(pattern, &call.path) && condition(&call)
                })
                .map(|(.., released)| released.clone())
        };
        self.changed.notify_waiters();
        if let Some(released) = hold {
            released.cancelled().await;
        }
        self.check()?;
        let handler = {
            let state = self.state();
            state
                .routes
                .iter()
                .rev()
                .find(|(method, pattern, _)| *method == call.method && matches(pattern, &call.path))
                .map(|(_, _, handler)| handler.clone())
        };
        match handler {
            Some(handler) => handler(&call),
            None => reply(404, json!({"error": format!("no route for {}", call.path)})),
        }
    }

    async fn open_stream(
        &self,
        _project_id: &str,
        call: EngineCall,
    ) -> Result<EventStream, BackendError> {
        let handler = {
            let mut state = self.state();
            state.calls.push(call.clone());
            state
                .streams
                .iter()
                .rev()
                .find(|(method, pattern, _)| *method == call.method && matches(pattern, &call.path))
                .map(|(_, _, handler)| handler.clone())
        };
        self.changed.notify_waiters();
        match handler {
            Some(handler) => handler(&call),
            None => Err(BackendError::NotSent(format!("no stream at {}", call.path))),
        }
    }

    fn subscribe(&self, _project_id: &str, topic: Topic) -> Subscription {
        let (sender, receiver) = mpsc::unbounded_channel();
        {
            let mut state = self.state();
            let mut subscriber = Subscriber {
                frames: sender,
                stale: false,
            };
            let first = match (state.outage, state.refusal(&topic)) {
                (Some(outage), _) => outage.frames(&topic),
                (None, Some(reason)) => vec![Frame::Closed(reason)],
                (None, None) => {
                    let known = state.topics.get(&topic);
                    known
                        .and_then(|entry| entry.last.clone())
                        .into_iter()
                        .collect()
                }
            };
            for frame in &first {
                subscriber.send(frame);
            }
            if !matches!(first.last(), Some(Frame::Closed(_))) {
                let entry = state.topics.entry(topic).or_default();
                entry.subscribers.push(subscriber);
            }
        }
        self.changed.notify_waiters();
        Subscription::new(futures::stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|frame| (frame, receiver))
        }))
    }

    fn chat_url(&self, project_id: &str, chat_id: &str) -> Option<String> {
        Some(format!("http://127.0.0.1:1/p/{project_id}/?chat={chat_id}"))
    }

    fn state_dir(&self) -> Option<PathBuf> {
        self.state().state_dir.clone()
    }

    async fn show_setup(&self) -> Result<(), BackendError> {
        self.state().setups_shown += 1;
        self.changed.notify_waiters();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;

    #[tokio::test]
    async fn the_fake_answers_routes_and_replays_the_last_snapshot() {
        let backend = FakeBackend::new("/work/demo");
        backend.route(Method::Post, "/chats/*/commands", |call| {
            reply(202, json!({"path": call.path}))
        });
        let answer = backend
            .call(PROJECT, EngineCall::post("/chats/a/commands", json!({})))
            .await
            .unwrap();
        assert_eq!(answer.body["path"], "/chats/a/commands");
        let missing = backend
            .call(PROJECT, EngineCall::get("/chats/a/b/commands"))
            .await
            .unwrap();
        assert_eq!(missing.status, 404);
        assert_eq!(backend.calls_to(Method::Post, "/chats/*/commands").len(), 1);

        let topic = Topic::chat("chat.thread", "a");
        backend.publish(topic.clone(), Frame::Snapshot(json!(1)));
        backend.publish(topic.clone(), Frame::Delta(json!(2)));
        let mut late = backend.subscribe(PROJECT, topic.clone());
        backend.publish(topic.clone(), Frame::Delta(json!(3)));
        assert_eq!(late.next().await, Some(Frame::Snapshot(json!(1))));
        assert_eq!(late.next().await, Some(Frame::Delta(json!(3))));
        drop(late);
        assert_eq!(backend.subscribers(&topic), 0);
    }

    #[tokio::test]
    async fn a_process_is_shown_only_in_the_name_of_its_chat() {
        let backend = FakeBackend::new("/work/demo");
        let output = |chat: Option<&str>, process: &str| Topic {
            chat_id: chat.map(str::to_owned),
            ..Topic::resource("exec.process", process).variant("transcript")
        };
        backend.publish(output(Some("a"), "p1"), Frame::Snapshot(json!(1)));
        for (topic, answer) in [
            (output(Some("a"), "p1"), "snapshot"),
            (output(None, "p1"), "refused"),
            (output(Some("b"), "p1"), "refused"),
            (output(Some("a"), "p2"), "not found"),
        ] {
            let first = backend.subscribe(PROJECT, topic.clone()).next().await;
            let got = match first.unwrap() {
                Frame::Snapshot(_) => "snapshot",
                Frame::Closed(Closed::Ended(_)) => "refused",
                Frame::Closed(Closed::NotFound) => "not found",
                other => panic!("{other:?}"),
            };
            assert_eq!(got, answer, "{topic:?}");
        }
    }

    #[tokio::test]
    async fn after_a_loss_subscribers_hear_only_of_a_new_snapshot_or_the_end() {
        let backend = FakeBackend::new("/work/demo");
        let (chat, list) = (
            Topic::chat("chat.thread", "a"),
            Topic::project("history.list"),
        );
        for topic in [&chat, &list] {
            backend.publish(topic.clone(), Frame::Snapshot(json!(1)));
        }
        let mut chats = backend.subscribe(PROJECT, chat.clone());
        let mut lists = backend.subscribe(PROJECT, list.clone());
        for frame in [&mut chats, &mut lists] {
            assert_eq!(frame.next().await, Some(Frame::Snapshot(json!(1))));
        }
        for _ in 0..2 {
            backend.publish(chat.clone(), Frame::Stale("a gap".into()));
        }
        backend.publish_change(chat.clone(), json!(2), json!(3));
        backend.take_down(Outage::ProjectStopped);
        assert!(matches!(chats.next().await, Some(Frame::Stale(_))));
        let ended = chats.next().await;
        assert!(
            matches!(ended, Some(Frame::Closed(Closed::Ended(_)))),
            "{ended:?}"
        );
        assert!(matches!(lists.next().await, Some(Frame::Stale(_))));
        assert!(backend.open_chat(PROJECT, "a").await.is_err());

        backend.bring_back();
        let mut again = backend.subscribe(PROJECT, chat);
        assert_eq!(again.next().await, Some(Frame::Snapshot(json!(3))));
        backend.publish(list, Frame::Snapshot(json!(4)));
        assert_eq!(lists.next().await, Some(Frame::Snapshot(json!(4))));
    }
}
