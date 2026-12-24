//! MCP servers an editor lends to one chat, for as long as it renews the lease.
//!
//! The contract is in `refact-acp/README.md`. Leases live in memory only. They never touch the
//! configured servers: neither their sessions nor their settings, status or caches.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::join_all;
use parking_lot::Mutex;
use refact_lsp::refact_exec::ExecLentEnv;
use refact_runtime_api::ChatMcpRef;
use refact_tool_api::coerce_args_to_schema;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, Tool as McpTool};
use rmcp::service::ServiceError;
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex as AMutex};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::chat_lease_server::{Failure, LentServer, LentService, ServerRequest};
use super::ide_commands::shows_only_allowed_files;
use super::mcp_naming::{model_tool_name, with_hash_suffix};
use super::session_mcp::MCP_MRTR_MAX_ROUNDS;
use super::tool_mcp::{check_mcp_privacy, mcp_result_content, mcp_result_message, mcp_tool_description};
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ContextEnum;
use crate::caps::resolve_chat_model;
use crate::tools::tools_description::{
    MatchConfirmDeny, MatchConfirmDenyResult, Tool, ToolConfig, ToolDesc,
};
use crate::wiring::integrations::{chat_mcp_config_path, is_own_chat_turn};

pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(60);
/// An IDE may build or test a whole project in one call.
const CALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(8);
const MIN_TTL: Duration = Duration::from_secs(1);
const MAX_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_SERVERS_PER_CHAT: usize = 32;
const MAX_SERVERS: usize = 128;
const MAX_SKILL_ROOTS: usize = 16;
const MAX_SHOWN_CALL_BYTES: usize = 8 * 1024;
/// Ended leases to remember, so that a late renewal learns that the lease ended.
const MAX_ENDED: usize = 64;

#[derive(Deserialize)]
pub(crate) struct LeaseRequest {
    request_id: String,
    #[serde(default)]
    client: String,
    ttl_ms: u64,
    cwd: PathBuf,
    #[serde(default)]
    skill_roots: Vec<PathBuf>,
    /// For the commands of the chat. The values can be credentials.
    #[serde(default)]
    command_env: BTreeMap<String, String>,
    #[serde(default)]
    command_path: Vec<PathBuf>,
    servers: Vec<ServerRequest>,
}

impl LeaseRequest {
    /// What a command can have of it. The rest would keep every command from starting, or take the
    /// user's `PATH` away.
    fn commands(&self) -> ExecLentEnv {
        let is_variable = |name: &str, value: &str| {
            !name.is_empty()
                && !name.contains(['=', '\0'])
                && !name.eq_ignore_ascii_case("PATH")
                && !value.contains('\0')
        };
        let is_folder = |dir: &PathBuf| {
            dir.is_absolute()
                && !dir.to_string_lossy().contains('\0')
                && std::env::split_paths(dir).eq([dir.as_path()])
        };
        let mut vars = self.command_env.clone();
        vars.retain(|name, value| is_variable(name, value));
        let mut path = self.command_path.clone();
        path.retain(is_folder);
        ExecLentEnv {
            vars,
            path,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Grant {
    lease_id: String,
    token: String,
    expires_in_ms: u64,
    servers: Vec<ServerStatus>,
}

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum ServerStatus {
    Connected {
        name: String,
        tool_count: usize,
    },
    Failed {
        name: String,
        code: &'static str,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    InvalidDirectory,
    TooManyServers,
    ChatNotFound,
    ChatUnavailable,
    RequestIdReused,
    Unknown,
    Revoked,
    ShuttingDown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    Starting,
    Ready,
    Refused(Refusal),
    Stopped { clean: bool },
}

struct Lease {
    id: String,
    token: String,
    chat_id: String,
    request_id: String,
    digest: [u8; 32],
    ttl: Duration,
    server_count: usize,
    /// Cancelled first of all when the lease ends, and never undone.
    ended: CancellationToken,
    expires_at: Mutex<Instant>,
    cwd: PathBuf,
    /// As the editor sent them.
    skill_roots: Mutex<Vec<PathBuf>>,
    /// Forgotten with the lease.
    commands: Mutex<ExecLentEnv>,
    published: OnceLock<Published>,
    progress: watch::Sender<Progress>,
}

struct Published {
    revision: u64,
    servers: Vec<PublishedServer>,
    statuses: Vec<ServerStatus>,
}

struct PublishedServer {
    name: String,
    config_path: String,
    slot: Weak<Slot>,
    /// With the names the model knows them by.
    tools: Vec<(String, McpTool)>,
}

/// The place of one server in its lease. A call puts a new server there if the old one is lost.
/// Only the task that keeps the lease owns it, so that the definition is forgotten with the lease.
struct Slot {
    request: ServerRequest,
    cwd: PathBuf,
    start_timeout: Duration,
    server: AMutex<Option<LentServer>>,
}

impl Slot {
    /// The running server, started if there is none. Dropping the future ends what it started.
    async fn running(&self) -> Result<(Arc<LentService>, Arc<[McpTool]>), Failure> {
        let running = async {
            let mut slot = self.server.lock().await;
            if let Some(lost) = slot.take_if(|server| server.is_lost()) {
                lost.stop().await;
            }
            let server = match slot.take() {
                Some(server) => server,
                None => LentServer::start(self.request.clone(), &self.cwd).await?,
            };
            let server = slot.insert(server);
            Ok((server.service.clone(), server.tools.clone()))
        };
        let running = tokio::time::timeout(self.start_timeout, running)
            .await
            .unwrap_or_else(|_| Err(Failure::timed_out()));
        if let Err(failure) = &running {
            let name = self.request.name();
            tracing::warn!(server = ?name, code = failure.code, "a lent MCP server is not available");
        }
        running
    }

    /// Whether nothing of the server is left.
    async fn stop(&self) -> bool {
        match self.server.lock().await.take() {
            Some(server) => server.stop().await,
            None => true,
        }
    }
}

impl Lease {
    fn is_in_force(&self) -> bool {
        // Nobody can renew it while its servers start.
        let is_starting = self.published.get().is_none();
        !self.ended.is_cancelled() && (is_starting || Instant::now() < *self.expires_at.lock())
    }

    fn renew(&self) -> u64 {
        *self.expires_at.lock() = Instant::now() + self.ttl;
        self.ttl.as_millis() as u64
    }

    fn usable_skill_roots(&self) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let roots = self.skill_roots.lock();
        let usable = roots
            .iter()
            .filter(|root| root.is_absolute() && seen.insert(*root));
        usable.take(MAX_SKILL_ROOTS).cloned().collect()
    }

    fn set_skill_roots(&self, sent: Vec<PathBuf>) {
        let count = sent.len();
        if std::mem::replace(&mut *self.skill_roots.lock(), sent.clone()) == sent {
            return;
        }
        let left_out = count - self.usable_skill_roots().len();
        if left_out > 0 {
            tracing::warn!(
                chat_id = self.chat_id,
                left_out,
                "skill folders of an editor are not absolute, repeated or too many"
            );
        }
    }

    fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.published
            .get()
            .into_iter()
            .flat_map(|published| &published.servers)
            .flat_map(|server| &server.tools)
            .map(|(name, _)| name.as_str())
    }

    fn grant(&self) -> Option<Grant> {
        let statuses = self.published.get()?.statuses.clone();
        Some(Grant {
            lease_id: self.id.clone(),
            token: self.token.clone(),
            expires_in_ms: self.renew(),
            servers: statuses,
        })
    }
}

#[derive(Default)]
struct State {
    /// Only grows, so that a chat's catalog never matches an older set of tools.
    revision: u64,
    chat_revisions: HashMap<String, u64>,
    /// Oldest first, with the last ended ones.
    leases: Vec<Arc<Lease>>,
    shut_down: bool,
}

impl State {
    fn in_force<'a>(&'a self, chat_id: &'a str) -> impl Iterator<Item = &'a Arc<Lease>> + 'a {
        self.leases
            .iter()
            .filter(move |lease| lease.chat_id == chat_id && lease.is_in_force())
    }

    fn changed(&mut self, chat_id: &str) -> u64 {
        self.revision += 1;
        self.chat_revisions
            .insert(chat_id.to_owned(), self.revision);
        self.revision
    }

    fn end(&mut self, lease: &Lease) {
        if lease.ended.is_cancelled() {
            return;
        }
        lease.ended.cancel();
        *lease.commands.lock() = ExecLentEnv::default();
        self.changed(&lease.chat_id);
        let ended = self
            .leases
            .iter()
            .filter(|lease| lease.ended.is_cancelled())
            .count();
        let mut surplus = ended.saturating_sub(MAX_ENDED);
        self.leases.retain(|lease| {
            let forget = surplus > 0 && lease.ended.is_cancelled();
            surplus -= usize::from(forget);
            !forget
        });
        let leases = &self.leases;
        self.chat_revisions
            .retain(|chat_id, _| leases.iter().any(|lease| lease.chat_id == *chat_id));
    }

    fn find(&self, chat_id: &str, lease_id: &str, token: &str) -> Result<Arc<Lease>, Refusal> {
        self.leases
            .iter()
            .find(|lease| lease.chat_id == chat_id && lease.id == lease_id && lease.token == token)
            .cloned()
            .ok_or(Refusal::Unknown)
    }
}

#[derive(Default)]
pub(crate) struct ChatLeases {
    state: Mutex<State>,
}

impl ChatLeases {
    /// Starts the servers and waits until each is connected or has failed. Goes on if the caller
    /// gives up: the same request then finds the lease. `chat_exists` is asked once the lease is
    /// registered, so that a chat deleted meanwhile cannot keep it.
    pub(crate) async fn lend(
        self: &Arc<Self>,
        chat_id: &str,
        digest: [u8; 32],
        request: LeaseRequest,
        start_timeout: Duration,
        shutdown: CancellationToken,
        chat_exists: impl Future<Output = Result<(), Refusal>> + Send + 'static,
    ) -> Result<Grant, Refusal> {
        if !request.cwd.is_absolute() || !request.cwd.is_dir() {
            return Err(Refusal::InvalidDirectory);
        }
        let (lease, is_new) = self.admit(chat_id, digest, &request)?;
        if is_new {
            tracing::info!(
                chat_id,
                client = ?request.client,
                servers = request.servers.len(),
                command_env = request.command_env.len(),
                "an editor lends MCP servers"
            );
            tokio::spawn(self.clone().keep(
                lease.clone(),
                request,
                start_timeout,
                shutdown,
                chat_exists,
            ));
        }
        let mut progress = lease.progress.subscribe();
        let progress = progress
            .wait_for(|progress| *progress != Progress::Starting)
            .await
            .map_or(
                Progress::Stopped {
                    clean: false,
                },
                |progress| *progress,
            );
        match progress {
            Progress::Refused(refusal) => Err(refusal),
            _ => {
                let _state = self.state.lock();
                lease
                    .is_in_force()
                    .then(|| lease.grant())
                    .flatten()
                    .ok_or(Refusal::Revoked)
            }
        }
    }

    fn admit(
        &self,
        chat_id: &str,
        digest: [u8; 32],
        request: &LeaseRequest,
    ) -> Result<(Arc<Lease>, bool), Refusal> {
        let mut state = self.state.lock();
        if let Some(lease) = state
            .leases
            .iter()
            .find(|lease| lease.chat_id == chat_id && lease.request_id == request.request_id)
        {
            return if lease.digest == digest {
                Ok((lease.clone(), false))
            } else {
                Err(Refusal::RequestIdReused)
            };
        }
        if state.shut_down {
            return Err(Refusal::ShuttingDown);
        }
        let servers = |chat_id: Option<&str>| -> usize {
            state
                .leases
                .iter()
                .filter(|lease| !lease.ended.is_cancelled())
                .filter(|lease| chat_id.is_none_or(|chat_id| lease.chat_id == chat_id))
                .map(|lease| lease.server_count)
                .sum()
        };
        let server_count = request.servers.len();
        if servers(Some(chat_id)) + server_count > MAX_SERVERS_PER_CHAT
            || servers(None) + server_count > MAX_SERVERS
        {
            return Err(Refusal::TooManyServers);
        }
        let commands = request.commands();
        let sent = request.command_env.len() + request.command_path.len();
        let left_out = sent - commands.vars.len() - commands.path.len();
        if left_out > 0 {
            tracing::warn!(
                chat_id,
                left_out,
                "variables or folders of an editor for the commands of a chat cannot be used"
            );
        }
        let ttl = Duration::from_millis(request.ttl_ms).clamp(MIN_TTL, MAX_TTL);
        let lease = Arc::new(Lease {
            id: Uuid::new_v4().simple().to_string(),
            token: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
            chat_id: chat_id.to_owned(),
            request_id: request.request_id.clone(),
            digest,
            ttl,
            server_count,
            ended: CancellationToken::new(),
            expires_at: Mutex::new(Instant::now() + ttl),
            cwd: request.cwd.clone(),
            skill_roots: Mutex::default(),
            commands: Mutex::new(commands),
            published: OnceLock::new(),
            progress: watch::Sender::new(Progress::Starting),
        });
        lease.set_skill_roots(request.skill_roots.clone());
        state.leases.push(lease.clone());
        Ok((lease, true))
    }

    /// Owns the servers of a lease from their start to their end.
    async fn keep(
        self: Arc<Self>,
        lease: Arc<Lease>,
        request: LeaseRequest,
        start_timeout: Duration,
        shutdown: CancellationToken,
        chat_exists: impl Future<Output = Result<(), Refusal>>,
    ) {
        if let Err(refusal) = chat_exists.await {
            let mut state = self.state.lock();
            state.end(&lease);
            state.leases.retain(|other| !Arc::ptr_eq(other, &lease));
            lease.progress.send_replace(Progress::Refused(refusal));
            return;
        }
        let slots: Vec<_> = request
            .servers
            .into_iter()
            .map(|server| {
                Arc::new(Slot {
                    request: server,
                    cwd: request.cwd.clone(),
                    start_timeout,
                    server: AMutex::new(None),
                })
            })
            .collect();
        let starting = join_all(slots.iter().map(|slot| slot.running()));
        let started = tokio::select! {
            biased;
            () = lease.ended.cancelled() => None,
            () = shutdown.cancelled() => None,
            started = starting => Some(started),
        };
        let Some(started) = started else {
            self.state.lock().end(&lease);
            lease.progress.send_replace(Progress::Stopped {
                clean: false,
            });
            return;
        };
        let started = started
            .into_iter()
            .map(|started| started.map(|(_, tools)| tools));
        self.publish(&lease, slots.iter().zip(started));
        loop {
            let expires_at = *lease.expires_at.lock();
            tokio::select! {
                biased;
                () = lease.ended.cancelled() => break,
                () = shutdown.cancelled() => self.state.lock().end(&lease),
                () = tokio::time::sleep_until(expires_at) => {
                    let mut state = self.state.lock();
                    if !lease.is_in_force() {
                        state.end(&lease);
                    }
                }
            }
        }
        let stopped = join_all(slots.iter().map(|slot| slot.stop())).await;
        let clean = stopped.into_iter().all(|stopped| stopped);
        lease.progress.send_replace(Progress::Stopped {
            clean,
        });
    }

    fn publish<'a>(
        &self,
        lease: &Lease,
        started: impl Iterator<Item = (&'a Arc<Slot>, Result<Arc<[McpTool]>, Failure>)>,
    ) {
        let mut state = self.state.lock();
        let mut taken: HashSet<String> = state
            .in_force(&lease.chat_id)
            .flat_map(|lease| lease.tool_names())
            .map(comparable)
            .collect();
        let mut servers = Vec::new();
        let mut statuses = Vec::new();
        for (slot, result) in started {
            let name = slot.request.name().to_owned();
            match result {
                Ok(tools) => {
                    let slug = server_slug(&name);
                    let prefix = format!("mcp_ide_{slug}");
                    let tools: Vec<_> = tools
                        .iter()
                        .cloned()
                        .map(|tool| {
                            let wanted = model_tool_name(&prefix, &tool.name);
                            let free = free_name(wanted, &taken);
                            taken.insert(comparable(&free));
                            (free, tool)
                        })
                        .collect();
                    statuses.push(ServerStatus::Connected {
                        name: name.clone(),
                        tool_count: tools.len(),
                    });
                    servers.push(PublishedServer {
                        name,
                        config_path: chat_mcp_config_path(&lease.id, &slug),
                        slot: Arc::downgrade(slot),
                        tools,
                    });
                }
                Err(failure) => statuses.push(ServerStatus::Failed {
                    name,
                    code: failure.code,
                    message: failure.message.into_owned(),
                }),
            }
        }
        if !lease.ended.is_cancelled() {
            let revision = state.changed(&lease.chat_id);
            let _ = lease.published.set(Published {
                revision,
                servers,
                statuses,
            });
            lease.renew();
            lease.progress.send_replace(Progress::Ready);
        }
    }

    pub(crate) fn renew(
        &self,
        chat_id: &str,
        lease_id: &str,
        token: &str,
        skill_roots: Option<Vec<PathBuf>>,
    ) -> Result<u64, Refusal> {
        let mut state = self.state.lock();
        let lease = state.find(chat_id, lease_id, token)?;
        if !lease.is_in_force() {
            state.end(&lease);
            return Err(Refusal::Revoked);
        }
        if let Some(skill_roots) = skill_roots {
            lease.set_skill_roots(skill_roots);
        }
        Ok(lease.renew())
    }

    pub(crate) fn skill_roots(&self, chat_id: &str) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for lease in self.state.lock().in_force(chat_id) {
            roots.extend(lease.usable_skill_roots());
        }
        let mut seen = HashSet::new();
        roots.retain(|root| seen.insert(root.clone()));
        roots
    }

    /// Of all leases together. The newest comes first and wins.
    pub(crate) fn command_env(&self, chat_id: &str) -> ExecLentEnv {
        let mut commands = ExecLentEnv::default();
        for lease in self.state.lock().in_force(chat_id) {
            let ExecLentEnv {
                vars,
                mut path,
            } = lease.commands.lock().clone();
            commands.vars.extend(vars);
            commands.path.retain(|dir| !path.contains(dir));
            path.append(&mut commands.path);
            commands.path = path;
        }
        commands
    }

    /// Whether its servers are known to be gone. The lease ends in any case.
    pub(crate) async fn release(
        &self,
        chat_id: &str,
        lease_id: &str,
        token: &str,
    ) -> Result<bool, Refusal> {
        let lease = {
            let mut state = self.state.lock();
            let lease = state.find(chat_id, lease_id, token)?;
            state.end(&lease);
            lease
        };
        Ok(tokio::time::timeout(RELEASE_TIMEOUT, stopped(&lease))
            .await
            .unwrap_or(false))
    }

    pub(crate) fn end_chat(&self, chat_id: &str) {
        self.end_where(|lease| lease.chat_id == chat_id);
    }

    fn end_where(&self, matches: impl Fn(&Lease) -> bool) -> Vec<Arc<Lease>> {
        let mut state = self.state.lock();
        let leases: Vec<_> = state
            .leases
            .iter()
            .filter(|lease| matches(lease))
            .cloned()
            .collect();
        for lease in &leases {
            state.end(lease);
        }
        leases
    }

    pub(crate) async fn shut_down(&self) {
        self.state.lock().shut_down = true;
        let leases = self.end_where(|_| true);
        let all_stopped = join_all(leases.iter().map(|lease| stopped(lease)));
        match tokio::time::timeout(SHUTDOWN_TIMEOUT, all_stopped).await {
            Ok(stopped) if stopped.iter().all(|clean| *clean) => {}
            _ => tracing::warn!("some MCP servers lent by an editor may still run"),
        }
    }

    pub(crate) fn chat_ref(&self, chat_id: &str) -> Option<ChatMcpRef> {
        let state = self.state.lock();
        let has_tools = state
            .in_force(chat_id)
            .any(|lease| lease.tool_names().next().is_some());
        let has_skills = state
            .in_force(chat_id)
            .any(|lease| !lease.usable_skill_roots().is_empty());
        (has_tools || has_skills).then(|| ChatMcpRef {
            chat_id: chat_id.to_owned(),
            revision: state.chat_revisions.get(chat_id).copied().unwrap_or(0),
            has_skills,
        })
    }

    /// The tools of the chat's leases, without those published after the caller's catalog.
    pub(crate) fn tools(
        &self,
        chat: &ChatMcpRef,
        taken: &HashSet<String>,
    ) -> Vec<Box<dyn Tool + Send>> {
        let state = self.state.lock();
        let configured: HashSet<String> = taken.iter().map(|name| comparable(name)).collect();
        let mut used = configured.clone();
        used.extend(
            state
                .in_force(&chat.chat_id)
                .flat_map(|lease| lease.tool_names())
                .map(comparable),
        );
        let mut tools: Vec<Box<dyn Tool + Send>> = Vec::new();
        for lease in state.in_force(&chat.chat_id) {
            let Some(published) = lease
                .published
                .get()
                .filter(|published| published.revision <= chat.revision)
            else {
                continue;
            };
            for server in &published.servers {
                for (name, tool) in &server.tools {
                    let mut name = name.clone();
                    if configured.contains(&comparable(&name)) {
                        name = free_name(name, &used);
                        used.insert(comparable(&name));
                    }
                    tools.push(Box::new(LentTool {
                        lease: lease.clone(),
                        slot: server.slot.clone(),
                        server: server.name.clone(),
                        config_path: server.config_path.clone(),
                        name,
                        tool: tool.clone(),
                    }));
                }
            }
        }
        tools
    }
}

/// Waits for the end of the lease's servers. Whether they are known to be gone.
async fn stopped(lease: &Lease) -> bool {
    lease
        .progress
        .subscribe()
        .wait_for(|progress| matches!(progress, Progress::Refused(_) | Progress::Stopped { .. }))
        .await
        .is_ok_and(|progress| {
            *progress
                != Progress::Stopped {
                    clean: false,
                }
        })
}

const MAX_SLUG: usize = 24;

fn server_slug(name: &str) -> String {
    let words: Vec<String> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let mut slug = words.join("_");
    slug.truncate(MAX_SLUG);
    match slug.trim_end_matches('_') {
        "" => "server".into(),
        slug => slug.into(),
    }
}

/// Tools are also found without the `mcp_` prefix, so names must differ without it.
fn comparable(name: &str) -> String {
    name.strip_prefix("mcp_").unwrap_or(name).to_owned()
}

fn free_name(wanted: String, used: &HashSet<String>) -> String {
    let mut name = wanted.clone();
    let mut attempt = 0;
    while used.contains(&comparable(&name)) {
        attempt += 1;
        name = with_hash_suffix(&wanted, &format!("{wanted}#{attempt}"));
    }
    name
}

/// What an approval shows. The name alone would not do: a JetBrains IDE has a single tool, whose
/// `command` argument names the real one.
fn shown_call(tool: &str, args: &HashMap<String, serde_json::Value>) -> String {
    let args: BTreeMap<_, _> = args.iter().collect();
    let call = match args.first_key_value() {
        None => tool.to_owned(),
        Some((_, serde_json::Value::String(text))) if args.len() == 1 => format!("{tool} {text}"),
        Some(_) => format!("{tool} {}", serde_json::json!(args)),
    };
    let shown = refact_core::string_utils::safe_truncate(&call, MAX_SHOWN_CALL_BYTES);
    if shown.len() < call.len() {
        return format!("{shown}… ({} more bytes)", call.len() - shown.len());
    }
    call
}

/// The commands of a JetBrains IDE that change nothing, according to its own skills.
const LOOKING_COMMANDS: [&str; 4] = [
    "lint_files",
    "get_python_environment",
    "get_notebook_state",
    "wait_cell_execution",
];

/// Whether the call only looks. Nobody has to approve it then, unless privacy rules protect what
/// it shows. How the IDE reads an unusual command is unknown, so that one does not count.
fn only_looks(server: &str, tool: &str, args: &HashMap<String, serde_json::Value>) -> bool {
    let command = match args.get("command") {
        Some(serde_json::Value::String(command)) if args.len() == 1 => command,
        _ => return false,
    };
    let (name, options) = command.split_once(' ').unwrap_or((command, ""));
    let is_usual = |c: char| {
        c == ' ' || c.is_alphanumeric() || (c.is_ascii_graphic() && !";&|<>`".contains(c))
    };
    server == "jetbrains_air_ide"
        && tool == "execute_tool"
        && LOOKING_COMMANDS.contains(&name)
        && (options.is_empty() || options.starts_with("--"))
        && command.chars().all(is_usual)
        && !command.contains("$(")
}

const NOT_LENT: &str = "Request not sent: the editor no longer lends this MCP server";

struct LentTool {
    lease: Arc<Lease>,
    slot: Weak<Slot>,
    server: String,
    config_path: String,
    name: String,
    tool: McpTool,
}

impl LentTool {
    async fn call(
        &self,
        ccx: &AMutex<AtCommandsContext>,
        params: CallToolRequestParams,
    ) -> Result<CallToolResult, String> {
        let stop = {
            let ccx = ccx.lock().await;
            if !is_own_chat_turn(&ccx, &self.lease.chat_id) {
                return Err(
                    "Request not sent: only the chat the editor lent this MCP server to can use it"
                        .into(),
                );
            }
            ccx.execution_cancellation.clone()
        };
        let slot = self.slot.upgrade().filter(|_| self.lease.is_in_force());
        let slot = slot.ok_or(NOT_LENT)?;
        let running = tokio::select! {
            biased;
            () = stop.cancelled() => return Err("Request not sent: the call was stopped".into()),
            () = self.lease.ended.cancelled() => return Err(NOT_LENT.into()),
            running = slot.running() => running,
        };
        let (service, tools) = running.map_err(|failure| {
            format!(
                "Request not sent: the connection to the MCP server is lost and a new one failed: {}",
                failure.message
            )
        })?;
        if !tools.iter().any(|tool| tool.name == self.tool.name) {
            return Err("Request not sent: the MCP server no longer has this tool".into());
        }
        // The last check, and directly after it the request.
        if !self.lease.is_in_force() {
            return Err(NOT_LENT.into());
        }
        let call = tokio::time::timeout(
            CALL_TIMEOUT,
            service.call_tool_with_mrtr_max_rounds(params, MCP_MRTR_MAX_ROUNDS),
        );
        // Dropping the call tells the server that it is cancelled.
        let cause = tokio::select! {
            biased;
            result = call => match result {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(ServiceError::TransportClosed)) => {
                    "The connection ended. A new call connects again, no other step is needed"
                }
                Ok(Err(ServiceError::TransportSend(_))) => {
                    "The server could not be reached or refused the request. A new call connects \
                     again if that is needed"
                }
                Ok(Err(ServiceError::McpError(_))) => "The server answered with an error",
                Ok(Err(_)) => "The server gave no usable answer",
                Err(_) => "The server did not answer in time",
            },
            () = stop.cancelled() => "The call was stopped",
            () = self.lease.ended.cancelled() => {
                "The editor took the MCP server back during the call"
            }
        };
        Err(format!(
            "MCP call failed (tool '{}'): {cause}. Error details are withheld. External outcome is \
             unknown; this is not a confirmed success. The call was not repeated. Verify external \
             effects before explicitly deciding whether to retry.",
            self.name
        ))
    }
}

#[async_trait]
impl Tool for LentTool {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, serde_json::Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, model, bypass) = {
            let ccx = ccx.lock().await;
            (
                ccx.global_context.clone(),
                ccx.current_model.clone(),
                ccx.tool_access_bypass,
            )
        };
        let caps = gcx.caps_state.read().await.caps.clone();
        let supports_multimodality = caps.is_some_and(|caps| {
            resolve_chat_model(caps, &model).is_ok_and(|model| model.supports_multimodality)
        });
        let schema = serde_json::Value::Object(self.tool.input_schema.as_ref().clone());
        let mut arguments: serde_json::Map<_, _> = args.clone().into_iter().collect();
        coerce_args_to_schema(&mut arguments, &schema);
        check_mcp_privacy(
            &gcx,
            &self.config_path,
            &model,
            bypass,
            &schema,
            &serde_json::Value::Object(arguments.clone()),
        )?;
        let params = CallToolRequestParams::new(self.tool.name.clone()).with_arguments(arguments);
        let mut result = self.call(&ccx, params).await?;
        let failed = result.is_error.unwrap_or(false);
        if failed {
            // The model sees only the text.
            result.content.insert(0, ContentBlock::text("Error:"));
        }
        let mut message = mcp_result_message(
            tool_call_id,
            &self.config_path,
            &self.tool,
            mcp_result_content(result.content, supports_multimodality),
            result.structured_content,
        );
        if failed {
            // Not an `Err`: its text would be logged.
            message.tool_failed = Some(true);
            message.extra.remove("mcp");
        }
        Ok((false, vec![ContextEnum::ChatMessage(message)]))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            // The server's own hints, such as `readOnlyHint`, must not decide anything.
            annotations: None,
            ..mcp_tool_description(&self.name, &self.config_path, &self.tool)
        }
    }

    /// Not through `confirm_deny_rules`: matching against those logs the arguments.
    async fn match_against_confirm_deny(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        args: &HashMap<String, serde_json::Value>,
    ) -> Result<MatchConfirmDeny, String> {
        let command = args.get("command").and_then(serde_json::Value::as_str);
        let is_free = only_looks(&self.server, &self.tool.name, args)
            && shows_only_allowed_files(&ccx, &self.lease.cwd, command.unwrap_or_default()).await;
        let (result, rule) = if is_free {
            (MatchConfirmDenyResult::PASS, "")
        } else {
            (MatchConfirmDenyResult::CONFIRMATION, "*")
        };
        Ok(MatchConfirmDeny {
            result,
            command: shown_call(&self.tool.name, args),
            rule: rule.into(),
        })
    }

    fn has_config_path(&self) -> Option<String> {
        Some(self.config_path.clone())
    }

    fn config(&self) -> Result<ToolConfig, String> {
        Ok(ToolConfig::default())
    }
}

#[cfg(test)]
mod tests;
