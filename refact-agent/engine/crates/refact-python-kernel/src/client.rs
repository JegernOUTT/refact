use crate::{
    kernel::{Kernel, KernelIo, OsBackend},
    protocol::*,
};
use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
#[cfg(any(test, not(target_os = "linux")))]
#[derive(Debug, PartialEq, Eq)]
struct ImageIdentity {
    path: PathBuf,
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    device_inode: (u64, u64),
}

#[cfg(any(test, not(target_os = "linux")))]
fn matches_running_image(startup: &ImageIdentity, candidate: Option<&ImageIdentity>) -> bool {
    candidate == Some(startup)
}

#[cfg(not(target_os = "linux"))]
impl ImageIdentity {
    fn current() -> io::Result<Self> {
        let path = std::env::current_exe()?.canonicalize()?;
        let metadata = path.metadata()?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            path,
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            device_inode: (metadata.dev(), metadata.ino()),
        })
    }
}

#[cfg(not(target_os = "linux"))]
static STARTUP_IMAGE: std::sync::OnceLock<io::Result<ImageIdentity>> = std::sync::OnceLock::new();

pub fn capture_running_image() {
    #[cfg(not(target_os = "linux"))]
    STARTUP_IMAGE.get_or_init(ImageIdentity::current);
}

#[derive(Debug, thiserror::Error)]
pub enum RunningImageError {
    #[error("The engine binary was replaced or removed since this engine started ({}). Restart the engine to use the python tool.", .0.display())]
    Changed(PathBuf),
    #[error("Cannot identify the engine binary to start the Python worker: {0}")]
    Inspect(io::Error),
}

pub fn running_image_program() -> Result<PathBuf, RunningImageError> {
    #[cfg(target_os = "linux")]
    {
        Ok(PathBuf::from("/proc/self/exe"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let startup = STARTUP_IMAGE
            .get()
            .ok_or_else(|| {
                io::Error::other("engine executable identity was not captured at startup")
            })
            .and_then(|identity| {
                identity
                    .as_ref()
                    .map_err(|e| io::Error::new(e.kind(), e.to_string()))
            })
            .map_err(RunningImageError::Inspect)?;
        let candidate = match ImageIdentity::current() {
            Ok(identity) => Some(identity),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(RunningImageError::Inspect(e)),
        };
        if matches_running_image(startup, candidate.as_ref()) {
            Ok(candidate.unwrap().path)
        } else {
            Err(RunningImageError::Changed(startup.path.clone()))
        }
    }
}

#[cfg(test)]
#[test]
fn running_image_identity_rejects_missing_renamed_and_replaced_files() {
    fn image(path: &str) -> ImageIdentity {
        ImageIdentity {
            path: path.into(),
            len: 123,
            modified: std::time::SystemTime::UNIX_EPOCH,
            #[cfg(unix)]
            device_inode: (1, 10),
        }
    }

    let startup = image("engine");
    assert!(matches_running_image(&startup, Some(&image("engine"))));
    assert!(!matches_running_image(&startup, None));
    assert!(!matches_running_image(&startup, Some(&image("engine.old"))));
    for candidate in [
        ImageIdentity {
            len: 124,
            ..image("engine")
        },
        ImageIdentity {
            modified: startup.modified + Duration::from_secs(1),
            ..image("engine")
        },
        #[cfg(unix)]
        ImageIdentity {
            device_inode: (1, 11),
            ..image("engine")
        },
    ] {
        assert!(!matches_running_image(&startup, Some(&candidate)));
    }
}

#[derive(Debug, Clone)]
pub struct WorkerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub cwd: Option<PathBuf>,
}
#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub memory_limit_bytes: u64,
    pub memory_poll_ms: u64,
}
impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 128 * 1024 * 1024,
            memory_poll_ms: 25,
        }
    }
}
#[derive(Debug, Clone)]
pub enum ClientEvent {
    Kernel(KernelEvent),
    ProtocolError {
        message: String,
    },
    MemoryExceeded {
        rss_bytes: u64,
    },
    Exited {
        code: Option<i32>,
        stderr_tail: String,
    },
}
pub struct KernelClient {
    commands: Option<mpsc::Sender<KernelCommand>>,
    events: mpsc::UnboundedReceiver<ClientEvent>,
    kill: Option<mpsc::UnboundedSender<()>>,
    pid: Option<u32>,
    rss: Option<Arc<AtomicU64>>,
}
impl KernelClient {
    pub fn spawn(command: WorkerCommand, options: ClientOptions) -> io::Result<Self> {
        let mut cmd = tokio::process::Command::new(command.program);
        cmd.args(command.args)
            .env_clear()
            .envs(command.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = command.cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (tx, mut rx) = mpsc::channel::<KernelCommand>(16);
        let (events, event_rx) = mpsc::unbounded_channel();
        let (kill, mut kill_rx) = mpsc::unbounded_channel();
        let output_events = events.clone();
        let output_kill = kill.clone();
        let event_limit = usize::try_from(options.memory_limit_bytes)
            .unwrap_or(usize::MAX)
            .max(RunLimits::default().max_memory_bytes as usize)
            .saturating_add(MAX_FRAME_BYTES);
        let mut output = tokio::spawn(async move {
            loop {
                let read = async {
                    let mut header = [0; 4];
                    if stdout.read(&mut header[..1]).await? == 0 {
                        return Ok(None);
                    }
                    stdout.read_exact(&mut header[1..]).await?;
                    let mut b = Vec::new();
                    loop {
                        let word = u32::from_le_bytes(header);
                        let more = word & MORE_EVENT_BYTES != 0;
                        let len = (word & !MORE_EVENT_BYTES) as usize;
                        let offset = b.len();
                        if len > MAX_FRAME_BYTES
                            || (more && len != MAX_FRAME_BYTES)
                            || offset.saturating_add(len) > event_limit
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid or oversized worker event frame",
                            ));
                        }
                        b.resize(offset + len, 0);
                        stdout.read_exact(&mut b[offset..]).await?;
                        if !more {
                            break;
                        }
                        stdout.read_exact(&mut header).await?;
                    }
                    serde_json::from_slice::<KernelEvent>(&b)
                        .map(Some)
                        .map_err(io::Error::other)
                }
                .await;
                let event = match read {
                    Ok(Some(e)) => e,
                    Ok(None) => break,
                    Err(e) => {
                        let _ = output_events.send(ClientEvent::ProtocolError {
                            message: e.to_string(),
                        });
                        let _ = output_kill.send(());
                        break;
                    }
                };
                if output_events.send(ClientEvent::Kernel(event)).is_err() {
                    break;
                }
            }
        });
        let tail = Arc::new(Mutex::new(Vec::new()));
        let stderr_tail = tail.clone();
        let mut error_reader = tokio::spawn(async move {
            let mut b = [0; 4096];
            while let Ok(n) = stderr.read(&mut b).await {
                if n == 0 {
                    break;
                }
                let mut t = stderr_tail.lock().unwrap();
                t.extend_from_slice(&b[..n]);
                let excess = t.len().saturating_sub(16384);
                t.drain(..excess);
            }
        });
        let writer = tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                let mut bytes = vec![];
                if write_frame(&mut bytes, &cmd).is_err() || stdin.write_all(&bytes).await.is_err()
                {
                    break;
                }
                if matches!(cmd, KernelCommand::Shutdown) {
                    break;
                }
            }
        });
        let mut child = ReapGuard(child);
        let rss = Arc::new(AtomicU64::new(0));
        let polled = rss.clone();
        // A portable per-process RSS limit notification is unavailable. Sampling stays in the
        // worker supervisor, off the run event receiver and off the async CPU threads.
        tokio::spawn(async move {
            let mut ticker =
                tokio::time::interval(Duration::from_millis(options.memory_poll_ms.max(1)));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let memory_limit = async {
                let Some(pid) = pid else {
                    return std::future::pending().await;
                };
                let pid = sysinfo::Pid::from_u32(pid);
                loop {
                    ticker.tick().await;
                    let rss = tokio::task::spawn_blocking(move || {
                        let mut system = sysinfo::System::new();
                        system.refresh_processes_specifics(
                            sysinfo::ProcessesToUpdate::Some(&[pid]),
                            true,
                            sysinfo::ProcessRefreshKind::nothing().with_memory(),
                        );
                        system.process(pid).map(|p| p.memory()).unwrap_or(0)
                    })
                    .await
                    .unwrap_or(0);
                    polled.store(rss, Ordering::Relaxed);
                    if options.memory_limit_bytes > 0 && rss > options.memory_limit_bytes {
                        break rss;
                    }
                }
            };
            let mut exceeded = None;
            let status = tokio::select! {
                status = child.wait() => status,
                _ = kill_rx.recv() => {
                    let _ = child.start_kill();
                    child.wait().await
                },
                rss = memory_limit => {
                    exceeded = Some(rss);
                    let _ = child.start_kill();
                    child.wait().await
                },
            };
            kill_rx.close();
            writer.abort();
            if tokio::time::timeout(Duration::from_secs(1), async {
                let _ = tokio::join!(&mut output, &mut error_reader);
            })
            .await
            .is_err()
            {
                output.abort();
                error_reader.abort();
            }
            if let Some(rss_bytes) = exceeded {
                let _ = events.send(ClientEvent::MemoryExceeded {
                    rss_bytes,
                });
            }
            let stderr_tail = String::from_utf8_lossy(&tail.lock().unwrap()).into_owned();
            let _ = events.send(ClientEvent::Exited {
                code: status.ok().and_then(|s| s.code()),
                stderr_tail,
            });
        });
        Ok(Self {
            commands: Some(tx),
            events: event_rx,
            kill: Some(kill),
            pid,
            rss: Some(rss),
        })
    }
    pub fn spawn_in_thread(os: Box<dyn OsBackend>, _options: ClientOptions) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel(16);
        let (events, event_rx) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("python-kernel".into())
            .stack_size(crate::worker::INTERPRETER_STACK_SIZE)
            .spawn(move || {
                struct ChannelIo {
                    rx: mpsc::Receiver<KernelCommand>,
                    tx: mpsc::UnboundedSender<ClientEvent>,
                }
                impl KernelIo for ChannelIo {
                    fn emit(&mut self, e: KernelEvent) -> io::Result<()> {
                        self.tx
                            .send(ClientEvent::Kernel(e))
                            .map_err(|_| io::ErrorKind::BrokenPipe.into())
                    }
                    fn recv(&mut self) -> io::Result<KernelCommand> {
                        self.rx
                            .blocking_recv()
                            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
                    }
                }
                let mut io = ChannelIo {
                    rx,
                    tx: events,
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut kernel = Kernel::new(os);
                    io.emit(KernelEvent::Ready {
                        monty_version: "1.6.0".into(),
                    })?;
                    while let Ok(cmd) = io.recv() {
                        if !kernel.handle(cmd, &mut io)? {
                            break;
                        }
                    }
                    Ok::<_, std::io::Error>(())
                }));
                let _ = io.tx.send(ClientEvent::Exited {
                    code: Some(if matches!(result, Ok(Ok(()))) { 0 } else { 1 }),
                    stderr_tail: String::new(),
                });
            })?;
        let (kill, mut kill_rx) = mpsc::unbounded_channel();
        let shutdown = tx.clone();
        tokio::spawn(async move {
            let _ = kill_rx.recv().await;
            let _ = shutdown.send(KernelCommand::Shutdown).await;
        });
        Ok(Self {
            commands: Some(tx),
            events: event_rx,
            kill: Some(kill),
            pid: None,
            rss: None,
        })
    }
    pub async fn send(&self, mut cmd: KernelCommand) -> io::Result<()> {
        // Values a frame cannot carry are refused here with an explicit error, never cut.
        match &mut cmd {
            KernelCommand::Feed {
                globals, ..
            } => {
                for g in globals.iter() {
                    if let GlobalKind::Json(v) = &g.kind {
                        if let Some(message) = frame_refusal(v) {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("global {}: {message}", g.name),
                            ));
                        }
                    }
                }
            }
            KernelCommand::Results {
                results, ..
            } => {
                for (_, r) in results.iter_mut() {
                    refuse_unframeable(r);
                }
                refuse_over_frame(results)?;
            }
            KernelCommand::SyncResult {
                result, ..
            } => refuse_unframeable(result),
            _ => {}
        }
        self.commands
            .as_ref()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .send(cmd)
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
    pub async fn next_event(&mut self) -> ClientEvent {
        self.events.recv().await.unwrap_or(ClientEvent::Exited {
            code: None,
            stderr_tail: String::new(),
        })
    }
    pub async fn kill(&mut self) -> io::Result<()> {
        if let Some(kill) = &self.kill {
            let _ = kill.send(());
        }
        self.commands.take();
        Ok(())
    }
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }
    /// The worker's resident memory at the last poll; unknown for an in-thread worker.
    pub fn rss_bytes(&self) -> Option<u64> {
        self.rss
            .as_ref()
            .map(|rss| rss.load(Ordering::Relaxed))
            .filter(|rss| *rss > 0)
    }
    pub fn kill_handle(&self) -> Option<mpsc::UnboundedSender<()>> {
        self.kill.clone()
    }
}
impl Drop for KernelClient {
    fn drop(&mut self) {
        if let Some(kill) = &self.kill {
            let _ = kill.send(());
        }
        self.commands.take();
    }
}

struct ReapGuard(tokio::process::Child);
impl std::ops::Deref for ReapGuard {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for ReapGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Drop for ReapGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.id() {
            let _ = self.0.start_kill();
            #[cfg(unix)]
            let _ = std::thread::Builder::new()
                .name("python-reaper".into())
                .spawn(move || {
                    let mut status = 0;
                    loop {
                        // The supervisor exclusively owns this direct child PID.
                        let result = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
                        if result >= 0
                            || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                        {
                            break;
                        }
                    }
                });
        }
    }
}
fn frame_refusal(v: &serde_json::Value) -> Option<String> {
    use crate::convert::{json_size, MAX_DEPTH, MAX_VALUE_BYTES};
    let size = json_size(v);
    (size.bytes as u64 > MAX_VALUE_BYTES || size.depth > MAX_DEPTH).then(|| {
        format!(
            "a result of {} bytes nested {} levels deep cannot be passed to a script (limit {MAX_VALUE_BYTES} bytes, {MAX_DEPTH} levels); narrow the call",
            size.bytes, size.depth
        )
    })
}
fn refuse_unframeable(r: &mut HostResult) {
    if let HostResult::Ok(v) = r {
        if let Some(message) = frame_refusal(v) {
            *r = HostResult::Err {
                exc_type: "RuntimeError".into(),
                message,
            };
        }
    }
}
/// Largest spillable result if the shared frame is too large. Every spill
/// replaces one candidate with a terminal handle or exception, even if it grows.
pub fn over_frame_result(results: &[(u32, HostResult)]) -> io::Result<Option<(usize, usize)>> {
    frame_spill_candidate(results, MAX_FRAME_BYTES)
}

fn frame_spill_candidate(
    results: &[(u32, HostResult)],
    limit: usize,
) -> io::Result<Option<(usize, usize)>> {
    use crate::convert::json_size;
    let mut total = 64 * 1024;
    let mut largest = None;
    for (i, (_, result)) in results.iter().enumerate() {
        let bytes = match result {
            HostResult::Ok(v) => {
                let size = json_size(v).bytes;
                if v.get("artifact").is_none() {
                    largest = largest.max(Some((size, i)));
                }
                size
            }
            HostResult::Err {
                message, ..
            } => message.len() * 6 + 64,
        };
        total += bytes + 16;
    }
    if total <= limit {
        return Ok(None);
    }
    largest.map(Some).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Nested artifact handles and exceptions exceed the worker frame limit",
        )
    })
}

/// Kernel-only clients do not have a workspace to spool results to.
fn refuse_over_frame(results: &mut [(u32, HostResult)]) -> io::Result<()> {
    while let Some((bytes, i)) = over_frame_result(results)? {
        let message = format!(
            "a result of {bytes} bytes did not fit: results awaited together must stay under {MAX_FRAME_BYTES} bytes in total; narrow the call or await it alone"
        );
        results[i].1 = HostResult::Err {
            exc_type: "RuntimeError".into(),
            message,
        };
    }
    Ok(())
}

#[test]
fn frame_spills_only_inline_values_and_reports_irreducible_overflow() {
    use serde_json::json;
    let handle = HostResult::Ok(json!({"artifact":{"path":"x".repeat(512)},"ok":false}));
    let mut results = vec![(1, handle.clone()), (2, HostResult::Ok(json!("smaller")))];
    let limit = 64 * 1024 + 512;
    assert_eq!(
        frame_spill_candidate(&results, limit).unwrap().unwrap().1,
        1
    );
    results[1].1 = handle;
    assert_eq!(
        frame_spill_candidate(&results, limit).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(over_frame_result(&results).unwrap(), None);
}
