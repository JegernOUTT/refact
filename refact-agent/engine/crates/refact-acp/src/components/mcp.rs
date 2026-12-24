//! MCP servers, folders with skills and an environment for commands that the client lends to one chat.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::TryFutureExt;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use crate::backend::{BackendError, EngineCall, EngineReply};
use crate::engine::Engine;

const TTL: Duration = Duration::from_secs(45);
const RENEW_EVERY: Duration = Duration::from_secs(15);
/// Servers may download themselves on their first start.
const START_TIMEOUT: Duration = Duration::from_secs(180);
const CREATE_ATTEMPTS: usize = 3;
const CREATE_AGAIN_AFTER: Duration = Duration::from_secs(1);
/// How long `release` waits for the engine, which cleans up by itself once the lease expires.
const RELEASE_WAIT: Duration = Duration::from_secs(5);
/// The engine refuses a lease with more, or with a relative one.
const MAX_SKILL_ROOTS: usize = 16;

/// `Debug` leaves out arguments, environment and headers: they can hold credentials.
#[derive(Clone, PartialEq, Eq)]
pub enum McpServer {
    Stdio {
        name: String,
        command: PathBuf,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        name: String,
        url: String,
        headers: Vec<(String, String)>,
    },
}

impl McpServer {
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio {
                name, ..
            }
            | Self::Http {
                name, ..
            } => name,
        }
    }

    /// What must not appear in a message about the server.
    fn secrets(&self) -> BTreeSet<&str> {
        let (own, pairs): (Vec<&str>, _) = match self {
            Self::Stdio {
                args,
                env,
                ..
            } => (args.iter().map(String::as_str).collect(), env),
            Self::Http {
                url,
                headers,
                ..
            } => (
                url.split_inclusive('?').chain([url.as_str()]).collect(),
                headers,
            ),
        };
        own.into_iter()
            .chain(pairs.iter().map(|(_, value)| value.as_str()))
            // `Bearer abc` may be quoted as `abc`.
            .flat_map(|secret| std::iter::once(secret).chain(secret.split_whitespace()))
            .filter(|secret| secret.len() > 3)
            .collect()
    }
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Stdio {
                ..
            } => "Stdio",
            Self::Http {
                ..
            } => "Http",
        };
        f.debug_struct(kind)
            .field("name", &self.name())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpStatus {
    pub name: String,
    /// The number of tools, or why there are none.
    pub result: Result<usize, String>,
}

/// Keeps what was lent available to the chat until released or dropped, also across engine restarts.
#[derive(Debug)]
pub struct McpLease {
    /// Absent when there was nothing to lend.
    keeper: Option<Keeper>,
}

#[derive(Debug)]
struct Keeper {
    task: JoinHandle<()>,
    renewals: mpsc::UnboundedSender<Renewal>,
    /// Ends the task, which then releases the lease.
    _stop: DropGuard,
}

/// What the engine says of a lease that it granted anew.
type Renewed = Result<Option<Value>, BackendError>;

/// Somebody wants the lease to be renewed now.
struct Renewal {
    /// Instead of the former ones.
    skill_roots: Option<Vec<PathBuf>>,
    done: oneshot::Sender<Renewed>,
}

/// What the engine needs to start the servers, again after it restarted.
struct Loan {
    engine: Engine,
    chat_id: String,
    request: Value,
}

struct Granted {
    lease_id: String,
    token: String,
}

impl McpLease {
    /// Returns once every server is connected or failed, so that the first prompt sees all tools.
    pub async fn attach(
        engine: Engine,
        chat_id: &str,
        cwd: &Path,
        client_name: &str,
        servers: Vec<McpServer>,
        skill_roots: Vec<PathBuf>,
        air_cli: AirCli,
    ) -> Result<(Self, Vec<McpStatus>), BackendError> {
        let environment = Environment::of_this_process();
        let mut statuses = Vec::new();
        let mut lent = Vec::new();
        for server in &servers {
            match environment.describe(server, cwd) {
                Ok(description) => lent.push(description),
                Err(reason) => statuses.push(McpStatus {
                    name: server.name().to_owned(),
                    result: Err(reason),
                }),
            }
        }
        let skill_roots = usable(skill_roots);
        if lent.is_empty() && skill_roots.is_empty() && air_cli.is_empty() {
            return Ok((
                Self {
                    keeper: None,
                },
                statuses,
            ));
        }
        let mut request = json!({
            "client": client_name,
            "ttl_ms": TTL.as_millis() as u64,
            "cwd": cwd,
            "skill_roots": skill_roots,
            "servers": lent,
        });
        if !air_cli.is_empty() {
            request["command_env"] = json!(air_cli.vars);
            request["command_path"] = json!(Vec::from_iter(air_cli.directory));
        }
        let loan = Loan {
            engine,
            chat_id: chat_id.to_owned(),
            request,
        };
        // The task owns the lease from the start, so that one granted to a caller who has given up
        // is still released.
        let stop = CancellationToken::new();
        let (sender, first) = oneshot::channel();
        let (renewals, asked) = mpsc::unbounded_channel();
        let keeper = Keeper {
            task: tokio::spawn(loan.keep(stop.clone(), sender, asked)),
            renewals,
            _stop: stop.drop_guard(),
        };
        let reply = first.await.unwrap_or_else(|_| {
            Err(BackendError::Unavailable(
                "the MCP servers could not be started".into(),
            ))
        })?;
        let failed = std::mem::take(&mut statuses);
        let statuses = servers
            .iter()
            .map(|server| {
                failed
                    .iter()
                    .find(|status| status.name == server.name())
                    .cloned()
                    .unwrap_or_else(|| status(server, &reply))
            })
            .collect();
        Ok((
            Self {
                keeper: Some(keeper),
            },
            statuses,
        ))
    }

    /// Lends these folders instead of the former ones. Resolves once the engine knows them.
    pub fn set_skill_roots(
        &self,
        roots: Vec<PathBuf>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send + 'static {
        self.renew(Some(roots)).map_ok(|_| ())
    }

    /// Makes sure that the engine, which may have restarted, has the lease. Resolves once it does,
    /// with the servers if they were started again.
    pub fn confirm(
        &self,
        servers: Vec<McpServer>,
    ) -> impl Future<Output = Result<Vec<McpStatus>, BackendError>> + Send + 'static {
        let renewed = self.keeper.is_some().then(|| self.renew(None));
        async move {
            let started = match renewed {
                Some(renewed) => renewed.await?,
                None => None,
            };
            let statuses = started.iter().flat_map(|reply| {
                let status = |server| status(server, reply);
                servers.iter().map(status)
            });
            Ok(statuses.collect())
        }
    }

    fn renew(
        &self,
        skill_roots: Option<Vec<PathBuf>>,
    ) -> impl Future<Output = Renewed> + Send + 'static {
        let (done, answer) = oneshot::channel();
        if let Some(keeper) = &self.keeper {
            // When the task is gone, `done` is dropped.
            let _ = keeper.renewals.send(Renewal {
                skill_roots,
                done,
            });
        }
        async {
            answer
                .await
                .unwrap_or_else(|_| Err(BackendError::Unavailable("the lease has ended".into())))
        }
    }

    pub async fn release(self) {
        let Some(Keeper {
            task,
            _stop,
            ..
        }) = self.keeper
        else {
            return;
        };
        drop(_stop);
        if tokio::time::timeout(RELEASE_WAIT, task).await.is_err() {
            tracing::warn!(
                "the engine has not confirmed yet that it stopped the client's MCP servers"
            );
        }
    }
}

impl Loan {
    async fn keep(
        mut self,
        stop: CancellationToken,
        first: oneshot::Sender<Result<Value, BackendError>>,
        mut renewals: mpsc::UnboundedReceiver<Renewal>,
    ) {
        let mut lease = match self.create().await {
            Ok((lease, reply)) => {
                let _ = first.send(Ok(reply));
                Some(lease)
            }
            Err(error) => {
                let _ = first.send(Err(error));
                return;
            }
        };
        loop {
            let mut waiting = None;
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                Some(renewal) = renewals.recv() => {
                    if let Some(roots) = renewal.skill_roots {
                        self.request["skill_roots"] = json!(usable(roots));
                    }
                    waiting = Some(renewal.done);
                }
                _ = sleep(RENEW_EVERY) => {}
            }
            let result = self.go_on(&mut lease).await;
            if let Err(error) = &result {
                tracing::warn!(chat = %self.chat_id, %error, "could not renew what the client lends");
            }
            if let Some(waiting) = waiting {
                let _ = waiting.send(result);
            }
        }
        if let Some(granted) = lease {
            let path = format!("{}/release", self.path(&granted));
            let call = EngineCall::post(path, json!({"token": granted.token}));
            if let Err(error) = self.engine.call(call).await {
                tracing::warn!(chat = %self.chat_id, %error, "the lease of the client's MCP servers was left to expire");
            }
        }
    }

    /// Renews the lease, or replaces one that the engine does not have any more.
    async fn go_on(&self, lease: &mut Option<Granted>) -> Renewed {
        if let Some(granted) = lease {
            if self.renew(granted).await? {
                return Ok(None);
            }
        }
        *lease = None;
        let (granted, reply) = self.create().await?;
        tracing::info!(chat = %self.chat_id, "the engine has again what the client lends");
        *lease = Some(granted);
        Ok(Some(reply))
    }

    fn path(&self, granted: &Granted) -> String {
        format!("/chats/{}/mcp-leases/{}", self.chat_id, granted.lease_id)
    }

    /// False once the engine no longer has the lease. Always says which folders are lent, so that a
    /// change which did not get through is made up for.
    async fn renew(&self, granted: &Granted) -> Result<bool, BackendError> {
        let path = format!("{}/renew", self.path(granted));
        let body = json!({"token": granted.token, "skill_roots": self.request["skill_roots"]});
        let reply = self.engine.call(EngineCall::post(path, body)).await?;
        match reply.status {
            404 | 410 => Ok(false),
            _ if reply.is_success() => Ok(true),
            _ => Err(refused(&reply)),
        }
    }

    async fn create(&self) -> Result<(Granted, Value), BackendError> {
        let mut request = self.request.clone();
        request["request_id"] = json!(Uuid::new_v4());
        let call = EngineCall::post(format!("/chats/{}/mcp-leases", self.chat_id), request)
            .timeout(START_TIMEOUT);
        let mut attempt = 1;
        let reply = loop {
            match self.engine.call(call.clone()).await {
                // The request id makes a second one return the lease of the first.
                Err(BackendError::OutcomeUnknown(_)) if attempt < CREATE_ATTEMPTS => {
                    attempt += 1;
                    sleep(CREATE_AGAIN_AFTER).await;
                }
                result => break result?,
            }
        };
        if !reply.is_success() {
            return Err(refused(&reply));
        }
        let text = |name: &str| reply.body[name].as_str().map(str::to_owned);
        match (text("lease_id"), text("token")) {
            (Some(lease_id), Some(token)) => Ok((
                Granted {
                    lease_id,
                    token,
                },
                reply.body,
            )),
            _ => Err(BackendError::Incompatible(
                "Refact did not confirm it. Update or restart Refact.".into(),
            )),
        }
    }
}

/// The folders as the engine accepts them.
fn usable(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut usable: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !root.is_absolute() || usable.len() == MAX_SKILL_ROOTS {
            tracing::warn!("a folder with skills was left out");
        } else if !usable.contains(&root) {
            usable.push(root);
        }
    }
    usable
}

/// The engine's own words are left out, because they may quote the request.
fn refused(reply: &EngineReply) -> BackendError {
    BackendError::Unavailable(match reply.status {
        404 => "Refact is too old for this, or the chat is gone".into(),
        status => format!("Refact refused it (status {status})"),
    })
}

fn status(server: &McpServer, reply: &Value) -> McpStatus {
    let row = reply["servers"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == server.name()));
    let result = match row {
        Some(row) if row["status"] == "connected" => {
            Ok(row["tool_count"].as_u64().unwrap_or_default() as usize)
        }
        Some(row) => {
            let reason = ["message", "code", "status"]
                .iter()
                .find_map(|key| row[*key].as_str())
                .unwrap_or("it did not start");
            Err(without_secrets(reason, server))
        }
        None => Err("Refact did not report on it".into()),
    };
    McpStatus {
        name: server.name().to_owned(),
        result,
    }
}

fn without_secrets(text: &str, server: &McpServer) -> String {
    // The longest first, or a part of one could remain.
    let mut secrets: Vec<_> = server.secrets().into_iter().collect();
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
        .iter()
        .fold(text.to_owned(), |text, secret| text.replace(secret, "…"))
}

const AIR_CLI: &str = "AIR_CLI_";

/// What JetBrains Air gives its agent for the program `air-ide`, which steers the IDE: variables,
/// one of them a token, and the program's directory in `PATH`. Not `Debug` because of the token.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AirCli {
    vars: BTreeMap<String, String>,
    directory: Option<PathBuf>,
}

impl AirCli {
    #[cfg(not(test))]
    pub fn of_this_process() -> Self {
        Self::among(std::env::vars_os(), &Environment::of_this_process())
    }

    /// The tests may themselves run in Air.
    #[cfg(test)]
    pub fn of_this_process() -> Self {
        tests::GIVEN_BY_AIR.with_borrow(Clone::clone)
    }

    fn among(vars: impl Iterator<Item = (OsString, OsString)>, environment: &Environment) -> Self {
        let vars: BTreeMap<_, _> = vars
            .filter(|(name, _)| is_air_cli(name))
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        if vars.is_empty() {
            // The program could not do anything, and may be the user's own.
            return Self::default();
        }
        let program = environment.find(Path::new("air-ide"), Path::new(""));
        Self {
            vars,
            directory: program.and_then(|program| program.parent().map(Path::to_owned)),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }

    /// Keeps it from a program that outlives this process: Air means this one agent.
    pub fn withhold_from(command: &mut std::process::Command) {
        for (name, _) in std::env::vars_os().filter(|(name, _)| is_air_cli(name)) {
            command.env_remove(name);
        }
        let own = Self::of_this_process().directory;
        if let (Some(own), Some(path)) = (own, std::env::var_os("PATH")) {
            let others = std::env::split_paths(&path).filter(|directory| *directory != own);
            // Joining what was split does not fail.
            if let Ok(path) = std::env::join_paths(others) {
                command.env("PATH", path);
            }
        }
    }
}

fn is_air_cli(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    let start = name.get(..AIR_CLI.len()).unwrap_or_default();
    start == AIR_CLI || (cfg!(windows) && start.eq_ignore_ascii_case(AIR_CLI))
}

/// Where commands are found. The editor starts this process, so it is what the user expects.
struct Environment {
    path: Option<String>,
    /// `PATHEXT` on Windows: the endings that make a file a command.
    endings: Vec<String>,
}

impl Environment {
    fn of_this_process() -> Self {
        let endings = if cfg!(windows) {
            std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
        } else {
            String::new()
        };
        Self {
            path: std::env::var("PATH").ok(),
            endings: endings
                .split(';')
                .filter(|ending| !ending.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }

    /// The server as the engine expects it, or why it cannot start.
    fn describe(&self, server: &McpServer, cwd: &Path) -> Result<Value, String> {
        let pairs = |pairs: &[(String, String)]| -> Vec<Value> {
            pairs
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect()
        };
        match server {
            McpServer::Http {
                name,
                url,
                headers,
            } => Ok(json!({"type": "http", "name": name, "url": url, "headers": pairs(headers)})),
            McpServer::Stdio {
                name,
                command,
                args,
                env,
            } => {
                let command = self
                    .find(command, cwd)
                    .ok_or_else(|| format!("the command {} was not found", command.display()))?;
                let mut env = pairs(env);
                let has_path = env.iter().any(|pair| {
                    let name = pair["name"].as_str().unwrap_or_default();
                    name == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH"))
                });
                if let Some(path) = self.path.as_ref().filter(|_| !has_path) {
                    env.push(json!({"name": "PATH", "value": path}));
                }
                Ok(json!({
                    "type": "stdio", "name": name, "command": command, "args": args, "env": env,
                }))
            }
        }
    }

    fn find(&self, command: &Path, cwd: &Path) -> Option<PathBuf> {
        let is_bare = command.components().count() == 1 && !command.is_absolute();
        if !is_bare {
            return self.executable(&cwd.join(command));
        }
        std::env::split_paths(self.path.as_deref()?)
            .filter(|directory| directory.is_absolute())
            .find_map(|directory| self.executable(&directory.join(command)))
    }

    /// The file itself, or with one of the endings.
    fn executable(&self, file: &Path) -> Option<PathBuf> {
        let has_ending = file.extension().and_then(OsStr::to_str).is_some_and(|own| {
            self.endings
                .iter()
                .any(|ending| ending.trim_start_matches('.').eq_ignore_ascii_case(own))
        });
        if self.endings.is_empty() || has_ending {
            return is_executable(file).then(|| file.to_owned());
        }
        self.endings
            .iter()
            .map(|ending| {
                let mut name = file.as_os_str().to_owned();
                name.push(ending);
                PathBuf::from(name)
            })
            .find(|file| is_executable(file))
    }
}

#[cfg(unix)]
fn is_executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    file.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(file: &Path) -> bool {
    file.is_file()
}

#[cfg(test)]
mod tests;
