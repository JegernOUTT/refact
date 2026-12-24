use std::io::{Read, Write};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty};
use process_wrap::tokio::{TokioChildWrapper, TokioCommandWrap};
#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
#[cfg(windows)]
use process_wrap::tokio::JobObject;
use refact_core::net_utils::is_someone_listening_on_that_tcp_port;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{mpsc, Mutex, Notify};
use tokio::task::JoinHandle;

use crate::env::{apply_pty_child_env, apply_tokio_child_env, lent_child_env};
use crate::registry::{ExecProcessCommand, ExecProcessRuntime};
use crate::types::{
    ExecLentEnv, ExecMode, ExecOutputStream, ExecProcessId, ExecProcessMeta, ExecProcessSnapshot,
    ExecReadinessProbe, ExecSpawnRequest, ExecStatus,
};
use crate::ExecRegistry;

const PIPE_READ_BYTES: usize = 8192;
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(2);
const KILL_PUMP_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const INITIAL_OWNER_WARNING_INTERVAL: Duration = Duration::from_secs(5);
const MAX_OWNER_WARNING_INTERVAL: Duration = Duration::from_secs(300);
#[cfg(not(test))]
const EXIT_PUMP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const EXIT_PUMP_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const ABORT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Of the polls for an abort, every so many also look for the folder of the process.
const FOLDER_POLL: u32 = 4;
/// Something may take the folder away for a moment, and bring it back.
const FOLDER_GONE_AFTER: Duration = Duration::from_secs(2);
const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const READINESS_PORT_CONNECT_TIMEOUT: Duration = Duration::from_millis(100);

pub struct ExecSpawnResult {
    pub snapshot: ExecProcessSnapshot,
}

fn status_from_exit(exit_code: Option<i32>) -> ExecStatus {
    ExecStatus::Exited {
        exit_code,
    }
}

impl ExecSpawnResult {
    fn new(snapshot: ExecProcessSnapshot) -> Self {
        Self {
            snapshot,
        }
    }
}

struct PtyRuntimeProcess {
    child: Box<dyn portable_pty::Child + Send>,
    process_id: Option<u32>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Option<Box<dyn MasterPty + Send>>,
    /// Only where the Windows startup replies are installed (see crate::pty).
    teardown: Option<crate::pty::PtyTeardown>,
}

impl Drop for PtyRuntimeProcess {
    fn drop(&mut self) {
        if let Some(teardown) = self.teardown.as_ref() {
            teardown.begin();
        }
        if let Some(master) = self.master.take() {
            drop_pty_master(master);
        }
    }
}

enum RuntimeChild {
    Tokio(Box<dyn TokioChildWrapper>),
    Pty(PtyRuntimeProcess),
}

impl RuntimeChild {
    fn is_pty(&self) -> bool {
        matches!(self, RuntimeChild::Pty(_))
    }

    fn start_kill(&mut self) -> Result<(), String> {
        match self {
            RuntimeChild::Tokio(child) => match child.start_kill() {
                Ok(()) => Ok(()),
                #[cfg(unix)]
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
                // The child leads its own process group (`ProcessGroup::leader`).
                #[cfg(unix)]
                Err(error)
                    if child.id().is_some_and(|pid| {
                        crate::process_group::eperm_left_no_live_member(
                            error.raw_os_error(),
                            || crate::process_group::list_members(pid as libc::pid_t),
                        )
                    }) =>
                {
                    Ok(())
                }
                Err(error) => Err(format!("failed to kill process: {error}")),
            },
            RuntimeChild::Pty(process) => start_kill_pty(process),
        }
    }

    fn resize(&self, rows: u16, cols: u16) -> Result<(), String> {
        match self {
            RuntimeChild::Pty(process) => process
                .master
                .as_ref()
                .ok_or_else(|| "pty is already released; process is not running".to_string())?
                .resize(crate::pty::pty_size(rows, cols))
                .map_err(|error| format!("failed to resize pty: {error}")),
            RuntimeChild::Tokio(_) => Err("process is not PTY-backed".to_string()),
        }
    }

    fn take_pty_master(&mut self) -> Option<Box<dyn MasterPty + Send>> {
        match self {
            RuntimeChild::Pty(process) => process.master.take(),
            RuntimeChild::Tokio(_) => None,
        }
    }

    fn try_wait_exit_code(&mut self) -> Result<Option<Option<i32>>, String> {
        match self {
            RuntimeChild::Tokio(child) => child
                .try_wait()
                .map(|status| status.map(|status| status.code()))
                .map_err(|error| format!("failed to check process status: {error}")),
            RuntimeChild::Pty(process) => process
                .child
                .try_wait()
                .map(|status| status.map(|status| Some(status.exit_code() as i32)))
                .map_err(|error| format!("failed to check process status: {error}")),
        }
    }
}

#[cfg(unix)]
fn start_kill_pty(process: &mut PtyRuntimeProcess) -> Result<(), String> {
    if let Ok(mut writer) = process.writer.try_lock() {
        let _ = writer.write_all(&[3]);
        let _ = writer.flush();
    }
    let mut errors = Vec::new();
    match process.process_id {
        Some(process_id) => {
            for signal in [libc::SIGTERM, libc::SIGKILL] {
                if let Err(error) = signal_pty_process_group(process_id, signal) {
                    errors.push(error);
                }
            }
        }
        None => errors.push("PTY child has no process id".to_string()),
    }
    if let Err(error) = process.child.kill() {
        if error.raw_os_error() != Some(libc::ESRCH) {
            errors.push(format!("failed to kill PTY child: {error}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(not(unix))]
fn start_kill_pty(process: &mut PtyRuntimeProcess) -> Result<(), String> {
    process
        .child
        .kill()
        .map_err(|error| format!("failed to kill process: {error}"))
}

#[cfg(unix)]
fn signal_pty_process_group(process_id: u32, signal: libc::c_int) -> Result<(), String> {
    if unsafe { libc::kill(-(process_id as i32), signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    let errno = error.raw_os_error();
    if errno == Some(libc::ESRCH)
        || crate::process_group::eperm_left_no_live_member(errno, || {
            crate::process_group::list_members(process_id as libc::pid_t)
        })
    {
        Ok(())
    } else {
        Err(format!(
            "failed to signal PTY process group {process_id} with signal {signal}: {error}"
        ))
    }
}

fn shell_parts() -> (&'static str, &'static str) {
    if cfg!(target_os = "windows") {
        ("powershell.exe", "-Command")
    } else {
        ("sh", "-c")
    }
}

fn ensure_command_is_not_empty(request: &ExecSpawnRequest) -> Result<(), String> {
    match request.argv.as_ref() {
        Some(argv)
            if argv
                .first()
                .is_some_and(|program| !program.trim().is_empty()) => {}
        Some(_) => return Err("Command argv is empty".to_string()),
        None if request.command.trim().is_empty() => return Err("Command is empty".to_string()),
        None => {}
    }
    Ok(())
}

fn launch_parts(request: &ExecSpawnRequest) -> Result<(String, Vec<String>), String> {
    ensure_command_is_not_empty(request)?;
    Ok(if let Some(argv) = request.argv.as_ref() {
        (argv[0].clone(), argv[1..].to_vec())
    } else {
        let (shell, shell_arg) = shell_parts();
        (
            shell.to_string(),
            vec![shell_arg.to_string(), request.command.clone()],
        )
    })
}

fn shell_command(request: &ExecSpawnRequest) -> Result<tokio::process::Command, String> {
    let (program, args) = launch_parts(request)?;
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    command.kill_on_drop(true);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    if let Some(cwd) = request.cwd.as_ref() {
        command.current_dir(cwd);
    }
    apply_tokio_child_env(&mut command, &request.env_policy, &request.env);
    command.envs(lent_child_env(request));
    Ok(command)
}

fn pty_command(request: &ExecSpawnRequest) -> Result<CommandBuilder, String> {
    let (program, args) = launch_parts(request)?;
    let mut command = CommandBuilder::new(program);
    command.args(args);
    if let Some(cwd) = request.cwd.as_ref() {
        command.cwd(cwd.as_os_str());
    }
    apply_pty_child_env(&mut command, &request.env_policy, &request.env);
    for (name, value) in lent_child_env(request) {
        command.env(name, value);
    }
    Ok(command)
}

fn build_process_meta(
    request: &ExecSpawnRequest,
) -> Result<(ExecProcessMeta, ExecProcessId), String> {
    let owner = request.owner.clone().with_normalized_workspace();
    let mut meta = ExecProcessMeta::new(request.mode.clone(), request.command.clone())
        .with_owner(owner.clone())
        .with_tty(request.tty)
        .with_push(request.push);
    if matches!(request.mode, ExecMode::Service) {
        let service_name = request
            .owner
            .service_name
            .as_deref()
            .ok_or_else(|| "service mode requires service_name".to_string())?;
        meta = meta.with_process_id(ExecProcessId::for_service(service_name, &owner));
    }
    if let Some(cwd) = request.cwd.clone() {
        meta = meta.with_cwd(cwd);
    }
    if let Some(short_description) = request.short_description.clone() {
        meta = meta.with_short_description(short_description);
    }
    let process_id = meta.process_id.clone();
    Ok((meta, process_id))
}

fn wrap_command(command: tokio::process::Command) -> TokioCommandWrap {
    let mut command_wrap = TokioCommandWrap::from(command);
    #[cfg(unix)]
    command_wrap.wrap(ProcessGroup::leader());
    #[cfg(windows)]
    command_wrap.wrap(JobObject);
    command_wrap
}

fn output_to_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&strip_ansi_escapes::strip(bytes)).to_string()
}

struct AbortOnDropTask(JoinHandle<()>);

impl Drop for AbortOnDropTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn incomplete_utf8_suffix_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    let start = len.saturating_sub(3);
    for index in (start..len).rev() {
        let byte = bytes[index];
        let seq_len = if byte >= 0xF0 {
            4
        } else if byte >= 0xE0 {
            3
        } else if byte >= 0xC0 {
            2
        } else if byte < 0x80 {
            1
        } else {
            continue;
        };
        return if index + seq_len > len {
            len - index
        } else {
            0
        };
    }
    0
}

/// A shorter value is no credential, and without it the output could become unreadable.
const MIN_HIDDEN_BYTES: usize = 8;

#[derive(Default)]
struct Utf8ChunkDecoder {
    pending: Vec<u8>,
    /// Values that the output must not show, the longest first.
    hidden: Vec<String>,
}

impl Utf8ChunkDecoder {
    fn hiding(lent: &ExecLentEnv) -> Self {
        let mut hidden: Vec<_> = lent.vars.values().cloned().collect();
        hidden.retain(|value| value.len() >= MIN_HIDDEN_BYTES);
        hidden.sort_by_key(|value| std::cmp::Reverse(value.len()));
        Self {
            pending: Vec::new(),
            hidden,
        }
    }

    fn decode(&mut self, bytes: &[u8]) -> String {
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(bytes);
        let (mut data, held) = self.hide(data, false);
        let split = data.len() - incomplete_utf8_suffix_len(&data);
        self.pending = data.split_off(split);
        self.pending.extend(held);
        String::from_utf8_lossy(&data).into_owned()
    }

    fn finish(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let pending = std::mem::take(&mut self.pending);
        let (pending, _) = self.hide(pending, true);
        Some(String::from_utf8_lossy(&pending).into_owned())
    }

    /// Puts `***` in place of the hidden values. Before the end, the last bytes may be the start of
    /// one: they come back separately.
    fn hide(&self, data: Vec<u8>, is_end: bool) -> (Vec<u8>, Vec<u8>) {
        if self.hidden.is_empty() {
            return (data, Vec::new());
        }
        let mut shown = Vec::with_capacity(data.len());
        let mut rest = &data[..];
        while !rest.is_empty() {
            let mut hidden = self.hidden.iter().map(String::as_bytes);
            let found = hidden
                .find(|value| rest.starts_with(value) || (!is_end && value.starts_with(rest)));
            let taken = match found {
                Some(value) if value.len() > rest.len() => break,
                Some(value) => {
                    shown.extend_from_slice(b"***");
                    value.len()
                }
                None => {
                    shown.push(rest[0]);
                    1
                }
            };
            rest = &rest[taken..];
        }
        (shown, rest.to_vec())
    }
}

fn pump_output(
    registry: ExecRegistry,
    process_id: crate::types::ExecProcessId,
    stream: ExecOutputStream,
    mut pipe: impl AsyncRead + Unpin + Send + 'static,
    mut decoder: Utf8ChunkDecoder,
    progress_tx: Option<mpsc::UnboundedSender<crate::types::ExecOutputChunk>>,
) -> AbortOnDropTask {
    AbortOnDropTask(tokio::spawn(async move {
        let mut buffer = [0; PIPE_READ_BYTES];
        loop {
            let (text, eof) = match pipe.read(&mut buffer).await {
                Ok(0) => (decoder.finish().unwrap_or_default(), true),
                Ok(bytes_read) => (decoder.decode(&buffer[..bytes_read]), false),
                Err(error) => {
                    registry
                        .capture_failed(&process_id, error.to_string())
                        .await;
                    tracing::warn!("exec output pump failed for {process_id}: {error}");
                    break;
                }
            };
            if !text.is_empty() {
                match registry
                    .append_output(&process_id, stream.clone(), text)
                    .await
                {
                    Ok(chunk) => {
                        if let Some(progress_tx) = progress_tx.as_ref() {
                            let _ = progress_tx.send(chunk);
                        }
                    }
                    Err(error) => {
                        registry.capture_failed(&process_id, error).await;
                        break;
                    }
                }
            }
            if eof {
                break;
            }
        }
    }))
}

fn drain_reader_into_registry(
    runtime: tokio::runtime::Handle,
    registry: ExecRegistry,
    process_id: crate::types::ExecProcessId,
    stream: ExecOutputStream,
    mut reader: Box<dyn Read + Send>,
    mut decoder: Utf8ChunkDecoder,
    progress_tx: Option<mpsc::UnboundedSender<crate::types::ExecOutputChunk>>,
) {
    let mut buffer = [0; PIPE_READ_BYTES];
    let mut append_failed = false;
    let mut append_raw = |raw_text: String| {
        if raw_text.is_empty() {
            return;
        }
        let text = output_to_text(raw_text.as_bytes());
        let appended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(registry.append_output_with_raw(
                &process_id,
                stream.clone(),
                text,
                &raw_text,
            ))
        }));
        let error = match appended {
            Ok(Ok(chunk)) => {
                if !chunk.text.is_empty() {
                    if let Some(progress_tx) = progress_tx.as_ref() {
                        let _ = progress_tx.send(chunk);
                    }
                }
                return;
            }
            Ok(Err(error)) => error,
            Err(_) => "output append panicked".to_string(),
        };
        if !append_failed {
            append_failed = true;
            runtime.block_on(registry.capture_failed(&process_id, error.clone()));
            tracing::warn!(
                "pty output append failed for {process_id}: {error}; discarding output and continuing to drain"
            );
        }
    };
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                if let Some(raw_text) = decoder.finish() {
                    append_raw(raw_text);
                }
                break;
            }
            Ok(bytes_read) => {
                append_raw(decoder.decode(&buffer[..bytes_read]));
            }
            Err(error) => {
                #[cfg(unix)]
                if error.raw_os_error() == Some(libc::EIO) {
                    // Unix PTY masters can signal EOF with EIO after the last slave closes.
                    if let Some(raw_text) = decoder.finish() {
                        append_raw(raw_text);
                    }
                    break;
                }
                runtime.block_on(registry.capture_failed(&process_id, error.to_string()));
                tracing::warn!("exec output pump failed for {process_id}: {error}");
                break;
            }
        }
    }
}

// A pty reader only reaches EOF once the pty is closed, and the registry entry that owns the pty
// is what the reader keeps alive. On the blocking pool that is a cycle: runtime shutdown waits for
// blocking tasks, the registry can never drop, and the pty never closes. An owned thread is not
// awaited by shutdown, so the drop chain completes and the read then ends.
fn pump_pty_output(
    registry: ExecRegistry,
    process_id: crate::types::ExecProcessId,
    stream: ExecOutputStream,
    reader: Box<dyn Read + Send>,
    decoder: Utf8ChunkDecoder,
    progress_tx: Option<mpsc::UnboundedSender<crate::types::ExecOutputChunk>>,
) -> AbortOnDropTask {
    let runtime = tokio::runtime::Handle::current();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel::<()>();
    let pump_process_id = process_id.clone();
    let pump_registry = registry.clone();
    let spawned = std::thread::Builder::new()
        .name("refact-pty-pump".to_string())
        .spawn(move || {
            drain_reader_into_registry(
                runtime,
                registry,
                process_id,
                stream,
                reader,
                decoder,
                progress_tx,
            );
            let _ = finished_tx.send(());
        });
    match spawned {
        Ok(_) => AbortOnDropTask(tokio::spawn(async move {
            if finished_rx.await.is_err() {
                pump_registry
                    .capture_failed(&pump_process_id, "PTY output thread terminated".into())
                    .await;
            }
        })),
        Err(error) => {
            tracing::warn!("pty output pump thread failed for {pump_process_id}: {error}");
            AbortOnDropTask(tokio::spawn(async move {
                pump_registry
                    .capture_failed(&pump_process_id, error.to_string())
                    .await;
            }))
        }
    }
}

async fn wait_pumps_with_timeout(
    stdout_task: &mut AbortOnDropTask,
    stderr_task: &mut AbortOnDropTask,
    timeout: Duration,
) -> bool {
    tokio::time::timeout(timeout, async {
        tokio::join!(
            async {
                if !stdout_task.0.is_finished() {
                    let _ = (&mut stdout_task.0).await;
                }
            },
            async {
                if !stderr_task.0.is_finished() {
                    let _ = (&mut stderr_task.0).await;
                }
            },
        );
    })
    .await
    .is_ok()
}

fn pump_drain_timeout_status(timeout: Duration) -> ExecStatus {
    ExecStatus::Failed {
        message: format!(
            "output drain timed out after {:.3}s; descendant process may have inherited stdout/stderr",
            timeout.as_secs_f64()
        ),
    }
}

// Windows ConPTY only closes the output pipe once the pseudoconsole itself is closed, so the
// blocking PTY reader never sees EOF while the runtime keeps `master` alive.
async fn release_pty_master(child: &Arc<Mutex<RuntimeChild>>) {
    if let Some(master) = child.lock().await.take_pty_master() {
        drop_pty_master(master);
    }
}

#[cfg(not(windows))]
fn drop_pty_master(master: Box<dyn MasterPty + Send>) {
    drop(master);
}

// `ClosePseudoConsole` waits for the console host on Windows before 11 24H2, and runtime shutdown
// joins tokio worker and blocking-pool threads, so that wait needs a thread of its own.
#[cfg(windows)]
fn drop_pty_master(master: Box<dyn MasterPty + Send>) {
    let _ = std::thread::Builder::new()
        .name("refact-pty-release".to_string())
        .spawn(move || drop(master));
}

async fn kill_and_reap(child: &Arc<Mutex<RuntimeChild>>) -> Result<(), String> {
    let kill_result = child.lock().await.start_kill();
    let wait_result = tokio::time::timeout(KILL_REAP_TIMEOUT, reap_child_after_kill(child)).await;
    kill_reap_result(kill_result, wait_result)
}

async fn retry_reap(process_id: &ExecProcessId, child: &Arc<Mutex<RuntimeChild>>) -> bool {
    let mut backoff = Duration::from_millis(100);
    loop {
        tokio::time::sleep(backoff).await;
        let pty_result = {
            let mut child = child.lock().await;
            child.is_pty().then(|| child.try_wait_exit_code())
        };
        match pty_result {
            Some(Ok(Some(_))) => return true,
            Some(Ok(None)) => {}
            Some(Err(error)) => tracing::debug!(%process_id, %error, "exec reap retry failed"),
            None => match tokio::time::timeout(KILL_REAP_TIMEOUT, reap_child_after_kill(child))
                .await
            {
                Ok(Ok(_)) => return true,
                Ok(Err(error)) => tracing::debug!(%process_id, %error, "exec reap retry failed"),
                Err(_) => tracing::debug!(%process_id, "exec reap retry timed out"),
            },
        }
        backoff = (backoff * 2).min(KILL_REAP_TIMEOUT);
    }
}

async fn wait_child_by_polling(child: &Arc<Mutex<RuntimeChild>>) -> Result<Option<i32>, String> {
    loop {
        match child.lock().await.try_wait_exit_code()? {
            Some(exit_code) => return Ok(exit_code),
            None => tokio::time::sleep(ABORT_POLL_INTERVAL).await,
        }
    }
}

async fn reap_child_after_kill(child: &Arc<Mutex<RuntimeChild>>) -> Result<Option<i32>, String> {
    let is_pty = {
        let child = child.lock().await;
        child.is_pty()
    };
    if is_pty {
        return wait_child_by_polling(child).await;
    }

    let mut child = child.lock().await;
    let RuntimeChild::Tokio(child) = &mut *child else {
        unreachable!();
    };
    let status = Box::into_pin(child.wait())
        .await
        .map_err(|error| format!("failed to wait for process: {error}"))?;
    Ok(status.code())
}

fn kill_reap_result(
    kill_result: Result<(), String>,
    wait_result: Result<Result<Option<i32>, String>, tokio::time::error::Elapsed>,
) -> Result<(), String> {
    match (kill_result, wait_result) {
        (Ok(()), Ok(Ok(_))) => Ok(()),
        (Err(kill_error), Ok(Ok(_))) => Err(format!("failed to kill process: {kill_error}")),
        (Ok(()), Ok(Err(wait_error))) => Err(format!("failed to reap process: {wait_error}")),
        (Err(kill_error), Ok(Err(wait_error))) => Err(format!(
            "failed to kill process: {kill_error}; failed to reap process: {wait_error}"
        )),
        (Ok(()), Err(_)) => Err("timed out while reaping process".to_string()),
        (Err(kill_error), Err(_)) => Err(format!(
            "failed to kill process: {kill_error}; timed out while reaping process"
        )),
    }
}

async fn kill_unregistered_child(mut child: Box<dyn TokioChildWrapper>) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(KILL_REAP_TIMEOUT, Box::into_pin(child.wait())).await;
}

async fn wait_child(child: &Arc<Mutex<RuntimeChild>>) -> Result<Option<i32>, String> {
    let is_pty = {
        let child = child.lock().await;
        child.is_pty()
    };
    if is_pty {
        return wait_child_by_polling(child).await;
    }

    let mut child = child.lock().await;
    let RuntimeChild::Tokio(child) = &mut *child else {
        unreachable!();
    };
    let status = child
        .inner_mut()
        .wait()
        .await
        .map_err(|error| format!("failed to wait for process: {error}"))?;
    Ok(status.code())
}

async fn try_wait_child(child: &Arc<Mutex<RuntimeChild>>) -> Result<Option<Option<i32>>, String> {
    let mut child = child.lock().await;
    child.try_wait_exit_code()
}

async fn status_or_killed(child: &Arc<Mutex<RuntimeChild>>) -> ExecStatus {
    match try_wait_child(child).await {
        Ok(Some(exit_code)) => status_from_exit(exit_code),
        Ok(None) => ExecStatus::Killed,
        Err(message) => ExecStatus::Failed {
            message,
        },
    }
}

async fn status_or_timed_out(child: &Arc<Mutex<RuntimeChild>>) -> ExecStatus {
    match try_wait_child(child).await {
        Ok(Some(exit_code)) => status_from_exit(exit_code),
        Ok(None) => ExecStatus::TimedOut,
        Err(message) => ExecStatus::Failed {
            message,
        },
    }
}

/// What the monitor of a timed process did, for tests that drive a paused clock.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonitorTrace {
    /// The deadline of the timer the monitor armed last: the very `Sleep` it waits on.
    pub armed: Option<tokio::time::Instant>,
    /// The clock when the monitor last polled its waits (its abort check runs every 50 ms of the
    /// clock, so it polls once the clock passes each such step). A timer due by then fires in the
    /// same poll.
    pub polled: Option<tokio::time::Instant>,
    /// The clock when that timer fired.
    pub fired: Option<tokio::time::Instant>,
}

#[cfg(any(test, feature = "test-support"))]
static MONITOR_TRACES: std::sync::Mutex<Vec<(ExecProcessId, MonitorTrace)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "test-support"))]
fn trace_monitor(process_id: &ExecProcessId, update: impl FnOnce(&mut MonitorTrace)) {
    let mut traces = MONITOR_TRACES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match traces.iter_mut().find(|(id, _)| id == process_id) {
        Some((_, trace)) => update(trace),
        None => {
            let mut trace = MonitorTrace::default();
            update(&mut trace);
            traces.push((process_id.clone(), trace));
        }
    }
}

/// What the monitor of `process_id` has done so far, once it has done anything (test support).
#[cfg(any(test, feature = "test-support"))]
pub fn monitor_trace_for_test(process_id: &ExecProcessId) -> Option<MonitorTrace> {
    MONITOR_TRACES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|(id, _)| id == process_id)
        .map(|(_, trace)| *trace)
}

fn next_owner_warning_interval(interval: Duration) -> Duration {
    (interval * 2).min(MAX_OWNER_WARNING_INTERVAL)
}

/// The folder with which a process ends.
struct BoundFolder {
    path: std::path::PathBuf,
    /// Another one at the same path has another number, at least while a process is in this one.
    number: Option<u64>,
    missing_since: Option<tokio::time::Instant>,
}

#[cfg(unix)]
fn folder_number(folder: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(folder)
}

/// On Windows nobody can remove the folder in which a process runs.
#[cfg(not(unix))]
fn folder_number(_: &std::fs::Metadata) -> u64 {
    0
}

impl BoundFolder {
    fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            number: None,
            missing_since: None,
        }
    }

    async fn is_gone(&mut self) -> bool {
        let is_there = match tokio::fs::symlink_metadata(&self.path).await {
            Ok(found) => {
                let number = folder_number(&found);
                *self.number.get_or_insert(number) == number
            }
            // A folder that cannot be examined at the moment is not gone.
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        };
        if is_there {
            self.missing_since = None;
            return false;
        }
        let since = self
            .missing_since
            .get_or_insert_with(tokio::time::Instant::now);
        since.elapsed() >= FOLDER_GONE_AFTER
    }
}

async fn monitor_process(
    registry: ExecRegistry,
    process_id: ExecProcessId,
    child: Arc<Mutex<RuntimeChild>>,
    mut control_rx: mpsc::Receiver<ExecProcessCommand>,
    control_tx: mpsc::WeakSender<ExecProcessCommand>,
    timeout: Option<Duration>,
    output_drain_timeout: Option<Duration>,
    abort_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    bound_to: Option<std::path::PathBuf>,
    startup_replies: Option<crate::pty::PtyTeardown>,
    mut stdout_task: AbortOnDropTask,
    mut stderr_task: AbortOnDropTask,
) {
    let mut quiescent = true;
    let mut bound_to = bound_to.map(BoundFolder::new);
    let (terminal_status, finish_response) = loop {
        let abort_wait = async {
            for poll in 1u32.. {
                tokio::time::sleep(ABORT_POLL_INTERVAL).await;
                #[cfg(any(test, feature = "test-support"))]
                if timeout.is_some() {
                    trace_monitor(&process_id, |trace| {
                        trace.polled = Some(tokio::time::Instant::now())
                    });
                }
                if abort_flag
                    .as_ref()
                    .map(|flag| flag.load(Ordering::Relaxed))
                    .unwrap_or(false)
                {
                    break;
                }
                let folder = bound_to.as_mut().filter(|_| poll % FOLDER_POLL == 0);
                if let Some(folder) = folder {
                    if folder.is_gone().await {
                        break;
                    }
                }
            }
        };

        match timeout {
            Some(timeout) => {
                let deadline = tokio::time::sleep(timeout);
                #[cfg(any(test, feature = "test-support"))]
                trace_monitor(&process_id, |trace| trace.armed = Some(deadline.deadline()));
                tokio::pin!(deadline);
                tokio::select! {
                    result = wait_child(&child) => {
                        break (
                            match result {
                                Ok(exit_code) => status_from_exit(exit_code),
                                Err(message) => ExecStatus::Failed { message },
                            },
                            None,
                        );
                    }
                    _ = &mut deadline => {
                        #[cfg(any(test, feature = "test-support"))]
                        trace_monitor(&process_id, |trace| {
                            trace.fired = Some(tokio::time::Instant::now())
                        });
                        break (status_or_timed_out(&child).await, None);
                    }
                    _ = abort_wait => {
                        break (status_or_killed(&child).await, None);
                    }
                    command = control_rx.recv() => {
                        match command {
                            Some(ExecProcessCommand::Kill { response }) => {
                                let status = status_or_killed(&child).await;
                                break (status, Some(response));
                            }
                            Some(ExecProcessCommand::Finish { status, response }) => {
                                break (status, Some(response));
                            }
                            Some(ExecProcessCommand::Resize { rows, cols, response }) => {
                                let result = child.lock().await.resize(rows, cols);
                                let _ = response.send(result);
                                continue;
                            }
                            None => {
                                let status = status_or_killed(&child).await;
                                break (status, None);
                            }
                        }
                    }
                }
            }
            None => {
                tokio::select! {
                    result = wait_child(&child) => {
                        break (
                            match result {
                                Ok(exit_code) => status_from_exit(exit_code),
                                Err(message) => ExecStatus::Failed { message },
                            },
                            None,
                        );
                    }
                    _ = abort_wait => {
                        break (status_or_killed(&child).await, None);
                    }
                    command = control_rx.recv() => {
                        match command {
                            Some(ExecProcessCommand::Kill { response }) => {
                                let status = status_or_killed(&child).await;
                                break (status, Some(response));
                            }
                            Some(ExecProcessCommand::Finish { status, response }) => {
                                break (status, Some(response));
                            }
                            Some(ExecProcessCommand::Resize { rows, cols, response }) => {
                                let result = child.lock().await.resize(rows, cols);
                                let _ = response.send(result);
                                continue;
                            }
                            None => {
                                let status = status_or_killed(&child).await;
                                break (status, None);
                            }
                        }
                    }
                }
            }
        }
    };

    // From here no new startup reply is admitted, though a write admitted before may still
    // complete; this comes before the child is stopped or its pseudoconsole released.
    if let Some(teardown) = startup_replies.as_ref() {
        teardown.begin();
    }
    if matches!(
        terminal_status,
        ExecStatus::Failed { .. } | ExecStatus::TimedOut | ExecStatus::Killed
    ) {
        if let Err(error) = kill_and_reap(&child).await {
            quiescent = false;
            tracing::warn!("exec kill/reap failed for {process_id}: {error}");
        }
    }
    #[cfg(test)]
    if let Some(teardown) = startup_replies.as_ref() {
        teardown.releasing_master();
    }
    release_pty_master(&child).await;

    let terminal_status = match terminal_status {
        ExecStatus::Failed {
            ..
        }
        | ExecStatus::TimedOut
        | ExecStatus::Killed => {
            wait_pumps_with_timeout(&mut stdout_task, &mut stderr_task, KILL_PUMP_DRAIN_TIMEOUT)
                .await;
            terminal_status
        }
        ExecStatus::Exited {
            ..
        } => {
            let drain_timeout = output_drain_timeout.unwrap_or(EXIT_PUMP_DRAIN_TIMEOUT);
            if wait_pumps_with_timeout(&mut stdout_task, &mut stderr_task, drain_timeout).await {
                terminal_status
            } else {
                // Preserve the one-time cleanup of same-group inherited output holders.
                if let Err(error) = kill_and_reap(&child).await {
                    quiescent = false;
                    tracing::warn!("exec kill/reap after output drain timeout failed for {process_id}: {error}");
                }
                wait_pumps_with_timeout(
                    &mut stdout_task,
                    &mut stderr_task,
                    KILL_PUMP_DRAIN_TIMEOUT,
                )
                .await;
                if child.lock().await.is_pty() {
                    tracing::warn!(
                        "pty output drain timed out after {:.3}s for {process_id}; keeping the exit status",
                        drain_timeout.as_secs_f64()
                    );
                    terminal_status
                } else {
                    pump_drain_timeout_status(drain_timeout)
                }
            }
        }
        ExecStatus::Starting | ExecStatus::Running => terminal_status,
    };
    let drained = stdout_task.0.is_finished() && stderr_task.0.is_finished();
    if !drained {
        registry
            .capture_failed(&process_id, "output drain timed out".into())
            .await;
    }
    let settled = quiescent && drained;
    let final_snapshot = match control_tx.upgrade() {
        Some(control_tx) => {
            // Registry waiters can see the terminal state before the command response.
            if settled {
                registry.monitor_quiesced(&process_id, &control_tx).await;
            }
            registry
                .complete_status(&process_id, &control_tx, terminal_status)
                .await
        }
        None => Err(format!(
            "process runtime retired; terminal outcome not applied: {process_id}"
        )),
    };
    if let Err(error) = &final_snapshot {
        tracing::warn!(%process_id, %error, "Process terminal outcome not applied to registered runtime");
    }
    if let Some(response) = finish_response {
        let _ = response.send(final_snapshot.clone());
    }
    if settled {
        return;
    }

    let mut retry_pending = !quiescent;
    let retry_reap = retry_reap(&process_id, &child);
    tokio::pin!(retry_reap);
    let mut warning_interval = INITIAL_OWNER_WARNING_INTERVAL;
    let mut next_warning = tokio::time::Instant::now() + warning_interval;
    loop {
        let stdout_pending = !stdout_task.0.is_finished();
        let stderr_pending = !stderr_task.0.is_finished();
        if quiescent && !stdout_pending && !stderr_pending {
            if let Some(control_tx) = control_tx.upgrade() {
                registry.monitor_quiesced(&process_id, &control_tx).await;
            }
            return;
        }
        tokio::select! {
            result = &mut retry_reap, if retry_pending => {
                retry_pending = false;
                quiescent = result;
            }
            _ = &mut stdout_task.0, if stdout_pending => {},
            _ = &mut stderr_task.0, if stderr_pending => {},
            command = control_rx.recv() => match command {
                Some(ExecProcessCommand::Kill { response } | ExecProcessCommand::Finish { response, .. }) => {
                    let _ = response.send(final_snapshot.clone());
                }
                Some(ExecProcessCommand::Resize { response, .. }) => {
                    let _ = response.send(Err(format!("process is not running: {process_id}")));
                }
                None => return,
            },
            _ = tokio::time::sleep_until(next_warning) => {
                tracing::warn!(
                    %process_id,
                    kill_reap_pending = !quiescent,
                    stdout_pending,
                    stderr_pending,
                    "exec monitor waiting for execution owners to quiesce"
                );
                warning_interval = next_owner_warning_interval(warning_interval);
                next_warning = tokio::time::Instant::now() + warning_interval;
            }
        }
    }
}

async fn wait_for_readiness(
    registry: &ExecRegistry,
    process_id: &ExecProcessId,
    readiness: &ExecReadinessProbe,
    startup_wait: Duration,
) -> Result<(), String> {
    let started = Instant::now();
    loop {
        if let Some(snapshot) = registry.get(process_id).await {
            if snapshot.status.is_terminal() {
                return Err(format!(
                    "process exited before startup readiness: {:?}",
                    snapshot.status
                ));
            }
        } else {
            return Err(format!(
                "process disappeared before startup readiness: {process_id}"
            ));
        }
        let read = registry.read(process_id, 0, None).await;
        if let Some(keyword) = readiness.wait_keyword.as_ref() {
            // A keyword can straddle two reads, so match the transcript rather than each chunk.
            let transcript = read
                .chunks
                .iter()
                .map(|chunk| chunk.text.as_str())
                .collect::<String>();
            if transcript.contains(keyword) {
                return Ok(());
            }
        }
        if let Some(port) = readiness.wait_port {
            if is_someone_listening_on_that_tcp_port(port, READINESS_PORT_CONNECT_TIMEOUT).await {
                return Ok(());
            }
        }
        if started.elapsed() >= startup_wait {
            return Err(format!(
                "startup readiness timed out after {:.3}s",
                startup_wait.as_secs_f64()
            ));
        }
        tokio::time::sleep(READINESS_POLL_INTERVAL).await;
    }
}

impl ExecRegistry {
    pub async fn spawn(&self, request: ExecSpawnRequest) -> Result<ExecSpawnResult, String> {
        if request.tty {
            return self.spawn_pty(request).await;
        }

        let mut command = wrap_command(shell_command(&request)?);
        let (meta, process_id) = build_process_meta(&request)?;
        let startup_wait = request.startup_wait;
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return Err(format!("failed to spawn command: {error}")),
        };
        let stdout = match child.stdout().take() {
            Some(stdout) => stdout,
            None => {
                kill_unregistered_child(child).await;
                return Err("failed to capture stdout".to_string());
            }
        };
        let stderr = match child.stderr().take() {
            Some(stderr) => stderr,
            None => {
                kill_unregistered_child(child).await;
                return Err("failed to capture stderr".to_string());
            }
        };
        let child = Arc::new(Mutex::new(RuntimeChild::Tokio(child)));
        let (control_tx, control_rx) = mpsc::channel(8);
        let monitor_tx = control_tx.downgrade();
        let terminal = Arc::new(Notify::new());
        if let Err(message) = self
            .register_new_with_runtime(
                meta,
                request.output_limits.transcript_max_bytes,
                ExecProcessRuntime {
                    control_tx,
                    terminal,
                    stdin_writer: None,
                },
                matches!(request.mode, ExecMode::Foreground),
            )
            .await
        {
            if let Err(cleanup_error) = kill_and_reap(&child).await {
                return Err(format!(
                    "{message}; additionally failed to cleanup spawned child: {cleanup_error}"
                ));
            }
            return Err(message);
        }
        let stdout_task = pump_output(
            self.clone(),
            process_id.clone(),
            ExecOutputStream::Stdout,
            stdout,
            Utf8ChunkDecoder::hiding(&request.lent_env),
            request.output_progress_tx.clone(),
        );
        let stderr_task = pump_output(
            self.clone(),
            process_id.clone(),
            ExecOutputStream::Stderr,
            stderr,
            Utf8ChunkDecoder::hiding(&request.lent_env),
            request.output_progress_tx.clone(),
        );
        let snapshot = self.mark_started(&process_id).await?;
        if let Some(guard) = request.execution_guard.clone() {
            let handle = self
                .execution_handle(&snapshot.meta)
                .await
                .expect("registered runtime");
            if let Err(guard) = self.attach_execution_guard(&handle, guard).await {
                std::mem::forget(guard); // Unknown effect ownership must not release guards.
            }
        }
        if request.notify_chat_on_spawn {
            self.notify_spawn(&snapshot);
        }
        self.track_monitor_task(monitor_process(
            self.clone(),
            process_id.clone(),
            child,
            control_rx,
            monitor_tx,
            request.timeout,
            request.output_drain_timeout,
            request.abort_flag.clone(),
            request.bound_to.clone(),
            None,
            stdout_task,
            stderr_task,
        ))
        .await;
        if request.return_after_monitor_attach {
            return Ok(ExecSpawnResult::new(snapshot));
        }
        if matches!(request.mode, ExecMode::Foreground) {
            return Ok(ExecSpawnResult::new(self.wait(&process_id).await?));
        }
        if let Some(readiness) = request.readiness.as_ref() {
            let startup_wait = startup_wait.unwrap_or(Duration::from_secs(10));
            if let Err(message) =
                wait_for_readiness(self, &process_id, readiness, startup_wait).await
            {
                if let Ok(snapshot) = self
                    .finish_with_status(
                        &process_id,
                        ExecStatus::Failed {
                            message: message.clone(),
                        },
                    )
                    .await
                {
                    return Ok(ExecSpawnResult::new(snapshot));
                }
                let snapshot = self
                    .mark_failed(&process_id, message)
                    .await
                    .unwrap_or_else(|_| snapshot.clone());
                return Ok(ExecSpawnResult::new(snapshot));
            }
        } else if let Some(startup_wait) = startup_wait {
            tokio::time::sleep(startup_wait).await;
        }
        Ok(ExecSpawnResult::new(
            self.get(&process_id).await.unwrap_or(snapshot),
        ))
    }

    async fn spawn_pty(&self, request: ExecSpawnRequest) -> Result<ExecSpawnResult, String> {
        let command = pty_command(&request)?;
        let (meta, process_id) = build_process_meta(&request)?;
        let startup_wait = request.startup_wait;
        let (pty_handle, child) =
            crate::pty::spawn_pty(command, crate::pty::pty_size(request.rows, request.cols))?;
        let child_process_id = child.process_id();
        let stdin_writer = Arc::new(Mutex::new(pty_handle.writer));
        // The GUI's terminal is attached to interactive sessions from the start and answers the
        // Windows console host's startup queries itself (see crate::pty).
        let (output, startup_replies) = crate::pty::answer_pseudoconsole_startup(
            pty_handle.reader,
            &stdin_writer,
            matches!(request.mode, ExecMode::Interactive),
        );
        let child = Arc::new(Mutex::new(RuntimeChild::Pty(PtyRuntimeProcess {
            child,
            process_id: child_process_id,
            writer: stdin_writer.clone(),
            master: Some(pty_handle.master),
            teardown: startup_replies.clone(),
        })));
        let (control_tx, control_rx) = mpsc::channel(8);
        let monitor_tx = control_tx.downgrade();
        let terminal = Arc::new(Notify::new());
        if let Err(message) = self
            .register_new_with_runtime(
                meta,
                request.output_limits.transcript_max_bytes,
                ExecProcessRuntime {
                    control_tx,
                    terminal,
                    stdin_writer: Some(stdin_writer),
                },
                matches!(request.mode, ExecMode::Foreground),
            )
            .await
        {
            if let Err(cleanup_error) = kill_and_reap(&child).await {
                return Err(format!(
                    "{message}; additionally failed to cleanup spawned child: {cleanup_error}"
                ));
            }
            return Err(message);
        }
        let stdout_task = pump_pty_output(
            self.clone(),
            process_id.clone(),
            ExecOutputStream::Combined,
            output,
            Utf8ChunkDecoder::hiding(&request.lent_env),
            request.output_progress_tx.clone(),
        );
        let stderr_task = AbortOnDropTask(tokio::spawn(async {}));
        let snapshot = self.mark_started(&process_id).await?;
        if let Some(guard) = request.execution_guard.clone() {
            let handle = self
                .execution_handle(&snapshot.meta)
                .await
                .expect("registered runtime");
            if let Err(guard) = self.attach_execution_guard(&handle, guard).await {
                std::mem::forget(guard); // Unknown effect ownership must not release guards.
            }
        }
        if request.notify_chat_on_spawn {
            self.notify_spawn(&snapshot);
        }
        self.track_monitor_task(monitor_process(
            self.clone(),
            process_id.clone(),
            child,
            control_rx,
            monitor_tx,
            request.timeout,
            request.output_drain_timeout,
            request.abort_flag.clone(),
            request.bound_to.clone(),
            startup_replies,
            stdout_task,
            stderr_task,
        ))
        .await;
        if request.return_after_monitor_attach {
            return Ok(ExecSpawnResult::new(snapshot));
        }
        if matches!(request.mode, ExecMode::Foreground) {
            return Ok(ExecSpawnResult::new(self.wait(&process_id).await?));
        }
        if let Some(readiness) = request.readiness.as_ref() {
            let startup_wait = startup_wait.unwrap_or(Duration::from_secs(10));
            if let Err(message) =
                wait_for_readiness(self, &process_id, readiness, startup_wait).await
            {
                if let Ok(snapshot) = self
                    .finish_with_status(
                        &process_id,
                        ExecStatus::Failed {
                            message: message.clone(),
                        },
                    )
                    .await
                {
                    return Ok(ExecSpawnResult::new(snapshot));
                }
                let snapshot = self
                    .mark_failed(&process_id, message)
                    .await
                    .unwrap_or_else(|_| snapshot.clone());
                return Ok(ExecSpawnResult::new(snapshot));
            }
        } else if let Some(startup_wait) = startup_wait {
            tokio::time::sleep(startup_wait).await;
        }
        Ok(ExecSpawnResult::new(
            self.get(&process_id).await.unwrap_or(snapshot),
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(unix)]
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use super::*;
    #[cfg(unix)]
    use crate::types::ExecEnvPolicy;

    /// Spawns a process-group leader and waits, without reaping it, until it has exited.
    #[cfg(unix)]
    pub(crate) fn exited_unreaped_group_leader() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("true")
            .process_group(0)
            .spawn()
            .unwrap();
        let exited = || {
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            // SAFETY: waitid only writes `info`; WNOWAIT leaves the child unreaped.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id() as libc::id_t,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            rc == 0 && unsafe { info.assume_init().si_pid() } != 0
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !exited() {
            assert!(Instant::now() < deadline, "group leader did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        child
    }

    /// The group holds only its exited, unreaped leader: macOS refuses the signal with EPERM,
    /// which the listing turns into success; Linux signals the zombie.
    #[cfg(unix)]
    #[test]
    fn pty_group_signal_to_an_exited_unreaped_leader_succeeds() {
        let mut leader = exited_unreaped_group_leader();
        assert_eq!(signal_pty_process_group(leader.id(), libc::SIGKILL), Ok(()));
        leader.wait().unwrap();
    }
    use crate::types::{ExecProcessFilter, ExecStatusKind};

    fn powershell_experiment_encode(script: &str) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let mut encoded = String::new();
        for chunk in bytes.chunks(3) {
            let first = chunk[0];
            let second = chunk.get(1).copied().unwrap_or(0);
            let third = chunk.get(2).copied().unwrap_or(0);
            encoded.push(ALPHABET[(first >> 2) as usize] as char);
            encoded.push(ALPHABET[(((first & 3) << 4) | (second >> 4)) as usize] as char);
            encoded.push(if chunk.len() > 1 {
                ALPHABET[(((second & 15) << 2) | (third >> 6)) as usize] as char
            } else {
                '='
            });
            encoded.push(if chunk.len() > 2 {
                ALPHABET[(third & 63) as usize] as char
            } else {
                '='
            });
        }
        encoded
    }

    fn powershell_experiment_command(script: &str, manifest: &str) -> String {
        let encoded = powershell_experiment_encode(script);
        format!(
            "try {{ Microsoft.PowerShell.Core\\Import-Module {manifest} -ErrorAction Stop }} catch {{ [Console]::Error.WriteLine($_.ToString()); exit 1 }}\n. ([scriptblock]::Create([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{encoded}'))))"
        )
    }

    const POWERSHELL_EXPERIMENT_MANIFEST: &str = "([IO.Path]::Combine($PSHOME,'Modules','Microsoft.PowerShell.Utility','Microsoft.PowerShell.Utility.psd1'))";

    fn powershell_experiment_request(script: String, tty: bool) -> ExecSpawnRequest {
        let mut request = ExecSpawnRequest::foreground(script)
            .with_tty(tty)
            .with_timeout(Duration::from_secs(10));
        request.return_after_monitor_attach = true;
        request
    }

    #[test]
    fn powershell_experiment_codec_and_initializer_shape() {
        for (script, expected) in [
            ("", ""),
            ("A", "QQA="),
            ("AB", "QQBCAA=="),
            ("ABC", "QQBCAEMA"),
            ("β", "sgM="),
            ("😀", "PdgA3g=="),
            ("'\n", "JwAKAA=="),
        ] {
            assert_eq!(powershell_experiment_encode(script), expected);
        }
        let script = "param($x='β')\n$x # trailing comment";
        let wrapped = powershell_experiment_command(script, POWERSHELL_EXPERIMENT_MANIFEST);
        assert!(wrapped.starts_with(&format!(
            "try {{ Microsoft.PowerShell.Core\\Import-Module {POWERSHELL_EXPERIMENT_MANIFEST} -ErrorAction Stop }} catch {{ [Console]::Error.WriteLine($_.ToString()); exit 1 }}\n. ([scriptblock]::Create("
        )));
        assert_eq!(wrapped.matches("FromBase64String(").count(), 1);
        assert!(wrapped.contains(&powershell_experiment_encode(script)));
        assert!(!wrapped.contains(script));
        assert!(!wrapped.contains("-PassThru"));
        assert!(!wrapped.contains("-NoProfile"));
        assert!(!wrapped.contains("-NonInteractive"));
    }

    #[test]
    fn powershell_experiment_does_not_change_production_launch() {
        let script = "param($x='β')\n$x # trailing comment";
        let request = ExecSpawnRequest::foreground(script);
        let (program, args) = launch_parts(&request).unwrap();
        let (shell, shell_arg) = shell_parts();
        assert_eq!(program, shell);
        assert_eq!(args, [shell_arg, script]);
        let argv = vec!["selected-program".into(), "space ' quote β".into()];
        let request = request.with_argv(argv.clone());
        assert_eq!(
            launch_parts(&request).unwrap(),
            (argv[0].clone(), argv[1..].to_vec())
        );
        for tty in [false, true] {
            let request = powershell_experiment_request(script.into(), tty);
            assert_eq!(request.mode, ExecMode::Foreground);
            assert_eq!(request.timeout, Some(Duration::from_secs(10)));
            assert_eq!(request.tty, tty);
            assert!(request.return_after_monitor_attach);
            assert_eq!(launch_parts(&request).unwrap().1, [shell_arg, script]);
        }
    }

    #[cfg(windows)]
    async fn powershell_experiment_run(
        script: String,
        tty: bool,
    ) -> Result<(ExecStatus, String, String), String> {
        let registry = ExecRegistry::new();
        let launched = registry
            .spawn(powershell_experiment_request(script, tty))
            .await;
        let process_id = launched
            .as_ref()
            .ok()
            .map(|result| result.snapshot.meta.process_id.clone());
        let captured = match launched {
            Ok(result) => {
                tokio::time::timeout(Duration::from_secs(30), async {
                    let snapshot = registry.wait(&result.snapshot.meta.process_id).await?;
                    let read = registry.read(&snapshot.meta.process_id, 0, None).await;
                    Ok::<_, String>((snapshot, read))
                })
                .await
            }
            Err(error) => Ok(Err(error)),
        };
        let joined = if matches!(&captured, Ok(Ok(_))) {
            Some(
                tokio::time::timeout(Duration::from_secs(10), registry.join_monitors_for_test())
                    .await,
            )
        } else {
            None
        };
        let cleanup = tokio::time::timeout(
            Duration::from_secs(30),
            registry.cleanup_shutdown(Duration::from_secs(10)),
        )
        .await;
        let joined = match joined {
            Some(joined) => joined,
            None => {
                tokio::time::timeout(Duration::from_secs(10), registry.join_monitors_for_test())
                    .await
            }
        };
        let removed = if let Some(process_id) = &process_id {
            Some(tokio::time::timeout(Duration::from_secs(10), registry.remove(process_id)).await)
        } else {
            None
        };
        let cleanup = cleanup.map_err(|error| format!("cleanup timed out: {error}"))?;
        joined.map_err(|error| format!("monitor join timed out: {error}"))?;
        if let Some(removed) = removed {
            removed.map_err(|error| format!("record removal timed out: {error}"))??;
        }
        if cleanup.runtime_failed_count != 0
            || cleanup.runtime_timed_out_count != 0
            || cleanup.child_failed_count != 0
            || cleanup.child_timed_out_count != 0
            || cleanup.monitor_aborted_count != 0
        {
            return Err(format!("cleanup incomplete: {cleanup:?}"));
        }
        let (snapshot, read) =
            captured.map_err(|error| format!("capture timed out: {error}"))??;
        if !read.found
            || read.is_truncated
            || read.dropped_chunks != 0
            || read.dropped_bytes != 0
            || read.truncated_chunks != 0
            || read.next_seq != read.latest_seq
        {
            return Err(format!("incomplete transcript: {read:?}"));
        }
        let mut output = String::new();
        let mut error = String::new();
        for chunk in read.chunks {
            if chunk.stream == ExecOutputStream::Stderr {
                error.push_str(&chunk.text);
            } else {
                output.push_str(&chunk.text);
            }
        }
        Ok((snapshot.status, output, error))
    }

    #[cfg(windows)]
    async fn powershell_experiment_native_case(case: usize, tty: bool) {
        // The last field is the wrapped run's stdout where it differs from the direct run's.
        let cases = [
            (
                "param([string]$value='parameter')\n[Console]::Out.Write($value)",
                "parameter",
                "",
                0,
                None,
            ),
            (
                "using namespace System.Text\n[Console]::Out.Write([StringBuilder]::new('using').ToString())",
                "using",
                "",
                0,
                None,
            ),
            (
                "data value { 'data' }; [Console]::Out.Write($value)",
                "data",
                "",
                0,
                None,
            ),
            (
                "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)\n[Console]::Out.Write(\"single' double`\" β 😀`nnext\") # trailing comment",
                "single' double\" β 😀\nnext",
                "",
                0,
                None,
            ),
            (
                "[Console]::Out.Write('out'); [Console]::Error.Write('err'); exit 17",
                "out",
                "err",
                17,
                None,
            ),
            (
                "[Console]::Out.Write(('args={0};path={1};root={2};success={3};last={4}' -f $args.Count,$PSCommandPath,$PSScriptRoot,$?,$LASTEXITCODE))",
                "args=0;path=;root=;success=True;last=",
                "",
                0,
                None,
            ),
            (
                "$value='scope'; function Read-ExperimentScope { $value }; [Console]::Out.Write((Read-ExperimentScope))",
                "scope",
                "",
                0,
                None,
            ),
            // The wrapper dot-sources the block (the scope case relies on that), so the block's
            // $MyInvocation.InvocationName is "." there, where `-Command` leaves it empty.
            (
                "[Console]::Out.Write(('invocation={0}' -f $MyInvocation.InvocationName))",
                "invocation=",
                "",
                0,
                Some("invocation=."),
            ),
        ];
        let (script, stdout, stderr, exit, wrapped_stdout) = cases[case];
        let expected = |stdout: &str| {
            (
                ExecStatus::Exited {
                    exit_code: Some(exit),
                },
                if tty {
                    format!("{stdout}{stderr}")
                } else {
                    stdout.into()
                },
                if tty { String::new() } else { stderr.into() },
            )
        };
        let direct = powershell_experiment_run(script.into(), tty).await;
        let wrapped = powershell_experiment_run(
            powershell_experiment_command(script, POWERSHELL_EXPERIMENT_MANIFEST),
            tty,
        )
        .await;
        assert_eq!(
            direct.as_ref().unwrap(),
            &expected(stdout),
            "direct tty={tty} script={script}; wrapped={wrapped:?}"
        );
        assert_eq!(
            wrapped.unwrap(),
            expected(wrapped_stdout.unwrap_or(stdout)),
            "wrapped tty={tty} script={script}"
        );
    }

    #[cfg(windows)]
    macro_rules! powershell_experiment_cases {
        ($(($pipe:ident, $pty:ident, $case:expr)),* $(,)?) => {
            $(
                #[tokio::test]
                async fn $pipe() { powershell_experiment_native_case($case, false).await; }
                #[tokio::test]
                async fn $pty() { powershell_experiment_native_case($case, true).await; }
            )*
        };
    }

    #[cfg(windows)]
    powershell_experiment_cases!(
        (
            powershell_experiment_param_pipe,
            powershell_experiment_param_pty,
            0
        ),
        (
            powershell_experiment_using_pipe,
            powershell_experiment_using_pty,
            1
        ),
        (
            powershell_experiment_data_pipe,
            powershell_experiment_data_pty,
            2
        ),
        (
            powershell_experiment_unicode_pipe,
            powershell_experiment_unicode_pty,
            3
        ),
        (
            powershell_experiment_exit_pipe,
            powershell_experiment_exit_pty,
            4
        ),
        (
            powershell_experiment_args_pipe,
            powershell_experiment_args_pty,
            5
        ),
        (
            powershell_experiment_scope_pipe,
            powershell_experiment_scope_pty,
            6
        ),
        (
            powershell_experiment_myinvocation_pipe,
            powershell_experiment_myinvocation_pty,
            7
        ),
    );

    #[cfg(windows)]
    async fn powershell_experiment_native_effect(tty: bool, mode: usize) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp
            .path()
            .join("once.txt")
            .to_string_lossy()
            .replace('\'', "''");
        let script =
            format!("[IO.File]::AppendAllText('{path}','once'); [Console]::Out.Write('once')");
        if mode < 2 {
            let command = if mode == 1 {
                powershell_experiment_command(&script, POWERSHELL_EXPERIMENT_MANIFEST)
            } else {
                script
            };
            let result = powershell_experiment_run(command, tty).await.unwrap();
            assert_eq!(
                result,
                (
                    ExecStatus::Exited {
                        exit_code: Some(0)
                    },
                    "once".into(),
                    String::new()
                )
            );
            assert_eq!(
                std::fs::read_to_string(temp.path().join("once.txt")).unwrap(),
                "once"
            );
        } else {
            let invalid_manifest = temp
                .path()
                .join("missing.psd1")
                .to_string_lossy()
                .replace('\'', "''");
            let failed = powershell_experiment_run(
                powershell_experiment_command(&script, &format!("'{invalid_manifest}'")),
                tty,
            )
            .await
            .unwrap();
            assert_eq!(
                failed.0,
                ExecStatus::Exited {
                    exit_code: Some(1)
                }
            );
            assert!(format!("{}{}", failed.1, failed.2).contains("missing.psd1"));
            assert!(!temp.path().join("once.txt").exists());
        }
    }

    #[cfg(windows)]
    async fn powershell_experiment_native_throw(tty: bool) {
        let script = "[Console]::Out.Write('before'); throw 'experiment-user-failure'";
        let direct = powershell_experiment_run(script.into(), tty).await;
        let wrapped = powershell_experiment_run(
            powershell_experiment_command(script, POWERSHELL_EXPERIMENT_MANIFEST),
            tty,
        )
        .await;
        let direct = direct.unwrap();
        let wrapped = wrapped.unwrap();
        for result in [&direct, &wrapped] {
            assert_eq!(
                result.0,
                ExecStatus::Exited {
                    exit_code: Some(1)
                }
            );
            assert!(result.1.contains("before"));
            assert!(format!("{}{}", result.1, result.2).contains("experiment-user-failure"));
        }
        assert_eq!(
            wrapped, direct,
            "full user diagnostic must remain unchanged tty={tty}"
        );
    }

    #[cfg(windows)]
    macro_rules! powershell_experiment_effects {
        ($(($name:ident, $tty:expr, $mode:expr)),* $(,)?) => {
            $(#[tokio::test]
            async fn $name() { powershell_experiment_native_effect($tty, $mode).await; })*
        };
    }

    #[cfg(windows)]
    powershell_experiment_effects!(
        (powershell_experiment_once_direct_pipe, false, 0),
        (powershell_experiment_once_direct_pty, true, 0),
        (powershell_experiment_once_wrapped_pipe, false, 1),
        (powershell_experiment_once_wrapped_pty, true, 1),
        (powershell_experiment_fail_stop_pipe, false, 2),
        (powershell_experiment_fail_stop_pty, true, 2),
    );

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_experiment_throw_pipe() {
        powershell_experiment_native_throw(false).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_experiment_throw_pty() {
        powershell_experiment_native_throw(true).await;
    }

    #[cfg(unix)]
    struct ParentEnvGuard {
        key: &'static str,
        previous: Option<OsString>,
    }

    #[cfg(unix)]
    impl ParentEnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self {
                key,
                previous,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for ParentEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[cfg(windows)]
    fn shell_script(script: &str) -> String {
        script.to_string()
    }

    #[cfg(not(windows))]
    fn shell_script(script: &str) -> String {
        script.to_string()
    }

    #[cfg(unix)]
    struct InheritedPipeChildGuard {
        pid_file: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl Drop for InheritedPipeChildGuard {
        fn drop(&mut self) {
            if let Ok(contents) = std::fs::read_to_string(&self.pid_file) {
                if let Ok(pid) = contents.parse::<u32>() {
                    unsafe {
                        libc::kill(pid as i32, libc::SIGKILL);
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    fn inherited_pipe_command(pid_file: &std::path::Path) -> String {
        let pid_file = pid_file.to_string_lossy().replace('\'', "'\\''");
        shell_script(&format!(
            "sleep 60 & child=$!; printf '%s' \"$child\" > '{pid_file}'; printf 'parent-done'; exit 0"
        ))
    }

    #[cfg(unix)]
    async fn kill_and_wait_inherited_child(pid_file: &std::path::Path) {
        let pid = std::fs::read_to_string(pid_file)
            .expect("inherited child pid recorded")
            .parse::<u32>()
            .expect("valid inherited child pid");
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
        for _ in 0..200 {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            if stat.is_empty()
                || stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, fields)| fields.starts_with('Z'))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("inherited-pipe child {pid} did not exit after SIGKILL");
    }

    async fn assert_process_missing(process_id: u32) {
        for _ in 0..20 {
            if !process_exists(process_id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!process_exists(process_id));
    }

    async fn wait_for_registry_output(
        registry: &ExecRegistry,
        process_id: &ExecProcessId,
        needle: &str,
    ) {
        let timeout = if cfg!(windows) {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(2)
        };
        let started = Instant::now();
        while started.elapsed() < timeout {
            let read = registry.read(process_id, 0, None).await;
            if read.chunks.iter().any(|chunk| chunk.text.contains(needle)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let read = registry.read(process_id, 0, None).await;
        panic!(
            "process output did not contain {needle:?}: {:?}",
            read.chunks
        );
    }

    #[cfg(target_os = "linux")]
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct OwnedProcessStat {
        pid: u32,
        state: char,
        parent: u32,
        group: i32,
        session: i32,
        start_time: u64,
    }

    #[cfg(target_os = "linux")]
    impl OwnedProcessStat {
        fn parse(stat: &str) -> Option<Self> {
            // comm may contain spaces and parentheses, including ") ". The final
            // closing parenthesis separates it from field 3 (state).
            let (pid, _) = stat.split_once(" (")?;
            let (_, fields) = stat.rsplit_once(") ")?;
            let fields = fields.split_whitespace().collect::<Vec<_>>();
            Some(Self {
                pid: pid.parse().ok()?,
                state: fields.first()?.parse().ok()?,
                parent: fields.get(1)?.parse().ok()?,
                group: fields.get(2)?.parse().ok()?,
                session: fields.get(3)?.parse().ok()?,
                start_time: fields.get(19)?.parse().ok()?,
            })
        }

        fn from_contents(pid: u32, stat: &str) -> std::io::Result<Option<Self>> {
            Self::parse(stat)
                .filter(|stat| stat.pid == pid)
                .map(Some)
                .ok_or_else(|| {
                    let parsed_pid = stat
                        .split_once(" (")
                        .and_then(|(value, _)| value.parse::<u32>().ok());
                    let fields = stat
                        .rsplit_once(") ")
                        .map(|(_, fields)| fields.split_whitespace().count());
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "invalid owned PID stat: expected_pid={pid} bytes={} parsed_pid={parsed_pid:?} fields_after_comm={fields:?}",
                            stat.len()
                        ),
                    )
                })
        }

        fn read(pid: u32) -> std::io::Result<Option<Self>> {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => Self::from_contents(pid, &stat),
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(libc::ESRCH) =>
                {
                    Ok(None)
                }
                Err(error) => Err(error),
            }
        }

        fn is_same_live_process(&self, current: Option<&Self>) -> bool {
            current.is_some_and(|current| {
                current.pid == self.pid
                    && current.start_time == self.start_time
                    && !matches!(current.state, 'Z' | 'X')
            })
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owned_process_stat_rejects_unknown_identity_without_exposing_contents() {
        let valid = "42 (private process name) S 7 42 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 1234 0";
        assert_eq!(
            OwnedProcessStat::from_contents(42, valid).unwrap(),
            OwnedProcessStat::parse(valid)
        );
        for (pid, contents) in [(42, ""), (42, "42 (private process name) S"), (43, valid)] {
            let error = OwnedProcessStat::from_contents(pid, contents).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            let message = error.to_string();
            assert!(message.contains(&format!("expected_pid={pid}")));
            assert!(message.contains(&format!("bytes={}", contents.len())));
            assert!(!message.contains("private process name"));
        }
        let mismatch = OwnedProcessStat::from_contents(43, valid)
            .unwrap_err()
            .to_string();
        assert!(mismatch.contains("parsed_pid=Some(42)"));
        assert!(mismatch.contains("fields_after_comm=Some(21)"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owned_process_stat_preserves_signed_teardown_context_without_hiding_liveness() {
        let original = OwnedProcessStat {
            pid: 42,
            state: 'S',
            parent: 7,
            group: 42,
            session: 42,
            start_time: 1234,
        };
        for state in ['X', 'Z', 'R'] {
            let mut fields = vec!["0".to_string(); 50];
            fields[0] = state.to_string();
            fields[2] = "-1".into();
            fields[3] = "-1".into();
            fields[19] = "1234".into();
            let contents = format!("42 (exiting process) {}", fields.join(" "));
            let parsed = OwnedProcessStat::from_contents(42, &contents)
                .unwrap()
                .expect("valid signed proc-stat context");
            assert_eq!(
                parsed,
                OwnedProcessStat {
                    pid: 42,
                    state,
                    parent: 0,
                    group: -1,
                    session: -1,
                    start_time: 1234,
                }
            );
            assert_eq!(original.is_same_live_process(Some(&parsed)), state == 'R');
            for index in [2, 3] {
                let mut invalid = fields.clone();
                invalid[index] = "not-a-number".into();
                let contents = format!("42 (exiting process) {}", invalid.join(" "));
                assert_eq!(
                    OwnedProcessStat::from_contents(42, &contents)
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::InvalidData
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owned_process_stat_parses_parenthesized_names() {
        let stat = OwnedProcessStat::parse(
            "42 (sleep (odd) ) name) S 7 42 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 1234 0",
        )
        .unwrap();
        assert_eq!(
            stat,
            OwnedProcessStat {
                pid: 42,
                state: 'S',
                parent: 7,
                group: 42,
                session: 42,
                start_time: 1234,
            }
        );
        assert!(OwnedProcessStat::parse("42 (truncated) S 7").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owned_process_identity_rejects_missing_zombie_and_reused_pid() {
        let original = OwnedProcessStat {
            pid: 42,
            state: 'S',
            parent: 7,
            group: 42,
            session: 42,
            start_time: 1234,
        };
        assert!(original.is_same_live_process(Some(&original)));
        assert!(!original.is_same_live_process(None));
        for state in ['Z', 'X'] {
            let current = OwnedProcessStat {
                state,
                ..original.clone()
            };
            assert!(!original.is_same_live_process(Some(&current)));
        }
        let reused = OwnedProcessStat {
            start_time: 1235,
            ..original.clone()
        };
        assert!(!original.is_same_live_process(Some(&reused)));
        let other_pid = OwnedProcessStat {
            pid: 43,
            ..original.clone()
        };
        assert!(!original.is_same_live_process(Some(&other_pid)));
    }

    #[cfg(unix)]
    async fn spawn_and_read_all(request: ExecSpawnRequest) -> String {
        let registry = ExecRegistry::new();
        let result = registry.spawn(request).await.unwrap();
        let snapshot = if result.snapshot.status.is_terminal() {
            result.snapshot
        } else {
            registry
                .wait(&result.snapshot.meta.process_id)
                .await
                .unwrap()
        };
        assert_eq!(
            snapshot.status,
            ExecStatus::Exited {
                exit_code: Some(0)
            }
        );
        let read = registry.read(&snapshot.meta.process_id, 0, None).await;
        read.chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<String>()
    }

    #[tokio::test]
    async fn pipe_capture_keeps_escape_sequences_and_split_utf8() {
        let registry = ExecRegistry::new();
        let id = registry
            .register(
                crate::types::ExecProcessMeta::new(ExecMode::Background, "output".into()),
                8,
            )
            .await
            .meta
            .process_id;
        let input = format!("{}λ\x1b[31mred\x1b[0m\r\n", "x".repeat(PIPE_READ_BYTES - 1));
        let mut task = pump_output(
            registry.clone(),
            id.clone(),
            ExecOutputStream::Stderr,
            std::io::Cursor::new(input.clone().into_bytes()),
            Utf8ChunkDecoder::default(),
            None,
        );
        (&mut task.0).await.unwrap();
        let read = registry.read_complete(&id, 0, None).await.unwrap();
        let output: String = read
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect();
        assert_eq!(output, input);
    }

    #[test]
    fn utf8_chunk_decoder_buffers_partial_trailing_codepoint() {
        let mut decoder = Utf8ChunkDecoder::default();
        let bytes = "aβc".as_bytes();
        let first = decoder.decode(&bytes[..2]);
        let second = decoder.decode(&bytes[2..]);
        assert_eq!(first, "a");
        assert_eq!(second, "βc");
        assert!(decoder.finish().is_none());
    }

    #[test]
    fn utf8_chunk_decoder_replaces_invalid_bytes_in_the_middle() {
        let mut decoder = Utf8ChunkDecoder::default();
        let text = decoder.decode(&[b'a', 0xFF, b'b']);
        assert_eq!(text, "a\u{FFFD}b");
        assert!(decoder.finish().is_none());
    }

    fn lent(vars: &[(&str, &str)]) -> ExecLentEnv {
        ExecLentEnv {
            vars: vars
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            path: Vec::new(),
        }
    }

    #[test]
    fn output_hides_lent_values_wherever_it_is_cut() {
        let lent = lent(&[
            ("TOKEN", "tötöken-1"),
            ("LONGER", "tötöken-1-and-more"),
            ("SHORT", "1234567"),
        ]);
        let input = "λ=tötöken-1 tötötöken-1-and-more tötöken-1-and 1234567 tötök";
        let expected = "λ=*** tö*** ***-and 1234567 tötök";
        let input = input.as_bytes();
        for first in 0..=input.len() {
            for second in first..=input.len() {
                let mut decoder = Utf8ChunkDecoder::hiding(&lent);
                let mut shown = decoder.decode(&input[..first]);
                shown += &decoder.decode(&input[first..second]);
                shown += &decoder.decode(&input[second..]);
                shown += &decoder.finish().unwrap_or_default();
                assert_eq!(shown, expected, "cut at {first} and {second}");
            }
        }
        let mut decoder = Utf8ChunkDecoder::hiding(&lent);
        assert_eq!(decoder.decode(b"no reason to wait>"), "no reason to wait>");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_lent_environment_comes_first_and_is_shown_nowhere() {
        use crate::types::ExecEnvPolicy;
        let parent = std::env::var("PATH").unwrap();
        let scrubbed = ExecEnvPolicy::Scrubbed {
            passthrough: Vec::new(),
        };
        for (policy, path, expected) in [
            (scrubbed, None, parent.as_str()),
            (ExecEnvPolicy::Exact, Some("/bin:/usr/bin"), "/bin:/usr/bin"),
            (
                ExecEnvPolicy::Inherit,
                Some("/bin:/usr/bin"),
                "/bin:/usr/bin",
            ),
        ] {
            for tty in [false, true] {
                let print = r#"echo "$TOKEN ${#TOKEN} $OWN PATH=$PATH.""#;
                let mut request = ExecSpawnRequest::foreground(print)
                    .with_tty(tty)
                    .with_env_policy(policy.clone())
                    .with_env("TOKEN", "own-token")
                    .with_env("OWN", "own");
                if let Some(path) = path {
                    request = request.with_env("PATH", path);
                }
                request.lent_env = lent(&[("TOKEN", "canary-token")]);
                request.lent_env.path = vec!["/lent/one".into(), "/lent/two".into()];
                let request_text = format!("{request:?}");
                assert!(!request_text.contains("canary"), "{request_text}");
                assert!(
                    request_text.contains(r#"vars: ["TOKEN"]"#),
                    "{request_text}"
                );
                let output = spawn_and_read_all(request).await;
                let expected = format!("*** 12 own PATH=/lent/one:/lent/two:{expected}.");
                assert!(
                    output.contains(&expected),
                    "{policy:?}, tty {tty}: {output}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tty_raw_capture_preserves_crlf_while_transcript_is_normalized() {
        let registry = ExecRegistry::new();
        let result = registry
            .spawn(ExecSpawnRequest::foreground("printf 'a\\r\\nb\\r\\n'").with_tty(true))
            .await
            .unwrap();
        let process_id = result.snapshot.meta.process_id;

        let raw = registry.read_raw_since(&process_id, 0, None).await.unwrap();
        assert!(
            raw.text.contains("\r\n"),
            "raw capture must keep CRLF byte-faithful: {:?}",
            raw.text
        );
        assert!(
            raw.text.contains('a') && raw.text.contains('b'),
            "raw capture must contain the printed lines: {:?}",
            raw.text
        );
        assert_eq!(raw.new_offset, raw.text.len() as u64);

        let read = registry.read(&process_id, 0, None).await;
        let transcript_text = read
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<String>();
        assert!(
            !transcript_text.contains('\r'),
            "transcript stays normalized: {transcript_text:?}"
        );
        assert!(transcript_text.contains('a') && transcript_text.contains('b'));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_master_is_released_once_process_is_terminal() {
        let registry = ExecRegistry::new();
        let request = ExecSpawnRequest::background("exit 0").with_tty(true);
        let command = pty_command(&request).unwrap();
        let (meta, process_id) = build_process_meta(&request).unwrap();
        let (pty_handle, pty_child) =
            crate::pty::spawn_pty(command, crate::pty::default_pty_size()).unwrap();
        let child_process_id = pty_child.process_id();
        let stdin_writer = Arc::new(Mutex::new(pty_handle.writer));
        let child = Arc::new(Mutex::new(RuntimeChild::Pty(PtyRuntimeProcess {
            child: pty_child,
            process_id: child_process_id,
            writer: stdin_writer.clone(),
            master: Some(pty_handle.master),
            teardown: Default::default(),
        })));
        let (control_tx, control_rx) = mpsc::channel(8);
        let monitor_tx = control_tx.downgrade();
        registry
            .register_new_with_runtime(
                meta,
                crate::transcript::DEFAULT_MAX_BYTES,
                ExecProcessRuntime {
                    control_tx,
                    terminal: Arc::new(Notify::new()),
                    stdin_writer: Some(stdin_writer),
                },
                false,
            )
            .await
            .unwrap();
        let stdout_task = pump_pty_output(
            registry.clone(),
            process_id.clone(),
            ExecOutputStream::Combined,
            pty_handle.reader,
            Utf8ChunkDecoder::default(),
            None,
        );
        let stderr_task = AbortOnDropTask(tokio::spawn(async {}));
        registry.mark_started(&process_id).await.unwrap();

        monitor_process(
            registry.clone(),
            process_id.clone(),
            child.clone(),
            control_rx,
            monitor_tx,
            None,
            None,
            None,
            None,
            None,
            stdout_task,
            stderr_task,
        )
        .await;

        assert!(registry
            .get(&process_id)
            .await
            .unwrap()
            .status
            .is_terminal());
        assert_eq!(
            child.lock().await.resize(40, 120),
            Err("pty is already released; process is not running".to_string())
        );
        assert!(child.lock().await.take_pty_master().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn monitor_teardown_stops_startup_replies_before_the_pty_is_released() {
        /// Pty output that holds a startup request back until the test lets it through.
        struct HeldRequest(Option<std::sync::mpsc::Receiver<()>>);

        impl Read for HeldRequest {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let Some(release) = self.0.take() else {
                    return Ok(0);
                };
                let _ = release.recv();
                buffer[..4].copy_from_slice(b"\x1b[6n");
                Ok(4)
            }
        }

        /// Counts every write attempted on the pty input.
        #[derive(Clone, Default)]
        struct WriteAttempts(Arc<std::sync::atomic::AtomicUsize>);

        impl Write for WriteAttempts {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let registry = ExecRegistry::new();
        let request = ExecSpawnRequest::background("exit 0").with_tty(true);
        let command = pty_command(&request).unwrap();
        let (meta, process_id) = build_process_meta(&request).unwrap();
        let (pty_handle, pty_child) =
            crate::pty::spawn_pty(command, crate::pty::default_pty_size()).unwrap();
        // Production installs the startup replies only on Windows; the test installs them here.
        let teardown = crate::pty::PtyTeardown::default();
        let attempts = WriteAttempts::default();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (visible_tx, visible_rx) = std::sync::mpsc::channel();
        // When the monitor goes to release the pseudoconsole, record whether teardown was already
        // visible, and only then let a startup request through, as one still buffered would be.
        teardown.on_master_release(move |teardown_visible| {
            let _ = visible_tx.send(teardown_visible);
            let _ = release_tx.send(());
        });
        let output = crate::pty::PseudoconsoleStartupReplies::new(
            Box::new(HeldRequest(Some(release_rx))),
            Arc::new(Mutex::new(Box::new(attempts.clone()))),
            teardown.clone(),
        );
        let child_process_id = pty_child.process_id();
        let child = Arc::new(Mutex::new(RuntimeChild::Pty(PtyRuntimeProcess {
            child: pty_child,
            process_id: child_process_id,
            writer: Arc::new(Mutex::new(pty_handle.writer)),
            master: Some(pty_handle.master),
            teardown: Some(teardown.clone()),
        })));
        let (control_tx, control_rx) = mpsc::channel(8);
        let monitor_tx = control_tx.downgrade();
        registry
            .register_new_with_runtime(
                meta,
                crate::transcript::DEFAULT_MAX_BYTES,
                ExecProcessRuntime {
                    control_tx,
                    terminal: Arc::new(Notify::new()),
                    stdin_writer: None,
                },
                false,
            )
            .await
            .unwrap();
        let stdout_task = pump_pty_output(
            registry.clone(),
            process_id.clone(),
            ExecOutputStream::Combined,
            Box::new(output),
            Utf8ChunkDecoder::default(),
            None,
        );
        let stderr_task = AbortOnDropTask(tokio::spawn(async {}));
        registry.mark_started(&process_id).await.unwrap();

        tokio::time::timeout(
            Duration::from_secs(10),
            monitor_process(
                registry.clone(),
                process_id.clone(),
                child.clone(),
                control_rx,
                monitor_tx,
                None,
                None,
                None,
                None,
                Some(teardown),
                stdout_task,
                stderr_task,
            ),
        )
        .await
        .expect("the monitor settles once the held output ends");

        assert_eq!(
            visible_rx.try_recv(),
            Ok(true),
            "teardown must be visible when the pseudoconsole is released"
        );
        assert_eq!(
            attempts.0.load(Ordering::SeqCst),
            0,
            "no startup reply may be attempted once teardown is visible"
        );
        let raw = registry.read_raw_since(&process_id, 0, None).await.unwrap();
        assert!(
            raw.text.contains("\x1b[6n"),
            "the unanswered request stays in the output: {:?}",
            raw.text
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pump_drain_timeout_retains_pending_pump_after_other_pump_completed() {
        for completed_is_stdout in [true, false] {
            let (alive_tx, mut alive_rx) = tokio::sync::oneshot::channel::<()>();
            let completed = AbortOnDropTask(tokio::spawn(async {}));
            let pending = AbortOnDropTask(tokio::spawn(async move {
                let _alive = alive_tx;
                std::future::pending::<()>().await;
            }));
            let (mut stdout_task, mut stderr_task) = if completed_is_stdout {
                (completed, pending)
            } else {
                (pending, completed)
            };

            assert!(
                !wait_pumps_with_timeout(
                    &mut stdout_task,
                    &mut stderr_task,
                    Duration::from_millis(500)
                )
                .await
            );
            assert_eq!(
                alive_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            );
            drop((stdout_task, stderr_task));
            assert!(alive_rx.await.is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pump_drain_reports_quiescence_when_both_pumps_complete() {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let mut stdout_task = AbortOnDropTask(tokio::spawn(async {}));
        let mut stderr_task = AbortOnDropTask(tokio::spawn(async move {
            let _ = release_rx.await;
        }));
        release_tx.send(()).unwrap();

        assert!(
            wait_pumps_with_timeout(
                &mut stdout_task,
                &mut stderr_task,
                Duration::from_millis(500)
            )
            .await
        );
    }

    #[cfg(unix)]
    #[derive(Debug)]
    struct CountedGroupKill {
        child: Box<dyn TokioChildWrapper>,
        attempts: Arc<std::sync::atomic::AtomicUsize>,
        exit_check_fails: bool,
    }

    #[cfg(unix)]
    impl TokioChildWrapper for CountedGroupKill {
        fn inner(&self) -> &tokio::process::Child {
            self.child.inner()
        }

        fn inner_mut(&mut self) -> &mut tokio::process::Child {
            self.child.inner_mut()
        }

        fn into_inner(self: Box<Self>) -> tokio::process::Child {
            self.child.into_inner()
        }

        fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
            if self.exit_check_fails {
                Err(std::io::Error::other("test status check failed"))
            } else {
                self.child.try_wait()
            }
        }

        fn start_kill(&mut self) -> std::io::Result<()> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            self.child.start_kill()
        }
    }

    #[cfg(unix)]
    fn counted_group_kill(script: &str, exit_check_fails: bool) -> CountedGroupKill {
        let request = ExecSpawnRequest::background(script);
        CountedGroupKill {
            child: wrap_command(shell_command(&request).unwrap())
                .spawn()
                .unwrap(),
            attempts: Arc::default(),
            exit_check_fails,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn first_kill_signals_group_when_exit_check_fails() {
        let child = counted_group_kill("exec sleep 30", true);
        let attempts = child.attempts.clone();
        let child = Arc::new(Mutex::new(RuntimeChild::Tokio(Box::new(child))));
        let result = kill_and_reap(&child).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "{result:?}");
        result.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn first_kill_signals_group_after_root_has_exited() {
        let mut child = counted_group_kill("exit 0", false);
        assert!(Box::into_pin(child.child.wait()).await.unwrap().success());
        let attempts = child.attempts.clone();
        let child = Arc::new(Mutex::new(RuntimeChild::Tokio(Box::new(child))));
        let result = kill_and_reap(&child).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        result.unwrap();
    }

    #[cfg(unix)]
    #[derive(Debug, Clone, Default)]
    struct PtyReapProbe {
        polls: Arc<std::sync::atomic::AtomicUsize>,
        exited: Arc<AtomicBool>,
    }

    #[cfg(unix)]
    impl portable_pty::ChildKiller for PtyReapProbe {
        fn kill(&mut self) -> std::io::Result<()> {
            panic!("reconciliation must not signal again");
        }

        fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
            Box::new(self.clone())
        }
    }

    #[cfg(unix)]
    impl portable_pty::Child for PtyReapProbe {
        fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .exited
                .load(Ordering::SeqCst)
                .then(|| portable_pty::ExitStatus::with_exit_code(0)))
        }

        fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
            panic!("reconciliation must not block on a PTY child");
        }

        fn process_id(&self) -> Option<u32> {
            None
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn pty_reap_retry_checks_once_per_backoff_tick_without_signalling() {
        let probe = PtyReapProbe::default();
        let child = Arc::new(Mutex::new(RuntimeChild::Pty(PtyRuntimeProcess {
            child: Box::new(probe.clone()),
            process_id: None,
            writer: Arc::new(Mutex::new(Box::new(std::io::sink()))),
            master: None,
            teardown: Default::default(),
        })));
        let id = ExecProcessId::new();
        let mut retry = Box::pin(retry_reap(&id, &child));
        assert!(futures::poll!(&mut retry).is_pending());
        assert_eq!(probe.polls.load(Ordering::SeqCst), 0);

        tokio::time::advance(Duration::from_millis(101)).await;
        assert!(futures::poll!(&mut retry).is_pending());
        assert_eq!(probe.polls.load(Ordering::SeqCst), 1);
        probe.exited.store(true, Ordering::SeqCst);

        tokio::time::advance(Duration::from_millis(198)).await;
        assert!(futures::poll!(&mut retry).is_pending());
        assert_eq!(probe.polls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(3)).await;
        assert_eq!(futures::poll!(&mut retry), std::task::Poll::Ready(true));
        assert_eq!(probe.polls.load(Ordering::SeqCst), 2);
    }

    #[cfg(target_os = "linux")]
    #[derive(Debug, Default)]
    struct MonitorSettlement(std::sync::atomic::AtomicUsize);

    #[cfg(target_os = "linux")]
    impl crate::types::ExecLifecycleGuard for MonitorSettlement {
        fn settle(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[cfg(target_os = "linux")]
    #[derive(Debug)]
    struct TransientKillFailure {
        child: Box<dyn TokioChildWrapper>,
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[cfg(target_os = "linux")]
    impl TokioChildWrapper for TransientKillFailure {
        fn inner(&self) -> &tokio::process::Child {
            self.child.inner()
        }

        fn inner_mut(&mut self) -> &mut tokio::process::Child {
            self.child.inner_mut()
        }

        fn into_inner(self: Box<Self>) -> tokio::process::Child {
            self.child.into_inner()
        }

        fn start_kill(&mut self) -> std::io::Result<()> {
            let result = self.child.start_kill();
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                result?;
                Err(std::io::Error::other("transient kill failure"))
            } else {
                result
            }
        }

        fn wait(
            &mut self,
        ) -> Box<
            dyn std::future::Future<Output = std::io::Result<std::process::ExitStatus>> + Send + '_,
        > {
            self.child.wait()
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn late_pumps_settle_monitor_guard_after_terminal_response() {
        for transient_kill_failure in [false, true] {
            for pty_reader in [false, true] {
                for pending_is_stdout in [false, true] {
                    let registry = ExecRegistry::new();
                    let request = ExecSpawnRequest::background("sleep 30");
                    let (meta, id) = build_process_meta(&request).unwrap();
                    let child = wrap_command(shell_command(&request).unwrap())
                        .spawn()
                        .unwrap();
                    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let child: Box<dyn TokioChildWrapper> = if transient_kill_failure {
                        Box::new(TransientKillFailure {
                            child,
                            attempts: attempts.clone(),
                        })
                    } else {
                        child
                    };
                    let child = Arc::new(Mutex::new(RuntimeChild::Tokio(child)));
                    let (control_tx, control_rx) = mpsc::channel(8);
                    let monitor_tx = control_tx.downgrade();
                    registry
                        .register_new_with_runtime(
                            meta.clone(),
                            1024,
                            ExecProcessRuntime {
                                control_tx,
                                terminal: Arc::new(Notify::new()),
                                stdin_writer: None,
                            },
                            false,
                        )
                        .await
                        .unwrap();
                    let guard = Arc::new(MonitorSettlement::default());
                    registry
                        .attach_execution_guard(
                            &registry.execution_handle(&meta).await.unwrap(),
                            guard.clone(),
                        )
                        .await
                        .unwrap();
                    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
                    let pending = if pty_reader {
                        struct Reader(Option<tokio::sync::oneshot::Receiver<()>>);
                        impl Read for Reader {
                            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                                if let Some(release) = self.0.take() {
                                    let _ = release.blocking_recv();
                                }
                                Ok(0)
                            }
                        }
                        pump_pty_output(
                            registry.clone(),
                            id.clone(),
                            ExecOutputStream::Combined,
                            Box::new(Reader(Some(release_rx))),
                            Utf8ChunkDecoder::default(),
                            None,
                        )
                    } else {
                        AbortOnDropTask(tokio::spawn(async move {
                            release_rx.await.unwrap();
                        }))
                    };
                    let completed = AbortOnDropTask(tokio::spawn(async {}));
                    let (stdout, stderr) = if pending_is_stdout {
                        (pending, completed)
                    } else {
                        (completed, pending)
                    };
                    registry.mark_started(&id).await.unwrap();
                    registry
                        .track_monitor_task(monitor_process(
                            registry.clone(),
                            id.clone(),
                            child,
                            control_rx,
                            monitor_tx,
                            None,
                            None,
                            None,
                            None,
                            None,
                            stdout,
                            stderr,
                        ))
                        .await;
                    let terminal = tokio::time::timeout(Duration::from_secs(3), registry.kill(&id))
                        .await
                        .expect("terminal response waited for a pending pump")
                        .unwrap();
                    assert_eq!(terminal.status, ExecStatus::Killed);
                    assert_eq!(guard.0.load(Ordering::SeqCst), 0);
                    release_tx
                        .send(())
                        .expect("pump completion observer was discarded");
                    tokio::time::timeout(Duration::from_secs(2), registry.join_monitors_for_test())
                        .await
                        .expect("late pump did not settle monitor");
                    assert_eq!(guard.0.load(Ordering::SeqCst), 1);
                    if transient_kill_failure {
                        assert_eq!(
                            attempts.load(Ordering::SeqCst),
                            1,
                            "reap retry re-signalled an exited child"
                        );
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy)]
    enum PendingMonitorAction {
        Settle,
        Remove,
        Shutdown,
    }

    #[cfg(target_os = "linux")]
    async fn killed_escaped_output_holder(tty: bool, action: PendingMonitorAction) {
        let registry = ExecRegistry::new();
        let temp = tempfile::tempdir().unwrap();
        let ready = temp.path().join("ready");
        let release = temp.path().join("release");
        let guard = Arc::new(MonitorSettlement::default());
        let request = ExecSpawnRequest::background("escaped output holder")
            .with_argv(vec![
                "/bin/bash".into(), "--noprofile".into(), "--norc".into(), "-c".into(),
                r#"trap '' HUP; /usr/bin/setsid /bin/bash --noprofile --norc -c 'printf "%s\n" "$$" > "$1"; for ((i=0;i<250;i++)); do [ -f "$2" ] && exit 0; /bin/sleep 0.02; done' holder "$1" "$2" & wait"#.into(),
                "parent".into(), ready.to_str().unwrap().into(), release.to_str().unwrap().into(),
            ])
            .with_env_policy(ExecEnvPolicy::Exact)
            .with_tty(tty);
        let result = registry.spawn(request).await.unwrap();
        let id = result.snapshot.meta.process_id.clone();
        registry
            .attach_execution_guard(
                &registry
                    .execution_handle(&result.snapshot.meta)
                    .await
                    .unwrap(),
                guard.clone(),
            )
            .await
            .unwrap();
        let holder = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(contents) = std::fs::read_to_string(&ready) {
                    if let Ok(pid) = contents.trim().parse::<u32>() {
                        break OwnedProcessStat::read(pid).unwrap().expect("live holder");
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("escaped holder handshake timed out");
        assert_eq!(holder.group, holder.pid as i32);
        let mut assertions = tokio::spawn({
            let registry = registry.clone();
            let guard = guard.clone();
            let release = release.clone();
            async move {
                let terminal = tokio::time::timeout(Duration::from_secs(3), registry.kill(&id))
                    .await
                    .expect("terminal publication waited for escaped holder")
                    .unwrap();
                assert_eq!(terminal.status, ExecStatus::Killed);
                assert!(holder
                    .is_same_live_process(OwnedProcessStat::read(holder.pid).unwrap().as_ref()));
                assert_eq!(guard.0.load(Ordering::SeqCst), 0);
                match action {
                    PendingMonitorAction::Settle => {}
                    PendingMonitorAction::Remove => {
                        let removed =
                            tokio::time::timeout(Duration::from_secs(1), registry.remove(&id))
                                .await
                                .expect("remove waited for a reconciling monitor")
                                .unwrap()
                                .expect("terminal record must be removed");
                        assert_eq!(removed.status, terminal.status);
                        assert!(registry.get(&id).await.is_none());
                        tokio::time::timeout(
                            Duration::from_secs(1),
                            registry.join_monitors_for_test(),
                        )
                        .await
                        .expect("monitor did not retire when the last sender disappeared");
                        assert_eq!(guard.0.load(Ordering::SeqCst), 0);
                        return;
                    }
                    PendingMonitorAction::Shutdown => {
                        let summary = registry.cleanup_shutdown(Duration::from_millis(500)).await;
                        assert_eq!(summary.runtime_stopped_count, 1);
                        assert_eq!(summary.runtime_timed_out_count, 0);
                        assert_eq!(summary.removed_count, 1);
                        assert!(registry.get(&id).await.is_none());
                        assert_eq!(guard.0.load(Ordering::SeqCst), 0);
                        return;
                    }
                }
                std::fs::write(release, "exit").unwrap();
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if !holder.is_same_live_process(
                            OwnedProcessStat::read(holder.pid).unwrap().as_ref(),
                        ) {
                            break;
                        }
                        assert_eq!(guard.0.load(Ordering::SeqCst), 0);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    registry.join_monitors_for_test().await;
                })
                .await
                .expect("monitor retained guard after escaped holder exited");
                assert_eq!(guard.0.load(Ordering::SeqCst), 1);
            }
        });
        let outcome = tokio::time::timeout(Duration::from_secs(7), &mut assertions).await;
        if outcome.is_err() {
            assertions.abort();
            let _ = assertions.await;
        }
        std::fs::write(&release, "exit").unwrap();
        registry.cleanup_shutdown(Duration::from_secs(1)).await;
        outcome
            .expect("assertions timed out")
            .expect("assertions failed");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn killed_escaped_pipe_holder_releases_guard_after_exit() {
        killed_escaped_output_holder(false, PendingMonitorAction::Settle).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn killed_escaped_pty_holder_releases_guard_after_exit() {
        killed_escaped_output_holder(true, PendingMonitorAction::Settle).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn remove_reconciling_terminal_monitor_preserves_status() {
        killed_escaped_output_holder(false, PendingMonitorAction::Remove).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shutdown_stops_reconciling_terminal_monitor() {
        killed_escaped_output_holder(false, PendingMonitorAction::Shutdown).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn normal_kill_settles_guard_before_acknowledging() {
        use tokio::sync::oneshot::{self, error::TryRecvError};

        #[derive(Debug)]
        struct CheckResponseOrder {
            response: std::sync::Mutex<oneshot::Receiver<Result<ExecProcessSnapshot, String>>>,
            settled_before_response: std::sync::atomic::AtomicBool,
        }
        impl crate::types::ExecLifecycleGuard for CheckResponseOrder {
            fn settle(&self) {
                self.settled_before_response.store(
                    matches!(
                        self.response.lock().unwrap().try_recv(),
                        Err(TryRecvError::Empty)
                    ),
                    Ordering::SeqCst,
                );
            }
        }

        let registry = ExecRegistry::new();
        let request = ExecSpawnRequest::background("exec /bin/sleep 10");
        let (meta, id) = build_process_meta(&request).unwrap();
        let child = wrap_command(shell_command(&request).unwrap())
            .spawn()
            .unwrap();
        let (control_tx, control_rx) = mpsc::channel(8);
        registry
            .register_new_with_runtime(
                meta.clone(),
                1024,
                ExecProcessRuntime {
                    control_tx: control_tx.clone(),
                    terminal: Arc::new(Notify::new()),
                    stdin_writer: None,
                },
                false,
            )
            .await
            .unwrap();
        let (response, receiver) = oneshot::channel();
        let guard = Arc::new(CheckResponseOrder {
            response: std::sync::Mutex::new(receiver),
            settled_before_response: std::sync::atomic::AtomicBool::new(false),
        });
        registry
            .attach_execution_guard(
                &registry.execution_handle(&meta).await.unwrap(),
                guard.clone(),
            )
            .await
            .unwrap();
        registry.mark_started(&id).await.unwrap();
        control_tx
            .send(ExecProcessCommand::Kill {
                response,
            })
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(3),
            monitor_process(
                registry.clone(),
                id,
                Arc::new(Mutex::new(RuntimeChild::Tokio(child))),
                control_rx,
                control_tx.downgrade(),
                None,
                None,
                None,
                None,
                None,
                AbortOnDropTask(tokio::spawn(async {})),
                AbortOnDropTask(tokio::spawn(async {})),
            ),
        )
        .await
        .expect("quiescent monitor did not return");
        assert!(
            guard.settled_before_response.load(Ordering::SeqCst),
            "kill was acknowledged before the guard settled"
        );
        assert_eq!(
            guard
                .response
                .lock()
                .unwrap()
                .try_recv()
                .unwrap()
                .unwrap()
                .status,
            ExecStatus::Killed
        );
    }

    #[test]
    fn pending_owner_warning_backoff_doubles_and_caps() {
        let mut interval = INITIAL_OWNER_WARNING_INTERVAL;
        for seconds in [5, 10, 20, 40, 80, 160, 300, 300] {
            assert_eq!(interval, Duration::from_secs(seconds));
            interval = next_owner_warning_interval(interval);
        }
    }

    #[cfg(target_os = "linux")]
    async fn inherited_output_monitor_settles(tty: bool, interrupt: bool, escaped: bool) {
        let registry = ExecRegistry::new();
        let temp = tempfile::tempdir().unwrap();
        let ready = temp.path().join("ready");
        let release = temp.path().join("release");
        let guard = Arc::new(MonitorSettlement::default());
        let mut request = ExecSpawnRequest::background("owned inherited output")
            .with_argv(vec![
                "/bin/bash".into(), "--noprofile".into(), "--norc".into(), "-c".into(),
                format!("trap '' HUP; {} /bin/sleep 30 & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > \"$1\"; for ((attempt=0; attempt<500; attempt++)); do if [ -f \"$2\" ]; then exit 7; fi; /bin/sleep 0.02; done; kill -KILL \"$child\"; exit 8", if escaped { "/usr/bin/setsid" } else { "" }),
                "owned-monitor-test".into(), ready.to_str().unwrap().into(), release.to_str().unwrap().into(),
            ])
            .with_tty(tty)
            .with_env_policy(ExecEnvPolicy::Exact)
            .with_output_drain_timeout(Duration::from_millis(100));
        request.execution_guard = Some(guard.clone());
        let owned = Arc::new(Mutex::new(Vec::<OwnedProcessStat>::new()));
        let task_owned = owned.clone();
        let task_registry = registry.clone();
        let task_guard = guard.clone();
        let mut assertions = tokio::spawn(async move {
            let result = task_registry.spawn(request).await.unwrap();
            let id = result.snapshot.meta.process_id;
            let pids = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let contents = std::fs::read_to_string(&ready).unwrap_or_default();
                    if contents.ends_with('\n') {
                        break contents
                            .split_whitespace()
                            .map(|pid| pid.parse::<u32>().unwrap())
                            .collect::<Vec<_>>();
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("owned process handshake timed out");
            assert_eq!(pids.len(), 2);
            let captured = pids
                .iter()
                .map(|&pid| {
                    OwnedProcessStat::read(pid)
                        .unwrap()
                        .expect("live owned process")
                })
                .collect::<Vec<_>>();
            *task_owned.lock().await = captured.clone();
            assert_eq!(captured[1].parent, captured[0].pid);
            if escaped {
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if OwnedProcessStat::read(captured[1].pid)
                            .unwrap()
                            .is_some_and(|stat| {
                                stat.group == i32::try_from(stat.pid).expect("Linux PID fits pid_t")
                            })
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("escaped child session handshake timed out");
            } else {
                assert_eq!(captured[1].group, captured[0].group);
            }
            assert!(captured
                .iter()
                .all(|identity| identity.is_same_live_process(Some(identity))));
            assert_eq!(
                task_guard.0.load(Ordering::SeqCst),
                0,
                "live command must retain its guard"
            );
            if interrupt {
                assert_eq!(
                    unsafe { libc::kill(captured[0].pid as i32, libc::SIGKILL) },
                    0
                );
            } else {
                std::fs::write(&release, "exit").unwrap();
            }
            let terminal = tokio::time::timeout(Duration::from_secs(5), task_registry.wait(&id))
                .await
                .expect("terminal wait timed out")
                .unwrap();
            if tty {
                assert_eq!(
                    terminal.status,
                    ExecStatus::Exited {
                        exit_code: Some(7)
                    }
                );
            } else {
                assert_eq!(
                    terminal.status,
                    pump_drain_timeout_status(Duration::from_millis(100))
                );
            }
            if escaped {
                assert!(
                    captured[1].is_same_live_process(
                        OwnedProcessStat::read(captured[1].pid).unwrap().as_ref()
                    ),
                    "escaped output holder must still be live"
                );
                assert_eq!(
                    task_guard.0.load(Ordering::SeqCst),
                    0,
                    "live inherited output must retain guard"
                );
                task_registry.remove_record_for_test(&id).await;
                tokio::time::timeout(
                    Duration::from_secs(5),
                    task_registry.join_monitors_for_test(),
                )
                .await
                .expect("monitor join timed out");
                assert_eq!(
                    task_guard.0.load(Ordering::SeqCst),
                    0,
                    "retiring a pending monitor must not settle its guard"
                );
                return;
            }
            tokio::time::timeout(
                Duration::from_secs(5),
                task_registry.join_monitors_for_test(),
            )
            .await
            .expect("monitor join timed out");
            assert_eq!(
                task_guard.0.load(Ordering::SeqCst),
                1,
                "terminal monitor retained guard after incomplete output capture"
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if captured.iter().all(|identity| {
                        !identity.is_same_live_process(
                            OwnedProcessStat::read(identity.pid).unwrap().as_ref(),
                        )
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("owned descendants survived monitor settlement");
        });
        let outcome = tokio::time::timeout(Duration::from_secs(15), &mut assertions).await;
        if outcome.is_err() {
            assertions.abort();
            let _ = assertions.await;
        }
        let cleanup = tokio::time::timeout(
            Duration::from_secs(5),
            registry.cleanup_shutdown(Duration::from_secs(4)),
        )
        .await;
        for identity in owned.lock().await.iter() {
            if identity.is_same_live_process(OwnedProcessStat::read(identity.pid).unwrap().as_ref())
            {
                unsafe {
                    libc::kill(identity.pid as i32, libc::SIGKILL);
                }
            }
        }
        assert!(cleanup.is_ok(), "private registry cleanup timed out");
        outcome
            .expect("monitor assertions timed out")
            .expect("monitor assertions failed");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn terminal_pipe_inherited_output_settles_monitor_guard() {
        inherited_output_monitor_settles(false, false, false).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn terminal_pty_inherited_output_settles_monitor_guard() {
        inherited_output_monitor_settles(true, false, false).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn interrupted_pipe_inherited_output_settles_monitor_guard() {
        inherited_output_monitor_settles(false, true, false).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn escaped_inherited_output_retains_monitor_guard() {
        inherited_output_monitor_settles(false, false, true).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn tty_kill_terminates_background_descendants() {
        let registry = ExecRegistry::new();
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("owned-pids");
        // A regular file in a private directory is a handshake, not a global
        // process search. Exact env and noninteractive bash avoid user startup files.
        // Finite sleeps also bound failure cleanup without signalling arbitrary PIDs.
        let request = ExecSpawnRequest::background("owned PTY descendants")
            .with_argv(vec![
                "/bin/bash".into(), "--noprofile".into(), "--norc".into(), "-c".into(),
                "/bin/sleep 30 & first=$!; /bin/sleep 30 & second=$!; printf '%s %s %s\\n' \"$$\" \"$first\" \"$second\" > \"$1\"; wait".into(),
                "owned-pty-test".into(), pid_file.to_str().unwrap().into(),
            ])
            .with_tty(true)
            .with_env_policy(ExecEnvPolicy::Exact);
        let owned = Arc::new(Mutex::new(Vec::<OwnedProcessStat>::new()));
        let task_registry = registry.clone();
        let task_owned = owned.clone();
        // Assertions run in a child task so panic/error/timeout cannot skip the
        // outer task's registry cleanup. No cleanup action precedes the kill oracle.
        let mut assertions = tokio::spawn(async move {
            let result = task_registry.spawn(request).await.unwrap();
            let process_id = result.snapshot.meta.process_id;
            let pids = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let contents = std::fs::read_to_string(&pid_file).unwrap_or_default();
                    if contents.ends_with('\n') {
                        let pids = contents
                            .split_whitespace()
                            .map(|pid| pid.parse::<u32>().unwrap())
                            .collect::<Vec<_>>();
                        assert_eq!(pids.len(), 3, "incomplete owned PID handshake");
                        break pids;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("owned PID handshake timed out");
            let shell = OwnedProcessStat::read(pids[0]).unwrap().expect("live bash");
            assert_eq!(shell.group, shell.session, "PTY group/session leader");
            let leader = OwnedProcessStat::read(
                u32::try_from(shell.group).expect("live PTY group must be nonnegative"),
            )
            .unwrap()
            .expect("live PTY leader");
            let leader_pid = i32::try_from(leader.pid).expect("Linux PID fits pid_t");
            assert_eq!(leader_pid, leader.group);
            assert_eq!(leader_pid, leader.session);
            if leader.pid != shell.pid {
                assert_eq!(shell.parent, leader.pid, "bash must belong to PTY leader");
            }
            let mut captured = vec![shell.clone()];
            for &pid in &pids[1..] {
                let child = OwnedProcessStat::read(pid)
                    .unwrap()
                    .expect("live background child");
                assert_eq!(child.parent, shell.pid, "background child parent");
                assert_eq!(child.group, shell.group, "background child group");
                assert_eq!(child.session, shell.session, "background child session");
                assert!(!captured.iter().any(|known| known.pid == child.pid));
                captured.push(child);
            }
            if leader.pid != shell.pid {
                captured.push(leader);
            }
            assert!(captured.len() >= 3, "must capture bash and both children");
            for identity in &captured {
                assert!(
                    identity.is_same_live_process(
                        OwnedProcessStat::read(identity.pid).unwrap().as_ref()
                    ),
                    "owned process must actually be live before kill: {identity:?}"
                );
            }
            *task_owned.lock().await = captured.clone();
            let snapshot =
                tokio::time::timeout(Duration::from_secs(5), task_registry.kill(&process_id))
                    .await
                    .expect("registry kill timed out")
                    .unwrap();
            assert_eq!(snapshot.status, ExecStatus::Killed);

            for _ in 0..40 {
                let survivors = captured
                    .iter()
                    .filter(|identity| {
                        identity.is_same_live_process(
                            OwnedProcessStat::read(identity.pid).unwrap().as_ref(),
                        )
                    })
                    .collect::<Vec<_>>();
                if survivors.is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let survivors = captured
                .iter()
                .filter(|identity| {
                    identity.is_same_live_process(
                        OwnedProcessStat::read(identity.pid).unwrap().as_ref(),
                    )
                })
                .collect::<Vec<_>>();
            assert!(
                survivors.is_empty(),
                "PTY descendants survived registry kill: {survivors:?}"
            );
        });
        let outcome = tokio::time::timeout(Duration::from_secs(15), &mut assertions).await;
        if outcome.is_err() {
            assertions.abort();
            let _ = assertions.await;
        }
        // Retry only this private registry's cleanup on failure, never global PIDs.
        let cleanup = tokio::time::timeout(
            Duration::from_secs(5),
            registry.cleanup_shutdown(Duration::from_secs(4)),
        )
        .await;
        let joined =
            tokio::time::timeout(Duration::from_secs(5), registry.join_monitors_for_test()).await;
        // Even if kill regresses, the owned finite-lived children cannot leak
        // indefinitely. This does not turn a failed kill oracle into success.
        let captured = owned.lock().await;
        let cleanup_gone = tokio::time::timeout(Duration::from_secs(35), async {
            loop {
                let live = captured.iter().any(|identity| {
                    identity.is_same_live_process(
                        OwnedProcessStat::read(identity.pid).unwrap().as_ref(),
                    )
                });
                if !live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(cleanup.is_ok(), "owned registry cleanup timed out");
        assert!(joined.is_ok(), "owned monitor cleanup timed out");
        assert!(cleanup_gone.is_ok(), "owned subprocess cleanup timed out");
        outcome
            .expect("PTY assertions timed out")
            .expect("PTY assertions failed");
    }

    #[cfg(unix)]
    fn process_exists(process_id: u32) -> bool {
        unsafe { libc::kill(process_id as i32, 0) == 0 }
    }

    #[cfg(windows)]
    fn process_exists(process_id: u32) -> bool {
        std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "if (Get-Process -Id {process_id} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"
                ),
            ])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_monitor_attach_preserves_tty_timeout_and_single_process() {
        for tty in [false, true] {
            let registry = ExecRegistry::new();
            let mut request = ExecSpawnRequest::foreground("printf once; sleep 30")
                .with_tty(tty)
                .with_timeout(Duration::from_millis(200));
            request.return_after_monitor_attach = true;
            let result = tokio::time::timeout(Duration::from_secs(2), registry.spawn(request))
                .await
                .unwrap()
                .unwrap();
            let id = result.snapshot.meta.process_id;
            assert_eq!(result.snapshot.meta.mode, ExecMode::Foreground);
            assert_eq!(result.snapshot.meta.tty, tty);
            registry.detach_foreground(&id).await.unwrap();
            let terminal = tokio::time::timeout(Duration::from_secs(5), registry.wait(&id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(terminal.status, ExecStatus::TimedOut);
            let all = registry.list(ExecProcessFilter::default()).await;
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].meta.process_id, id);
            let text = registry
                .read(&id, 0, None)
                .await
                .chunks
                .into_iter()
                .map(|chunk| chunk.text)
                .collect::<String>();
            assert_eq!(text.matches("once").count(), 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detached_foreground_abort_still_kills_original_process() {
        let registry = ExecRegistry::new();
        let abort = Arc::new(AtomicBool::new(false));
        let mut request = ExecSpawnRequest::foreground("sleep 30").with_abort_flag(abort.clone());
        request.return_after_monitor_attach = true;
        let result = registry.spawn(request).await.unwrap();
        let id = result.snapshot.meta.process_id;
        registry.detach_foreground(&id).await.unwrap();
        abort.store(true, Ordering::Relaxed);
        let terminal = tokio::time::timeout(Duration::from_secs(5), registry.wait(&id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.status, ExecStatus::Killed);
    }

    fn bound_to(folder: &std::path::Path) -> ExecSpawnRequest {
        std::fs::create_dir(folder).unwrap();
        let command = if cfg!(windows) {
            "Start-Sleep 30"
        } else {
            "sleep 30"
        };
        ExecSpawnRequest::background(shell_script(command)).bound_to(folder)
    }

    async fn start(registry: &ExecRegistry, request: ExecSpawnRequest) -> ExecProcessId {
        let started = registry.spawn(request).await.unwrap();
        looks(2).await;
        started.snapshot.meta.process_id
    }

    /// Waits until the monitor has looked for the folder so often.
    async fn looks(number: u32) {
        tokio::time::sleep(ABORT_POLL_INTERVAL * FOLDER_POLL * number).await;
    }

    async fn assert_ends(registry: &ExecRegistry, id: &ExecProcessId) {
        let ended = tokio::time::timeout(Duration::from_secs(10), registry.wait(id)).await;
        let ended = ended.expect("the command goes on without its folder");
        assert_eq!(ended.unwrap().status, ExecStatus::Killed);
    }

    #[tokio::test]
    async fn a_command_ends_with_the_folder_it_is_bound_to() {
        let registry = ExecRegistry::new();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("worktree");
        let id = start(&registry, bound_to(&folder)).await;

        let elsewhere = dir.path().join("elsewhere");
        for _ in 0..2 {
            std::fs::rename(&folder, &elsewhere).unwrap();
            looks(3).await;
            std::fs::rename(&elsewhere, &folder).unwrap();
            looks(3).await;
        }
        assert_eq!(registry.get(&id).await.unwrap().status, ExecStatus::Running);

        std::fs::remove_dir(&folder).unwrap();
        assert_ends(&registry, &id).await;
        assert!(!folder.exists());
    }

    /// Commands like `mkdir -p` make it again.
    #[cfg(unix)]
    #[tokio::test]
    async fn another_folder_at_the_same_path_does_not_keep_a_command() {
        let registry = ExecRegistry::new();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("worktree");
        let id = start(&registry, bound_to(&folder).with_cwd(&folder)).await;
        std::fs::remove_dir(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert_ends(&registry, &id).await;
    }

    #[tokio::test]
    async fn foreground_success_captures_stdout() {
        let registry = ExecRegistry::new();
        let command = if cfg!(windows) {
            "[Console]::Out.Write('hello')"
        } else {
            "printf hello"
        };
        let result = registry
            .spawn(ExecSpawnRequest::foreground(shell_script(command)))
            .await
            .unwrap();

        assert_eq!(
            result.snapshot.status,
            ExecStatus::Exited {
                exit_code: Some(0)
            }
        );
        let read = registry
            .read(&result.snapshot.meta.process_id, 0, None)
            .await;
        assert_eq!(read.chunks.len(), 1);
        assert_eq!(read.chunks[0].stream, ExecOutputStream::Stdout);
        assert_eq!(read.chunks[0].text, "hello");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn argv_exec_preserves_spaces_and_quotes_without_shell() {
        let registry = ExecRegistry::new();
        let script = "printf '%s\\n' \"$#\" \"$1\" \"$2\" \"$3\"";
        let result = registry
            .spawn(ExecSpawnRequest::argv(
                ExecMode::Foreground,
                vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    script.to_string(),
                    "argv-test".to_string(),
                    "space value".to_string(),
                    "single'quote".to_string(),
                    "double\"quote".to_string(),
                ],
            ))
            .await
            .unwrap();

        let read = registry
            .read(&result.snapshot.meta.process_id, 0, None)
            .await;
        let output = read
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<String>();

        assert_eq!(output, "3\nspace value\nsingle'quote\ndouble\"quote\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scrubbed_pipe_and_pty_envs_exclude_parent_values_and_keep_request_defaults() {
        let _secret = ParentEnvGuard::set("SECRET_TEST_API_KEY", "secret-value");
        let _unrelated = ParentEnvGuard::set("TOTALLY_RANDOM_VAR", "random-value");
        let expected_path = std::env::var("PATH").unwrap();
        let expected_home = std::env::var("HOME").unwrap();

        for tty in [false, true] {
            let output = spawn_and_read_all(
                ExecSpawnRequest::foreground("env")
                    .with_tty(tty)
                    .with_env("FOO", "bar"),
            )
            .await;

            assert!(!output.contains("SECRET_TEST_API_KEY="), "{output}");
            assert!(!output.contains("TOTALLY_RANDOM_VAR="), "{output}");
            assert!(output.contains("FOO=bar"), "{output}");
            assert!(output.contains("NO_COLOR=1"), "{output}");
            assert!(output.contains("TERM=dumb"), "{output}");
            assert!(output.contains("LANG=C.UTF-8"), "{output}");
            assert!(output.contains("REFACT_EXEC=1"), "{output}");
            assert!(
                output.contains(&format!("PATH={expected_path}")),
                "{output}"
            );
            assert!(
                output.contains(&format!("HOME={expected_home}")),
                "{output}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scrubbed_passthrough_glob_keeps_non_secrets_only() {
        let _visible = ParentEnvGuard::set("REFACT_TEST_PASSTHROUGH_VISIBLE", "visible-value");
        let _secret = ParentEnvGuard::set("REFACT_TEST_PASSTHROUGH_API_KEY", "secret-value");
        let output = spawn_and_read_all(ExecSpawnRequest::foreground("env").with_env_policy(
            ExecEnvPolicy::Scrubbed {
                passthrough: vec!["REFACT_TEST_PASSTHROUGH_*".to_string()],
            },
        ))
        .await;

        assert!(
            output.contains("REFACT_TEST_PASSTHROUGH_VISIBLE=visible-value"),
            "{output}"
        );
        assert!(
            !output.contains("REFACT_TEST_PASSTHROUGH_API_KEY="),
            "{output}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn request_env_can_explicitly_supply_secret_name() {
        let output = spawn_and_read_all(
            ExecSpawnRequest::foreground("env")
                .with_env("REFACT_TEST_REQUEST_API_KEY", "request-value"),
        )
        .await;

        assert!(
            output.contains("REFACT_TEST_REQUEST_API_KEY=request-value"),
            "{output}"
        );
    }

    #[tokio::test]
    async fn foreground_captures_stderr() {
        let registry = ExecRegistry::new();
        let command = if cfg!(windows) {
            "[Console]::Error.Write('warn')"
        } else {
            "printf warn >&2"
        };
        let result = registry
            .spawn(ExecSpawnRequest::foreground(shell_script(command)))
            .await
            .unwrap();

        assert_eq!(
            result.snapshot.status,
            ExecStatus::Exited {
                exit_code: Some(0)
            }
        );
        let read = registry
            .read(&result.snapshot.meta.process_id, 0, None)
            .await;
        assert_eq!(read.chunks.len(), 1);
        assert_eq!(read.chunks[0].stream, ExecOutputStream::Stderr);
        assert_eq!(read.chunks[0].text, "warn");
    }

    #[tokio::test]
    async fn foreground_reports_non_zero_exit_code() {
        let registry = ExecRegistry::new();
        let command = if cfg!(windows) { "exit 7" } else { "exit 7" };
        let result = registry
            .spawn(ExecSpawnRequest::foreground(shell_script(command)))
            .await
            .unwrap();

        assert_eq!(
            result.snapshot.status,
            ExecStatus::Exited {
                exit_code: Some(7)
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_eacces_without_sandbox_is_a_normal_process_exit() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let program = temp.path().join("not-executable");
        std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o600)).unwrap();
        let result = ExecRegistry::new()
            .spawn(
                ExecSpawnRequest::foreground("run non-executable")
                    .with_argv(vec![program.to_string_lossy().into_owned()]),
            )
            .await;

        match result {
            Ok(result) => assert!(
                matches!(result.snapshot.status, ExecStatus::Exited { .. }),
                "ordinary permission failure must not be reported as a sandbox failure: {:?}",
                result.snapshot.status
            ),
            Err(error) => {
                assert!(error.contains("Permission denied"), "{error}");
                assert!(!error.contains("sandbox"), "{error}");
            }
        }
    }

    #[tokio::test]
    async fn timeout_kills_and_keeps_partial_output() {
        let registry = ExecRegistry::new();
        let command = if cfg!(windows) {
            "[Console]::Out.WriteLine('start'); Start-Sleep -Seconds 5"
        } else {
            "printf start; sleep 5"
        };
        let timeout = if cfg!(windows) {
            Duration::from_secs(4)
        } else {
            Duration::from_millis(200)
        };
        let result = registry
            .spawn(ExecSpawnRequest::foreground(shell_script(command)).with_timeout(timeout))
            .await
            .unwrap();

        assert_eq!(result.snapshot.status, ExecStatus::TimedOut);
        let read = registry
            .read(&result.snapshot.meta.process_id, 0, None)
            .await;
        if cfg!(windows) {
            assert!(
                read.chunks.is_empty()
                    || read.chunks.iter().any(|chunk| chunk.text.contains("start"))
            );
        } else {
            assert!(read.chunks.iter().any(|chunk| chunk.text.contains("start")));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_fails_promptly_when_descendant_keeps_pipe_open() {
        let registry = ExecRegistry::new();
        let temp = tempfile::tempdir().unwrap();
        let child = InheritedPipeChildGuard {
            pid_file: temp.path().join("child.pid"),
        };
        let pid_file = &child.pid_file;
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            registry.spawn(ExecSpawnRequest::foreground(inherited_pipe_command(
                &pid_file,
            ))),
        )
        .await
        .expect("foreground spawn must not hang when descendant holds pipe open")
        .unwrap();

        assert!(started.elapsed() < Duration::from_secs(3));
        kill_and_wait_inherited_child(pid_file).await;
        match &result.snapshot.status {
            ExecStatus::Failed {
                message,
            } => {
                assert!(message.contains("output drain timed out"));
                assert!(message.contains("stdout/stderr"));
            }
            status => panic!("expected drain timeout failure, got {status:?}"),
        }
        let read = registry
            .read(&result.snapshot.meta.process_id, 0, None)
            .await;
        assert!(read
            .chunks
            .iter()
            .any(|chunk| chunk.text.contains("parent-done")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_fails_when_descendant_keeps_pipe_open() {
        let registry = ExecRegistry::new();
        let temp = tempfile::tempdir().unwrap();
        let child = InheritedPipeChildGuard {
            pid_file: temp.path().join("child.pid"),
        };
        let pid_file = &child.pid_file;
        let result = registry
            .spawn(ExecSpawnRequest::background(inherited_pipe_command(
                &pid_file,
            )))
            .await
            .unwrap();
        assert_eq!(result.snapshot.status, ExecStatus::Running);

        let snapshot = tokio::time::timeout(
            Duration::from_secs(5),
            registry.wait(&result.snapshot.meta.process_id),
        )
        .await
        .expect("background process must become terminal when descendant holds pipe open")
        .unwrap();

        kill_and_wait_inherited_child(pid_file).await;
        match &snapshot.status {
            ExecStatus::Failed {
                message,
            } => {
                assert!(message.contains("output drain timed out"));
                assert!(message.contains("stdout/stderr"));
            }
            status => panic!("expected drain timeout failure, got {status:?}"),
        }
        let listed = registry
            .list(ExecProcessFilter {
                status: Some(ExecStatusKind::Running),
                ..ExecProcessFilter::default()
            })
            .await;
        assert!(listed.is_empty());
    }

    #[tokio::test]
    async fn abort_flag_kills_and_keeps_partial_output() {
        let registry = ExecRegistry::new();
        let abort_flag = Arc::new(AtomicBool::new(false));
        let command = if cfg!(windows) {
            "[Console]::Out.WriteLine('start'); Start-Sleep -Seconds 5"
        } else {
            "printf start; sleep 5"
        };
        let request = ExecSpawnRequest::foreground(shell_script(command))
            .with_abort_flag(abort_flag.clone())
            .with_timeout(Duration::from_secs(10));
        let abort_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            abort_flag.store(true, Ordering::Relaxed);
        });
        let result = registry.spawn(request).await.unwrap();
        abort_task.await.unwrap();

        assert_eq!(result.snapshot.status, ExecStatus::Killed);
        let read = registry
            .read(&result.snapshot.meta.process_id, 0, None)
            .await;
        if cfg!(windows) {
            assert!(
                read.chunks.is_empty()
                    || read.chunks.iter().any(|chunk| chunk.text.contains("start"))
            );
        } else {
            assert!(read.chunks.iter().any(|chunk| chunk.text.contains("start")));
        }
    }

    #[tokio::test]
    async fn large_output_is_bounded() {
        let registry = ExecRegistry::new();
        let command = if cfg!(windows) {
            "[Console]::Out.Write(('x' * 4096))"
        } else {
            "chunk=x; i=0; while [ $i -lt 12 ]; do chunk=\"$chunk$chunk\"; i=$((i + 1)); done; printf '%s' \"$chunk\""
        };
        let result = registry
            .spawn(ExecSpawnRequest::foreground(shell_script(command)).with_transcript_limit(1024))
            .await
            .unwrap();

        assert_eq!(
            result.snapshot.status,
            ExecStatus::Exited {
                exit_code: Some(0)
            }
        );
        let read = registry
            .read(&result.snapshot.meta.process_id, 0, None)
            .await;
        assert!(read.current_bytes <= 1024);
        assert!(read.is_truncated);
    }

    #[tokio::test]
    async fn background_can_be_listed_read_and_killed() {
        let registry = ExecRegistry::new();
        let command = if cfg!(windows) {
            "[Console]::Out.WriteLine('ready'); Start-Sleep -Seconds 5"
        } else {
            "printf ready; sleep 5"
        };
        let result = registry
            .spawn(ExecSpawnRequest::background(shell_script(command)))
            .await
            .unwrap();
        assert_eq!(result.snapshot.status, ExecStatus::Running);

        let listed = registry
            .list(ExecProcessFilter {
                status: Some(ExecStatusKind::Running),
                ..ExecProcessFilter::default()
            })
            .await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].meta.process_id, result.snapshot.meta.process_id);

        wait_for_registry_output(&registry, &result.snapshot.meta.process_id, "ready").await;

        let killed = registry
            .kill(&result.snapshot.meta.process_id)
            .await
            .unwrap();
        assert_eq!(killed.status, ExecStatus::Killed);
        let waited = registry
            .wait(&result.snapshot.meta.process_id)
            .await
            .unwrap();
        assert_eq!(waited.status, ExecStatus::Killed);
    }

    #[tokio::test]
    async fn closed_channel_does_not_spin() {
        let registry = ExecRegistry::new();
        let command = if cfg!(windows) {
            "[Console]::Out.WriteLine('ready'); Start-Sleep -Seconds 30"
        } else {
            "printf ready; sleep 30"
        };
        let result = registry
            .spawn(ExecSpawnRequest::background(shell_script(command)))
            .await
            .unwrap();
        let process_id = result.snapshot.meta.process_id.clone();
        let mut completion = registry.subscribe_completion();
        let (replacement_tx, mut replacement_rx) = mpsc::channel(1);
        registry
            .attach_runtime(
                &process_id,
                ExecProcessRuntime {
                    control_tx: replacement_tx,
                    terminal: Arc::new(Notify::new()),
                    stdin_writer: None,
                },
            )
            .await
            .unwrap();

        let joined =
            tokio::time::timeout(Duration::from_secs(10), registry.join_monitors_for_test())
                .await
                .expect("monitor should finish after control channel closes");
        assert_eq!(joined, 1);
        let snapshot = registry.get(&process_id).await.unwrap();
        assert_eq!(snapshot.meta, result.snapshot.meta);
        assert_eq!(snapshot.status, ExecStatus::Running);
        assert!(matches!(
            replacement_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            completion.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        drop(replacement_rx);
        registry.remove_record_for_test(&process_id).await;
    }

    async fn assert_instant_chat_owned_process_broadcast_order(tty: bool) {
        let registry = ExecRegistry::new();
        let mut lifecycle = registry.subscribe_lifecycle();
        let command = if cfg!(windows) { "exit 0" } else { "true" };
        let result = registry
            .spawn(
                ExecSpawnRequest::background(shell_script(command))
                    .with_tty(tty)
                    .with_owner(crate::types::ExecOwnerMeta {
                        chat_id: Some("chat-spawn-order".to_string()),
                        ..crate::types::ExecOwnerMeta::default()
                    })
                    .with_chat_spawn_notification(),
            )
            .await
            .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(1), lifecycle.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(1), lifecycle.recv())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            [first, second],
            [
                crate::registry::ProcessLifecycleEvent::Spawn,
                crate::registry::ProcessLifecycleEvent::Completion,
            ]
        );
        registry
            .wait(&result.snapshot.meta.process_id)
            .await
            .unwrap();
    }

    #[cfg(unix)]
    async fn assert_output_beyond_spill_threshold_is_drained_and_spilled(tty: bool) {
        const OUTPUT_BYTES: usize = 1024 * 1024;
        let registry = ExecRegistry::new();
        let result = registry
            .spawn(
                ExecSpawnRequest::background(format!(
                    "sleep 0.5; yes 0123456789abcdef | head -c {OUTPUT_BYTES}"
                ))
                .with_tty(tty)
                .with_owner(crate::types::ExecOwnerMeta {
                    chat_id: Some("chat-large-output".to_string()),
                    ..crate::types::ExecOwnerMeta::default()
                }),
            )
            .await
            .unwrap();
        let process_id = result.snapshot.meta.process_id;
        let temp = tempfile::tempdir().unwrap();
        let target = crate::spill::SpillTarget::with_root(
            temp.path().to_path_buf(),
            "chat-large-output",
            &process_id,
        );
        registry
            .set_spill_target_for_test(&process_id, target.clone())
            .await
            .unwrap();

        let snapshot = tokio::time::timeout(Duration::from_secs(20), registry.wait(&process_id))
            .await
            .unwrap_or_else(|_| panic!("process with large output must exit (tty={tty})"))
            .unwrap();

        assert_eq!(
            snapshot.status,
            ExecStatus::Exited {
                exit_code: Some(0)
            },
            "tty={tty}"
        );
        let read = registry.read(&process_id, 0, None).await;
        assert!(
            read.total_bytes_appended >= OUTPUT_BYTES,
            "tty={tty}: appended {} bytes",
            read.total_bytes_appended
        );
        assert_eq!(
            read.disk_log_path.as_ref(),
            Some(&target.path()),
            "tty={tty}"
        );
        let spilled = std::fs::metadata(target.path()).unwrap().len() as usize;
        assert_eq!(spilled, read.total_bytes_appended, "tty={tty}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_output_beyond_spill_threshold_is_drained_and_spilled() {
        assert_output_beyond_spill_threshold_is_drained_and_spilled(true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_output_beyond_spill_threshold_is_drained_and_spilled() {
        assert_output_beyond_spill_threshold_is_drained_and_spilled(false).await;
    }

    #[tokio::test]
    async fn instant_pipe_process_broadcasts_spawn_before_completion() {
        assert_instant_chat_owned_process_broadcast_order(false).await;
    }

    #[tokio::test]
    async fn remove_kills_active_process() {
        let registry = ExecRegistry::new();
        let command = if cfg!(windows) {
            "[Console]::Out.WriteLine($PID); Start-Sleep -Seconds 30"
        } else {
            "printf \"%s\\n\" $$; sleep 30"
        };
        let result = registry
            .spawn(ExecSpawnRequest::background(shell_script(command)))
            .await
            .unwrap();
        let process_id = result.snapshot.meta.process_id.clone();
        let child_id = loop {
            let read = registry.read(&process_id, 0, None).await;
            if let Some(id) = read.chunks.iter().find_map(|chunk| {
                chunk
                    .text
                    .lines()
                    .find_map(|line| line.trim().parse::<u32>().ok())
            }) {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        let removed = registry.remove(&process_id).await.unwrap().unwrap();

        assert_eq!(removed.status, ExecStatus::Killed);
        assert!(registry.get(&process_id).await.is_none());
        assert_process_missing(child_id).await;
    }

    #[tokio::test]
    async fn service_ids_include_workspace_scope() {
        let registry = ExecRegistry::new();
        let first_workspace = tempfile::tempdir().unwrap();
        let second_workspace = tempfile::tempdir().unwrap();
        let command = if cfg!(windows) {
            "[Console]::Out.Write('svc'); Start-Sleep -Seconds 5"
        } else {
            "printf svc; sleep 5"
        };
        let owner_a = crate::types::ExecOwnerMeta {
            chat_id: Some("chat".to_string()),
            tool_call_id: Some("tool-a".to_string()),
            service_name: Some("api".to_string()),
            workspace: Some(first_workspace.path().to_path_buf()),
        };
        let owner_b = crate::types::ExecOwnerMeta {
            chat_id: Some("chat".to_string()),
            tool_call_id: Some("tool-b".to_string()),
            service_name: Some("api".to_string()),
            workspace: Some(second_workspace.path().to_path_buf()),
        };

        let first = registry
            .spawn(
                ExecSpawnRequest::service(shell_script(command))
                    .with_owner(owner_a.clone())
                    .with_startup_wait(Duration::from_millis(50)),
            )
            .await
            .unwrap();
        let second = registry
            .spawn(
                ExecSpawnRequest::service(shell_script(command))
                    .with_owner(owner_b.clone())
                    .with_startup_wait(Duration::from_millis(50)),
            )
            .await
            .unwrap();

        assert_ne!(
            first.snapshot.meta.process_id,
            second.snapshot.meta.process_id
        );
        assert_eq!(first.snapshot.status, ExecStatus::Running);
        assert_eq!(second.snapshot.status, ExecStatus::Running);
        assert_eq!(
            registry
                .find_service(
                    crate::types::ExecServiceLookup::new("api")
                        .with_chat_id("chat")
                        .with_workspace(first_workspace.path().to_path_buf()),
                )
                .await
                .unwrap()
                .meta
                .process_id,
            first.snapshot.meta.process_id
        );
        assert_eq!(
            registry
                .find_service(
                    crate::types::ExecServiceLookup::new("api")
                        .with_chat_id("chat")
                        .with_workspace(second_workspace.path().to_path_buf()),
                )
                .await
                .unwrap()
                .meta
                .process_id,
            second.snapshot.meta.process_id
        );

        registry
            .kill(&first.snapshot.meta.process_id)
            .await
            .unwrap();
        registry
            .kill(&second.snapshot.meta.process_id)
            .await
            .unwrap();
    }
}
