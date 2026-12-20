//! Supervisor for the private `--desktop-worker` processes behind Computer Use.
//!
//! A chat with Computer Use on owns at most one worker: the running engine image
//! started with [`super::WORKER_ARG`] and spoken to over its own pipes, one JSON
//! object per line. The worker starts when the user turns Computer Use on, leaves
//! after an idle period without ending the session and is replaced by a new
//! generation after a crash or a stall. A request is never sent twice: a written
//! request whose answer is lost is reported as `effect_unknown`. Every operation
//! outside [`OBSERVE_OPS`] holds the physical-input slot until the worker answers:
//! the controller's own slot plus a per-user lock file shared by every engine on
//! the same display, so input from different chats and engines never interleaves.
//! A chat can keep the slot across several operations with `hold_input`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use refact_python_kernel::client::{running_image_program, RunningImageError};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How long a written request may wait for its answer before the worker counts as stalled.
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(120);

/// Operations that only observe. The worker runs them concurrently; every other
/// operation waits for the physical-input slot.
pub const OBSERVE_OPS: &[&str] = &[
    "list_apps",
    "list_windows",
    "get_window_state",
    "get_desktop_state",
    "get_screen_size",
    "get_cursor_position",
    "get_accessibility_tree",
    "zoom",
    "verify_state",
    "check_permissions",
    "health_report",
    "clipboard_read",
    "describe",
    "ping",
    "request_permissions",
];

/// Worker operations whose data is not a driver tool result.
const WORKER_OPS: &[&str] = &["describe", "ping", "request_permissions"];
/// Operations that may leave a key or mouse button down after they answer.
const PRESS_OPS: &[&str] = &["mouse_button_down", "keyboard_down"];
const CANCEL_OP: &str = "cancel";
const PROTOCOL: u64 = 1;
const MAX_ATTEMPTS: u32 = 3;
const STDERR_TAIL_BYTES: usize = 8 * 1024;
const STDERR_LINE_BYTES: usize = 4 * 1024;
const ERROR_TAIL_BYTES: usize = 400;

/// The desktop session environment handed to the worker and the apps it launches.
const FORWARDED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "DESKTOP_SESSION",
    "DBUS_SESSION_BUS_ADDRESS",
    "AT_SPI_BUS_ADDRESS",
    "NO_AT_BRIDGE",
    "GTK_IM_MODULE",
    "QT_IM_MODULE",
    "XMODIFIERS",
    "REFACT_DESKTOP_WORKER_LOG",
    "RUST_BACKTRACE",
    "SystemRoot",
    "WINDIR",
    "SYSTEMDRIVE",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "USERNAME",
    "USERDOMAIN",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "PUBLIC",
    "PATHEXT",
    "ComSpec",
];
const FORWARDED_ENV_PREFIXES: &[&str] = &["LC_", "XDG_"];

pub fn uses_physical_input(op: &str) -> bool {
    !OBSERVE_OPS.contains(&op)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tuning {
    pub handshake: Duration,
    pub grace: Duration,
    pub stop_wait: Duration,
    pub idle: Duration,
    pub hold_idle: Duration,
    pub drain: Duration,
    pub max_reply_bytes: usize,
    pub max_request_bytes: usize,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(30),
            grace: Duration::from_secs(8),
            stop_wait: Duration::from_secs(2),
            idle: Duration::from_secs(15 * 60),
            hold_idle: Duration::from_secs(30),
            drain: Duration::from_millis(500),
            max_reply_bytes: 64 << 20,
            max_request_bytes: 16 << 20,
        }
    }
}

fn fail(code: &str, message: impl std::fmt::Display) -> String {
    format!("{code}: {message}")
}

fn desktop_off() -> String {
    fail(
        "desktop_off",
        "Computer Use is not on for this chat; the user can start it from the chat",
    )
}

fn seconds(duration: Duration) -> String {
    format!("{}s", duration.as_secs_f64())
}

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A started worker process, as seen by its supervisor.
pub(crate) trait WorkerProcess: Send {
    fn process_id(&self) -> Option<u32>;
    /// Starts killing the process; repeated calls are harmless.
    fn terminate(&mut self);
    /// Resolves once the process has ended, describing how. Cancel-safe.
    fn exited(&mut self) -> BoxFuture<'_, String>;
}

pub(crate) struct Spawned {
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    pub stderr: Option<Box<dyn AsyncRead + Send + Unpin>>,
    pub process: Box<dyn WorkerProcess>,
}

/// Starts desktop workers. Tests replace the process with in-memory pipes.
pub(crate) trait Launcher: Send + Sync {
    /// A check that starts nothing; `Err` carries the reason shown to the user.
    fn availability(&self) -> Result<(), String>;
    fn launch(&self) -> Result<Spawned, String>;
    /// The lock file that engines driving the same display take for input.
    fn input_lock(&self) -> Option<PathBuf>;
}

#[derive(Default)]
pub(crate) struct ProcessLauncher;

impl Launcher for ProcessLauncher {
    fn availability(&self) -> Result<(), String> {
        host_availability(
            super::installed(),
            std::env::var_os("DISPLAY"),
            std::env::var_os("WAYLAND_DISPLAY"),
        )
    }

    fn launch(&self) -> Result<Spawned, String> {
        let program = running_image_program().map_err(|error| match error {
            RunningImageError::Changed(_) => "the engine binary was replaced or removed since \
                this engine started; restart the engine to use Computer Use"
                .to_string(),
            RunningImageError::Inspect(error) => {
                format!("cannot identify the engine binary to start the desktop worker: {error}")
            }
        })?;
        let mut command = tokio::process::Command::new(program);
        command
            .arg(super::WORKER_ARG)
            .env_clear()
            .envs(worker_env(std::env::vars_os()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("cannot start the desktop worker: {error}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("the desktop worker started without its pipes".into());
        };
        Ok(Spawned {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: Some(Box::new(stderr)),
            process: Box::new(child),
        })
    }

    fn input_lock(&self) -> Option<PathBuf> {
        Some(input_lock_path(
            std::env::var_os("DISPLAY"),
            std::env::var_os("WAYLAND_DISPLAY"),
        ))
    }
}

/// A stable per-user path shared by every engine that drives the same display.
fn input_lock_path(display: Option<OsString>, wayland: Option<OsString>) -> PathBuf {
    let mut digest = Sha256::new();
    digest.update(b"refact-desktop-input-v1\0");
    if cfg!(target_os = "linux") {
        for value in [display, wayland] {
            let value = value.unwrap_or_default();
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(value.as_encoded_bytes());
        }
    }
    let key = hex::encode(&digest.finalize()[..8]);
    crate::host::paths::cache_root()
        .join("desktop")
        .join(format!("input-{key}.lock"))
}

fn open_input_lock(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Waits for the shared input lock without blocking the runtime; dropping the
/// future gives up the wait. The operating system releases the lock when the
/// returned file is closed or the engine exits.
async fn lock_input_file(path: &Path) -> Result<File, String> {
    let refuse = |error: &dyn std::fmt::Display| {
        fail(
            "unavailable",
            format!(
                "the shared desktop input lock {} cannot be used: {error}",
                path.display()
            ),
        )
    };
    let file = open_input_lock(path).map_err(|error| refuse(&error))?;
    let mut pause = Duration::from_millis(5);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => return Err(refuse(&error)),
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// Exclusive use of the display's physical input: this controller's slot plus,
/// for real workers, the lock shared with other engines on the same display.
struct InputSlot {
    _shared: Option<File>,
    _local: OwnedMutexGuard<()>,
}

fn host_availability(
    installed: bool,
    display: Option<OsString>,
    wayland: Option<OsString>,
) -> Result<(), String> {
    if !installed {
        return Err("Computer Use is not included in this build of Refact".into());
    }
    let present = |value: &Option<OsString>| value.as_ref().is_some_and(|value| !value.is_empty());
    if cfg!(target_os = "linux") && !present(&display) && !present(&wayland) {
        return Err(
            "no graphical session: neither DISPLAY nor WAYLAND_DISPLAY is set for the engine"
                .into(),
        );
    }
    Ok(())
}

fn worker_env(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = vars
        .into_iter()
        .filter(|(name, value)| {
            !value.is_empty()
                && name.to_str().is_some_and(|name| {
                    FORWARDED_ENV
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(name))
                        || FORWARDED_ENV_PREFIXES
                            .iter()
                            .any(|prefix| name.starts_with(prefix))
                })
        })
        .collect();
    env.push(("CUA_DRIVER_RS_TELEMETRY_ENABLED".into(), "false".into()));
    env.push(("DO_NOT_TRACK".into(), "1".into()));
    env
}

impl WorkerProcess for tokio::process::Child {
    fn process_id(&self) -> Option<u32> {
        self.id()
    }

    fn terminate(&mut self) {
        if let Err(error) = self.start_kill() {
            tracing::debug!("the desktop worker was already gone when killed: {error}");
        }
    }

    fn exited(&mut self) -> BoxFuture<'_, String> {
        Box::pin(async move {
            match self.wait().await {
                Ok(status) => status.to_string(),
                Err(error) => format!("could not be waited for: {error}"),
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Directive {
    Run,
    Retire,
    Kill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Running,
    Retiring,
    Finished,
}

enum Outcome {
    Answer(Value),
    Lost { written: bool, reason: String },
}

struct Request {
    line: Option<Vec<u8>>,
    written: bool,
    reply: Option<oneshot::Sender<Outcome>>,
    slot: Option<Arc<InputSlot>>,
    /// Set once nobody waits for the answer of the written request.
    orphan: Option<Orphan>,
}

/// The deadline a written request keeps after its caller went away.
struct Orphan {
    due: Instant,
    /// Why the worker is restarted when the act is still unanswered at `due`;
    /// `None` for the controller's cancellation of an act, then forgotten.
    restart: Option<String>,
}

impl Request {
    fn settle(self, outcome: Outcome) {
        if let Some(reply) = self.reply {
            let _ = reply.send(outcome);
        }
    }
}

struct Table {
    phase: Phase,
    reason: Option<String>,
    requests: HashMap<u64, Request>,
    retiring_input: Option<Arc<InputSlot>>,
}

/// One generation of a chat's worker process.
pub(crate) struct Worker {
    generation: u64,
    pid: Option<u32>,
    ids: Arc<AtomicU64>,
    table: Mutex<Table>,
    outgoing: Mutex<Option<mpsc::UnboundedSender<u64>>>,
    directive: watch::Sender<Directive>,
    finished: watch::Receiver<bool>,
    activity: Mutex<Instant>,
    /// Asks the supervisor to look at the request table again.
    wakeup: Notify,
}

impl Worker {
    fn is_running(&self) -> bool {
        self.table.lock().phase == Phase::Running
    }

    /// Queues a request for the writer. When this generation no longer takes
    /// requests the input slot is handed back so the caller can try a fresh one.
    fn submit(
        &self,
        id: u64,
        line: Vec<u8>,
        slot: Option<Arc<InputSlot>>,
    ) -> Result<oneshot::Receiver<Outcome>, Option<Arc<InputSlot>>> {
        let mut table = self.table.lock();
        let outgoing = self.outgoing.lock();
        let Some(sender) = outgoing.as_ref().filter(|_| table.phase == Phase::Running) else {
            return Err(slot);
        };
        let (reply, receiver) = oneshot::channel();
        table.requests.insert(
            id,
            Request {
                line: Some(line),
                written: false,
                reply: Some(reply),
                slot,
                orphan: None,
            },
        );
        if sender.send(id).is_err() {
            return Err(table.requests.remove(&id).and_then(|request| request.slot));
        }
        *self.activity.lock() = Instant::now();
        Ok(receiver)
    }

    /// The caller stopped waiting. A request that never reached the worker is
    /// withdrawn. A written one keeps its input slot until the worker answers or
    /// exits, and the worker is asked to cancel it. It also keeps the caller's
    /// deadline `due`: an act still unanswered then means the worker stalled, so
    /// the supervisor restarts it and the slot cannot be held forever, while a
    /// cancellation still unanswered then is forgotten.
    fn abandon(&self, id: u64, op: &str, deadline: Duration, due: Option<Instant>) {
        let mut table = self.table.lock();
        let Some(request) = table.requests.get_mut(&id) else {
            return;
        };
        if !request.written {
            table.requests.remove(&id);
            drop(table);
            self.wakeup.notify_one();
            return;
        }
        request.reply = None;
        request.orphan = due.map(|due| Orphan {
            due,
            restart: Some(format!("`{op}` got no answer within {}", seconds(deadline))),
        });
        if table.phase == Phase::Running {
            let outgoing = self.outgoing.lock();
            if let Some(sender) = outgoing.as_ref() {
                let cancel = self.ids.fetch_add(1, Ordering::Relaxed);
                let line = json!({
                    "id": cancel.to_string(),
                    "op": CANCEL_OP,
                    "args": {"id": id.to_string()},
                });
                table.requests.insert(
                    cancel,
                    Request {
                        line: Some(format!("{line}\n").into_bytes()),
                        written: false,
                        reply: None,
                        slot: None,
                        orphan: due.map(|due| Orphan {
                            due,
                            restart: None,
                        }),
                    },
                );
                if sender.send(cancel).is_err() {
                    table.requests.remove(&cancel);
                }
            }
        }
        drop(table);
        self.wakeup.notify_one();
    }

    /// When the first request nobody waits for runs out of time.
    fn overdue_at(&self) -> Option<Instant> {
        let table = self.table.lock();
        if table.phase != Phase::Running {
            return None;
        }
        table
            .requests
            .values()
            .filter_map(|request| request.orphan.as_ref().map(|orphan| orphan.due))
            .min()
    }

    /// Settles the requests nobody waits for whose deadline passed. A cancellation
    /// is forgotten; an act still unanswered means the worker stalled, so it is
    /// killed, and the act keeps its input slot until the worker has exited.
    fn reap_overdue(&self) {
        let now = Instant::now();
        let stalled = {
            let mut table = self.table.lock();
            let mut stalled = None;
            table.requests.retain(|_, request| match &request.orphan {
                Some(orphan) if orphan.due <= now => match &orphan.restart {
                    Some(late) => {
                        stalled.get_or_insert_with(|| late.clone());
                        true
                    }
                    None => false,
                },
                _ => true,
            });
            stalled
        };
        if let Some(late) = stalled {
            tracing::warn!(
                generation = self.generation,
                "{late} after its caller left; restarting the desktop worker"
            );
            self.kill(&format!("the desktop worker was restarted after {late}"));
        }
    }

    /// The caller's deadline passed. Returns whether the request had been written,
    /// or `None` when its outcome arrived in the meantime.
    fn expire(&self, id: u64) -> Option<bool> {
        let mut table = self.table.lock();
        let request = table.requests.get_mut(&id)?;
        if request.written {
            request.reply = None;
            return Some(true);
        }
        table.requests.remove(&id);
        drop(table);
        self.wakeup.notify_one();
        Some(false)
    }

    /// Closes the worker's input; the supervisor kills it after the grace period.
    fn retire(&self, reason: &str) {
        self.escalate(Directive::Retire, reason);
    }

    fn kill(&self, reason: &str) {
        self.escalate(Directive::Kill, reason);
    }

    fn escalate(&self, directive: Directive, reason: &str) {
        let withdrawn: Vec<Request> = {
            let mut table = self.table.lock();
            if table.phase == Phase::Finished {
                return;
            }
            table.phase = Phase::Retiring;
            if table.reason.is_none() {
                table.reason = Some(reason.to_string());
            }
            let unwritten: Vec<u64> = table
                .requests
                .iter()
                .filter(|(_, request)| !request.written)
                .map(|(id, _)| *id)
                .collect();
            unwritten
                .into_iter()
                .filter_map(|id| table.requests.remove(&id))
                .collect()
        };
        *self.outgoing.lock() = None;
        for request in withdrawn {
            request.settle(Outcome::Lost {
                written: false,
                reason: reason.to_string(),
            });
        }
        self.directive.send_if_modified(|current| {
            let raise = *current < directive;
            if raise {
                *current = directive;
            }
            raise
        });
    }

    async fn wait_finished(&self, limit: Duration) {
        let mut finished = self.finished.clone();
        let _ = tokio::time::timeout(limit, finished.wait_for(|done| *done)).await;
    }

    fn idle_deadline(&self, idle: Duration) -> Option<Instant> {
        let table = self.table.lock();
        (table.phase == Phase::Running && table.requests.is_empty())
            .then(|| *self.activity.lock() + idle)
    }

    fn deliver(&self, line: &[u8]) {
        let answer: Value = match serde_json::from_slice(line) {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!(
                    generation = self.generation,
                    "the desktop worker wrote a line that is not JSON: {error}"
                );
                return;
            }
        };
        let id = answer
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<u64>().ok());
        let Some(id) = id else {
            tracing::warn!(
                generation = self.generation,
                "the desktop worker wrote a line without a request id"
            );
            return;
        };
        let request = self.table.lock().requests.remove(&id);
        *self.activity.lock() = Instant::now();
        // The table may have emptied, which lets the idle timer run again.
        self.wakeup.notify_one();
        match request {
            Some(request) => request.settle(Outcome::Answer(answer)),
            None => tracing::warn!(
                generation = self.generation,
                id,
                "the desktop worker answered a request nobody waits for"
            ),
        }
    }
}

struct Session {
    epoch: u64,
    receipts: Arc<super::semantic::Receipts>,
    /// Cancelled when the user's session ends; workers come and go within it.
    token: CancellationToken,
    worker: Option<Arc<Worker>>,
    spawning: Arc<AsyncMutex<()>>,
    hold: HoldCell,
    holding: Arc<AsyncMutex<()>>,
}

impl Session {
    fn retire_worker(&self, reason: &str) {
        let hold = self.hold.lock().take();
        if let Some(worker) = &self.worker {
            // EOF cleanup can still send input. Keep both display locks until the worker exits.
            if let Some(hold) = hold.filter(|h| h.pressed) {
                let mut table = worker.table.lock();
                if table.phase != Phase::Finished {
                    table.retiring_input = Some(hold.slot);
                }
            }
            worker.retire(reason);
        }
    }

    fn close(&self, reason: &str) {
        self.token.cancel();
        self.retire_worker(reason);
    }
}

/// Input kept by one chat between operations.
struct Hold {
    id: u64,
    slot: Arc<InputSlot>,
    touched: Instant,
    /// A key or mouse button may be down under this hold, so it no longer
    /// expires while the chat is quiet: other input must not run while it is
    /// pressed.
    pressed: bool,
}

type HoldCell = Arc<Mutex<Option<Hold>>>;

enum Lookup {
    Live(Arc<Worker>),
    Spawn(Arc<AsyncMutex<()>>),
}

enum Waited {
    Done(Result<Value, String>),
    Undelivered(String),
}

/// Desktop sessions of one engine: chat-bound workers and the physical-input slot.
pub(crate) struct Controller {
    launcher: Arc<dyn Launcher>,
    tuning: Tuning,
    sessions: Mutex<HashMap<String, Session>>,
    input: Arc<AsyncMutex<()>>,
    ids: Arc<AtomicU64>,
    epochs: AtomicU64,
    generations: AtomicU64,
    verdict: Mutex<Option<String>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Default for Controller {
    fn default() -> Self {
        Self::new(Arc::new(ProcessLauncher), Tuning::default())
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        for (_, session) in self.sessions.get_mut().drain() {
            session.close("the engine is shutting down");
        }
    }
}

/// Undoes a `start` that did not finish, including one whose caller went away.
struct StartGuard<'a> {
    controller: &'a Controller,
    chat_id: &'a str,
    epoch: u64,
    armed: bool,
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.controller.discard(self.chat_id, self.epoch);
        }
    }
}

impl Controller {
    pub(crate) fn new(launcher: Arc<dyn Launcher>, tuning: Tuning) -> Self {
        Self {
            launcher,
            tuning,
            sessions: Mutex::new(HashMap::new()),
            input: Arc::new(AsyncMutex::new(())),
            ids: Arc::new(AtomicU64::new(1)),
            epochs: AtomicU64::new(1),
            generations: AtomicU64::new(1),
            verdict: Mutex::new(None),
            tasks: Mutex::default(),
        }
    }

    fn track(&self, task: JoinHandle<()>) {
        let mut tasks = self.tasks.lock();
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }

    pub(crate) fn is_enabled(&self, chat_id: &str) -> bool {
        self.sessions.lock().contains_key(chat_id)
    }

    /// Cancelled when this chat's current Computer Use session ends.
    pub(crate) fn session_token(&self, chat_id: &str) -> Option<CancellationToken> {
        self.sessions
            .lock()
            .get(chat_id)
            .map(|session| session.token.clone())
    }

    pub(crate) fn status(&self, chat_id: &str) -> Value {
        let enabled = self.is_enabled(chat_id);
        let reason = self
            .launcher
            .availability()
            .err()
            .or_else(|| self.verdict.lock().clone());
        let mut status = json!({"enabled": enabled, "available": reason.is_none()});
        if let Some(reason) = reason {
            status["reason"] = Value::String(reason);
        }
        status
    }

    /// Turns Computer Use on for the chat and waits until its worker is ready.
    pub(crate) async fn start(&self, chat_id: &str) -> Result<(), String> {
        if chat_id.is_empty() {
            return Err(fail("invalid_request", "Computer Use belongs to a chat"));
        }
        self.launcher
            .availability()
            .map_err(|reason| fail("unavailable", reason))?;
        let (epoch, created) = {
            let mut sessions = self.sessions.lock();
            match sessions.get(chat_id) {
                Some(session) => (session.epoch, false),
                None => {
                    let epoch = self.epochs.fetch_add(1, Ordering::Relaxed);
                    sessions.insert(
                        chat_id.to_string(),
                        Session {
                            epoch,
                            receipts: Arc::default(),
                            token: CancellationToken::new(),
                            worker: None,
                            spawning: Arc::default(),
                            hold: HoldCell::default(),
                            holding: Arc::default(),
                        },
                    );
                    (epoch, true)
                }
            }
        };
        let mut guard = StartGuard {
            controller: self,
            chat_id,
            epoch,
            armed: created,
        };
        self.ensure_worker(chat_id, epoch).await?;
        guard.armed = false;
        Ok(())
    }

    /// Removes a session that `start` created but did not finish.
    fn discard(&self, chat_id: &str, epoch: u64) {
        let session = {
            let mut sessions = self.sessions.lock();
            let current = sessions
                .get(chat_id)
                .is_some_and(|session| session.epoch == epoch);
            if current {
                sessions.remove(chat_id)
            } else {
                None
            }
        };
        let Some(session) = session else {
            return;
        };
        session.close("Computer Use did not finish starting");
    }

    pub(super) fn operation(&self, chat_id: &str) -> (Option<u64>, Arc<super::semantic::Receipts>) {
        self.sessions
            .lock()
            .get(chat_id)
            .map(|session| (Some(session.epoch), session.receipts.clone()))
            .unwrap_or_default()
    }

    #[cfg(test)]
    async fn stop(&self, chat_id: &str, reason: &str) {
        self.stop_session(chat_id, self.epoch(chat_id), reason)
            .await;
    }

    pub(super) async fn stop_session(&self, chat_id: &str, epoch: Option<u64>, reason: &str) {
        if let Some(worker) = self.end_session(chat_id, epoch, reason) {
            worker.wait_finished(self.tuning.stop_wait).await;
        }
    }

    pub(crate) fn end(&self, chat_id: &str, reason: &str) -> Option<Arc<Worker>> {
        self.end_session(chat_id, self.epoch(chat_id), reason)
    }

    fn end_session(&self, chat_id: &str, epoch: Option<u64>, reason: &str) -> Option<Arc<Worker>> {
        let session = {
            let mut sessions = self.sessions.lock();
            if sessions.get(chat_id)?.epoch != epoch? {
                return None;
            }
            sessions.remove(chat_id)?
        };
        session.close(reason);
        session.worker
    }

    pub(super) fn failed_release(&self, chat_id: &str, epoch: Option<u64>) {
        let sessions = self.sessions.lock();
        if let Some(session) = sessions.get(chat_id).filter(|s| Some(s.epoch) == epoch) {
            session.retire_worker("a held input could not be released at run end");
            session.receipts.forget_worker_button(chat_id);
        }
    }

    /// Keeps the physical input for the chat across operations, for example from
    /// a mouse button press to its release or through a clipboard edit, until
    /// `release_input` or the end of the session. Other chats and engines wait
    /// meanwhile. A hold under which no key or mouse button was pressed also ends
    /// after `hold_idle` without a desktop request from the chat; a hold with a
    /// press does not, as handing the input over would run other input with the
    /// key or button still down.
    pub(crate) async fn hold_input(&self, chat_id: &str) -> Result<(), String> {
        self.hold_in_session(chat_id, self.epoch(chat_id)).await
    }

    pub(super) async fn hold_in_session(
        &self,
        chat_id: &str,
        epoch: Option<u64>,
    ) -> Result<(), String> {
        let epoch = epoch.ok_or_else(desktop_off)?;
        let (holding, token) = {
            let sessions = self.sessions.lock();
            match sessions.get(chat_id) {
                Some(session) if session.epoch == epoch => {
                    (session.holding.clone(), session.token.clone())
                }
                _ => return Err(desktop_off()),
            }
        };
        let _holding = tokio::select! {
            biased;
            _=token.cancelled()=>return Err(desktop_off()),
            guard=holding.lock()=>guard,
        };
        if self.held_slot(chat_id, epoch, false).is_some() {
            return Ok(());
        }
        let slot = tokio::select! {
            biased;
            _=token.cancelled()=>return Err(desktop_off()),
            input=self.acquire_input()=>Arc::new(input?),
        };
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        let cell = {
            let sessions = self.sessions.lock();
            match sessions.get(chat_id) {
                Some(session) if session.epoch == epoch => {
                    *session.hold.lock() = Some(Hold {
                        id,
                        slot,
                        touched: Instant::now(),
                        pressed: false,
                    });
                    session.hold.clone()
                }
                _ => return Err(desktop_off()),
            }
        };
        self.track(tokio::spawn(expire_hold(cell, id, self.tuning.hold_idle)));
        Ok(())
    }

    /// Gives up the chat's held input; returns whether there was one.
    pub(crate) fn release_input(&self, chat_id: &str) -> bool {
        self.release_in_session(chat_id, self.epoch(chat_id))
    }

    pub(super) fn release_in_session(&self, chat_id: &str, epoch: Option<u64>) -> bool {
        self.sessions
            .lock()
            .get(chat_id)
            .filter(|session| Some(session.epoch) == epoch)
            .is_some_and(|session| session.hold.lock().take().is_some())
    }

    /// The input held in the chat's session `epoch`, if any; marks the hold as in
    /// use and, for an operation that may leave a key or mouse button down, as
    /// pressed.
    fn held_slot(&self, chat_id: &str, epoch: u64, presses: bool) -> Option<Arc<InputSlot>> {
        let cell = self
            .sessions
            .lock()
            .get(chat_id)
            .filter(|session| session.epoch == epoch)?
            .hold
            .clone();
        let mut hold = cell.lock();
        let hold = hold.as_mut()?;
        hold.touched = Instant::now();
        hold.pressed |= presses;
        Some(hold.slot.clone())
    }

    async fn acquire_input(&self) -> Result<InputSlot, String> {
        let local = self.input.clone().lock_owned().await;
        let shared = match self.launcher.input_lock() {
            Some(path) => Some(lock_input_file(&path).await?),
            None => None,
        };
        Ok(InputSlot {
            _shared: shared,
            _local: local,
        })
    }

    pub(crate) async fn raw(
        &self,
        chat_id: &str,
        op: &str,
        args: Value,
        deadline: Duration,
    ) -> Result<Value, String> {
        self.raw_in_session(chat_id, self.epoch(chat_id), op, args, deadline)
            .await
    }

    pub(super) async fn raw_in_session(
        &self,
        chat_id: &str,
        epoch: Option<u64>,
        op: &str,
        args: Value,
        deadline: Duration,
    ) -> Result<Value, String> {
        check_op(op)?;
        let args = match args {
            Value::Null => Value::Object(Map::new()),
            Value::Object(_) => args,
            _ => {
                return Err(fail(
                    "invalid_request",
                    format!("arguments for `{op}` must be an object"),
                ))
            }
        };
        let epoch = epoch.ok_or_else(desktop_off)?;
        let token = self
            .sessions
            .lock()
            .get(chat_id)
            .filter(|s| s.epoch == epoch)
            .map(|s| s.token.clone())
            .ok_or_else(desktop_off)?;
        // Any request from the chat keeps its held input from expiring, and a
        // press keeps it until it is released.
        let presses = PRESS_OPS.contains(&op);
        self.held_slot(chat_id, epoch, presses);
        let input = uses_physical_input(op);
        let mut slot = None;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let id = self.ids.fetch_add(1, Ordering::Relaxed);
            let line = encode_request(id, op, &args, self.tuning.max_request_bytes)?;
            let worker = self.ensure_worker(chat_id, epoch).await?;
            if input && slot.is_none() {
                slot = Some(match self.held_slot(chat_id, epoch, presses) {
                    Some(held) => held,
                    None => tokio::select! {
                        biased;
                        _=token.cancelled()=>return Err(desktop_off()),
                        input=self.acquire_input()=>Arc::new(input?),
                    },
                });
            }
            if self.epoch(chat_id) != Some(epoch) {
                return Err(desktop_off());
            }
            let receiver = match worker.submit(id, line, slot.take()) {
                Ok(receiver) => receiver,
                Err(returned) => {
                    slot = returned;
                    if attempt < MAX_ATTEMPTS {
                        continue;
                    }
                    return Err(fail(
                        "not_dispatched",
                        format!("the desktop worker kept stopping before `{op}` could be sent"),
                    ));
                }
            };
            match await_answer(&worker, id, op, receiver, deadline).await {
                Waited::Done(result) => return result,
                Waited::Undelivered(reason) => {
                    if self.epoch(chat_id) != Some(epoch) {
                        return Err(desktop_off());
                    }
                    if attempt >= MAX_ATTEMPTS {
                        return Err(fail(
                            "not_dispatched",
                            format!("`{op}` was not delivered because {reason}"),
                        ));
                    }
                }
            }
        }
    }

    /// Identifies the chat's current Computer Use session; a new start gets a new one.
    pub(super) fn epoch(&self, chat_id: &str) -> Option<u64> {
        self.sessions
            .lock()
            .get(chat_id)
            .map(|session| session.epoch)
    }

    fn lookup(&self, chat_id: &str, epoch: u64) -> Result<Lookup, String> {
        let sessions = self.sessions.lock();
        let session = sessions
            .get(chat_id)
            .filter(|session| session.epoch == epoch)
            .ok_or_else(desktop_off)?;
        Ok(match &session.worker {
            Some(worker) if worker.is_running() => Lookup::Live(worker.clone()),
            _ => Lookup::Spawn(session.spawning.clone()),
        })
    }

    async fn ensure_worker(&self, chat_id: &str, epoch: u64) -> Result<Arc<Worker>, String> {
        let spawning = match self.lookup(chat_id, epoch)? {
            Lookup::Live(worker) => return Ok(worker),
            Lookup::Spawn(spawning) => spawning,
        };
        let _spawning = spawning.lock().await;
        if let Lookup::Live(worker) = self.lookup(chat_id, epoch)? {
            return Ok(worker);
        }
        let worker = self.spawn_worker(chat_id).await?;
        let accepted = {
            let mut sessions = self.sessions.lock();
            match sessions.get_mut(chat_id) {
                Some(session) if session.epoch == epoch => {
                    session.worker = Some(worker.clone());
                    true
                }
                _ => false,
            }
        };
        if !accepted {
            worker.retire("Computer Use was turned off while its desktop worker started");
            return Err(desktop_off());
        }
        Ok(worker)
    }

    fn refuse(&self, reason: String) -> String {
        tracing::warn!("Computer Use is unavailable: {reason}");
        let error = fail("unavailable", &reason);
        *self.verdict.lock() = Some(reason);
        error
    }

    async fn spawn_worker(&self, chat_id: &str) -> Result<Arc<Worker>, String> {
        let generation = self.generations.fetch_add(1, Ordering::Relaxed);
        let Spawned {
            stdin,
            stdout,
            stderr,
            mut process,
        } = self
            .launcher
            .launch()
            .map_err(|reason| self.refuse(reason))?;
        let tail = Arc::new(Mutex::new(Tail::default()));
        let mut stderr =
            stderr.map(|stderr| tokio::spawn(drain_stderr(stderr, tail.clone(), generation)));
        let mut stdout = BufReader::new(stdout);
        let mut partial = Vec::new();
        let first = tokio::time::timeout(
            self.tuning.handshake,
            read_frame(&mut stdout, &mut partial, self.tuning.max_reply_bytes),
        )
        .await;
        let failure = match first {
            Ok(Ok(Some(line))) => match parse_hello(&line) {
                Ok(Hello::Ready) => None,
                Ok(Hello::Unavailable(reason)) => Some((reason, true)),
                Err(reason) => Some((reason, false)),
            },
            Ok(Ok(None)) => Some((
                "the desktop worker exited during startup".to_string(),
                false,
            )),
            Ok(Err(error)) => Some((
                format!("the desktop worker's startup output is unreadable: {error}"),
                false,
            )),
            Err(_) => Some((
                format!(
                    "the desktop worker did not become ready within {}",
                    seconds(self.tuning.handshake)
                ),
                false,
            )),
        };
        if let Some((reason, reported)) = failure {
            if !reported {
                process.terminate();
            }
            let status = match tokio::time::timeout(self.tuning.grace, process.exited()).await {
                Ok(status) => Some(status),
                Err(_) => {
                    process.terminate();
                    None
                }
            };
            if let Some(task) = stderr.as_mut() {
                if tokio::time::timeout(self.tuning.drain, &mut *task)
                    .await
                    .is_err()
                {
                    task.abort();
                }
            }
            let mut detail = reason;
            if !reported {
                if let Some(status) = status {
                    detail = format!("{detail} ({status})");
                }
                let tail = tail.lock().last(ERROR_TAIL_BYTES).to_string();
                if !tail.is_empty() {
                    detail = format!("{detail}: {tail}");
                }
            }
            return Err(self.refuse(detail));
        }
        *self.verdict.lock() = None;
        let (queue, requests) = mpsc::unbounded_channel();
        let (directive, directive_rx) = watch::channel(Directive::Run);
        let (finished, finished_rx) = watch::channel(false);
        let worker = Arc::new(Worker {
            generation,
            pid: process.process_id(),
            ids: self.ids.clone(),
            table: Mutex::new(Table {
                phase: Phase::Running,
                reason: None,
                requests: HashMap::new(),
                retiring_input: None,
            }),
            outgoing: Mutex::new(Some(queue)),
            directive,
            finished: finished_rx,
            activity: Mutex::new(Instant::now()),
            wakeup: Notify::new(),
        });
        let writer = tokio::spawn(write_requests(worker.clone(), stdin, requests));
        let reader = tokio::spawn(read_answers(
            worker.clone(),
            stdout,
            partial,
            self.tuning.max_reply_bytes,
        ));
        self.track(tokio::spawn(supervise(Supervision {
            worker: worker.clone(),
            process,
            directive: directive_rx,
            reader,
            writer,
            stderr,
            tail,
            tuning: self.tuning,
            finished,
        })));
        tracing::info!(chat_id, generation, pid = ?worker.pid, "the desktop worker is ready");
        Ok(worker)
    }
}

/// Drops a hold once its chat has made no desktop request for `idle`. A hold
/// under which a key or mouse button was pressed is left to `release_input` or
/// the end of the session, so another chat never gets the input with it down.
async fn expire_hold(cell: HoldCell, id: u64, idle: Duration) {
    loop {
        let deadline = match cell.lock().as_ref() {
            Some(hold) if hold.id == id && !hold.pressed => hold.touched + idle,
            _ => return,
        };
        tokio::time::sleep_until(deadline).await;
        let mut hold = cell.lock();
        let ours = hold
            .as_ref()
            .is_some_and(|hold| hold.id == id && !hold.pressed);
        let expired = ours
            && hold
                .as_ref()
                .is_some_and(|hold| hold.touched + idle <= Instant::now());
        if expired {
            *hold = None;
            tracing::warn!(
                "released held desktop input after {} without a desktop request",
                seconds(idle)
            );
        }
        if expired || !ours {
            return;
        }
    }
}

/// Clears a caller's interest in its request when the caller goes away; the
/// worker keeps the request's deadline `due`.
struct Abandon<'a> {
    worker: &'a Worker,
    id: u64,
    op: &'a str,
    deadline: Duration,
    due: Option<Instant>,
    armed: bool,
}

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.worker
                .abandon(self.id, self.op, self.deadline, self.due);
        }
    }
}

async fn await_answer(
    worker: &Worker,
    id: u64,
    op: &str,
    mut receiver: oneshot::Receiver<Outcome>,
    deadline: Duration,
) -> Waited {
    let dropped = || Outcome::Lost {
        written: true,
        reason: "the desktop worker dropped the request".to_string(),
    };
    let due = Instant::now().checked_add(deadline);
    let mut guard = Abandon {
        worker,
        id,
        op,
        deadline,
        due,
        armed: true,
    };
    let answered = match due {
        Some(due) => tokio::time::timeout_at(due, &mut receiver).await,
        None => Ok((&mut receiver).await),
    };
    let outcome = match answered {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => dropped(),
        Err(_) => {
            guard.armed = false;
            match worker.expire(id) {
                None => receiver.try_recv().unwrap_or_else(|_| dropped()),
                Some(false) => {
                    return Waited::Done(Err(fail(
                        "not_dispatched",
                        format!(
                            "`{op}` was not sent to the desktop worker within {}",
                            seconds(deadline)
                        ),
                    )));
                }
                Some(true) => {
                    let late = format!("`{op}` got no answer within {}", seconds(deadline));
                    tracing::warn!(
                        generation = worker.generation,
                        "{late}; restarting the desktop worker"
                    );
                    worker.kill(&format!("the desktop worker was restarted after {late}"));
                    return Waited::Done(Err(fail(
                        "timeout",
                        format!(
                            "{late}; the desktop worker was restarted and the effect is unknown, \
                             so check the application before repeating it"
                        ),
                    )));
                }
            }
        }
    };
    guard.armed = false;
    match outcome {
        Outcome::Answer(answer) => Waited::Done(answer_value(op, answer)),
        Outcome::Lost {
            written: false,
            reason,
        } => Waited::Undelivered(reason),
        Outcome::Lost {
            written: true,
            reason,
        } => Waited::Done(Err(fail(
            "effect_unknown",
            format!(
                "`{op}` got no answer because {reason}; it may have taken effect, so check the \
                 application before repeating it"
            ),
        ))),
    }
}

fn check_op(op: &str) -> Result<(), String> {
    let valid = !op.is_empty()
        && op.len() <= 64
        && op
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if !valid {
        let shown: String = op.chars().take(64).collect();
        return Err(fail(
            "invalid_request",
            format!("{shown:?} is not a desktop operation"),
        ));
    }
    if op == CANCEL_OP {
        return Err(fail(
            "invalid_request",
            "`cancel` is reserved for the desktop controller",
        ));
    }
    Ok(())
}

#[derive(Serialize)]
struct WireRequest<'a> {
    id: String,
    op: &'a str,
    args: &'a Value,
}

fn encode_request(id: u64, op: &str, args: &Value, max: usize) -> Result<Vec<u8>, String> {
    let request = WireRequest {
        id: id.to_string(),
        op,
        args,
    };
    let mut line = serde_json::to_vec(&request)
        .map_err(|error| fail("invalid_request", format!("cannot encode `{op}`: {error}")))?;
    line.push(b'\n');
    if line.len() > max {
        return Err(fail(
            "invalid_request",
            format!(
                "the `{op}` request takes {} bytes; the desktop worker accepts at most {max}",
                line.len()
            ),
        ));
    }
    Ok(line)
}

/// Turns a worker answer into the value or error returned by `raw`.
fn answer_value(op: &str, mut answer: Value) -> Result<Value, String> {
    let Some(answer) = answer.as_object_mut() else {
        return Err(fail(
            "protocol",
            format!("the desktop worker sent a malformed answer to `{op}`"),
        ));
    };
    match answer.get("ok").and_then(Value::as_bool) {
        Some(true) => {}
        Some(false) => {
            let code = answer
                .get("code")
                .and_then(Value::as_str)
                .filter(|code| !code.is_empty())
                .unwrap_or("driver_error");
            let text = answer
                .get("error")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or("the desktop worker could not run the operation");
            return Err(fail(code, text));
        }
        None => {
            return Err(fail(
                "protocol",
                format!("the desktop worker sent a malformed answer to `{op}`"),
            ))
        }
    }
    let data = answer.remove("data").unwrap_or(Value::Null);
    let images = match answer.remove("images") {
        Some(Value::Array(images)) if !images.is_empty() => Some(images),
        _ => None,
    };
    let mut data = match data {
        Value::Object(data) => data,
        other => return Ok(with_images(other, images)),
    };
    if WORKER_OPS.contains(&op) {
        return Ok(with_images(Value::Object(data), images));
    }
    if data.get("is_error").and_then(Value::as_bool) == Some(true) {
        let text = data
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("the desktop driver refused `{op}`"));
        return Err(match data.get("error_code").and_then(Value::as_str) {
            Some(code) if !code.is_empty() => fail(code, text),
            _ => text,
        });
    }
    let text = match data.remove("text") {
        Some(Value::String(text)) if !text.is_empty() => Some(text),
        _ => None,
    };
    let mut value = match data.remove("structured") {
        Some(Value::Object(structured)) => structured,
        _ => {
            let mut value = Map::new();
            value.insert(
                "text".into(),
                Value::String(text.clone().unwrap_or_default()),
            );
            value
        }
    };
    if let Some(action) = data.remove("action").filter(|action| !action.is_null()) {
        value.insert("action".into(), action);
    }
    if let Some(text) = text {
        value.entry("text").or_insert(Value::String(text));
    }
    if data.get("degraded").and_then(Value::as_bool) == Some(true) {
        value.insert("degraded".into(), Value::Bool(true));
    }
    Ok(with_images(Value::Object(value), images))
}

fn with_images(data: Value, images: Option<Vec<Value>>) -> Value {
    let Some(images) = images else {
        return data;
    };
    match data {
        Value::Object(mut data) => {
            data.insert("images".into(), Value::Array(images));
            Value::Object(data)
        }
        Value::Null => json!({ "images": images }),
        other => json!({ "value": other, "images": images }),
    }
}

enum Hello {
    Ready,
    Unavailable(String),
}

fn parse_hello(line: &[u8]) -> Result<Hello, String> {
    let hello: Value = serde_json::from_slice(line)
        .map_err(|error| format!("the desktop worker's first line is not JSON: {error}"))?;
    match hello.get("event").and_then(Value::as_str) {
        Some("ready") => match hello.get("protocol").and_then(Value::as_u64) {
            Some(PROTOCOL) => Ok(Hello::Ready),
            other => Err(format!(
                "the desktop worker speaks protocol {other:?}, expected {PROTOCOL}"
            )),
        },
        Some("unavailable") => Ok(Hello::Unavailable(
            hello
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .unwrap_or("the desktop worker cannot control this desktop")
                .to_string(),
        )),
        _ => Err("the desktop worker did not start with a ready or unavailable line".into()),
    }
}

/// Reads one `\n`-terminated line. Bytes of an unfinished line stay in `partial`,
/// so the read can be resumed.
async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    partial: &mut Vec<u8>,
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if partial.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the output ended inside a line",
            ));
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if partial.len() + take > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("a line is longer than {max} bytes"),
            ));
        }
        partial.extend_from_slice(&chunk[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(std::mem::take(partial)));
        }
    }
}

async fn write_requests(
    worker: Arc<Worker>,
    mut stdin: Box<dyn AsyncWrite + Send + Unpin>,
    mut queue: mpsc::UnboundedReceiver<u64>,
) {
    while let Some(id) = queue.recv().await {
        let line = {
            let mut table = worker.table.lock();
            if table.phase != Phase::Running {
                let reason = table.reason.clone().unwrap_or_default();
                if let Some(request) = table.requests.remove(&id) {
                    request.settle(Outcome::Lost {
                        written: false,
                        reason,
                    });
                }
                continue;
            }
            match table.requests.get_mut(&id) {
                Some(request) => {
                    request.written = true;
                    request.line.take()
                }
                None => continue,
            }
        };
        let Some(line) = line else {
            continue;
        };
        let mut written = stdin.write_all(&line).await;
        if written.is_ok() {
            written = stdin.flush().await;
        }
        if let Err(error) = written {
            worker.kill(&format!("writing to the desktop worker failed: {error}"));
            return;
        }
    }
    if let Err(error) = stdin.shutdown().await {
        tracing::debug!(
            generation = worker.generation,
            "closing the desktop worker's input: {error}"
        );
    }
}

enum ReadEnd {
    Closed,
    Failed(String),
}

async fn read_answers(
    worker: Arc<Worker>,
    mut stdout: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    mut partial: Vec<u8>,
    max: usize,
) -> ReadEnd {
    loop {
        match read_frame(&mut stdout, &mut partial, max).await {
            Ok(Some(line)) => worker.deliver(&line),
            Ok(None) => return ReadEnd::Closed,
            Err(error) => {
                return ReadEnd::Failed(format!("its output is unreadable: {error}"));
            }
        }
    }
}

#[derive(Default)]
struct Tail {
    text: String,
}

impl Tail {
    fn push(&mut self, line: &str) {
        self.text.push_str(line);
        self.text.push('\n');
        if self.text.len() > STDERR_TAIL_BYTES {
            let mut cut = self.text.len() - STDERR_TAIL_BYTES;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.text.drain(..cut);
        }
    }

    fn last(&self, limit: usize) -> &str {
        let text = self.text.trim_end();
        let mut start = text.len().saturating_sub(limit);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text[start..].trim_start()
    }
}

async fn drain_stderr(
    mut stderr: Box<dyn AsyncRead + Send + Unpin>,
    tail: Arc<Mutex<Tail>>,
    generation: u64,
) {
    let mut chunk = vec![0u8; 4096];
    let mut line = Vec::new();
    loop {
        let read = match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        for byte in &chunk[..read] {
            if *byte == b'\n' {
                record_stderr(&tail, generation, &line);
                line.clear();
            } else if line.len() < STDERR_LINE_BYTES {
                line.push(*byte);
            }
        }
    }
    record_stderr(&tail, generation, &line);
}

fn record_stderr(tail: &Mutex<Tail>, generation: u64, line: &[u8]) {
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end();
    if text.is_empty() {
        return;
    }
    tracing::info!(target: "desktop_worker", generation, "{text}");
    tail.lock().push(text);
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

struct Supervision {
    worker: Arc<Worker>,
    process: Box<dyn WorkerProcess>,
    directive: watch::Receiver<Directive>,
    reader: JoinHandle<ReadEnd>,
    writer: JoinHandle<()>,
    stderr: Option<JoinHandle<()>>,
    tail: Arc<Mutex<Tail>>,
    tuning: Tuning,
    finished: watch::Sender<bool>,
}

/// Owns one worker process: applies retire/kill directives and idle exit, kills
/// it when a request nobody waits for outlives its deadline, then reaps the
/// process and settles every request it left unanswered.
async fn supervise(supervision: Supervision) {
    let Supervision {
        worker,
        mut process,
        mut directive,
        mut reader,
        writer,
        stderr,
        tail,
        tuning,
        finished,
    } = supervision;
    let mut kill_at: Option<Instant> = None;
    let mut exit: Option<String> = None;
    let mut read_end: Option<ReadEnd> = None;
    loop {
        let idle_at = worker.idle_deadline(tuning.idle);
        let overdue_at = worker.overdue_at();
        tokio::select! {
            status = process.exited() => {
                exit = Some(status);
                break;
            }
            end = &mut reader => {
                read_end = Some(end.unwrap_or_else(|error| {
                    ReadEnd::Failed(format!("its reader stopped: {error}"))
                }));
                break;
            }
            changed = directive.changed() => {
                if changed.is_err() {
                    break;
                }
                let current = *directive.borrow_and_update();
                match current {
                    Directive::Run => {}
                    Directive::Retire => {
                        kill_at.get_or_insert(Instant::now() + tuning.grace);
                    }
                    Directive::Kill => process.terminate(),
                }
            }
            _ = sleep_until(kill_at) => {
                kill_at = None;
                process.terminate();
            }
            _ = sleep_until(idle_at) => {
                if worker.idle_deadline(tuning.idle).is_some_and(|at| at <= Instant::now()) {
                    worker.retire("the desktop worker was idle");
                }
            }
            _ = sleep_until(overdue_at) => worker.reap_overdue(),
            _ = worker.wakeup.notified() => {}
        }
    }
    if matches!(read_end, Some(ReadEnd::Failed(_))) {
        process.terminate();
    }
    let exit = match exit {
        Some(exit) => exit,
        None => match tokio::time::timeout(tuning.grace, process.exited()).await {
            Ok(exit) => exit,
            Err(_) => {
                process.terminate();
                tokio::time::timeout(tuning.grace, process.exited())
                    .await
                    .unwrap_or_else(|_| "it did not exit after being killed".to_string())
            }
        },
    };
    if read_end.is_none() {
        read_end = Some(
            match tokio::time::timeout(tuning.drain, &mut reader).await {
                Ok(end) => end.unwrap_or_else(|error| {
                    ReadEnd::Failed(format!("its reader stopped: {error}"))
                }),
                Err(_) => {
                    reader.abort();
                    ReadEnd::Failed("its output stayed open after it exited".to_string())
                }
            },
        );
    }
    if let Some(mut stderr) = stderr {
        if tokio::time::timeout(tuning.drain, &mut stderr)
            .await
            .is_err()
        {
            stderr.abort();
        }
    }
    let mut detail = match &read_end {
        Some(ReadEnd::Failed(why)) => format!("the desktop worker failed: {why} ({exit})"),
        _ => format!("the desktop worker ended ({exit})"),
    };
    let tail = tail.lock().last(ERROR_TAIL_BYTES).to_string();
    if !tail.is_empty() {
        detail = format!("{detail}: {tail}");
    }
    let (pending, reason, intended) = {
        let mut table = worker.table.lock();
        table.phase = Phase::Finished;
        table.retiring_input.take();
        let intended = table.reason.is_some();
        let reason = table.reason.get_or_insert_with(|| detail.clone()).clone();
        (std::mem::take(&mut table.requests), reason, intended)
    };
    *worker.outgoing.lock() = None;
    writer.abort();
    if intended {
        tracing::info!(generation = worker.generation, "{reason}; {detail}");
    } else {
        tracing::warn!(generation = worker.generation, "{detail}");
    }
    for (_, request) in pending {
        let written = request.written;
        request.settle(Outcome::Lost {
            written,
            reason: reason.clone(),
        });
    }
    let _ = finished.send(true);
}

#[cfg(test)]
pub(crate) mod testing {
    //! An in-memory desktop worker that the test drives line by line.

    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use parking_lot::Mutex;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
    use tokio::sync::{mpsc, watch};
    use tokio::task::JoinHandle;

    use super::{BoxFuture, Launcher, Spawned, WorkerProcess};

    /// What a fake worker writes first.
    pub(crate) enum Hello {
        Ready,
        Unavailable(&'static str),
        Crash(&'static str),
        Silent,
    }

    /// The test's end of one fake worker process.
    pub(crate) struct Remote {
        requests: mpsc::UnboundedReceiver<Value>,
        replies: mpsc::UnboundedSender<Vec<u8>>,
        input_closed: watch::Receiver<bool>,
        killed: watch::Receiver<bool>,
    }

    impl Remote {
        pub(crate) async fn request(&mut self) -> Value {
            tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
                .await
                .expect("the worker receives a request in time")
                .expect("the fake worker is running")
        }

        pub(crate) fn has_no_request(&mut self) -> bool {
            self.requests.try_recv().is_err()
        }

        pub(crate) fn send_line(&self, line: &str) {
            let _ = self.replies.send(format!("{line}\n").into_bytes());
        }

        pub(crate) fn reply(&self, reply: Value) {
            self.send_line(&reply.to_string());
        }

        pub(crate) fn answer(&self, request: &Value, data: Value) {
            self.reply(json!({"id": request["id"], "ok": true, "data": data, "images": []}));
        }

        pub(crate) async fn input_closed(&mut self) {
            let closed = self.input_closed.wait_for(|closed| *closed);
            tokio::time::timeout(Duration::from_secs(5), closed)
                .await
                .expect("the controller closes the worker's input in time")
                .expect("the fake worker saw its input close");
        }

        pub(crate) async fn killed(&mut self) {
            let killed = self.killed.wait_for(|killed| *killed);
            tokio::time::timeout(Duration::from_secs(5), killed)
                .await
                .expect("the controller kills the worker in time")
                .expect("the fake process records its kill");
        }

        pub(crate) fn was_killed(&self) -> bool {
            *self.killed.borrow()
        }

        /// Ends the fake worker as if its process exited on its own.
        pub(crate) fn exit(self) {}
    }

    pub(crate) struct FakeLauncher {
        hellos: Mutex<VecDeque<Hello>>,
        availability: Mutex<Result<(), String>>,
        input_lock: Mutex<Option<PathBuf>>,
        exit_on_eof: AtomicBool,
        launches: AtomicUsize,
        remotes: mpsc::UnboundedSender<Remote>,
    }

    impl FakeLauncher {
        pub(crate) fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Remote>) {
            let (remotes, spawned) = mpsc::unbounded_channel();
            let launcher = Self {
                hellos: Mutex::new(VecDeque::new()),
                availability: Mutex::new(Ok(())),
                input_lock: Mutex::new(None),
                exit_on_eof: AtomicBool::new(true),
                launches: AtomicUsize::new(0),
                remotes,
            };
            (Arc::new(launcher), spawned)
        }

        pub(crate) fn next_hello(&self, hello: Hello) {
            self.hellos.lock().push_back(hello);
        }

        pub(crate) fn set_availability(&self, availability: Result<(), String>) {
            *self.availability.lock() = availability;
        }

        /// Makes input wait for `path` as engines sharing a display do.
        pub(crate) fn share_input_lock(&self, path: PathBuf) {
            *self.input_lock.lock() = Some(path);
        }

        /// Workers launched from now on keep running after their input closes.
        pub(crate) fn ignore_eof(&self) {
            self.exit_on_eof.store(false, Ordering::SeqCst);
        }

        pub(crate) fn launches(&self) -> usize {
            self.launches.load(Ordering::SeqCst)
        }
    }

    impl Launcher for FakeLauncher {
        fn availability(&self) -> Result<(), String> {
            self.availability.lock().clone()
        }

        fn input_lock(&self) -> Option<PathBuf> {
            self.input_lock.lock().clone()
        }

        fn launch(&self) -> Result<Spawned, String> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            let hello = self.hellos.lock().pop_front().unwrap_or(Hello::Ready);
            let (stdin, worker_stdin) = tokio::io::duplex(1 << 16);
            let (worker_stdout, stdout) = tokio::io::duplex(1 << 16);
            let (worker_stderr, stderr) = tokio::io::duplex(1 << 16);
            let (requests_tx, requests) = mpsc::unbounded_channel();
            let (replies, replies_rx) = mpsc::unbounded_channel();
            let (input_closed_tx, input_closed) = watch::channel(false);
            let (killed_tx, killed) = watch::channel(false);
            let task = tokio::spawn(fake_worker(FakeWorker {
                hello,
                exit_on_eof: self.exit_on_eof.load(Ordering::SeqCst),
                stdin: worker_stdin,
                stdout: worker_stdout,
                stderr: worker_stderr,
                requests: requests_tx,
                replies: replies_rx,
                input_closed: input_closed_tx,
            }));
            let _ = self.remotes.send(Remote {
                requests,
                replies,
                input_closed,
                killed,
            });
            Ok(Spawned {
                stdin: Box::new(stdin),
                stdout: Box::new(stdout),
                stderr: Some(Box::new(stderr)),
                process: Box::new(FakeProcess {
                    task,
                    killed: killed_tx,
                    exit: None,
                }),
            })
        }
    }

    struct FakeProcess {
        task: JoinHandle<()>,
        killed: watch::Sender<bool>,
        exit: Option<String>,
    }

    /// Like `kill_on_drop` for a real child.
    impl Drop for FakeProcess {
        fn drop(&mut self) {
            self.terminate();
        }
    }

    impl WorkerProcess for FakeProcess {
        fn process_id(&self) -> Option<u32> {
            Some(4242)
        }

        fn terminate(&mut self) {
            if self.exit.is_none() && !self.task.is_finished() {
                self.killed.send_replace(true);
                self.task.abort();
            }
        }

        fn exited(&mut self) -> BoxFuture<'_, String> {
            Box::pin(async move {
                if self.exit.is_none() {
                    let status = match (&mut self.task).await {
                        Ok(()) => "exit status: 0".to_string(),
                        Err(error) if error.is_cancelled() => "signal: 9 (SIGKILL)".to_string(),
                        Err(error) => format!("panicked: {error}"),
                    };
                    self.exit = Some(status);
                }
                self.exit.clone().unwrap_or_default()
            })
        }
    }

    struct FakeWorker {
        hello: Hello,
        exit_on_eof: bool,
        stdin: DuplexStream,
        stdout: DuplexStream,
        stderr: DuplexStream,
        requests: mpsc::UnboundedSender<Value>,
        replies: mpsc::UnboundedReceiver<Vec<u8>>,
        input_closed: watch::Sender<bool>,
    }

    async fn fake_worker(worker: FakeWorker) {
        let FakeWorker {
            hello,
            exit_on_eof,
            stdin,
            mut stdout,
            mut stderr,
            requests,
            mut replies,
            input_closed,
        } = worker;
        match hello {
            Hello::Ready => {
                let ready = b"{\"event\":\"ready\",\"protocol\":1}\n";
                if stdout.write_all(ready).await.is_err() {
                    return;
                }
            }
            Hello::Unavailable(reason) => {
                let line = json!({"event": "unavailable", "reason": reason});
                let _ = stdout.write_all(format!("{line}\n").as_bytes()).await;
                return;
            }
            Hello::Crash(message) => {
                let _ = stderr.write_all(format!("{message}\n").as_bytes()).await;
                return;
            }
            Hello::Silent => std::future::pending::<()>().await,
        }
        let mut lines = BufReader::new(stdin).lines();
        let mut open = true;
        loop {
            tokio::select! {
                line = lines.next_line(), if open => match line {
                    Ok(Some(line)) => {
                        let request: Value =
                            serde_json::from_str(&line).expect("the controller writes JSON lines");
                        let _ = requests.send(request);
                    }
                    _ => {
                        open = false;
                        input_closed.send_replace(true);
                        if exit_on_eof {
                            return;
                        }
                    }
                },
                reply = replies.recv() => match reply {
                    Some(bytes) => {
                        if stdout.write_all(&bytes).await.is_err() {
                            return;
                        }
                    }
                    None => return,
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{json, Value};
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::testing::{FakeLauncher, Hello, Remote};
    use super::*;

    fn tuning() -> Tuning {
        Tuning {
            handshake: Duration::from_secs(5),
            grace: Duration::from_secs(5),
            stop_wait: Duration::from_secs(5),
            idle: Duration::from_secs(3600),
            hold_idle: Duration::from_secs(3600),
            drain: Duration::from_millis(200),
            max_reply_bytes: 1 << 20,
            max_request_bytes: 1 << 16,
        }
    }

    fn controller(launcher: &Arc<FakeLauncher>, tuning: Tuning) -> Arc<Controller> {
        Arc::new(Controller::new(launcher.clone(), tuning))
    }

    async fn worker(remotes: &mut mpsc::UnboundedReceiver<Remote>) -> Remote {
        tokio::time::timeout(Duration::from_secs(5), remotes.recv())
            .await
            .expect("a worker starts in time")
            .expect("the launcher is alive")
    }

    fn spawn_raw(
        desktop: &Arc<Controller>,
        chat: &str,
        op: &str,
        args: Value,
    ) -> JoinHandle<Result<Value, String>> {
        spawn_raw_within(desktop, chat, op, args, DEFAULT_DEADLINE)
    }

    fn spawn_raw_within(
        desktop: &Arc<Controller>,
        chat: &str,
        op: &str,
        args: Value,
        deadline: Duration,
    ) -> JoinHandle<Result<Value, String>> {
        let desktop = desktop.clone();
        let (chat, op) = (chat.to_string(), op.to_string());
        tokio::spawn(async move { desktop.raw(&chat, &op, args, deadline).await })
    }

    fn cua(structured: Value) -> Value {
        json!({
            "structured": structured,
            "action": null,
            "text": "",
            "is_error": false,
            "error_code": null,
            "degraded": false,
        })
    }

    #[tokio::test]
    async fn start_launches_one_worker_per_chat_and_raw_speaks_the_wire_protocol() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("chat").await.unwrap();
        desktop.start("chat").await.unwrap();
        assert_eq!(launcher.launches(), 1);
        assert_eq!(
            desktop.status("chat"),
            json!({"enabled": true, "available": true})
        );
        let mut remote = worker(&mut remotes).await;
        let call = spawn_raw(
            &desktop,
            "chat",
            "get_window_state",
            json!({"pid": 7, "window_id": 9}),
        );
        let request = remote.request().await;
        assert_eq!(request["op"], "get_window_state");
        assert_eq!(request["args"], json!({"pid": 7, "window_id": 9}));
        assert!(
            request["id"]
                .as_str()
                .is_some_and(|id| id.parse::<u64>().is_ok()),
            "{request}"
        );
        remote.reply(json!({
            "id": request["id"],
            "ok": true,
            "data": {
                "structured": {"window_id": 9, "elements": []},
                "action": {"effect": "none"},
                "text": "1 window",
                "is_error": false,
                "error_code": null,
                "degraded": true,
            },
            "images": [{"m_type": "image/png", "m_content": "iVBORw0KGgo="}],
        }));
        assert_eq!(
            call.await.unwrap(),
            Ok(json!({
                "window_id": 9,
                "elements": [],
                "action": {"effect": "none"},
                "text": "1 window",
                "degraded": true,
                "images": [{"m_type": "image/png", "m_content": "iVBORw0KGgo="}],
            }))
        );
    }

    #[tokio::test]
    async fn operations_need_the_user_started_session() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        let error = desktop
            .raw("chat", "list_windows", json!({}), DEFAULT_DEADLINE)
            .await
            .unwrap_err();
        assert!(error.starts_with("desktop_off: "), "{error}");
        assert_eq!(launcher.launches(), 0);
        assert_eq!(
            desktop.status("chat"),
            json!({"enabled": false, "available": true})
        );
        desktop.start("chat").await.unwrap();
        let remote = worker(&mut remotes).await;
        desktop
            .stop("chat", "Computer Use was turned off for this chat")
            .await;
        assert!(!desktop.is_enabled("chat"));
        let error = desktop
            .raw("chat", "list_windows", json!({}), DEFAULT_DEADLINE)
            .await
            .unwrap_err();
        assert!(error.starts_with("desktop_off: "), "{error}");
        assert_eq!(launcher.launches(), 1);
        assert!(!remote.was_killed());
    }

    #[tokio::test]
    async fn an_unavailable_worker_fails_start_and_reports_why() {
        let (launcher, _remotes) = FakeLauncher::new();
        launcher.next_hello(Hello::Unavailable("the AT-SPI bus is not running"));
        let desktop = controller(&launcher, tuning());
        assert_eq!(
            desktop.start("chat").await,
            Err("unavailable: the AT-SPI bus is not running".to_string())
        );
        assert!(!desktop.is_enabled("chat"));
        assert_eq!(
            desktop.status("chat"),
            json!({"enabled": false, "available": false, "reason": "the AT-SPI bus is not running"})
        );
        desktop.start("chat").await.unwrap();
        assert_eq!(
            desktop.status("chat"),
            json!({"enabled": true, "available": true})
        );
        assert_eq!(launcher.launches(), 2);
    }

    #[tokio::test]
    async fn a_host_without_desktop_support_is_reported_without_launching() {
        let (launcher, _remotes) = FakeLauncher::new();
        let reason = "Computer Use is not included in this build of Refact";
        launcher.set_availability(Err(reason.to_string()));
        let desktop = controller(&launcher, tuning());
        assert_eq!(
            desktop.start("chat").await,
            Err(format!("unavailable: {reason}"))
        );
        assert_eq!(launcher.launches(), 0);
        assert_eq!(
            desktop.status("chat"),
            json!({"enabled": false, "available": false, "reason": reason})
        );
    }

    #[tokio::test]
    async fn a_worker_that_dies_during_startup_reports_its_stderr() {
        let (launcher, _remotes) = FakeLauncher::new();
        launcher.next_hello(Hello::Crash(
            "libatspi.so.0: cannot open shared object file",
        ));
        let desktop = controller(&launcher, tuning());
        let error = desktop.start("chat").await.unwrap_err();
        assert!(
            error.starts_with("unavailable: the desktop worker exited during startup"),
            "{error}"
        );
        assert!(
            error.contains("libatspi.so.0: cannot open shared object file"),
            "{error}"
        );
        assert!(!desktop.is_enabled("chat"));
    }

    #[tokio::test]
    async fn a_worker_that_never_greets_is_killed_after_the_handshake_timeout() {
        let (launcher, mut remotes) = FakeLauncher::new();
        launcher.next_hello(Hello::Silent);
        let tuning = Tuning {
            handshake: Duration::from_millis(50),
            ..tuning()
        };
        let desktop = controller(&launcher, tuning);
        let error = desktop.start("chat").await.unwrap_err();
        assert!(
            error.starts_with("unavailable: the desktop worker did not become ready within 0.05s"),
            "{error}"
        );
        worker(&mut remotes).await.killed().await;
        assert!(!desktop.is_enabled("chat"));
    }

    #[tokio::test]
    async fn a_lost_answer_is_effect_unknown_and_never_replayed() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("chat").await.unwrap();
        let mut first = worker(&mut remotes).await;
        let click = spawn_raw(&desktop, "chat", "click", json!({"x": 10, "y": 20}));
        assert_eq!(first.request().await["op"], "click");
        first.exit();
        let error = click.await.unwrap().unwrap_err();
        assert!(
            error.starts_with(
                "effect_unknown: `click` got no answer because the desktop worker ended"
            ),
            "{error}"
        );
        assert!(desktop.is_enabled("chat"));
        let read = spawn_raw(&desktop, "chat", "list_windows", json!({}));
        let mut second = worker(&mut remotes).await;
        let request = second.request().await;
        assert_eq!(request["op"], "list_windows");
        second.answer(&request, cua(json!({"windows": []})));
        assert_eq!(read.await.unwrap(), Ok(json!({"windows": []})));
        assert!(second.has_no_request());
        assert_eq!(launcher.launches(), 2);
    }

    #[tokio::test]
    async fn dispatched_input_keeps_the_slot_after_its_caller_is_gone() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("a").await.unwrap();
        let mut a = worker(&mut remotes).await;
        desktop.start("b").await.unwrap();
        let mut b = worker(&mut remotes).await;
        let click_a = spawn_raw(&desktop, "a", "click", json!({"x": 1}));
        let request_a = a.request().await;
        let click_b = spawn_raw(&desktop, "b", "click", json!({"x": 2}));
        let read_b = spawn_raw(&desktop, "b", "list_windows", json!({}));
        let request_read = b.request().await;
        assert_eq!(request_read["op"], "list_windows");
        b.answer(&request_read, cua(json!({"windows": []})));
        assert_eq!(read_b.await.unwrap(), Ok(json!({"windows": []})));
        click_a.abort();
        assert!(click_a.await.unwrap_err().is_cancelled());
        let cancel = a.request().await;
        assert_eq!(cancel["op"], "cancel");
        assert_eq!(cancel["args"], json!({"id": request_a["id"]}));
        assert!(desktop.input.try_lock().is_err());
        assert!(b.has_no_request());
        assert!(!click_b.is_finished());
        a.answer(&request_a, cua(json!({})));
        let request_b = b.request().await;
        assert_eq!(request_b["op"], "click");
        assert_eq!(request_b["args"], json!({"x": 2}));
        b.answer(&request_b, cua(json!({"clicked": true})));
        assert_eq!(click_b.await.unwrap(), Ok(json!({"clicked": true})));
    }

    #[tokio::test]
    async fn queued_input_is_withdrawn_when_its_caller_is_gone() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("a").await.unwrap();
        let mut a = worker(&mut remotes).await;
        desktop.start("b").await.unwrap();
        let mut b = worker(&mut remotes).await;
        let click_a = spawn_raw(&desktop, "a", "click", json!({"x": 1}));
        let request_a = a.request().await;
        let typing_b = spawn_raw(&desktop, "b", "type_text", json!({"text": "never"}));
        // On the test's single-threaded runtime this lets `typing_b` reach the input slot.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!typing_b.is_finished());
        typing_b.abort();
        assert!(typing_b.await.unwrap_err().is_cancelled());
        a.answer(&request_a, cua(json!({"clicked": true})));
        assert_eq!(click_a.await.unwrap(), Ok(json!({"clicked": true})));
        let read = spawn_raw(&desktop, "b", "list_windows", json!({}));
        let request = b.request().await;
        assert_eq!(request["op"], "list_windows");
        b.answer(&request, cua(json!({"windows": []})));
        assert_eq!(read.await.unwrap(), Ok(json!({"windows": []})));
        assert!(desktop.input.try_lock().is_ok());
    }

    #[tokio::test]
    async fn stop_closes_the_worker_input_and_lets_answers_arrive() {
        let (launcher, mut remotes) = FakeLauncher::new();
        launcher.ignore_eof();
        let desktop = controller(&launcher, tuning());
        desktop.start("chat").await.unwrap();
        let mut remote = worker(&mut remotes).await;
        let read = spawn_raw(
            &desktop,
            "chat",
            "get_window_state",
            json!({"window_id": 3}),
        );
        let request = remote.request().await;
        let stopping = {
            let desktop = desktop.clone();
            tokio::spawn(async move { desktop.stop("chat", "Computer Use was turned off").await })
        };
        remote.input_closed().await;
        assert!(!desktop.is_enabled("chat"));
        let late = desktop
            .raw("chat", "list_windows", json!({}), DEFAULT_DEADLINE)
            .await
            .unwrap_err();
        assert!(late.starts_with("desktop_off: "), "{late}");
        remote.answer(&request, cua(json!({"window_id": 3})));
        assert_eq!(read.await.unwrap(), Ok(json!({"window_id": 3})));
        assert!(!remote.was_killed());
        remote.exit();
        stopping.await.unwrap();
    }

    #[tokio::test]
    async fn ending_a_chat_kills_a_worker_that_ignores_eof_after_the_grace_period() {
        let (launcher, mut remotes) = FakeLauncher::new();
        launcher.ignore_eof();
        let tuning = Tuning {
            grace: Duration::from_millis(50),
            ..tuning()
        };
        let desktop = controller(&launcher, tuning);
        desktop.start("chat").await.unwrap();
        let mut remote = worker(&mut remotes).await;
        let click = spawn_raw(&desktop, "chat", "click", json!({"x": 1}));
        assert_eq!(remote.request().await["op"], "click");
        assert!(desktop.end("chat", "the chat ended").is_some());
        assert!(!desktop.is_enabled("chat"));
        remote.input_closed().await;
        remote.killed().await;
        assert_eq!(
            click.await.unwrap(),
            Err(
                "effect_unknown: `click` got no answer because the chat ended; it may have \
                 taken effect, so check the application before repeating it"
                    .to_string()
            )
        );
    }

    #[tokio::test]
    async fn a_stalled_worker_is_killed_and_replaced() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("chat").await.unwrap();
        let mut first = worker(&mut remotes).await;
        let deadline = Duration::from_millis(200);
        let click = spawn_raw_within(&desktop, "chat", "click", json!({"x": 1}), deadline);
        assert_eq!(first.request().await["op"], "click");
        let error = click.await.unwrap().unwrap_err();
        assert!(
            error.starts_with("timeout: `click` got no answer within 0.2s"),
            "{error}"
        );
        first.killed().await;
        assert!(desktop.is_enabled("chat"));
        let read = spawn_raw(&desktop, "chat", "list_windows", json!({}));
        let mut second = worker(&mut remotes).await;
        let request = second.request().await;
        assert_eq!(request["op"], "list_windows");
        second.answer(&request, cua(json!({"windows": []})));
        assert_eq!(read.await.unwrap(), Ok(json!({"windows": []})));
        assert_eq!(launcher.launches(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn abandoning_a_written_action_keeps_its_original_deadline_and_releases_input() {
        let (launcher, mut remotes) = FakeLauncher::new();
        launcher.ignore_eof();
        let desktop = controller(&launcher, tuning());
        desktop.start("a").await.unwrap();
        let mut first = worker(&mut remotes).await;
        let click = spawn_raw_within(&desktop, "a", "click", json!({}), Duration::from_secs(20));
        let request = first.request().await;
        assert_eq!(request["op"], "click");
        tokio::time::advance(Duration::from_secs(12)).await;
        click.abort();
        assert!(click.await.unwrap_err().is_cancelled());
        let cancel = first.request().await;
        assert_eq!(cancel["op"], "cancel");
        assert_eq!(cancel["args"]["id"], request["id"]);
        assert!(desktop.input.try_lock().is_err());
        tokio::time::advance(Duration::from_secs(7)).await;
        assert!(!first.was_killed());
        first.killed().await;
        let _slot = tokio::time::timeout(Duration::from_secs(1), desktop.input.lock())
            .await
            .unwrap();
        assert_eq!(launcher.launches(), 1);
        assert!(desktop.is_enabled("a"));
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_gestures_do_not_expire_while_a_button_or_key_is_down() {
        for op in PRESS_OPS {
            let (launcher, mut remotes) = FakeLauncher::new();
            let desktop = controller(
                &launcher,
                Tuning {
                    hold_idle: Duration::from_secs(10),
                    ..tuning()
                },
            );
            desktop.start("a").await.unwrap();
            let mut remote = worker(&mut remotes).await;
            desktop.hold_input("a").await.unwrap();
            let press = spawn_raw(&desktop, "a", op, json!({}));
            let request = remote.request().await;
            assert_eq!(request["op"], *op);
            remote.answer(&request, cua(json!({})));
            assert_eq!(press.await.unwrap(), Ok(json!({})));
            tokio::time::advance(Duration::from_secs(20)).await;
            tokio::task::yield_now().await;
            assert!(desktop.input.try_lock().is_err(), "{op}");
            assert!(desktop.release_input("a"));
            assert!(desktop.input.try_lock().is_ok());
        }
    }

    #[tokio::test]
    async fn an_idle_worker_leaves_without_ending_the_session() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let tuning = Tuning {
            idle: Duration::from_millis(50),
            ..tuning()
        };
        let desktop = controller(&launcher, tuning);
        desktop.start("chat").await.unwrap();
        let mut first = worker(&mut remotes).await;
        first.input_closed().await;
        assert!(desktop.is_enabled("chat"));
        assert!(!first.was_killed());
        let read = spawn_raw(&desktop, "chat", "list_windows", json!({}));
        let mut second = worker(&mut remotes).await;
        let request = second.request().await;
        second.answer(&request, cua(json!({"windows": [1]})));
        assert_eq!(read.await.unwrap(), Ok(json!({"windows": [1]})));
        assert_eq!(launcher.launches(), 2);
    }

    #[tokio::test]
    async fn answers_are_matched_by_request_id() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("chat").await.unwrap();
        let mut remote = worker(&mut remotes).await;
        let first = spawn_raw(
            &desktop,
            "chat",
            "get_window_state",
            json!({"window_id": 1}),
        );
        let second = spawn_raw(
            &desktop,
            "chat",
            "get_window_state",
            json!({"window_id": 2}),
        );
        let one = remote.request().await;
        let two = remote.request().await;
        for request in [&two, &one] {
            remote.answer(
                request,
                cua(json!({"window_id": request["args"]["window_id"]})),
            );
        }
        assert_eq!(first.await.unwrap(), Ok(json!({"window_id": 1})));
        assert_eq!(second.await.unwrap(), Ok(json!({"window_id": 2})));
    }

    #[tokio::test]
    async fn stray_output_is_ignored_but_an_oversized_line_ends_the_worker() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let tuning = Tuning {
            max_reply_bytes: 256,
            ..tuning()
        };
        let desktop = controller(&launcher, tuning);
        desktop.start("chat").await.unwrap();
        let mut remote = worker(&mut remotes).await;
        let read = spawn_raw(&desktop, "chat", "list_windows", json!({}));
        let request = remote.request().await;
        remote.send_line("Gtk-WARNING **: cannot open display");
        remote.reply(json!({"id": "999999", "ok": true, "data": {}, "images": []}));
        remote.answer(&request, cua(json!({"windows": []})));
        assert_eq!(read.await.unwrap(), Ok(json!({"windows": []})));
        let click = spawn_raw(&desktop, "chat", "click", json!({"x": 1}));
        assert_eq!(remote.request().await["op"], "click");
        remote.send_line(&"x".repeat(512));
        let error = click.await.unwrap().unwrap_err();
        assert!(
            error.starts_with(
                "effect_unknown: `click` got no answer because the desktop worker failed: its \
                 output is unreadable"
            ),
            "{error}"
        );
        remote.killed().await;
    }

    #[tokio::test]
    async fn invalid_requests_are_refused_before_reaching_the_worker() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let tuning = Tuning {
            max_request_bytes: 128,
            ..tuning()
        };
        let desktop = controller(&launcher, tuning);
        desktop.start("chat").await.unwrap();
        let mut remote = worker(&mut remotes).await;
        let refused = [
            ("type_text", json!({"text": "x".repeat(200)})),
            ("cancel", json!({"id": "1"})),
            ("Click", json!({})),
            ("list_windows", json!([1])),
        ];
        for (op, args) in refused {
            let error = desktop
                .raw("chat", op, args, DEFAULT_DEADLINE)
                .await
                .unwrap_err();
            assert!(error.starts_with("invalid_request: "), "{op}: {error}");
        }
        let read = spawn_raw(&desktop, "chat", "list_windows", Value::Null);
        let request = remote.request().await;
        assert_eq!(request["op"], "list_windows");
        assert_eq!(request["args"], json!({}));
        remote.answer(&request, cua(json!({"windows": []})));
        assert_eq!(read.await.unwrap(), Ok(json!({"windows": []})));
    }

    #[test]
    fn worker_answers_become_values_or_coded_errors() {
        let ok = |data: Value| json!({"id": "1", "ok": true, "data": data, "images": []});
        let result = |structured: Value, text: &str, code: Value, is_error: bool| {
            ok(json!({
                "structured": structured,
                "action": null,
                "text": text,
                "is_error": is_error,
                "error_code": code,
                "degraded": false,
            }))
        };
        assert_eq!(
            answer_value(
                "press_key",
                result(Value::Null, "pressed", Value::Null, false)
            ),
            Ok(json!({"text": "pressed"}))
        );
        assert_eq!(
            answer_value(
                "zoom",
                result(json!({"text": "own"}), "summary", Value::Null, false)
            ),
            Ok(json!({"text": "own"}))
        );
        assert_eq!(
            answer_value(
                "click",
                result(
                    json!({"x": 1}),
                    " Background delivery is unavailable ",
                    json!("background_unavailable"),
                    true
                )
            ),
            Err("background_unavailable: Background delivery is unavailable".to_string())
        );
        assert_eq!(
            answer_value(
                "click",
                result(
                    Value::Null,
                    "element_token is stale; call get_window_state again",
                    Value::Null,
                    true
                )
            ),
            Err("element_token is stale; call get_window_state again".to_string())
        );
        assert_eq!(
            answer_value(
                "get_config",
                json!({"id": "1", "ok": false, "error": "get_config is not offered", "code": "unsupported_op"})
            ),
            Err("unsupported_op: get_config is not offered".to_string())
        );
        let describe = json!({
            "id": "1",
            "ok": true,
            "data": {"protocol": 1, "available": false, "reason": "no display"},
            "images": [{"m_type": "image/png", "m_content": "AA=="}],
        });
        assert_eq!(
            answer_value("describe", describe),
            Ok(json!({
                "protocol": 1,
                "available": false,
                "reason": "no display",
                "images": [{"m_type": "image/png", "m_content": "AA=="}],
            }))
        );
        for malformed in [json!({"id": "1"}), json!("ok")] {
            let error = answer_value("click", malformed).unwrap_err();
            assert!(error.starts_with("protocol: "), "{error}");
        }
    }

    #[test]
    fn the_worker_gets_only_the_desktop_session_environment() {
        let parent = [
            ("DISPLAY", ":1"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("LC_TIME", "C.UTF-8"),
            ("Path", "C:\\Windows"),
            ("HOME", ""),
            ("CUA_WAYLAND_NEST", "1"),
            ("ELECTRON_RUN_AS_NODE", "1"),
            ("OPENAI_API_KEY", "secret"),
            ("DO_NOT_TRACK", "0"),
        ];
        let env: Vec<(String, String)> = worker_env(
            parent
                .iter()
                .map(|(name, value)| (OsString::from(*name), OsString::from(*value))),
        )
        .into_iter()
        .map(|(name, value)| (name.into_string().unwrap(), value.into_string().unwrap()))
        .collect();
        let expected = [
            ("DISPLAY", ":1"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("LC_TIME", "C.UTF-8"),
            ("Path", "C:\\Windows"),
            ("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false"),
            ("DO_NOT_TRACK", "1"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        assert_eq!(env, expected);
    }

    #[test]
    fn hosts_need_the_desktop_build_and_a_graphical_session() {
        let display = || Some(OsString::from(":0"));
        assert_eq!(
            host_availability(false, display(), None),
            Err("Computer Use is not included in this build of Refact".to_string())
        );
        assert_eq!(host_availability(true, display(), None), Ok(()));
        assert_eq!(
            host_availability(true, None, Some(OsString::from("wayland-0"))),
            Ok(())
        );
        let headless = host_availability(true, Some(OsString::new()), None);
        if cfg!(target_os = "linux") {
            assert_eq!(
                headless,
                Err(
                    "no graphical session: neither DISPLAY nor WAYLAND_DISPLAY is set for the \
                     engine"
                        .to_string()
                )
            );
        } else {
            assert_eq!(headless, Ok(()));
        }
    }

    #[test]
    fn the_stderr_tail_keeps_the_newest_text_on_character_boundaries() {
        let mut tail = Tail::default();
        for index in 0..2000 {
            tail.push(&format!("line {index} é"));
        }
        assert!(tail.text.len() <= STDERR_TAIL_BYTES);
        assert_eq!(tail.last(13), "line 1999 é");
        assert!(tail.text.contains("\nline 1998 é\n"));
        assert!(!tail.text.contains("\nline 5 é\n"));
    }

    #[tokio::test]
    async fn a_cancelled_start_leaves_computer_use_off() {
        let (launcher, mut remotes) = FakeLauncher::new();
        launcher.next_hello(Hello::Silent);
        let desktop = controller(&launcher, tuning());
        let starting = {
            let desktop = desktop.clone();
            tokio::spawn(async move { desktop.start("chat").await })
        };
        let mut remote = worker(&mut remotes).await;
        starting.abort();
        assert!(starting.await.unwrap_err().is_cancelled());
        assert!(!desktop.is_enabled("chat"));
        remote.killed().await;
        desktop.start("chat").await.unwrap();
        assert!(desktop.is_enabled("chat"));
        assert_eq!(launcher.launches(), 2);
    }

    #[tokio::test]
    async fn input_waits_for_other_engines_on_the_same_display() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("desktop").join("input-test.lock");
        let (one, mut one_workers) = FakeLauncher::new();
        let (two, mut two_workers) = FakeLauncher::new();
        one.share_input_lock(lock.clone());
        two.share_input_lock(lock.clone());
        let first = controller(&one, tuning());
        let second = controller(&two, tuning());
        first.start("a").await.unwrap();
        second.start("b").await.unwrap();
        let mut a = worker(&mut one_workers).await;
        let mut b = worker(&mut two_workers).await;
        let click_a = spawn_raw(&first, "a", "click", json!({"x": 1}));
        let request_a = a.request().await;
        let click_b = spawn_raw(&second, "b", "click", json!({"x": 2}));
        let read_b = spawn_raw(&second, "b", "list_windows", json!({}));
        let request_read = b.request().await;
        assert_eq!(request_read["op"], "list_windows");
        b.answer(&request_read, cua(json!({"windows": []})));
        assert_eq!(read_b.await.unwrap(), Ok(json!({"windows": []})));
        assert!(b.has_no_request());
        assert!(!click_b.is_finished());
        a.answer(&request_a, cua(json!({"clicked": 1})));
        assert_eq!(click_a.await.unwrap(), Ok(json!({"clicked": 1})));
        let request_b = b.request().await;
        assert_eq!(request_b["op"], "click");
        b.answer(&request_b, cua(json!({"clicked": 2})));
        assert_eq!(click_b.await.unwrap(), Ok(json!({"clicked": 2})));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &std::path::Path| {
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777
            };
            assert_eq!(mode(lock.as_path()), 0o600);
            assert_eq!(mode(lock.parent().unwrap()), 0o700);
        }
    }

    #[tokio::test]
    async fn a_held_gesture_keeps_other_input_out_until_released() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("a").await.unwrap();
        let mut a = worker(&mut remotes).await;
        desktop.start("b").await.unwrap();
        let mut b = worker(&mut remotes).await;
        desktop.hold_input("a").await.unwrap();
        desktop.hold_input("a").await.unwrap();
        let press = spawn_raw(&desktop, "a", "mouse_button_down", json!({"x": 1, "y": 1}));
        let request = a.request().await;
        a.answer(&request, cua(json!({})));
        assert_eq!(press.await.unwrap(), Ok(json!({})));
        let click_b = spawn_raw(&desktop, "b", "click", json!({"x": 2}));
        let read_b = spawn_raw(&desktop, "b", "get_cursor_position", json!({}));
        let request = b.request().await;
        assert_eq!(request["op"], "get_cursor_position");
        b.answer(&request, cua(json!({"x": 1, "y": 1})));
        assert_eq!(read_b.await.unwrap(), Ok(json!({"x": 1, "y": 1})));
        let release = spawn_raw(&desktop, "a", "mouse_button_up", json!({"x": 5, "y": 5}));
        let request = a.request().await;
        assert_eq!(request["op"], "mouse_button_up");
        a.answer(&request, cua(json!({})));
        assert_eq!(release.await.unwrap(), Ok(json!({})));
        assert!(b.has_no_request());
        assert!(!click_b.is_finished());
        assert!(desktop.release_input("a"));
        assert!(!desktop.release_input("a"));
        let request = b.request().await;
        assert_eq!(request["op"], "click");
        b.answer(&request, cua(json!({"clicked": true})));
        assert_eq!(click_b.await.unwrap(), Ok(json!({"clicked": true})));
    }

    #[tokio::test]
    async fn an_abandoned_hold_expires_after_its_chat_goes_quiet() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let tuning = Tuning {
            hold_idle: Duration::from_millis(100),
            ..tuning()
        };
        let desktop = controller(&launcher, tuning);
        desktop.start("a").await.unwrap();
        let _a = worker(&mut remotes).await;
        desktop.start("b").await.unwrap();
        let mut b = worker(&mut remotes).await;
        desktop.hold_input("a").await.unwrap();
        let click_b = spawn_raw(&desktop, "b", "click", json!({"x": 2}));
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(b.has_no_request());
        let request = b.request().await;
        assert_eq!(request["op"], "click");
        assert!(!desktop.release_input("a"));
        b.answer(&request, cua(json!({})));
        assert_eq!(click_b.await.unwrap(), Ok(json!({})));
    }

    #[tokio::test]
    async fn ending_a_chat_releases_its_held_input() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("a").await.unwrap();
        let _a = worker(&mut remotes).await;
        desktop.start("b").await.unwrap();
        let mut b = worker(&mut remotes).await;
        desktop.hold_input("a").await.unwrap();
        let click_b = spawn_raw(&desktop, "b", "click", json!({"x": 2}));
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(b.has_no_request());
        assert!(desktop.end("a", "the chat ended").is_some());
        let request = b.request().await;
        assert_eq!(request["op"], "click");
        b.answer(&request, cua(json!({})));
        assert_eq!(click_b.await.unwrap(), Ok(json!({})));
        let error = desktop.hold_input("a").await.unwrap_err();
        assert!(error.starts_with("desktop_off: "), "{error}");
    }

    #[test]
    fn engines_on_one_display_share_one_input_lock() {
        let path = |display: &str, wayland: &str| {
            input_lock_path(Some(display.into()), Some(wayland.into()))
        };
        let lock = path(":0", "wayland-0");
        assert_eq!(lock, path(":0", "wayland-0"));
        assert_eq!(
            lock.parent(),
            Some(crate::host::paths::cache_root().join("desktop").as_path())
        );
        let name = lock.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("input-") && name.ends_with(".lock"),
            "{name}"
        );
        if cfg!(target_os = "linux") {
            assert_ne!(lock, path(":1", "wayland-0"));
            assert_ne!(lock, path(":0", ""));
        } else {
            assert_eq!(lock, path(":1", "wayland-1"));
        }
    }

    #[tokio::test]
    async fn an_old_action_cannot_send_to_or_release_a_new_sessions_input() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop = controller(&launcher, tuning());
        desktop.start("a").await.unwrap();
        let _first = worker(&mut remotes).await;
        let (old, old_receipts) = desktop.operation("a");
        desktop.stop("a", "ended").await;
        desktop.start("a").await.unwrap();
        let mut current = worker(&mut remotes).await;
        desktop.hold_input("a").await.unwrap();
        let (new, new_receipts) = desktop.operation("a");
        assert!(!Arc::ptr_eq(&old_receipts, &new_receipts));
        desktop.stop_session("a", old, "late close").await;
        assert_eq!(desktop.epoch("a"), new);
        assert!(desktop.hold_in_session("a", old).await.is_err());
        let result = desktop
            .raw_in_session("a", old, "click", json!({}), DEFAULT_DEADLINE)
            .await;
        assert!(result.unwrap_err().starts_with("desktop_off:"));
        assert!(current.has_no_request());
        assert!(!desktop.release_in_session("a", old));
        assert!(desktop.release_input("a"));
    }

    #[tokio::test]
    async fn the_session_token_ends_with_the_users_session() {
        let (launcher, mut remotes) = FakeLauncher::new();
        launcher.next_hello(Hello::Silent);
        let tuning = Tuning {
            handshake: Duration::from_millis(100),
            ..tuning()
        };
        let desktop = controller(&launcher, tuning);
        assert!(desktop.session_token("chat").is_none());
        let starting = {
            let desktop = desktop.clone();
            tokio::spawn(async move { desktop.start("chat").await })
        };
        let _silent = worker(&mut remotes).await;
        let failed = desktop
            .session_token("chat")
            .expect("a starting session has a token");
        assert!(starting.await.unwrap().is_err());
        assert!(failed.is_cancelled());
        assert!(desktop.session_token("chat").is_none());

        desktop.start("chat").await.unwrap();
        let _first_worker = worker(&mut remotes).await;
        let first = desktop.session_token("chat").unwrap();
        let first_epoch = desktop.epoch("chat");
        desktop.start("chat").await.unwrap();
        assert!(!first.is_cancelled());
        assert_eq!(desktop.epoch("chat"), first_epoch);
        desktop.stop("chat", "Computer Use was turned off").await;
        assert!(first.is_cancelled());
        assert_eq!(desktop.epoch("chat"), None);

        desktop.start("chat").await.unwrap();
        let _second_worker = worker(&mut remotes).await;
        let second = desktop.session_token("chat").unwrap();
        assert!(!second.is_cancelled());
        assert!(desktop
            .epoch("chat")
            .is_some_and(|epoch| Some(epoch) != first_epoch));
        assert!(desktop.end("chat", "the chat ended").is_some());
        assert!(second.is_cancelled());
        assert!(first.is_cancelled());
    }
}
