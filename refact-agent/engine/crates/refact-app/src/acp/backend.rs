//! Refact as the ACP agent sees it: the user's daemon, over loopback HTTP and the event bus.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use parking_lot::Mutex;
use refact_acp::backend::{
    Backend, BackendError, EngineCall, EngineReply, Frame, Method, OpenedChat, Project,
    Subscription, Topic, Workspace, Worktree,
};
use refact_acp::components::mcp::AirCli;
use refact_lsp::files_correction::canonicalize_normalized_path;
use refact_runtime_api::event_bus::{Interest, Scope, Topic as BusTopic};
use reqwest::header::ACCEPT;
use reqwest::{RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use super::records;
use super::workspace::{self, KnownProject, Target};
use crate::daemon::bus_client::{BusClient, Endpoint};
use crate::daemon::chat_client::{self, daemon_base_url};
use crate::daemon::client::{self, AttachError};
use crate::daemon::state::DaemonInfo;

/// Longer than the daemon itself waits for an engine to wake up.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const OPEN_CHAT_TIMEOUT: Duration = Duration::from_secs(60);
/// The daemon waits this long for a new engine.
const ENGINE_START_TIMEOUT: Duration = Duration::from_secs(125);
const FEED_RETRY: Duration = Duration::from_secs(1);
const BROWSER_START: Duration = Duration::from_secs(3);
/// What the daemon answers, before it does anything else, for a project that the user stopped.
const STOPPED: &str = "project explicitly stopped";
const REQUIRED_FEATURE: &str = "prompt_outcome";
const LOST: &str = "The connection to Refact was lost";

type OpenBrowser = Box<dyn Fn(String) -> BoxFuture<'static, std::io::Result<()>> + Send + Sync>;

pub struct DaemonBackend {
    may_start: bool,
    http: reqwest::Client,
    attaching: tokio::sync::Mutex<()>,
    /// A daemon was reached before. When it is gone, the user may have stopped it.
    attached: AtomicBool,
    base_url: Mutex<Option<String>>,
    /// The project of the newest session.
    recent_project: Mutex<Option<String>>,
    /// The engine process of each project that passed the check.
    checked_engines: Mutex<HashMap<String, EngineProcess>>,
    buses: Mutex<HashMap<String, BusClient>>,
    open_browser: OpenBrowser,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EngineProcess {
    daemon: Option<String>,
    pid: u64,
}

#[derive(Debug, Deserialize)]
struct Worker {
    project_id: String,
    state: Value,
    #[serde(default)]
    pid: Option<u64>,
}

impl Worker {
    fn is(&self, state: &str) -> bool {
        self.state == state
    }
}

struct Listing {
    projects: Vec<KnownProject>,
    workers: Vec<Worker>,
}

impl Listing {
    fn worker(&self, project_id: &str) -> Option<&Worker> {
        self.workers
            .iter()
            .find(|worker| worker.project_id == project_id)
    }

    fn describe(&self, project: &KnownProject) -> Project {
        Project {
            id: project.id.clone(),
            name: project_name(&project.root),
            root: project.root.clone(),
            stopped: project.automation_suspended,
            awake: self
                .worker(&project.id)
                .is_some_and(|worker| worker.is("ready")),
        }
    }
}

fn project_name(root: &Path) -> String {
    root.file_name()
        .unwrap_or(root.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn encoded(segment: &str) -> String {
    const RESERVED: &percent_encoding::AsciiSet =
        &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_');
    percent_encoding::utf8_percent_encode(segment, RESERVED).to_string()
}

fn unavailable(message: impl Into<String>) -> BackendError {
    BackendError::Unavailable(message.into())
}

fn stopped(project: &str) -> BackendError {
    BackendError::ProjectStopped(format!(
        "You stopped the project {project} in Refact. Open it there to work on it again."
    ))
}

fn too_old(running: &str) -> BackendError {
    let mine = refact_lsp::version::VERSION;
    BackendError::Incompatible(if client::version_is_older(running, mine) {
        format!("Refact {running} is running, which is too old for editor sessions. Restart Refact to use version {mine}.")
    } else {
        format!("Refact {running} is running, which does not support editor sessions. Update Refact and restart it.")
    })
}

/// `reply` is the answer to `GET /acp`.
fn check_engine_reply(reply: &EngineReply, running: &str) -> Result<(), BackendError> {
    // Without the route the engine answers in plain text.
    if reply.status == 404 && !reply.body.is_object() {
        return Err(too_old(running));
    }
    if !reply.is_success() {
        return Err(unavailable(reply.error_text()));
    }
    let has_required = reply.body["features"]
        .as_array()
        .is_some_and(|features| features.iter().any(|feature| feature == REQUIRED_FEATURE));
    if has_required {
        Ok(())
    } else {
        Err(too_old(running))
    }
}

/// Reads are not actions, so an unknown outcome is no more than a missing answer.
fn without_effect(error: BackendError) -> BackendError {
    match error {
        BackendError::NotSent(message) | BackendError::OutcomeUnknown(message) => {
            unavailable(message)
        }
        other => other,
    }
}

fn unknown(method: Method, reason: &str) -> BackendError {
    BackendError::OutcomeUnknown(match method {
        Method::Get => reason.to_owned(),
        _ => format!("{reason}. The request may have taken effect."),
    })
}

async fn discover() -> Result<DaemonInfo, BackendError> {
    match client::read_daemon_json().await {
        Ok(Some(info)) => Ok(info),
        Ok(None) => Err(BackendError::NotSent("Refact is not running".into())),
        Err(error) => {
            tracing::warn!(%error, "the daemon's address is unreadable");
            Err(BackendError::NotSent(
                "Refact's address file cannot be read".into(),
            ))
        }
    }
}

fn is_same_daemon(a: &DaemonInfo, b: &DaemonInfo) -> bool {
    (a.pid, a.port, &a.auth_token, &a.launch_nonce)
        == (b.pid, b.port, &b.auth_token, &b.launch_nonce)
}

impl DaemonBackend {
    pub fn new(may_start: bool) -> Self {
        Self {
            may_start,
            http: reqwest::Client::builder()
                .connect_timeout(client::CONTROL_CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .retry(reqwest::retry::never())
                // A kept connection may close under a request, which leaves its outcome unknown.
                .pool_max_idle_per_host(0)
                .build()
                .expect("a client without TLS files or proxies builds"),
            attaching: tokio::sync::Mutex::default(),
            attached: AtomicBool::new(false),
            base_url: Mutex::default(),
            recent_project: Mutex::default(),
            checked_engines: Mutex::default(),
            buses: Mutex::default(),
            open_browser: Box::new(|url| open_in_browser(url).boxed()),
        }
    }

    async fn attach(&self, start: bool) -> Result<DaemonInfo, BackendError> {
        let _one = self.attaching.lock().await;
        let was_running = self.attached.load(Ordering::Relaxed);
        let info = client::attach_or_start_daemon(start && self.may_start, was_running)
            .await
            .map_err(|error| match error {
                AttachError::NotRunning => unavailable(
                    "Refact is not running. Start it with `refact --background` and try again.",
                ),
                AttachError::TooOld {
                    version,
                } => too_old(&version),
                AttachError::Unhealthy(reason) => {
                    tracing::warn!(reason, "the running daemon does not answer");
                    unavailable("Refact is running but does not answer. Restart it and try again.")
                }
                AttachError::StartFailed(reason) => {
                    unavailable(format!("Refact could not be started: {reason}"))
                }
            })?;
        if !self.attached.swap(true, Ordering::Relaxed) {
            tracing::info!(pid = info.pid, version = %info.version, "attached to the daemon");
        }
        self.remember_address(&info);
        Ok(info)
    }

    /// For what may happen by itself. It starts a daemon at most once, for whoever opens the history
    /// right after starting the editor. Later it would undo a stop by the user.
    async fn attach_once(&self) -> Result<DaemonInfo, BackendError> {
        self.attach(!self.attached.load(Ordering::Relaxed)).await
    }

    fn remember_address(&self, info: &DaemonInfo) {
        *self.base_url.lock() = Some(daemon_base_url(info));
    }

    /// Sends one request. A second attempt is made only when the first one cannot have reached an
    /// engine and the daemon has moved since: nobody listened, or it refused the old token.
    async fn send(
        &self,
        method: Method,
        build: impl Fn(&DaemonInfo) -> RequestBuilder,
    ) -> Result<Response, BackendError> {
        let mut info = discover().await?;
        let mut moved = false;
        loop {
            self.remember_address(&info);
            let sent = build(&info).send().await;
            let failure = match sent {
                Ok(response) if response.status() == 401 && !moved => Ok(response),
                Ok(response) => return Ok(response),
                Err(error) if error.is_connect() => {
                    Err(BackendError::NotSent("Refact is not running".into()))
                }
                Err(error) if error.is_timeout() => {
                    return Err(unknown(method, "Refact did not answer in time"))
                }
                Err(error) => {
                    tracing::debug!(error = %error.without_url(), "a request failed");
                    return Err(unknown(method, LOST));
                }
            };
            let now = discover().await?;
            if moved || is_same_daemon(&info, &now) {
                return failure;
            }
            info = now;
            moved = true;
        }
    }

    fn request(&self, info: &DaemonInfo, project_id: &str, call: &EngineCall) -> RequestBuilder {
        let method = match call.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Put => reqwest::Method::PUT,
            Method::Patch => reqwest::Method::PATCH,
            Method::Delete => reqwest::Method::DELETE,
        };
        let url = format!(
            "{}/p/{}/v1{}",
            daemon_base_url(info),
            encoded(project_id),
            call.path
        );
        let mut request = self.http.request(method, url);
        if !call.query.is_empty() {
            request = request.query(&call.query);
        }
        if let Some(body) = &call.body {
            request = request.json(body);
        }
        authorized(request, info)
    }

    /// Reads the answer of a project's engine, or of the daemon in its place.
    async fn reply(
        &self,
        project_id: &str,
        method: Method,
        response: Response,
    ) -> Result<EngineReply, BackendError> {
        let status = response.status().as_u16();
        let bytes = response.bytes().await.map_err(|_| unknown(method, LOST))?;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into_owned().into())
        };
        let reply = EngineReply {
            status,
            body,
        };
        if !matches!(status, 502 | 504) {
            return Ok(reply);
        }
        let reason = reply.error_text();
        if reason.starts_with(STOPPED) {
            return Err(stopped(&self.name_of(project_id).await));
        }
        Err(unknown(
            method,
            &format!("Refact's engine did not answer: {reason}"),
        ))
    }

    async fn name_of(&self, project_id: &str) -> String {
        let listing = match discover().await {
            Ok(info) => self.list(&info).await.ok(),
            Err(_) => None,
        };
        listing
            .and_then(|listing| {
                let project = listing.projects.iter().find(|it| it.id == project_id)?;
                Some(project_name(&project.root))
            })
            .unwrap_or_else(|| project_id.to_owned())
    }

    /// What the daemon knows, without waking anything.
    async fn list(&self, info: &DaemonInfo) -> Result<Listing, BackendError> {
        let topics = [BusTopic::DaemonProjects, BusTopic::DaemonWorkers];
        let read = async {
            let mut feed = daemon_feed(&self.http, info, &topics).await?;
            let mut values = HashMap::<BusTopic, Value>::new();
            while !topics.iter().all(|topic| values.contains_key(topic)) {
                let (topic, value) = feed.next().await?;
                values.insert(topic, value);
            }
            Some(Listing {
                projects: rows(values.remove(&topics[0])?),
                workers: rows(values.remove(&topics[1])?),
            })
        };
        tokio::time::timeout(LIST_TIMEOUT, read)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| unavailable("Refact did not list its projects"))
    }

    async fn locate(&self, cwd: &Path, listing: &Listing) -> Result<Target, BackendError> {
        let (cwd, projects) = (cwd.to_path_buf(), listing.projects.clone());
        tokio::task::spawn_blocking(move || {
            // Engines register worktrees at any time.
            let worktrees =
                refact_lsp::files_correction::registered_worktree_path_mappings_uncached(
                    &crate::daemon::paths::cache_root(),
                );
            workspace::resolve(&cwd, &projects, &worktrees, home().as_deref())
        })
        .await
        .map_err(|_| unavailable("The directory could not be examined"))
    }

    /// Makes the daemon create a project at `root`. This would also undo a stop, so it is only for
    /// roots that are no project yet.
    async fn register(&self, info: &DaemonInfo, root: &Path) -> Result<KnownProject, BackendError> {
        let url = format!("{}/daemon/v1/projects/open", daemon_base_url(info));
        let request = self
            .http
            .post(url)
            .json(&json!({"root": root, "client_kind": "acp"}))
            .timeout(ENGINE_START_TIMEOUT);
        let response = authorized(request, info).send().await.map_err(|error| {
            tracing::debug!(error = %error.without_url(), "opening a project failed");
            unavailable(LOST)
        })?;
        let status = response.status().as_u16();
        let body = response.json::<Value>().await.unwrap_or_default();
        let reply = EngineReply {
            status,
            body,
        };
        match (status, reply.body["project_id"].as_str()) {
            (200, Some(id)) => Ok(KnownProject {
                id: id.to_owned(),
                root: root.to_path_buf(),
                automation_suspended: false,
            }),
            (400, _) => Err(BackendError::InvalidDirectory(reply.error_text())),
            _ => Err(unavailable(reply.error_text())),
        }
    }

    /// Wakes the project's engine if needed, and checks that it can serve editor sessions. Unlike
    /// opening the project, this respects a stop by the user.
    async fn wake_engine(&self, info: &DaemonInfo, project_id: &str) -> Result<(), BackendError> {
        let deadline = Instant::now() + ENGINE_START_TIMEOUT;
        loop {
            match self.call(project_id, EngineCall::get("/acp")).await {
                Ok(reply) => return check_engine_reply(&reply, &info.version),
                Err(BackendError::OutcomeUnknown(reason)) => {
                    let is_starting = Instant::now() < deadline
                        && self
                            .list(info)
                            .await?
                            .worker(project_id)
                            .is_some_and(|worker| worker.is("starting"));
                    if !is_starting {
                        return Err(unavailable(reason));
                    }
                }
                Err(error) => return Err(without_effect(error)),
            }
        }
    }

    /// Tells the project's engine about a worktree that Refact did not create.
    async fn adopt(
        &self,
        project: &KnownProject,
        worktree: &Worktree,
        running: &str,
    ) -> Result<(), BackendError> {
        let call = EngineCall::post("/worktrees/adopt", json!({"root": worktree.root}))
            .query("source_workspace_root", project.root.to_string_lossy());
        let reply = self.call(&project.id, call).await.map_err(without_effect)?;
        match reply.status {
            200 => Ok(()),
            404 | 405 if !reply.body.is_object() => Err(too_old(running)),
            400..=499 => Err(BackendError::InvalidDirectory(reply.error_text())),
            _ => Err(unavailable(reply.error_text())),
        }
    }

    fn bus(&self, project_id: &str) -> BusClient {
        self.buses
            .lock()
            .entry(project_id.to_owned())
            .or_insert_with(|| {
                let (http, project) = (self.http.clone(), project_id.to_owned());
                BusClient::new(
                    project_id.to_owned(),
                    self.http.clone(),
                    Arc::new(|| {
                        async {
                            let info = discover().await.map_err(|error| error.to_string())?;
                            Ok(Endpoint::from(&info))
                        }
                        .boxed()
                    }),
                    Arc::new(move || until_stopped(http.clone(), project.clone()).boxed()),
                )
            })
            .clone()
    }
}

fn home() -> Option<PathBuf> {
    dunce::canonicalize(dirs::home_dir()?).ok()
}

fn authorized(request: RequestBuilder, info: &DaemonInfo) -> RequestBuilder {
    match &info.auth_token {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

/// The rows of the daemon's `topics`, now and whenever they change, until the connection is lost.
async fn daemon_feed(
    http: &reqwest::Client,
    info: &DaemonInfo,
    topics: &[BusTopic],
) -> Option<BoxStream<'static, (BusTopic, Value)>> {
    let url = format!("{}/daemon/v1/event-bus", daemon_base_url(info));
    let interests = topics.iter().map(|topic| Interest {
        topic: *topic,
        scope: Scope::Daemon,
        cursor: None,
        credits: None,
    });
    let mut records =
        chat_client::subscribe_bus(http, &url, info.auth_token.as_deref(), interests.collect())
            .await
            .ok()?;
    let feed = async_stream::stream! {
        let mut chunks = HashMap::<BusTopic, _>::new();
        while let Some(Ok(record)) = records.next().await {
            let topic = record.topic;
            match chat_client::unpack(chunks.entry(topic).or_default(), record) {
                Ok(Some(value)) => yield (topic, value),
                Ok(None) => {}
                Err(_) => return,
            }
        }
    };
    Some(feed.boxed())
}

/// Resolves, with what to tell the user, once they have stopped the project. A daemon that does not
/// answer says nothing about that.
async fn until_stopped(http: reqwest::Client, project_id: String) -> String {
    let watch = || async {
        let info = discover().await.ok()?;
        let mut feed = daemon_feed(&http, &info, &[BusTopic::DaemonProjects]).await?;
        while let Some((_, projects)) = feed.next().await {
            let mut projects = rows::<KnownProject>(projects).into_iter();
            let project = projects.find(|project| project.id == project_id);
            if let Some(project) = project.filter(|project| project.automation_suspended) {
                return Some(stopped(&project_name(&project.root)).to_string());
            }
        }
        None
    };
    loop {
        if let Some(reason) = watch().await {
            return reason;
        }
        tokio::time::sleep(FEED_RETRY).await;
    }
}

/// The rows that this version understands.
fn rows<T: DeserializeOwned>(list: Value) -> Vec<T> {
    let Value::Array(rows) = list else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect()
}

/// The id of the running engine, once it is not `outdated`.
async fn running_engine(
    health: &mut Subscription,
    outdated: Option<&str>,
) -> Result<String, BackendError> {
    while let Some(frame) = health.next().await {
        match frame {
            Frame::Snapshot(state) | Frame::Delta(state) => {
                if let (Some("ready"), Some(id)) =
                    (state["state"].as_str(), state["instance_id"].as_str())
                {
                    if Some(id) != outdated {
                        return Ok(id.to_owned());
                    }
                }
            }
            Frame::Stale(_) => {}
            Frame::Closed(_) => break,
        }
    }
    Err(unavailable("Refact's engine is not available"))
}

#[async_trait]
impl Backend for DaemonBackend {
    fn version(&self) -> &str {
        refact_lsp::version::VERSION
    }

    fn state_dir(&self) -> Option<PathBuf> {
        Some(crate::daemon::paths::daemon_dir())
    }

    async fn start(&self) -> Result<(), BackendError> {
        if self.may_start {
            self.attach(true).await?;
        }
        Ok(())
    }

    async fn open_workspace(&self, cwd: &Path) -> Result<Workspace, BackendError> {
        let cwd = workspace::canonical(cwd)?;
        let info = self.attach_once().await?;
        let listing = self.list(&info).await?;
        let target = self.locate(&cwd, &listing).await?;
        let project = match target.project {
            Some(project) if project.automation_suspended => {
                return Err(stopped(&project_name(&project.root)));
            }
            Some(project) => project,
            None => {
                workspace::check_new_root(&target.root, home().as_deref())?;
                self.register(&info, &target.root).await?
            }
        };
        let engine = listing
            .worker(&project.id)
            .filter(|worker| worker.is("ready"))
            .and_then(|worker| worker.pid)
            .map(|pid| EngineProcess {
                daemon: info.launch_nonce.clone(),
                pid,
            });
        let is_checked =
            engine.is_some() && self.checked_engines.lock().get(&project.id) == engine.as_ref();
        if !is_checked {
            self.wake_engine(&info, &project.id).await?;
            if let Some(engine) = engine {
                self.checked_engines
                    .lock()
                    .insert(project.id.clone(), engine);
            }
        }
        if let Some(worktree) = target.worktree.as_ref().filter(|_| target.is_foreign) {
            self.adopt(&project, worktree, &info.version).await?;
        }
        *self.recent_project.lock() = Some(project.id.clone());
        Ok(Workspace {
            project: Project {
                awake: true,
                ..listing.describe(&project)
            },
            cwd,
            worktree: target.worktree,
        })
    }

    async fn hide_records(&self, root: &Path) {
        if let Err(error) = records::hide_from_git(root).await {
            let root = root.display();
            tracing::warn!(%root, %error, "Git sees Refact's records, so the editor can undo them");
        }
    }

    async fn find_workspace(&self, cwd: &Path) -> Result<Option<Workspace>, BackendError> {
        let existing = workspace::canonical(cwd).ok();
        let is_gone = existing.is_none();
        let cwd = existing.unwrap_or_else(|| canonicalize_normalized_path(cwd.to_owned()));
        let info = self.attach_once().await?;
        let listing = self.list(&info).await?;
        let target = self.locate(&cwd, &listing).await?;
        // Chats outlast the worktree that they worked in.
        if is_gone && target.worktree.is_none() {
            return Ok(None);
        }
        Ok(target.project.map(|project| Workspace {
            project: listing.describe(&project),
            cwd,
            worktree: target.worktree,
        }))
    }

    async fn projects(&self) -> Result<Vec<Project>, BackendError> {
        let info = self.attach_once().await?;
        let listing = self.list(&info).await?;
        Ok(listing
            .projects
            .iter()
            .map(|project| listing.describe(project))
            .collect())
    }

    async fn open_chat(&self, project_id: &str, chat_id: &str) -> Result<OpenedChat, BackendError> {
        let info = discover().await.map_err(without_effect)?;
        let open = async {
            let mut health = self.subscribe(project_id, Topic::project("worker.health"));
            let mut replaced = None;
            loop {
                self.wake_engine(&info, project_id).await?;
                let engine = running_engine(&mut health, replaced.as_deref()).await?;
                // Only with `resume_worker` an unknown chat is refused instead of created.
                let command = EngineCall::post(
                    format!("/chats/{}/commands", encoded(chat_id)),
                    json!({
                        "type": "open_chat",
                        "client_request_id": uuid::Uuid::new_v4().to_string(),
                        "resume_worker": engine,
                    }),
                );
                let reply = self
                    .call(project_id, command)
                    .await
                    .map_err(without_effect)?;
                let text = |key: &str| reply.body[key].as_str().map(str::to_owned);
                match (reply.status, reply.body["code"].as_str()) {
                    (200, _) => {
                        return Ok(OpenedChat {
                            settings_revision: text("settings_revision"),
                            incarnation: text("incarnation"),
                        })
                    }
                    (404, Some("chat_not_found")) => {
                        return Err(BackendError::ChatNotFound(chat_id.to_owned()))
                    }
                    (409, Some("worker_changed")) => replaced = Some(engine),
                    _ => return Err(unavailable(reply.error_text())),
                }
            }
        };
        tokio::time::timeout(OPEN_CHAT_TIMEOUT, open)
            .await
            .unwrap_or_else(|_| Err(unavailable("Refact did not open the chat in time")))
    }

    async fn call(&self, project_id: &str, call: EngineCall) -> Result<EngineReply, BackendError> {
        let timeout = call.timeout.unwrap_or(CALL_TIMEOUT);
        let response = self
            .send(call.method, |info| {
                self.request(info, project_id, &call).timeout(timeout)
            })
            .await?;
        self.reply(project_id, call.method, response).await
    }

    async fn open_stream(
        &self,
        project_id: &str,
        call: EngineCall,
    ) -> Result<BoxStream<'static, Result<Value, BackendError>>, BackendError> {
        let timeout = call.timeout.unwrap_or(CALL_TIMEOUT);
        let sending = self.send(call.method, |info| {
            self.request(info, project_id, &call)
                .header(ACCEPT, "text/event-stream")
        });
        let response = tokio::time::timeout(timeout, sending)
            .await
            .unwrap_or_else(|_| Err(unavailable("Refact did not answer in time")))?;
        if !response.status().is_success() {
            let reply = self.reply(project_id, call.method, response).await?;
            if reply.status == 404 && !reply.body.is_object() {
                let running = discover().await.map_err(without_effect)?.version;
                return Err(too_old(&running));
            }
            return Err(unavailable(reply.error_text()));
        }
        let mut events = response.bytes_stream().eventsource();
        Ok(async_stream::stream! {
            while let Some(event) = events.next().await {
                let Ok(event) = event else {
                    yield Err(unavailable(LOST));
                    return;
                };
                if event.data.is_empty() {
                    continue;
                }
                match serde_json::from_str(&event.data) {
                    Ok(value) => yield Ok(value),
                    Err(_) => {
                        yield Err(unavailable("Refact's engine sent something unexpected"));
                        return;
                    }
                }
            }
        }
        .boxed())
    }

    fn subscribe(&self, project_id: &str, topic: Topic) -> Subscription {
        self.bus(project_id).subscribe(topic)
    }

    fn chat_url(&self, project_id: &str, chat_id: &str) -> Option<String> {
        let base = self.base_url.lock().clone()?;
        Some(format!(
            "{base}/p/{}/?chat={}",
            encoded(project_id),
            encoded(chat_id)
        ))
    }

    async fn show_setup(&self) -> Result<(), BackendError> {
        let info = self.attach(true).await?;
        let listing = self.list(&info).await?;
        let recent = self.recent_project.lock().clone();
        let mut open: Vec<Project> = listing
            .projects
            .iter()
            .map(|project| listing.describe(project))
            .filter(|project| !project.stopped)
            .collect();
        // Provider settings are part of a project's page. Any project shows the same ones.
        open.sort_by_key(|project| (Some(&project.id) != recent.as_ref(), !project.awake));
        let base = daemon_base_url(&info);
        // Local requests need no token, and one in the address would show in the process list.
        let url = match open.first() {
            Some(project) => {
                format!("{base}/p/{}/#/settings/providers", encoded(&project.id))
            }
            None => format!("{base}/"),
        };
        (self.open_browser)(url.clone()).await.map_err(|error| {
            tracing::warn!(%error, "no browser could be opened");
            unavailable(format!("Open {url} in a browser to set up a provider"))
        })
    }
}

async fn open_in_browser(url: String) -> std::io::Result<()> {
    let (program, args): (_, &[&str]) = if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else if cfg!(target_os = "macos") {
        ("open", &[])
    } else {
        ("xdg-open", &[])
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // The browser outlives the editor session.
    AirCli::withhold_from(command.as_std_mut());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    match tokio::time::timeout(BROWSER_START, child.wait()).await {
        Ok(status) => {
            if status?.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("{program} failed")))
            }
        }
        // Some launchers stay for as long as the browser runs.
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::OsString;
    use std::path::PathBuf;

    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{header, Request, Response as Answer};
    use serial_test::serial;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::watch;
    use tokio_util::task::AbortOnDropHandle;

    const SECRET: &str = "secret-token";
    const PROJECTS: &str = "daemon.projects";

    /// Discovery and caches of their own, so that a test never meets the user's Refact.
    struct Isolated {
        dir: tempfile::TempDir,
        previous: Vec<(&'static str, Option<OsString>)>,
    }

    impl Isolated {
        fn new() -> Self {
            // Core honours the cache and config overrides only in test mode.
            refact_lsp::test_mode::activate();
            let dir = tempfile::tempdir().unwrap();
            let previous = [
                (crate::daemon::paths::DAEMON_DIR_ENV, "daemon"),
                ("REFACT_DAEMON_CACHE_DIR", "cache"),
                ("REFACT_DAEMON_CONFIG_DIR", "config"),
            ]
            .map(|(key, name)| {
                let previous = std::env::var_os(key);
                std::fs::create_dir(dir.path().join(name)).unwrap();
                std::env::set_var(key, dir.path().join(name));
                (key, previous)
            })
            .into();
            Self {
                dir,
                previous,
            }
        }

        fn project(&self, name: &str) -> PathBuf {
            let root = dunce::canonicalize(self.dir.path()).unwrap().join(name);
            std::fs::create_dir_all(root.join(".git")).unwrap();
            root
        }

        fn publish(&self, port: u16, token: &str) {
            std::fs::write(
                crate::daemon::paths::daemon_json_path(),
                json!({
                    "pid": port, "port": port, "bind": "127.0.0.1", "version": "7.0.0",
                    "auth_token": token, "started_at_ms": 0, "hostname_local": "",
                    "urls": {"loopback": "", "mdns": ""},
                })
                .to_string(),
            )
            .unwrap();
        }
    }

    impl Drop for Isolated {
        fn drop(&mut self) {
            for (key, value) in self.previous.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    type Respond = Arc<dyn Fn(&str, Value) -> (u16, String) + Send + Sync>;

    #[derive(Clone)]
    struct Served {
        projects: watch::Receiver<Value>,
        workers: Value,
        respond: Respond,
        /// `METHOD /path`, without the event bus.
        requests: Arc<Mutex<Vec<String>>>,
        subscribed: Arc<tokio::sync::Notify>,
    }

    struct FakeDaemon {
        port: u16,
        projects: watch::Sender<Value>,
        requests: Arc<Mutex<Vec<String>>>,
        _server: AbortOnDropHandle<()>,
    }

    async fn answer(State(served): State<Served>, request: Request<Body>) -> Answer<Body> {
        let line = format!("{} {}", request.method(), request.uri());
        let authorized = request.headers().get(header::AUTHORIZATION).is_some();
        let body = hyper::body::to_bytes(request.into_body()).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        let bus = |kind: &str, payload: Value| json!({"v": 1, "topic": "_bus", "type": kind, "payload": payload});
        let ack = json!({"request_id": 1, "subscription_revision": 1});
        let (status, body) = match line.as_str() {
            "GET /daemon/v1/event-bus" => {
                let hello = bus(
                    "hello",
                    json!({
                        "connection_id": "c", "heartbeat_interval_ms": 15000, "heartbeat_deadline_ms": 45000,
                        "identity": {"kind": "daemon", "instance_id": "d"},
                    }),
                );
                let data = |topic: &str, seq: u64, rows: Value| {
                    json!({
                        "v": 1, "topic": topic, "scope": {"kind": "daemon"}, "epoch": "e",
                        "seq": seq.to_string(), "subscription_revision": 1, "type": "snapshot",
                        "payload": rows,
                    })
                };
                let mut projects = served.projects;
                let records = [
                    bus("subscription_ack", ack),
                    data(PROJECTS, 1, projects.borrow_and_update().clone()),
                    data("daemon.workers", 1, served.workers),
                ];
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(format!("data: {hello}\n\n"));
                    served.subscribed.notified().await;
                    for record in records {
                        yield Ok(format!("data: {record}\n\n"));
                    }
                    for seq in 2.. {
                        if projects.changed().await.is_err() {
                            return;
                        }
                        let record = data(PROJECTS, seq, projects.borrow_and_update().clone());
                        yield Ok(format!("data: {record}\n\n"));
                    }
                };
                (200, Body::wrap_stream(stream))
            }
            "POST /daemon/v1/event-bus/control" => {
                served.subscribed.notify_one();
                (200, ack.to_string().into())
            }
            _ => {
                assert!(authorized, "{line}");
                let (status, text) = (served.respond)(&line, body);
                served.requests.lock().push(line);
                (status, text.into())
            }
        };
        Answer::builder().status(status).body(body).unwrap()
    }

    impl FakeDaemon {
        fn start(
            projects: Value,
            workers: Value,
            respond: impl Fn(&str, Value) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::<Mutex<Vec<String>>>::default();
            let (projects, rows) = watch::channel(projects);
            let app = axum::Router::new().fallback(answer).with_state(Served {
                projects: rows,
                workers,
                respond: Arc::new(respond),
                requests: requests.clone(),
                subscribed: Arc::default(),
            });
            let server = axum::Server::from_tcp(listener)
                .unwrap()
                .serve(app.into_make_service());
            Self {
                port,
                projects,
                requests,
                _server: AbortOnDropHandle::new(tokio::spawn(async move {
                    let _ = server.await;
                })),
            }
        }

        fn requests(&self) -> Vec<String> {
            std::mem::take(&mut *self.requests.lock())
        }
    }

    fn post(path: &str) -> EngineCall {
        EngineCall::post(path, json!({"text": "my prompt"}))
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn answers_are_passed_on_and_gateway_failures_are_unknown_outcomes() {
        let home = Isolated::new();
        let daemon = FakeDaemon::start(json!([]), json!([]), |line, _| {
            let (status, body) = match line.rsplit_once("/v1").unwrap().1 {
                "/ok?a=%26&b=1" => (200, "{\"a\":1}"),
                "/empty" => (204, ""),
                "/text" => (404, "no handler for /text"),
                "/refused" => (409, "{\"code\":\"pause_changed\"}"),
                "/gone" => (502, "{\"error\":\"worker unavailable\"}"),
                "/late" => (504, "{}"),
                "/stopped" => (
                    502,
                    "{\"error\":\"project explicitly stopped; open or restart it\"}",
                ),
                other => panic!("{other}"),
            };
            (status, body.to_owned())
        });
        home.publish(daemon.port, SECRET);
        let backend = DaemonBackend::new(false);
        let call = |call: EngineCall| backend.call("project", call);
        let reply = |status, body| {
            Ok(EngineReply {
                status,
                body,
            })
        };
        assert_eq!(
            call(post("/ok").query("a", "&").query("b", "1")).await,
            reply(200, json!({"a": 1}))
        );
        assert_eq!(call(post("/empty")).await, reply(204, Value::Null));
        assert_eq!(
            call(post("/text")).await,
            reply(404, json!("no handler for /text"))
        );
        assert_eq!(
            call(post("/refused")).await,
            reply(409, json!({"code": "pause_changed"}))
        );
        for path in ["/gone", "/late"] {
            assert!(
                matches!(call(post(path)).await, Err(BackendError::OutcomeUnknown(_))),
                "{path}"
            );
        }
        assert!(matches!(
            call(post("/stopped")).await,
            Err(BackendError::ProjectStopped(_))
        ));
        assert_eq!(daemon.requests().len(), 7, "each request is sent once");
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn a_lost_answer_is_an_unknown_outcome_after_one_request_and_a_refusal_is_not() {
        let home = Isolated::new();
        let backend = DaemonBackend::new(false);
        let refused = backend.call("project", post("/chats")).await;
        assert!(
            matches!(refused, Err(BackendError::NotSent(_))),
            "{refused:?}"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        home.publish(listener.local_addr().unwrap().port(), SECRET);
        for keeps_silent in [false, true] {
            let peer = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\"my prompt\"}") {
                    request.push(socket.read_u8().await.unwrap());
                }
                if keeps_silent {
                    socket.write_all(b"HTTP/1.1 200 OK\r\n").await.unwrap();
                    let _ = socket.read_u8().await;
                }
            };
            let call = post("/chats").timeout(Duration::from_millis(500));
            let (sent, ()) = tokio::join!(backend.call("project", call), peer);
            let Err(BackendError::OutcomeUnknown(message)) = sent else {
                panic!("{sent:?}");
            };
            for secret in [SECRET, "my prompt", "127.0.0.1"] {
                assert!(!message.contains(secret), "{message}");
            }
        }
        let another = tokio::time::timeout(Duration::from_millis(100), listener.accept()).await;
        assert!(another.is_err(), "a request was repeated");
        drop(listener);
        let (port, _reservation) = crate::daemon::refused_loopback_port();
        home.publish(port, SECRET);
        let refused = backend.call("project", post("/chats")).await;
        assert!(
            matches!(refused, Err(BackendError::NotSent(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn a_restarted_daemon_is_found_and_none_is_started() {
        let home = Arc::new(Isolated::new());
        let new = FakeDaemon::start(json!([]), json!([]), |_, _| (200, "\"new\"".into()));
        let (port, restarted) = (new.port, home.clone());
        let old = FakeDaemon::start(json!([]), json!([]), move |_, _| {
            restarted.publish(port, "another-token");
            (401, "{}".into())
        });
        home.publish(old.port, SECRET);
        let backend = DaemonBackend::new(true);
        let reply = backend.call("project", post("/chats")).await.unwrap();
        assert_eq!((reply.status, reply.body), (200, json!("new")));
        assert_eq!((old.requests().len(), new.requests().len()), (1, 1));
        assert_eq!(
            backend.chat_url("project", "c-1").unwrap(),
            format!("http://127.0.0.1:{port}/p/project/?chat=c-1")
        );
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn workspaces_follow_the_registry_and_a_stopped_project_stays_stopped() {
        let home = Isolated::new();
        let (awake, stopped, fresh) = (
            home.project("awake"),
            home.project("stopped"),
            home.project("fresh"),
        );
        std::fs::create_dir(awake.join("src")).unwrap();
        let projects = json!([
            {"id": "a", "root": awake, "slug": "awake", "added_later": 1},
            {"id": "s", "root": stopped, "automation_suspended": true},
            {"unreadable": true},
        ]);
        let workers = json!([{"project_id": "a", "state": "ready", "pid": 5}]);
        let daemon = FakeDaemon::start(projects, workers, |line, body| match line {
            "POST /daemon/v1/projects/open" => {
                assert!(body["root"].as_str().unwrap().ends_with("fresh"), "{body}");
                (200, json!({"project_id": "f"}).to_string())
            }
            _ => (
                200,
                json!({"version": 1, "features": ["prompt_outcome"]}).to_string(),
            ),
        });
        home.publish(daemon.port, SECRET);
        let backend = DaemonBackend::new(false);

        let known = backend.projects().await.unwrap();
        let expected = |id: &str, root: &Path, stopped, awake| Project {
            id: id.into(),
            root: root.into(),
            name: root.file_name().unwrap().to_str().unwrap().into(),
            stopped,
            awake,
        };
        assert_eq!(
            known,
            [
                expected("a", &awake, false, true),
                expected("s", &stopped, true, false)
            ]
        );
        let found = backend.find_workspace(&stopped).await.unwrap().unwrap();
        assert_eq!((&found.project, &found.cwd), (&known[1], &stopped));
        let top = fresh.ancestors().last().unwrap();
        for unknown in [&fresh, &home.dir.path().join("missing"), top] {
            assert_eq!(backend.find_workspace(unknown).await.unwrap(), None);
        }
        let refused = backend.open_workspace(top).await;
        assert!(
            matches!(refused, Err(BackendError::InvalidDirectory(_))),
            "{refused:?}"
        );
        let refused = backend.open_workspace(&stopped).await;
        assert!(
            matches!(refused, Err(BackendError::ProjectStopped(_))),
            "{refused:?}"
        );
        assert_eq!(daemon.requests(), [""; 0], "nothing was woken or changed");

        for _ in 0..2 {
            let opened = backend.open_workspace(&awake.join("src")).await.unwrap();
            assert_eq!(
                (opened.project, opened.cwd),
                (known[0].clone(), awake.join("src"))
            );
        }
        assert_eq!(
            daemon.requests(),
            ["GET /p/a/v1/acp"],
            "one check per engine"
        );
        let opened = backend.open_workspace(&fresh).await.unwrap();
        assert_eq!(opened.project, expected("f", &fresh, false, true));
        assert_eq!(
            daemon.requests(),
            ["POST /daemon/v1/projects/open", "GET /p/f/v1/acp"]
        );
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn the_engine_of_the_main_project_adopts_the_worktree_of_an_editor() {
        let home = Isolated::new();
        let (main, tree) = (home.project("main"), home.dir.path().join("robin"));
        let git = |args: &[&str]| {
            let identity = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
            let mut command = std::process::Command::new("git");
            command.args(identity).args(args).current_dir(&main);
            assert!(command.status().unwrap().success(), "{args:?}");
        };
        let path = tree.to_str().unwrap();
        std::fs::remove_dir(main.join(".git")).unwrap();
        git(&["init", "--quiet"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", "initial"]);
        git(&["worktree", "add", "--quiet", path]);
        let tree = dunce::canonicalize(&tree).unwrap();

        let refuses = Arc::new(AtomicBool::new(false));
        let (refusing, asked) = (refuses.clone(), tree.clone());
        let daemon = FakeDaemon::start(json!([]), json!([]), move |line, body| {
            if line.starts_with("POST /daemon") {
                assert!(body["root"].as_str().unwrap().ends_with("main"), "{body}");
                return (200, json!({"project_id": "m"}).to_string());
            }
            if line.starts_with("POST /p/m/v1/worktrees/adopt?source_workspace_root=") {
                assert_eq!(body, json!({"root": asked}));
                if refusing.load(Ordering::Relaxed) {
                    return (409, json!({"error": "it cannot be adopted"}).to_string());
                }
            }
            (200, json!({"features": ["prompt_outcome"]}).to_string())
        });
        home.publish(daemon.port, SECRET);
        let backend = DaemonBackend::new(false);
        assert_eq!(backend.find_workspace(&tree).await.unwrap(), None);
        assert_eq!(daemon.requests(), [""; 0]);

        let opened = backend.open_workspace(&tree).await.unwrap();
        assert_eq!((&opened.project.root, &opened.cwd), (&main, &tree));
        assert_eq!(opened.worktree.as_ref().map(|it| &it.root), Some(&tree));
        let requests = daemon.requests();
        assert_eq!(
            requests[..2],
            ["POST /daemon/v1/projects/open", "GET /p/m/v1/acp"]
        );
        assert!(requests[2].contains("/worktrees/adopt"), "{requests:?}");

        let rows = |stopped| json!([{"id": "m", "root": main, "automation_suspended": stopped}]);
        daemon.projects.send(rows(false)).unwrap();
        let found = backend.find_workspace(&tree).await.unwrap().unwrap();
        assert_eq!(
            (&found.project.id, found.worktree),
            (&opened.project.id, opened.worktree)
        );
        assert_eq!(daemon.requests(), [""; 0], "looking adopts nothing");

        refuses.store(true, Ordering::Relaxed);
        let refused = backend.open_workspace(&tree).await;
        let reason = BackendError::InvalidDirectory("it cannot be adopted".into());
        assert_eq!(refused, Err(reason));
        daemon.requests();
        daemon.projects.send(rows(true)).unwrap();
        let refused = backend.open_workspace(&tree).await;
        assert!(
            matches!(refused, Err(BackendError::ProjectStopped(_))),
            "{refused:?}"
        );
        assert_eq!(daemon.requests(), [""; 0]);
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn a_stop_by_the_user_is_noticed_and_not_undone() {
        let home = Isolated::new();
        let root = home.project("demo");
        let project =
            |suspended| json!([{"id": "p", "root": root, "automation_suspended": suspended}]);
        let daemon = FakeDaemon::start(project(false), json!([]), |line, _| {
            assert_eq!(line, "GET /p/p/v1/acp");
            (
                502,
                json!({"error": format!("{STOPPED}; open it")}).to_string(),
            )
        });
        let backend = DaemonBackend::new(true);
        // Nothing is known about the project before a daemon answers.
        let mut noticed = tokio::spawn(until_stopped(backend.http.clone(), "p".into()));
        let early = tokio::time::timeout(Duration::from_millis(50), &mut noticed).await;
        assert!(early.is_err(), "{early:?}");
        home.publish(daemon.port, SECRET);
        while daemon.projects.receiver_count() < 2 {
            tokio::task::yield_now().await;
        }
        assert!(!noticed.is_finished());
        daemon.projects.send(project(true)).unwrap();
        let reason = "You stopped the project demo in Refact. Open it there to work on it again.";
        assert_eq!(noticed.await.unwrap(), reason);

        assert_eq!(
            backend.open_chat("p", "c").await,
            Err(BackendError::ProjectStopped(reason.into()))
        );
        assert_eq!(daemon.requests(), ["GET /p/p/v1/acp"]);
    }

    #[test]
    fn an_engine_without_prompt_outcomes_is_incompatible() {
        let check = |status, body| {
            check_engine_reply(
                &EngineReply {
                    status,
                    body,
                },
                "7.0.0",
            )
        };
        assert_eq!(
            check(200, json!({"features": ["x", "prompt_outcome"]})),
            Ok(())
        );
        for (status, body) in [
            (404, json!("no handler for /v1/acp")),
            (404, Value::Null),
            (200, json!({"features": ["prompt_cancel"]})),
            (200, json!({})),
        ] {
            let Err(BackendError::Incompatible(message)) = check(status, body) else {
                panic!("{status}");
            };
            assert!(
                message.contains("7.0.0") && message.contains("estart"),
                "{message}"
            );
        }
        for (status, body) in [
            (404, json!({"error": "project not found"})),
            (503, json!({})),
        ] {
            assert!(matches!(
                check(status, body),
                Err(BackendError::Unavailable(_))
            ));
        }
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn event_streams_yield_values_and_refusals_come_first() {
        let home = Isolated::new();
        let daemon = FakeDaemon::start(json!([]), json!([]), |line, _| {
            let (status, body) = match line.rsplit_once("/v1").unwrap().1 {
                "/link/subscribe" => (
                    200,
                    ": hi\n\ndata: {\"n\":1}\n\ndata: 2\n\ndata: {\n\ndata: 3\n\n",
                ),
                "/taken/subscribe" => (409, "{\"code\":\"editor_link_exists\"}"),
                _ => (404, "no handler"),
            };
            (status, body.to_owned())
        });
        home.publish(daemon.port, SECRET);
        let backend = DaemonBackend::new(false);
        let open = |path: &str| backend.open_stream("project", post(path));
        let events: Vec<_> = open("/link/subscribe").await.unwrap().collect().await;
        assert_eq!(events[..2], [Ok(json!({"n": 1})), Ok(json!(2))]);
        assert!(matches!(events[2..], [Err(BackendError::Unavailable(_))]));
        assert!(matches!(
            open("/taken/subscribe").await.err(),
            Some(BackendError::Unavailable(message)) if message == "editor_link_exists"
        ));
        assert!(matches!(
            open("/none/subscribe").await.err(),
            Some(BackendError::Incompatible(_))
        ));
    }

    #[tokio::test]
    #[serial(daemon)]
    async fn provider_setup_opens_in_the_project_at_hand_without_credentials() {
        let home = Isolated::new();
        let (awake, asleep) = (home.project("awake"), home.project("asleep"));
        let projects = json!([
            {"id": "asleep", "root": asleep},
            {"id": "stopped", "root": "/x", "automation_suspended": true},
            {"id": "awake", "root": awake},
        ]);
        let workers = json!([{"project_id": "awake", "state": "ready", "pid": 1}]);
        let daemon = FakeDaemon::start(projects, workers, |_, _| {
            (200, json!({"features": ["prompt_outcome"]}).to_string())
        });
        home.publish(daemon.port, SECRET);
        let opened = Arc::<Mutex<Vec<String>>>::default();
        let log = opened.clone();
        let mut backend = DaemonBackend::new(false);
        backend.open_browser = Box::new(move |url| {
            log.lock().push(url);
            async { Ok(()) }.boxed()
        });
        backend.show_setup().await.unwrap();
        backend.open_workspace(&asleep).await.unwrap();
        backend.show_setup().await.unwrap();
        let page = |project: &str| {
            format!(
                "http://127.0.0.1:{}/p/{project}/#/settings/providers",
                daemon.port
            )
        };
        assert_eq!(*opened.lock(), [page("awake"), page("asleep")]);

        backend.open_browser =
            Box::new(|_| async { Err(std::io::Error::from(std::io::ErrorKind::NotFound)) }.boxed());
        let Err(BackendError::Unavailable(message)) = backend.show_setup().await else {
            panic!("expected a hint");
        };
        assert!(
            message.contains(&page("asleep")) && !message.contains(SECRET),
            "{message}"
        );
    }
}
