use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex, Notify};
use tokio::task::JoinSet;

use crate::transcript::{
    ExecRawOutput, ExecRawRead, ExecReplay, ExecTranscript, DEFAULT_SPILL_THRESHOLD_BYTES,
};
use crate::spill::SpillTarget;
use crate::types::{
    current_timestamp_ms, ExecMode, ExecOutputChunk, ExecOutputStream, ExecProcessFilter,
    ExecProcessId, ExecProcessMeta, ExecProcessSnapshot, ExecReadResult, ExecServiceLookup,
    ExecStatus, ExecWriteStdinResult, PushMode,
};

// Tests used to shorten this to 200ms on non-Windows, which turned a kill budget into a
// measurement of the machine: removing two processes exceeded it on a loaded macOS runner and
// failed the release. Windows tests already opted back out to 5s. No test asserts the duration,
// only that the path is reached, so one value everywhere costs ~10s of suite time and removes the
// flake.
const REMOVE_KILL_TIMEOUT: Duration = Duration::from_secs(5);
const PROCESS_COMPLETION_CHANNEL_CAPACITY: usize = 256;
const PROCESS_OUTPUT_CHANNEL_CAPACITY: usize = 4096;
const STDIN_OUTPUT_QUIET_PERIOD: Duration = Duration::from_millis(100);
const MAX_CHAT_CLEANUP_TARGETS: usize = 256;
#[cfg(not(test))]
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_millis(50);

pub type ProcessCompletionTx = broadcast::Sender<ProcessCompletionEvent>;
pub type ProcessSpawnTx = broadcast::Sender<ProcessSpawnEvent>;

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessLifecycleEvent {
    Spawn,
    Completion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessCompletionEvent {
    pub process_id: ExecProcessId,
    pub chat_id: String,
    pub status: ExecStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub short_description: String,
    pub mode: ExecMode,
    /// Delivery policy chosen when the process was started, carried through so
    /// the chat side does not have to re-derive it from the registry.
    pub push: PushMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpawnEvent {
    pub process_id: ExecProcessId,
    pub chat_id: String,
    pub command_preview: String,
    pub mode: ExecMode,
    pub tty: bool,
    pub status: ExecStatus,
    pub started_at_ms: u64,
    /// The tool call that started the process.
    pub tool_call_id: Option<String>,
}

#[derive(Clone)]
pub struct ExecExecutionHandle {
    meta: ExecProcessMeta,
    control_tx: mpsc::Sender<ExecProcessCommand>,
}

pub struct ExecProcessCleanupTarget {
    snapshot: ExecProcessSnapshot,
    control_tx: mpsc::Sender<ExecProcessCommand>,
}

impl ExecProcessCleanupTarget {
    pub fn process_id(&self) -> &ExecProcessId {
        &self.snapshot.meta.process_id
    }
}

pub struct ExecProcessCleanupCapture {
    pub targets: Vec<ExecProcessCleanupTarget>,
    pub unavailable: usize,
    pub omitted: usize,
    pub pending: usize,
}

#[cfg(any(test, feature = "test-support"))]
pub struct TestProcessRuntime {
    registry: ExecRegistry,
    process_id: ExecProcessId,
    control_tx: mpsc::Sender<ExecProcessCommand>,
    control_rx: mpsc::Receiver<ExecProcessCommand>,
}

#[cfg(any(test, feature = "test-support"))]
impl TestProcessRuntime {
    pub fn process_id(&self) -> &ExecProcessId {
        &self.process_id
    }

    pub fn assert_no_command(&mut self) {
        assert!(matches!(
            self.control_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fill_control_channel(&self) -> usize {
        let count = self.control_tx.max_capacity();
        assert_eq!(self.control_tx.capacity(), count);
        for _ in 0..count {
            let (response, _) = oneshot::channel();
            assert!(self
                .control_tx
                .try_send(ExecProcessCommand::Resize {
                    rows: 1,
                    cols: 1,
                    response,
                })
                .is_ok());
        }
        let (response, _) = oneshot::channel();
        assert!(matches!(
            self.control_tx.try_send(ExecProcessCommand::Resize {
                rows: 1,
                cols: 1,
                response,
            }),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        count
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn drain_control_fillers(&mut self, count: usize) {
        for _ in 0..count {
            assert!(matches!(
                self.control_rx.try_recv(),
                Ok(ExecProcessCommand::Resize {
                    rows: 1,
                    cols: 1,
                    ..
                })
            ));
        }
        self.assert_no_command();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn acknowledge_kill(&mut self) {
        let Some(ExecProcessCommand::Kill {
            response,
        }) = self.control_rx.recv().await
        else {
            panic!("expected process kill command");
        };
        let result = self.publish_terminal().await;
        let _ = response.send(result);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn lose_kill_acknowledgement(&mut self) {
        let Some(ExecProcessCommand::Kill {
            response,
        }) = self.control_rx.recv().await
        else {
            panic!("expected process kill command");
        };
        drop(response);
    }

    pub async fn publish_terminal(&self) -> Result<ExecProcessSnapshot, String> {
        self.registry
            .complete_status(&self.process_id, &self.control_tx, ExecStatus::Killed)
            .await
    }

    pub async fn retire(&self) {
        self.publish_terminal().await.unwrap();
        self.registry.remove_record(&self.process_id).await.unwrap();
    }
}

pub(crate) enum ExecProcessCommand {
    Kill {
        response: oneshot::Sender<Result<ExecProcessSnapshot, String>>,
    },
    Finish {
        status: ExecStatus,
        response: oneshot::Sender<Result<ExecProcessSnapshot, String>>,
    },
    Resize {
        rows: u16,
        cols: u16,
        response: oneshot::Sender<Result<(), String>>,
    },
}

pub(crate) struct ExecProcessRuntime {
    pub control_tx: mpsc::Sender<ExecProcessCommand>,
    pub terminal: Arc<Notify>,
    pub stdin_writer: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
}

impl Clone for ExecProcessRuntime {
    fn clone(&self) -> Self {
        Self {
            control_tx: self.control_tx.clone(),
            terminal: self.terminal.clone(),
            stdin_writer: self.stdin_writer.clone(),
        }
    }
}

struct ExecProcessRecord {
    snapshot: ExecProcessSnapshot,
    transcript: ExecTranscript,
    capture_raw: bool,
    raw_tty: Option<Arc<Mutex<ExecReplay>>>,
    replay: Arc<Mutex<ExecReplay>>,
    child: Option<tokio::process::Child>,
    runtime: Option<ExecProcessRuntime>,
    process_group_isolated: bool,
    cleanup_requested: bool,
    detached_foreground: bool,
    completion_notified: bool,
    execution_guards: Vec<Arc<dyn crate::types::ExecLifecycleGuard>>,
    monitor_quiesced: bool,
}

struct DiskSnapshot {
    file: tokio::fs::File,
    len: u64,
}

impl DiskSnapshot {
    async fn open(path: &std::path::Path) -> Result<Self, String> {
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| format!("failed to open process log: {e}"))?;
        let len = file
            .metadata()
            .await
            .map_err(|e| format!("failed to size process log: {e}"))?
            .len();
        Ok(Self {
            file,
            len,
        })
    }

    async fn read(self) -> Result<String, String> {
        use tokio::io::AsyncReadExt;
        let mut text = String::new();
        self.file
            .take(self.len)
            .read_to_string(&mut text)
            .await
            .map_err(|e| format!("failed to read process output from disk: {e}"))?;
        if text.len() as u64 != self.len {
            return Err("process log shortened during read".into());
        }
        Ok(text)
    }
}

async fn remove_spill_file(path: Option<std::path::PathBuf>) {
    let Some(path) = path else { return };
    if let Err(error) = tokio::fs::remove_file(&path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                "failed to remove exec spill file {}: {error}",
                path.display()
            );
        }
    }
}

impl ExecProcessRecord {
    fn new(
        meta: ExecProcessMeta,
        transcript_limit_bytes: usize,
        capture_raw: bool,
        spill_root: Option<&std::path::Path>,
    ) -> Self {
        let process_id = meta.process_id.clone();
        let chat_id = meta.owner.chat_id.clone();
        let replay = || {
            Arc::new(Mutex::new(ExecReplay::new(
                chat_id.as_deref().unwrap_or("unowned"),
                spill_root,
            )))
        };
        Self {
            capture_raw: capture_raw || meta.tty,
            raw_tty: meta.tty.then(replay),
            replay: replay(),
            snapshot: ExecProcessSnapshot::new(meta),
            transcript: ExecTranscript::new_with_spill_root(
                process_id,
                transcript_limit_bytes,
                chat_id,
                DEFAULT_SPILL_THRESHOLD_BYTES,
                spill_root,
            ),
            child: None,
            runtime: None,
            process_group_isolated: false,
            cleanup_requested: false,
            detached_foreground: false,
            completion_notified: false,
            execution_guards: Vec::new(),
            monitor_quiesced: false,
        }
    }

    #[cfg(test)]
    fn with_child(
        meta: ExecProcessMeta,
        transcript_limit_bytes: usize,
        child: tokio::process::Child,
        spill_root: Option<&std::path::Path>,
    ) -> Self {
        let mut record = Self::new(meta, transcript_limit_bytes, false, spill_root);
        record.child = Some(child);
        record.process_group_isolated = true;
        record
    }

    fn with_runtime(
        meta: ExecProcessMeta,
        transcript_limit_bytes: usize,
        runtime: ExecProcessRuntime,
        capture_raw: bool,
        spill_root: Option<&std::path::Path>,
    ) -> Self {
        let mut record = Self::new(meta, transcript_limit_bytes, capture_raw, spill_root);
        record.runtime = Some(runtime);
        record
    }

    fn set_status(&mut self, status: ExecStatus) {
        if self.snapshot.status == status {
            return;
        }
        if self.snapshot.status.is_terminal() {
            return;
        }
        if matches!(status, ExecStatus::Running) && self.snapshot.meta.started_at_ms.is_none() {
            self.snapshot.meta.started_at_ms = Some(current_timestamp_ms());
        }
        if status.is_terminal() && self.snapshot.meta.ended_at_ms.is_none() {
            self.snapshot.meta.ended_at_ms = Some(current_timestamp_ms());
        }
        self.snapshot.status = status;
    }
}

fn completion_event(
    snapshot: &ExecProcessSnapshot,
    detached: bool,
) -> Option<ProcessCompletionEvent> {
    if !detached && !matches!(snapshot.meta.mode, ExecMode::Background | ExecMode::Service) {
        return None;
    }
    let chat_id = snapshot.meta.owner.chat_id.clone()?;
    let duration_ms = snapshot.meta.ended_at_ms.and_then(|ended| {
        ended.checked_sub(
            snapshot
                .meta
                .started_at_ms
                .unwrap_or(snapshot.meta.created_at_ms),
        )
    });
    Some(ProcessCompletionEvent {
        process_id: snapshot.meta.process_id.clone(),
        chat_id,
        status: snapshot.status.clone(),
        exit_code: status_exit_code(&snapshot.status),
        duration_ms,
        short_description: snapshot.meta.short_description.clone(),
        mode: snapshot.meta.mode.clone(),
        push: snapshot.meta.push,
    })
}

fn process_spawn_event(snapshot: &ExecProcessSnapshot) -> Option<ProcessSpawnEvent> {
    let chat_id = snapshot.meta.owner.chat_id.clone()?;
    let Some(started_at_ms) = snapshot.meta.started_at_ms else {
        tracing::debug!(
            process_id = %snapshot.meta.process_id,
            "skipping process spawn event without started_at_ms"
        );
        return None;
    };
    Some(ProcessSpawnEvent {
        process_id: snapshot.meta.process_id.clone(),
        chat_id,
        command_preview: snapshot.meta.short_description.clone(),
        mode: snapshot.meta.mode.clone(),
        tty: snapshot.meta.tty,
        status: snapshot.status.clone(),
        started_at_ms,
        tool_call_id: snapshot.meta.owner.tool_call_id.clone(),
    })
}

fn status_exit_code(status: &ExecStatus) -> Option<i32> {
    match status {
        ExecStatus::Exited {
            exit_code,
        } => *exit_code,
        ExecStatus::Starting
        | ExecStatus::Running
        | ExecStatus::Failed {
            ..
        }
        | ExecStatus::Killed
        | ExecStatus::TimedOut => None,
    }
}

fn combine_cleanup_message(existing: Option<String>, message: String) -> String {
    match existing {
        Some(existing) if !existing.is_empty() => format!("{existing}; {message}"),
        _ => message,
    }
}

fn append_cleanup_message(target: &mut Option<String>, message: String) {
    *target = Some(combine_cleanup_message(target.take(), message));
}

#[cfg(unix)]
fn send_sigkill(process_id: i32) -> Result<(), std::io::Error> {
    if unsafe { libc::kill(process_id, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn send_sigkill_to_group(process_id: u32) -> Result<(), String> {
    match send_sigkill(-(process_id as i32)) {
        Ok(()) => Ok(()),
        Err(error)
            if crate::process_group::eperm_left_no_live_member(error.raw_os_error(), || {
                crate::process_group::list_members(process_id as libc::pid_t)
            }) =>
        {
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(all(test, unix))]
fn proc_stat_parent_id(stat: &str) -> Option<i32> {
    let (_, after_name) = stat.rsplit_once(") ")?;
    let mut fields = after_name.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

#[cfg(all(test, unix))]
fn collect_descendant_processes(root_pid: i32) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(parent_id) = proc_stat_parent_id(&stat) else {
            continue;
        };
        children.entry(parent_id).or_default().push(pid);
    }
    let mut descendants = Vec::new();
    let mut stack = children.remove(&root_pid).unwrap_or_default();
    while let Some(pid) = stack.pop() {
        descendants.push(pid);
        if let Some(child_ids) = children.remove(&pid) {
            stack.extend(child_ids);
        }
    }
    descendants
}

#[cfg(all(test, unix))]
fn kill_descendant_processes(root_pid: i32) -> Result<(), String> {
    let mut cleanup_error = None;
    let descendants = collect_descendant_processes(root_pid);
    for descendant_pid in descendants.into_iter().rev() {
        match send_sigkill(descendant_pid) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => append_cleanup_message(&mut cleanup_error, error.to_string()),
        }
    }
    match cleanup_error {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

#[cfg(test)]
async fn stop_rejected_child(
    mut child: tokio::process::Child,
    process_group_isolated: bool,
) -> Result<(), String> {
    let mut cleanup_error = None;
    #[cfg(unix)]
    {
        match child.id() {
            Some(pid) if process_group_isolated => {
                if let Err(message) = send_sigkill_to_group(pid) {
                    append_cleanup_message(&mut cleanup_error, message);
                }
            }
            #[cfg(test)]
            Some(pid) => {
                if let Err(message) = kill_descendant_processes(pid as i32) {
                    append_cleanup_message(&mut cleanup_error, message);
                }
            }
            #[cfg(not(test))]
            Some(_) => {}
            None => {
                append_cleanup_message(
                    &mut cleanup_error,
                    "missing child pid for rejected child cleanup".to_string(),
                );
            }
        }
    }
    if let Err(error) = child.start_kill() {
        append_cleanup_message(&mut cleanup_error, error.to_string());
    }
    match tokio::time::timeout(REMOVE_KILL_TIMEOUT, child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => append_cleanup_message(&mut cleanup_error, error.to_string()),
        Err(_) => append_cleanup_message(
            &mut cleanup_error,
            format!(
                "timed out while stopping rejected child after {:.3}s",
                REMOVE_KILL_TIMEOUT.as_secs_f64()
            ),
        ),
    }
    match cleanup_error {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

async fn write_stdin_bytes(
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    bytes: Vec<u8>,
) -> Result<usize, String> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let bytes_len = bytes.len();
    let write_task = tokio::task::spawn_blocking(move || {
        let mut writer = writer.blocking_lock();
        writer
            .write_all(&bytes)
            .map_err(|error| format!("failed to write stdin: {error}"))?;
        writer
            .flush()
            .map_err(|error| format!("failed to flush stdin: {error}"))?;
        Ok(bytes_len)
    });
    match tokio::time::timeout(STDIN_WRITE_TIMEOUT, write_task).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(format!("stdin writer task failed: {error}")),
        Err(_) => Err(format!(
            "timed out while writing stdin after {:.3}s",
            STDIN_WRITE_TIMEOUT.as_secs_f64()
        )),
    }
}

struct ExecCleanupTarget {
    snapshot: ExecProcessSnapshot,
    child: Option<tokio::process::Child>,
    runtime: Option<ExecProcessRuntime>,
    process_group_isolated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecShutdownCleanupSummary {
    pub removed_count: usize,
    pub runtime_stop_attempts: usize,
    pub runtime_stopped_count: usize,
    pub runtime_failed_count: usize,
    pub runtime_timed_out_count: usize,
    pub child_stop_attempts: usize,
    pub child_stopped_count: usize,
    pub child_failed_count: usize,
    pub child_timed_out_count: usize,
    pub monitor_joined_count: usize,
    pub monitor_aborted_count: usize,
}

#[derive(Clone, Copy)]
enum ExecCleanupTargetKind {
    Runtime,
    Child,
    NoChild,
}

enum ExecCleanupOutcome {
    NoChild,
    Stopped,
    Failed {
        message: String,
        child: Option<tokio::process::Child>,
    },
    TimedOut {
        message: String,
        child: Option<tokio::process::Child>,
    },
}

enum ExecRemoveTargetKind {
    Runtime,
    TerminalRuntime,
    Child,
}

struct ExecRemoveTarget {
    process_id: ExecProcessId,
    kind: ExecRemoveTargetKind,
    runtime: Option<ExecProcessRuntime>,
    child: Option<tokio::process::Child>,
    process_group_isolated: bool,
    was_terminal: bool,
}

#[derive(Clone)]
pub struct ExecRegistry {
    records: Arc<Mutex<HashMap<ExecProcessId, ExecProcessRecord>>>,
    /// Where transcripts spill output logs; the user's cache directory when unset.
    spill_root: Option<Arc<std::path::Path>>,
    completion_tx: ProcessCompletionTx,
    spawn_tx: ProcessSpawnTx,
    #[cfg(test)]
    lifecycle_tx: broadcast::Sender<ProcessLifecycleEvent>,
    output_tx: broadcast::Sender<ExecOutputChunk>,
    revision_tx: Arc<watch::Sender<u64>>,
    monitor_tasks: Arc<Mutex<JoinSet<()>>>,
}

impl Default for ExecRegistry {
    fn default() -> Self {
        let (completion_tx, _) = broadcast::channel(PROCESS_COMPLETION_CHANNEL_CAPACITY);
        let (spawn_tx, _) = broadcast::channel(PROCESS_COMPLETION_CHANNEL_CAPACITY);
        #[cfg(test)]
        let (lifecycle_tx, _) = broadcast::channel(PROCESS_COMPLETION_CHANNEL_CAPACITY);
        let (output_tx, _) = broadcast::channel(PROCESS_OUTPUT_CHANNEL_CAPACITY);
        Self {
            records: Arc::new(Mutex::new(HashMap::new())),
            spill_root: None,
            completion_tx,
            spawn_tx,
            #[cfg(test)]
            lifecycle_tx,
            output_tx,
            revision_tx: Arc::new(watch::channel(0).0),
            monitor_tasks: Arc::new(Mutex::new(JoinSet::new())),
        }
    }
}

impl ExecRegistry {
    pub async fn execution_handle(
        &self,
        expected: &ExecProcessMeta,
    ) -> Option<ExecExecutionHandle> {
        let records = self.records.lock().await;
        let record = records.get(&expected.process_id)?;
        (record.snapshot.meta.owner == expected.owner
            && record.snapshot.meta.mode == expected.mode
            && record.snapshot.meta.created_at_ms == expected.created_at_ms)
            .then_some(ExecExecutionHandle {
                meta: expected.clone(),
                control_tx: record.runtime.as_ref()?.control_tx.clone(),
            })
    }

    /// Exact owner/tool-call/mode binding; the retained runtime is the incarnation.
    /// On failure ownership is returned to the caller, never silently settled.
    pub async fn attach_execution_guard(
        &self,
        expected: &ExecExecutionHandle,
        guard: Arc<dyn crate::types::ExecLifecycleGuard>,
    ) -> Result<(), Arc<dyn crate::types::ExecLifecycleGuard>> {
        let mut records = self.records.lock().await;
        let Some(record) = records.get_mut(&expected.meta.process_id) else {
            return Err(guard);
        };
        if record.snapshot.meta.owner != expected.meta.owner
            || record.snapshot.meta.mode != expected.meta.mode
            || record.snapshot.meta.created_at_ms != expected.meta.created_at_ms
            || !record
                .runtime
                .as_ref()
                .is_some_and(|r| r.control_tx.same_channel(&expected.control_tx))
        {
            return Err(guard);
        }
        if record.monitor_quiesced {
            drop(records);
            guard.settle();
        } else {
            record.execution_guards.push(guard);
        }
        Ok(())
    }

    pub(crate) async fn monitor_quiesced(
        &self,
        id: &ExecProcessId,
        expected: &mpsc::Sender<ExecProcessCommand>,
    ) {
        let guards = {
            let mut records = self.records.lock().await;
            let Some(record) = records.get_mut(id) else {
                return;
            };
            if !record
                .runtime
                .as_ref()
                .is_some_and(|r| r.control_tx.same_channel(expected))
            {
                return;
            }
            record.monitor_quiesced = true;
            std::mem::take(&mut record.execution_guards)
        };
        for guard in guards {
            guard.settle();
        }
    }

    #[cfg(test)]
    async fn lifecycle_test_runtime(
        &self,
        id: &str,
    ) -> (
        ExecProcessMeta,
        mpsc::Sender<ExecProcessCommand>,
        mpsc::Receiver<ExecProcessCommand>,
    ) {
        let meta = ExecProcessMeta::new(ExecMode::Foreground, "controlled".into())
            .with_process_id(ExecProcessId(id.into()))
            .with_chat_id("chat")
            .with_tool_call_id("tool");
        let (tx, rx) = mpsc::channel(8);
        self.register_new_with_runtime(
            meta.clone(),
            1024,
            ExecProcessRuntime {
                control_tx: tx.clone(),
                terminal: Arc::new(Notify::new()),
                stdin_writer: None,
            },
            false,
        )
        .await
        .unwrap();
        (meta, tx, rx)
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// A registry whose transcripts spill output logs under `root`.
    pub fn with_spill_root(root: std::path::PathBuf) -> Self {
        Self {
            spill_root: Some(root.into()),
            ..Self::default()
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn register_test_process(&self, meta: ExecProcessMeta) -> TestProcessRuntime {
        let process_id = meta.process_id.clone();
        let (control_tx, control_rx) = mpsc::channel(8);
        self.register_new_with_runtime(
            meta,
            crate::transcript::DEFAULT_MAX_BYTES,
            ExecProcessRuntime {
                control_tx: control_tx.clone(),
                terminal: Arc::new(Notify::new()),
                stdin_writer: None,
            },
            false,
        )
        .await
        .unwrap();
        self.mark_started(&process_id).await.unwrap();
        TestProcessRuntime {
            registry: self.clone(),
            process_id,
            control_tx,
            control_rx,
        }
    }

    pub fn subscribe_completion(&self) -> broadcast::Receiver<ProcessCompletionEvent> {
        self.completion_tx.subscribe()
    }

    pub fn subscribe_spawn(&self) -> broadcast::Receiver<ProcessSpawnEvent> {
        self.spawn_tx.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn subscribe_lifecycle(&self) -> broadcast::Receiver<ProcessLifecycleEvent> {
        self.lifecycle_tx.subscribe()
    }

    pub fn subscribe_revision(&self) -> watch::Receiver<u64> {
        self.revision_tx.subscribe()
    }

    fn bump_revision(&self) {
        self.revision_tx
            .send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    pub fn subscribe_output(&self) -> broadcast::Receiver<ExecOutputChunk> {
        self.output_tx.subscribe()
    }

    pub fn completion_tx(&self) -> ProcessCompletionTx {
        self.completion_tx.clone()
    }

    pub fn notify_spawn(&self, snapshot: &ExecProcessSnapshot) {
        if let Some(event) = process_spawn_event(snapshot) {
            #[cfg(test)]
            let _ = self.lifecycle_tx.send(ProcessLifecycleEvent::Spawn);
            let _ = self.spawn_tx.send(event);
        }
    }

    pub(crate) async fn track_monitor_task<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self.monitor_tasks.lock().await;
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                tracing::warn!("exec monitor task failed: {error}");
            }
        }
        tasks.spawn(task);
    }

    #[cfg(test)]
    pub(crate) async fn join_monitors_for_test(&self) -> usize {
        let mut tasks = self.monitor_tasks.lock().await;
        let mut joined = 0;
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
            joined += 1;
        }
        joined
    }

    #[cfg(test)]
    pub(crate) async fn remove_record_for_test(&self, process_id: &ExecProcessId) {
        self.remove_record(process_id).await.unwrap();
    }

    pub async fn register(
        &self,
        meta: ExecProcessMeta,
        transcript_limit_bytes: usize,
    ) -> ExecProcessSnapshot {
        let process_id = meta.process_id.clone();
        let record = ExecProcessRecord::new(
            meta,
            transcript_limit_bytes,
            false,
            self.spill_root.as_deref(),
        );
        let snapshot = record.snapshot.clone();
        let mut records = self.records.lock().await;
        match records.get(&process_id) {
            Some(existing) if !existing.snapshot.status.is_terminal() => {
                return existing.snapshot.clone();
            }
            Some(existing) if existing.child.is_some() => {
                return existing.snapshot.clone();
            }
            Some(existing) if existing.runtime.is_some() => {
                return existing.snapshot.clone();
            }
            Some(_) | None => {}
        }
        records.insert(process_id, record);
        self.bump_revision();
        snapshot
    }

    pub(crate) async fn register_new_with_runtime(
        &self,
        meta: ExecProcessMeta,
        transcript_limit_bytes: usize,
        runtime: ExecProcessRuntime,
        capture_raw: bool,
    ) -> Result<ExecProcessSnapshot, String> {
        let process_id = meta.process_id.clone();
        let record = ExecProcessRecord::with_runtime(
            meta,
            transcript_limit_bytes,
            runtime,
            capture_raw,
            self.spill_root.as_deref(),
        );
        let snapshot = record.snapshot.clone();
        let mut records = self.records.lock().await;
        match records.get(&process_id) {
            Some(existing) if !existing.snapshot.status.is_terminal() => {
                return Err(format!("process already exists: {process_id}"));
            }
            Some(existing) if existing.child.is_some() => {
                return Err(format!("process already exists: {process_id}"));
            }
            Some(existing) if existing.runtime.is_some() => {
                return Err(format!("process already exists: {process_id}"));
            }
            Some(_) | None => {}
        }
        records.insert(process_id, record);
        self.bump_revision();
        Ok(snapshot)
    }

    // Already-spawned child attachment is test-only; any production exec-module caller added later
    // must preserve the process-group isolation invariant before registration.
    #[cfg(test)]
    pub(super) async fn register_isolated_child(
        &self,
        meta: ExecProcessMeta,
        transcript_limit_bytes: usize,
        child: tokio::process::Child,
    ) -> Result<ExecProcessSnapshot, String> {
        self.register_with_child(meta, transcript_limit_bytes, child, true)
            .await
    }

    #[cfg(test)]
    async fn register_with_child(
        &self,
        meta: ExecProcessMeta,
        transcript_limit_bytes: usize,
        child: tokio::process::Child,
        process_group_isolated: bool,
    ) -> Result<ExecProcessSnapshot, String> {
        let process_id = meta.process_id.clone();
        let mut records = self.records.lock().await;
        if let Some(existing) = records.get(&process_id) {
            if !existing.snapshot.status.is_terminal()
                || existing.child.is_some()
                || existing.runtime.is_some()
            {
                let snapshot = existing.snapshot.clone();
                drop(records);
                stop_rejected_child(child, process_group_isolated).await?;
                return Ok(snapshot);
            }
        }
        let mut record = ExecProcessRecord::with_child(
            meta,
            transcript_limit_bytes,
            child,
            self.spill_root.as_deref(),
        );
        record.process_group_isolated = process_group_isolated;
        let snapshot = record.snapshot.clone();
        records.insert(process_id, record);
        self.bump_revision();
        Ok(snapshot)
    }

    #[cfg(test)]
    pub(crate) async fn attach_runtime(
        &self,
        process_id: &ExecProcessId,
        runtime: ExecProcessRuntime,
    ) -> Result<ExecProcessSnapshot, String> {
        let mut records = self.records.lock().await;
        let record = records
            .get_mut(process_id)
            .ok_or_else(|| format!("process not found: {process_id}"))?;
        record.runtime = Some(runtime);
        Ok(record.snapshot.clone())
    }

    pub async fn get(&self, process_id: &ExecProcessId) -> Option<ExecProcessSnapshot> {
        let records = self.records.lock().await;
        records
            .get(process_id)
            .map(|record| record.snapshot.clone())
    }

    pub async fn authorize_process_access(
        &self,
        process_id: &ExecProcessId,
        current_chat_id: &str,
        current_workspace: Option<&std::path::Path>,
    ) -> Result<ExecProcessSnapshot, String> {
        let records = self.records.lock().await;
        let snapshot = records
            .get(process_id)
            .map(|record| record.snapshot.clone())
            .ok_or_else(|| format!("process not found: {process_id}"))?;
        if snapshot
            .meta
            .owner
            .permits_access(current_chat_id, current_workspace)
        {
            Ok(snapshot)
        } else {
            Err(format!("process access denied: {process_id}"))
        }
    }

    pub async fn list(&self, filter: ExecProcessFilter) -> Vec<ExecProcessSnapshot> {
        let records = self.records.lock().await;
        let mut snapshots = records
            .values()
            .filter(|record| record.snapshot.meta.owner.matches_filter(&filter))
            .filter(|record| {
                filter
                    .mode
                    .as_ref()
                    .map(|mode| &record.snapshot.meta.mode == mode)
                    .unwrap_or(true)
            })
            .filter(|record| {
                filter
                    .status
                    .map(|status| record.snapshot.status.kind() == status)
                    .unwrap_or(true)
            })
            .map(|record| record.snapshot.clone())
            .collect::<Vec<_>>();
        snapshots.sort_by(|a, b| a.meta.created_at_ms.cmp(&b.meta.created_at_ms));
        snapshots
    }

    pub async fn find_service(&self, lookup: ExecServiceLookup) -> Option<ExecProcessSnapshot> {
        let records = self.records.lock().await;
        records
            .values()
            .filter(|record| record.snapshot.meta.owner.matches_service_lookup(&lookup))
            .max_by_key(|record| record.snapshot.meta.created_at_ms)
            .map(|record| record.snapshot.clone())
    }

    pub async fn append_output(
        &self,
        process_id: &ExecProcessId,
        stream: ExecOutputStream,
        text: String,
    ) -> Result<ExecOutputChunk, String> {
        self.append_output_inner(process_id, stream, text, None)
            .await
    }

    pub async fn append_output_with_raw(
        &self,
        process_id: &ExecProcessId,
        stream: ExecOutputStream,
        text: String,
        raw_text: &str,
    ) -> Result<ExecOutputChunk, String> {
        self.append_output_inner(process_id, stream, text, Some(raw_text))
            .await
    }

    async fn append_output_inner(
        &self,
        process_id: &ExecProcessId,
        stream: ExecOutputStream,
        text: String,
        raw_text: Option<&str>,
    ) -> Result<ExecOutputChunk, String> {
        let replay_handle = self.replay(process_id).await?;
        let mut replay = replay_handle.lock().await;
        let ((chunk, spill_append), raw_tty) = {
            let mut records = self.records.lock().await;
            let record = records
                .get_mut(process_id)
                .ok_or_else(|| format!("process not found: {process_id}"))?;
            if !Arc::ptr_eq(&record.replay, &replay_handle) {
                return Err(format!("process replaced: {process_id}"));
            }
            (
                record.transcript.append_chunk(stream, text.clone()),
                record.raw_tty.clone(),
            )
        };
        if let Some(raw) = raw_tty {
            raw.lock()
                .await
                .append_text(raw_text.unwrap_or(&text))
                .await;
        }
        if !text.is_empty() {
            replay
                .append(&ExecOutputChunk {
                    text,
                    ..chunk.clone()
                })
                .await;
        }
        let _ = self.output_tx.send(chunk.clone());
        let spill_result = if let Some(spill_append) = spill_append {
            let result = spill_append.write().await;
            let mut records = self.records.lock().await;
            if let Some(record) = records
                .get_mut(process_id)
                .filter(|r| Arc::ptr_eq(&r.replay, &replay_handle))
            {
                record.transcript.record_spill_result(&result);
                record.snapshot.disk_log_path = record.transcript.disk_log_path().cloned();
            }
            result.map(|_| ())
        } else {
            Ok(())
        };
        if let Err(error) = spill_result {
            tracing::warn!("exec spill failed for {process_id}: {error}");
        }
        Ok(chunk)
    }

    async fn replay(&self, process_id: &ExecProcessId) -> Result<Arc<Mutex<ExecReplay>>, String> {
        self.records
            .lock()
            .await
            .get(process_id)
            .map(|record| record.replay.clone())
            .ok_or_else(|| format!("process not found: {process_id}"))
    }

    pub(crate) async fn capture_failed(&self, process_id: &ExecProcessId, error: String) {
        if let Ok(handle) = self.replay(process_id).await {
            handle.lock().await.fail(error);
        }
    }

    /// Read the requested range including chunks evicted from the live UI transcript.
    pub async fn read_complete(
        &self,
        process_id: &ExecProcessId,
        since_seq: u64,
        limit: Option<usize>,
    ) -> Result<ExecReadResult, String> {
        self.read_complete_inner(process_id, since_seq, limit, false)
            .await
    }

    /// A prior successful spill can leave a readable but incomplete file after an error.
    pub async fn read_for_disk(
        &self,
        process_id: &ExecProcessId,
        since_seq: u64,
    ) -> Result<ExecReadResult, String> {
        self.read_complete_inner(process_id, since_seq, None, true)
            .await
    }

    async fn read_complete_inner(
        &self,
        process_id: &ExecProcessId,
        since_seq: u64,
        limit: Option<usize>,
        from_disk: bool,
    ) -> Result<ExecReadResult, String> {
        let handle = self.replay(process_id).await?;
        let replay = handle.lock().await;
        let (mut result, last_truncated_seq) = {
            let records = self.records.lock().await;
            let record = records
                .get(process_id)
                .filter(|record| Arc::ptr_eq(&record.replay, &handle))
                .ok_or_else(|| format!("process replaced: {process_id}"))?;
            if from_disk {
                if let Some(error) = record.transcript.last_spill_error() {
                    return Err(format!("failed to persist process output to disk: {error}"));
                }
            }
            (
                record.transcript.read(since_seq, limit),
                record.transcript.last_truncated_seq(),
            )
        };
        let range = replay.snapshot_range(&mut result, limit, last_truncated_seq)?;
        if from_disk && since_seq == 0 {
            if let Some(path) = &result.disk_log_path {
                let snapshot = DiskSnapshot::open(path).await?;
                drop(replay);
                let text = snapshot.read().await?;
                result.next_seq = result.latest_seq;
                result.current_bytes = text.len();
                result.chunk_count = 1;
                result.is_truncated = false;
                result.dropped_bytes = 0;
                result.dropped_chunks = 0;
                result.truncated_chunks = 0;
                result.chunks = vec![ExecOutputChunk {
                    process_id: process_id.clone(),
                    seq: result.next_seq.saturating_sub(1),
                    stream: ExecOutputStream::Combined,
                    text,
                    timestamp_ms: current_timestamp_ms(),
                }];
                return Ok(result);
            }
        }
        drop(replay);
        if let Some(range) = range {
            range.read(&mut result).await?;
        }
        Ok(result)
    }

    pub async fn read_raw_capture(&self, process_id: &ExecProcessId) -> Option<ExecRawOutput> {
        if !self.records.lock().await.get(process_id)?.capture_raw {
            return None;
        }
        let read = self
            .read_complete(process_id, 0, None)
            .await
            .map_err(|error| {
                tracing::error!("cannot read command capture {process_id}: {error}");
            })
            .ok()?;
        let mut stdout = String::new();
        let mut stderr = String::new();
        for chunk in read.chunks {
            match chunk.stream {
                ExecOutputStream::Stdout | ExecOutputStream::Combined => {
                    stdout.push_str(&chunk.text)
                }
                ExecOutputStream::Stderr => stderr.push_str(&chunk.text),
            }
        }
        Some(ExecRawOutput {
            process_id: process_id.clone(),
            stdout_captured_bytes: stdout.len(),
            stderr_captured_bytes: stderr.len(),
            stdout,
            stderr,
            stdout_elided_bytes: 0,
            stderr_elided_bytes: 0,
            stdout_max_bytes: usize::MAX,
            stderr_max_bytes: usize::MAX,
        })
    }

    pub async fn read_raw_since(
        &self,
        process_id: &ExecProcessId,
        offset: u64,
        max_bytes: Option<usize>,
    ) -> Option<ExecRawRead> {
        let raw = self.records.lock().await.get(process_id)?.raw_tty.clone()?;
        let capture = raw.lock().await;
        capture
            .read_combined_since(process_id, offset, max_bytes)
            .await
            .map_err(|error| {
                tracing::error!("cannot read PTY capture {process_id}: {error}");
            })
            .ok()
    }

    pub async fn read(
        &self,
        process_id: &ExecProcessId,
        since_seq: u64,
        limit: Option<usize>,
    ) -> ExecReadResult {
        let records = self.records.lock().await;
        records
            .get(process_id)
            .map(|record| record.transcript.read(since_seq, limit))
            .unwrap_or_else(|| ExecReadResult::not_found(process_id.clone(), since_seq))
    }

    pub async fn disk_log_path(&self, process_id: &ExecProcessId) -> Option<std::path::PathBuf> {
        let records = self.records.lock().await;
        records
            .get(process_id)
            .and_then(|record| record.transcript.disk_log_path().cloned())
    }

    #[doc(hidden)]
    pub async fn set_spill_target_for_test(
        &self,
        process_id: &ExecProcessId,
        target: SpillTarget,
    ) -> Result<(), String> {
        let mut records = self.records.lock().await;
        let record = records
            .get_mut(process_id)
            .ok_or_else(|| format!("process not found: {process_id}"))?;
        record.transcript.set_spill_target_for_test(target);
        record.snapshot.disk_log_path = None;
        Ok(())
    }

    pub async fn write_stdin(
        &self,
        process_id: &ExecProcessId,
        chars: &str,
        yield_time_ms: u64,
    ) -> Result<ExecWriteStdinResult, String> {
        let mut output_rx = self.subscribe_output();
        let (writer, since_seq) = {
            let records = self.records.lock().await;
            let record = records
                .get(process_id)
                .ok_or_else(|| format!("process not found: {process_id}"))?;
            if record.snapshot.status.is_terminal() {
                return Err(format!("process is not running: {process_id}"));
            }
            let writer = record
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.stdin_writer.clone())
                .ok_or_else(|| format!("process is not PTY-backed: {process_id}"))?;
            (writer, record.transcript.next_seq())
        };
        let bytes_written = write_stdin_bytes(writer, chars.as_bytes().to_vec()).await?;
        self.wait_for_output_since(
            process_id,
            since_seq,
            Duration::from_millis(yield_time_ms),
            &mut output_rx,
        )
        .await;
        let read = self.read_complete(process_id, since_seq, None).await?;
        Ok(ExecWriteStdinResult {
            process_id: process_id.clone(),
            bytes_written,
            chunks_returned: read.chunks.len(),
            read,
        })
    }

    pub async fn resize(
        &self,
        process_id: &ExecProcessId,
        rows: u16,
        cols: u16,
    ) -> Result<(), String> {
        if rows == 0 || cols == 0 {
            return Err("PTY rows and cols must be greater than zero".to_string());
        }
        let control_tx = {
            let records = self.records.lock().await;
            let record = records
                .get(process_id)
                .ok_or_else(|| format!("process not found: {process_id}"))?;
            if record.snapshot.status.is_terminal() {
                return Err(format!("process is not running: {process_id}"));
            }
            if !record.snapshot.meta.tty {
                return Err(format!("process is not PTY-backed: {process_id}"));
            }
            record
                .runtime
                .as_ref()
                .map(|runtime| runtime.control_tx.clone())
                .ok_or_else(|| format!("process is not running: {process_id}"))?
        };
        let (response, rx) = oneshot::channel();
        control_tx
            .send(ExecProcessCommand::Resize {
                rows,
                cols,
                response,
            })
            .await
            .map_err(|_| format!("process is not running: {process_id}"))?;
        rx.await
            .map_err(|_| format!("process is not running: {process_id}"))?
    }

    async fn wait_for_output_since(
        &self,
        process_id: &ExecProcessId,
        since_seq: u64,
        yield_time: Duration,
        output_rx: &mut broadcast::Receiver<ExecOutputChunk>,
    ) {
        if yield_time.is_zero() {
            return;
        }
        let started = tokio::time::Instant::now();
        let deadline = started + yield_time;
        let initial_read = self.read(process_id, since_seq, None).await;
        let mut observed_latest_seq = initial_read.latest_seq;
        let mut quiet_deadline =
            (observed_latest_seq > since_seq).then_some(started + STDIN_OUTPUT_QUIET_PERIOD);

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            if quiet_deadline.map(|quiet| now >= quiet).unwrap_or(false) {
                break;
            }
            let wait_until = match quiet_deadline {
                Some(quiet) if quiet < deadline => quiet,
                Some(_) | None => deadline,
            };
            match tokio::time::timeout_at(wait_until, output_rx.recv()).await {
                Ok(Ok(chunk)) if chunk.process_id == *process_id && chunk.seq >= since_seq => {
                    observed_latest_seq = observed_latest_seq.max(chunk.seq.saturating_add(1));
                    quiet_deadline = Some(tokio::time::Instant::now() + STDIN_OUTPUT_QUIET_PERIOD);
                }
                Ok(Ok(_)) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                    let read = self.read(process_id, since_seq, None).await;
                    if read.latest_seq > observed_latest_seq {
                        observed_latest_seq = read.latest_seq;
                        quiet_deadline =
                            Some(tokio::time::Instant::now() + STDIN_OUTPUT_QUIET_PERIOD);
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_) => {
                    if quiet_deadline
                        .map(|quiet| wait_until == quiet)
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            }
        }
    }

    pub async fn set_status(
        &self,
        process_id: &ExecProcessId,
        status: ExecStatus,
    ) -> Result<ExecProcessSnapshot, String> {
        self.set_status_for_runtime(process_id, status, None).await
    }

    async fn set_status_for_runtime(
        &self,
        process_id: &ExecProcessId,
        status: ExecStatus,
        expected: Option<&mpsc::Sender<ExecProcessCommand>>,
    ) -> Result<ExecProcessSnapshot, String> {
        let mut records = self.records.lock().await;
        let record = records
            .get_mut(process_id)
            .ok_or_else(|| format!("process not found: {process_id}"))?;
        if expected.is_some_and(|expected| {
            !record
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.control_tx.same_channel(expected))
        }) {
            return Err(format!(
                "process runtime changed; status not applied: {process_id}"
            ));
        }
        let previous_status = record.snapshot.status.clone();
        let was_terminal = previous_status.is_terminal();
        record.set_status(status);
        if record.snapshot.status != previous_status {
            self.bump_revision();
        }
        let snapshot = record.snapshot.clone();
        let completion_event =
            if !was_terminal && snapshot.status.is_terminal() && !record.completion_notified {
                let event = completion_event(&snapshot, record.detached_foreground);
                record.completion_notified = event.is_some();
                event
            } else {
                None
            };
        let terminal = if snapshot.status.is_terminal() {
            record
                .runtime
                .as_ref()
                .map(|runtime| runtime.terminal.clone())
        } else {
            None
        };
        drop(records);
        if let Some(event) = completion_event {
            #[cfg(test)]
            let _ = self.lifecycle_tx.send(ProcessLifecycleEvent::Completion);
            let _ = self.completion_tx.send(event);
        }
        if let Some(terminal) = terminal {
            terminal.notify_waiters();
        }
        Ok(snapshot)
    }

    pub(crate) async fn complete_status(
        &self,
        process_id: &ExecProcessId,
        control_tx: &mpsc::Sender<ExecProcessCommand>,
        status: ExecStatus,
    ) -> Result<ExecProcessSnapshot, String> {
        self.set_status_for_runtime(process_id, status, Some(control_tx))
            .await
    }

    /// Atomically opt the existing foreground process into metadata-only completion delivery.
    /// Terminal publication and detachment share the record lock, so either ordering emits once.
    pub async fn detach_foreground(
        &self,
        process_id: &ExecProcessId,
    ) -> Result<ExecProcessSnapshot, String> {
        let mut records = self.records.lock().await;
        let record = records
            .get_mut(process_id)
            .ok_or_else(|| format!("process not found: {process_id}"))?;
        if record.snapshot.meta.mode != ExecMode::Foreground {
            return Err(format!("process is not foreground: {process_id}"));
        }
        record.detached_foreground = true;
        let snapshot = record.snapshot.clone();
        let event = if snapshot.status.is_terminal() && !record.completion_notified {
            let event = completion_event(&snapshot, true);
            record.completion_notified = event.is_some();
            event
        } else {
            None
        };
        drop(records);
        if let Some(event) = event {
            #[cfg(test)]
            let _ = self.lifecycle_tx.send(ProcessLifecycleEvent::Completion);
            let _ = self.completion_tx.send(event);
        }
        Ok(snapshot)
    }

    pub async fn mark_started(
        &self,
        process_id: &ExecProcessId,
    ) -> Result<ExecProcessSnapshot, String> {
        self.set_status(process_id, ExecStatus::Running).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn mark_exited(
        &self,
        process_id: &ExecProcessId,
        exit_code: Option<i32>,
    ) -> Result<ExecProcessSnapshot, String> {
        self.set_status(
            process_id,
            ExecStatus::Exited {
                exit_code,
            },
        )
        .await
    }

    pub async fn mark_failed(
        &self,
        process_id: &ExecProcessId,
        message: String,
    ) -> Result<ExecProcessSnapshot, String> {
        self.set_status(
            process_id,
            ExecStatus::Failed {
                message,
            },
        )
        .await
    }

    pub async fn mark_killed(
        &self,
        process_id: &ExecProcessId,
    ) -> Result<ExecProcessSnapshot, String> {
        self.set_status(process_id, ExecStatus::Killed).await
    }

    #[cfg(test)]
    pub async fn mark_timed_out(
        &self,
        process_id: &ExecProcessId,
    ) -> Result<ExecProcessSnapshot, String> {
        self.set_status(process_id, ExecStatus::TimedOut).await
    }

    pub async fn kill(&self, process_id: &ExecProcessId) -> Result<ExecProcessSnapshot, String> {
        self.finish_process(process_id, None).await
    }

    pub async fn capture_chat_cleanup_targets(&self, chat_id: &str) -> ExecProcessCleanupCapture {
        let records = self.records.lock().await;
        let mut capture = ExecProcessCleanupCapture {
            targets: Vec::new(),
            unavailable: 0,
            omitted: 0,
            pending: 0,
        };
        for record in records.values().filter(|record| {
            record.snapshot.meta.owner.chat_id.as_deref() == Some(chat_id)
                && record.snapshot.meta.mode != ExecMode::Foreground
                && !record.snapshot.status.is_terminal()
        }) {
            if record.cleanup_requested {
                capture.pending += 1;
                continue;
            }
            let Some(runtime) = record.runtime.as_ref() else {
                capture.unavailable += 1;
                continue;
            };
            if capture.targets.len() == MAX_CHAT_CLEANUP_TARGETS {
                capture.omitted += 1;
                continue;
            }
            capture.targets.push(ExecProcessCleanupTarget {
                snapshot: record.snapshot.clone(),
                control_tx: runtime.control_tx.clone(),
            });
        }
        capture
    }

    pub async fn kill_cleanup_target(
        &self,
        target: &ExecProcessCleanupTarget,
    ) -> Result<ExecProcessSnapshot, String> {
        let process_id = target.process_id();
        let permit =
            target.control_tx.reserve().await.map_err(|_| {
                format!("cleanup runtime unavailable; command not sent: {process_id}")
            })?;
        let (response, rx) = oneshot::channel();
        {
            let mut records = self.records.lock().await;
            let record = records
                .get_mut(process_id)
                .ok_or_else(|| format!("cleanup process no longer registered: {process_id}"))?;
            record
                .runtime
                .as_ref()
                .filter(|runtime| runtime.control_tx.same_channel(&target.control_tx))
                .filter(|_| {
                    record.snapshot.meta.owner == target.snapshot.meta.owner
                        && record.snapshot.meta.mode == target.snapshot.meta.mode
                })
                .ok_or_else(|| format!("cleanup process incarnation changed: {process_id}"))?;
            if record.snapshot.status.is_terminal() {
                return Ok(record.snapshot.clone());
            }
            if record.cleanup_requested {
                return Err(format!(
                    "cleanup already requested; outcome not inferred: {process_id}"
                ));
            }
            if target.control_tx.is_closed() {
                return Err(format!(
                    "cleanup runtime unavailable; command not sent: {process_id}"
                ));
            }
            record.cleanup_requested = true;
            permit.send(ExecProcessCommand::Kill {
                response,
            });
        }
        rx.await
            .map_err(|_| format!("cleanup acknowledgement lost; outcome unknown: {process_id}"))?
    }

    pub(crate) async fn finish_with_status(
        &self,
        process_id: &ExecProcessId,
        status: ExecStatus,
    ) -> Result<ExecProcessSnapshot, String> {
        self.finish_process(process_id, Some(status)).await
    }

    async fn finish_process(
        &self,
        process_id: &ExecProcessId,
        status: Option<ExecStatus>,
    ) -> Result<ExecProcessSnapshot, String> {
        let control_tx = {
            let records = self.records.lock().await;
            let record = records
                .get(process_id)
                .ok_or_else(|| format!("process not found: {process_id}"))?;
            if record.snapshot.status.is_terminal() {
                if status.is_none() && (record.runtime.is_some() || record.child.is_some()) {
                    return Err(format!(
                        "process is already terminal and retains cleanup handles; use remove() to clean up: {}",
                        process_id
                    ));
                }
                return Ok(record.snapshot.clone());
            }
            record
                .runtime
                .as_ref()
                .map(|runtime| runtime.control_tx.clone())
                .ok_or_else(|| format!("process is not running: {process_id}"))?
        };
        let (response, rx) = oneshot::channel();
        let terminal_status = status.clone().unwrap_or(ExecStatus::Killed);
        let command = match status {
            Some(status) => ExecProcessCommand::Finish {
                status,
                response,
            },
            None => ExecProcessCommand::Kill {
                response,
            },
        };
        if control_tx.send(command).await.is_err() {
            return self.set_status(process_id, terminal_status).await;
        }
        tokio::select! {
            response = rx => match response {
                Ok(result) => result,
                Err(_) => self.wait(process_id).await,
            },
            result = self.wait(process_id) => result,
        }
    }

    pub async fn wait(&self, process_id: &ExecProcessId) -> Result<ExecProcessSnapshot, String> {
        loop {
            let mut records = self.records.lock().await;
            let record = records
                .get_mut(process_id)
                .ok_or_else(|| format!("process not found: {process_id}"))?;
            if record.snapshot.status.is_terminal() {
                return Ok(record.snapshot.clone());
            }
            if record
                .runtime
                .as_ref()
                .map(|runtime| runtime.control_tx.is_closed())
                .unwrap_or(false)
            {
                drop(records);
                return self
                    .set_status(
                        process_id,
                        ExecStatus::Failed {
                            message: "process runtime stopped before terminal status".to_string(),
                        },
                    )
                    .await;
            }
            let terminal = record
                .runtime
                .as_ref()
                .map(|runtime| runtime.terminal.clone())
                .ok_or_else(|| format!("process is not running: {process_id}"))?;
            let notified = terminal.notified();
            drop(records);
            notified.await;
        }
    }

    pub async fn remove(
        &self,
        process_id: &ExecProcessId,
    ) -> Result<Option<ExecProcessSnapshot>, String> {
        let Some(target) = self.remove_target(process_id).await else {
            return Ok(self.remove_record(process_id).await);
        };
        self.stop_remove_target(target, REMOVE_KILL_TIMEOUT).await?;
        Ok(self.remove_record(process_id).await)
    }

    pub async fn remove_by_owner(
        &self,
        filter: ExecProcessFilter,
    ) -> Result<Vec<ExecProcessSnapshot>, String> {
        let process_ids = {
            let records = self.records.lock().await;
            records
                .iter()
                .filter(|(_, record)| record.snapshot.meta.owner.matches_filter(&filter))
                .filter(|(_, record)| {
                    filter
                        .mode
                        .as_ref()
                        .map(|mode| &record.snapshot.meta.mode == mode)
                        .unwrap_or(true)
                })
                .filter(|(_, record)| {
                    filter
                        .status
                        .map(|status| record.snapshot.status.kind() == status)
                        .unwrap_or(true)
                })
                .map(|(process_id, _)| process_id.clone())
                .collect::<Vec<_>>()
        };
        let mut removed = Vec::with_capacity(process_ids.len());
        for process_id in process_ids {
            if let Some(snapshot) = self.remove(&process_id).await? {
                removed.push(snapshot);
            }
        }
        Ok(removed)
    }

    async fn remove_target(&self, process_id: &ExecProcessId) -> Option<ExecRemoveTarget> {
        let mut records = self.records.lock().await;
        let record = records.get_mut(process_id)?;
        let is_terminal = record.snapshot.status.is_terminal();
        if !is_terminal {
            if let Some(runtime) = record.runtime.clone() {
                return Some(ExecRemoveTarget {
                    process_id: process_id.clone(),
                    kind: ExecRemoveTargetKind::Runtime,
                    runtime: Some(runtime),
                    child: None,
                    process_group_isolated: false,
                    was_terminal: false,
                });
            }
            if record.child.is_some() {
                return Some(ExecRemoveTarget {
                    process_id: process_id.clone(),
                    kind: ExecRemoveTargetKind::Child,
                    runtime: None,
                    child: record.child.take(),
                    process_group_isolated: record.process_group_isolated,
                    was_terminal: false,
                });
            }
        } else if record.child.is_some() {
            return Some(ExecRemoveTarget {
                process_id: process_id.clone(),
                kind: ExecRemoveTargetKind::Child,
                runtime: None,
                child: record.child.take(),
                process_group_isolated: record.process_group_isolated,
                was_terminal: true,
            });
        } else if let Some(runtime) = record.runtime.clone() {
            return Some(ExecRemoveTarget {
                process_id: process_id.clone(),
                kind: ExecRemoveTargetKind::TerminalRuntime,
                runtime: Some(runtime),
                child: None,
                process_group_isolated: false,
                was_terminal: true,
            });
        }
        None
    }

    async fn stop_remove_target(
        &self,
        target: ExecRemoveTarget,
        timeout: Duration,
    ) -> Result<ExecProcessSnapshot, String> {
        match target.kind {
            ExecRemoveTargetKind::Runtime => {
                match tokio::time::timeout(timeout, self.kill(&target.process_id)).await {
                    Ok(Ok(snapshot)) => Ok(snapshot),
                    Ok(Err(message)) => {
                        let _ = self
                            .mark_failed(&target.process_id, message.clone())
                            .await?;
                        if let Some(runtime) = target.runtime {
                            runtime.terminal.notify_waiters();
                        }
                        Err(message)
                    }
                    Err(_) => {
                        let message = format!(
                            "timed out while removing process after {:.3}s",
                            timeout.as_secs_f64()
                        );
                        let _ = self
                            .mark_failed(&target.process_id, message.clone())
                            .await?;
                        if let Some(runtime) = target.runtime {
                            runtime.terminal.notify_waiters();
                        }
                        Err(message)
                    }
                }
            }
            ExecRemoveTargetKind::TerminalRuntime => {
                let Some(runtime) = target.runtime else {
                    return Err(format!(
                        "terminal remove target has no runtime: {}",
                        target.process_id
                    ));
                };
                let (response_tx, response_rx) = oneshot::channel();
                if runtime
                    .control_tx
                    .send(ExecProcessCommand::Kill {
                        response: response_tx,
                    })
                    .await
                    .is_err()
                {
                    runtime.terminal.notify_waiters();
                    return self
                        .get(&target.process_id)
                        .await
                        .ok_or_else(|| format!("process not found: {}", target.process_id));
                }
                match tokio::time::timeout(timeout, response_rx).await {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => self
                        .get(&target.process_id)
                        .await
                        .ok_or_else(|| format!("process not found: {}", target.process_id)),
                    Err(_) => {
                        let message = format!(
                            "timed out while removing terminal runtime process after {:.3}s",
                            timeout.as_secs_f64()
                        );
                        self.keep_remove_failure(&target.process_id, message.clone(), None)
                            .await;
                        Err(message)
                    }
                }
            }
            ExecRemoveTargetKind::Child => {
                let Some(mut child) = target.child else {
                    return Err(format!("remove target has no child: {}", target.process_id));
                };
                let mut kill_error = None;
                #[cfg(unix)]
                {
                    if target.process_group_isolated {
                        if let Some(pid) = child.id() {
                            match send_sigkill_to_group(pid) {
                                Ok(()) => {}
                                Err(message) if target.was_terminal => {
                                    tracing::debug!(
                                        process_id = %target.process_id,
                                        error = %message,
                                        "ignoring process-group kill failure for terminal child cleanup"
                                    );
                                }
                                Err(message) => {
                                    kill_error = Some(message);
                                }
                            }
                        }
                    }
                }
                if let Err(error) = child.start_kill() {
                    append_cleanup_message(&mut kill_error, error.to_string());
                }
                match tokio::time::timeout(timeout, child.wait()).await {
                    Ok(Ok(_)) => match kill_error {
                        Some(message) => {
                            self.keep_remove_failure(&target.process_id, message.clone(), None)
                                .await;
                            Err(message)
                        }
                        None => self.mark_killed(&target.process_id).await,
                    },
                    Ok(Err(err)) => {
                        let message = combine_cleanup_message(kill_error, err.to_string());
                        self.keep_remove_failure(&target.process_id, message.clone(), Some(child))
                            .await;
                        Err(message)
                    }
                    Err(_) => {
                        let message = combine_cleanup_message(
                            kill_error,
                            format!(
                                "timed out while removing child process after {:.3}s",
                                timeout.as_secs_f64()
                            ),
                        );
                        self.keep_remove_failure(&target.process_id, message.clone(), Some(child))
                            .await;
                        Err(message)
                    }
                }
            }
        }
    }

    async fn remove_terminal_record(
        &self,
        process_id: &ExecProcessId,
    ) -> Option<ExecProcessSnapshot> {
        let (snapshot, terminal, spill_path) = {
            let mut records = self.records.lock().await;
            let record = records.get(process_id)?;
            if !record.snapshot.status.is_terminal() {
                return None;
            }
            let record = records.remove(process_id)?;
            self.bump_revision();
            (
                record.snapshot,
                record.runtime.map(|runtime| runtime.terminal),
                record.transcript.disk_log_path().cloned(),
            )
        };
        if let Some(terminal) = terminal {
            terminal.notify_waiters();
        }
        remove_spill_file(spill_path).await;
        Some(snapshot)
    }

    async fn remove_record(&self, process_id: &ExecProcessId) -> Option<ExecProcessSnapshot> {
        let (snapshot, terminal, spill_path) = {
            let mut records = self.records.lock().await;
            let record = records.remove(process_id)?;
            self.bump_revision();
            (
                record.snapshot,
                record.runtime.map(|runtime| runtime.terminal),
                record.transcript.disk_log_path().cloned(),
            )
        };
        if let Some(terminal) = terminal {
            terminal.notify_waiters();
        }
        remove_spill_file(spill_path).await;
        Some(snapshot)
    }

    pub async fn cleanup_shutdown(&self, timeout: Duration) -> ExecShutdownCleanupSummary {
        let targets = self.collect_active_targets().await;
        let mut summary = ExecShutdownCleanupSummary::default();
        let outcomes = futures::future::join_all(
            targets
                .into_iter()
                .map(|target| cleanup_target(self.clone(), target, timeout)),
        )
        .await;
        for (process_id, short_description, kind, outcome) in outcomes {
            match outcome {
                ExecCleanupOutcome::NoChild => {
                    if self.remove_terminal_record(&process_id).await.is_some() {
                        summary.removed_count += 1;
                    }
                }
                ExecCleanupOutcome::Stopped => {
                    match kind {
                        ExecCleanupTargetKind::Runtime => {
                            summary.runtime_stop_attempts += 1;
                            summary.runtime_stopped_count += 1;
                        }
                        ExecCleanupTargetKind::Child => {
                            summary.child_stop_attempts += 1;
                            summary.child_stopped_count += 1;
                        }
                        ExecCleanupTargetKind::NoChild => {}
                    }
                    if self.remove_terminal_record(&process_id).await.is_some() {
                        summary.removed_count += 1;
                    }
                }
                ExecCleanupOutcome::Failed {
                    message,
                    child,
                } => {
                    match kind {
                        ExecCleanupTargetKind::Runtime => {
                            summary.runtime_stop_attempts += 1;
                            summary.runtime_failed_count += 1;
                        }
                        ExecCleanupTargetKind::Child => {
                            summary.child_stop_attempts += 1;
                            summary.child_failed_count += 1;
                        }
                        ExecCleanupTargetKind::NoChild => {}
                    }
                    self.keep_cleanup_failure(&process_id, message.clone(), child)
                        .await;
                    tracing::warn!(
                        "exec cleanup: failed to stop {} ({}): {}",
                        process_id,
                        short_description,
                        message
                    );
                }
                ExecCleanupOutcome::TimedOut {
                    message,
                    child,
                } => {
                    match kind {
                        ExecCleanupTargetKind::Runtime => {
                            summary.runtime_stop_attempts += 1;
                            summary.runtime_timed_out_count += 1;
                        }
                        ExecCleanupTargetKind::Child => {
                            summary.child_stop_attempts += 1;
                            summary.child_timed_out_count += 1;
                        }
                        ExecCleanupTargetKind::NoChild => {}
                    }
                    self.keep_cleanup_failure(&process_id, message, child).await;
                    tracing::warn!(
                        "exec cleanup: process {} ({}) did not stop within {:?}",
                        process_id,
                        short_description,
                        timeout
                    );
                }
            }
        }
        let (joined, aborted) = self.shutdown_monitor_tasks().await;
        summary.monitor_joined_count = joined;
        summary.monitor_aborted_count = aborted;
        summary
    }

    async fn shutdown_monitor_tasks(&self) -> (usize, usize) {
        let mut tasks = self.monitor_tasks.lock().await;
        let mut joined = 0;
        while let Some(result) = tasks.try_join_next() {
            joined += 1;
            if let Err(error) = result {
                tracing::warn!("exec monitor task failed during shutdown: {error}");
            }
        }
        let aborted = tasks.len();
        tasks.abort_all();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                if !error.is_cancelled() {
                    tracing::warn!("exec monitor task failed during shutdown: {error}");
                }
            }
        }
        (joined, aborted)
    }

    async fn keep_cleanup_failure(
        &self,
        process_id: &ExecProcessId,
        message: String,
        child: Option<tokio::process::Child>,
    ) {
        let terminal = {
            let mut records = self.records.lock().await;
            let Some(record) = records.get_mut(process_id) else {
                return;
            };
            if record.child.is_none() {
                record.child = child;
            }
            if record.snapshot.meta.ended_at_ms.is_none() {
                record.snapshot.meta.ended_at_ms = Some(current_timestamp_ms());
            }
            record.snapshot.status = ExecStatus::Failed {
                message,
            };
            self.bump_revision();
            record
                .runtime
                .as_ref()
                .map(|runtime| runtime.terminal.clone())
        };
        if let Some(terminal) = terminal {
            terminal.notify_waiters();
        }
    }

    async fn keep_remove_failure(
        &self,
        process_id: &ExecProcessId,
        message: String,
        child: Option<tokio::process::Child>,
    ) {
        let terminal = {
            let mut records = self.records.lock().await;
            let Some(record) = records.get_mut(process_id) else {
                return;
            };
            if record.child.is_none() {
                record.child = child;
            }
            if record.snapshot.meta.ended_at_ms.is_none() {
                record.snapshot.meta.ended_at_ms = Some(current_timestamp_ms());
            }
            record.snapshot.status = ExecStatus::Failed {
                message,
            };
            self.bump_revision();
            record
                .runtime
                .as_ref()
                .map(|runtime| runtime.terminal.clone())
        };
        if let Some(terminal) = terminal {
            terminal.notify_waiters();
        }
    }

    async fn collect_active_targets(&self) -> Vec<ExecCleanupTarget> {
        let mut records = self.records.lock().await;
        records
            .values_mut()
            .filter(|record| {
                !record.snapshot.status.is_terminal()
                    || record.child.is_some()
                    || record.runtime.is_some()
            })
            .map(|record| {
                let runtime = record.runtime.clone();
                if runtime.is_none() && !record.snapshot.status.is_terminal() {
                    record.set_status(ExecStatus::Killed);
                    self.bump_revision();
                }
                ExecCleanupTarget {
                    snapshot: record.snapshot.clone(),
                    child: record.child.take(),
                    runtime,
                    process_group_isolated: record.process_group_isolated,
                }
            })
            .collect()
    }
}

async fn cleanup_target(
    registry: ExecRegistry,
    target: ExecCleanupTarget,
    timeout: Duration,
) -> (
    ExecProcessId,
    String,
    ExecCleanupTargetKind,
    ExecCleanupOutcome,
) {
    let process_id = target.snapshot.meta.process_id.clone();
    let short_description = target.snapshot.meta.short_description.clone();
    if target.runtime.is_some() && !target.snapshot.status.is_terminal() {
        let outcome = match tokio::time::timeout(timeout, registry.kill(&process_id)).await {
            Ok(Ok(_)) => ExecCleanupOutcome::Stopped,
            Ok(Err(message)) => ExecCleanupOutcome::Failed {
                message,
                child: None,
            },
            Err(_) => ExecCleanupOutcome::TimedOut {
                message: format!(
                    "timed out while stopping runtime process after {:.3}s",
                    timeout.as_secs_f64()
                ),
                child: None,
            },
        };
        return (
            process_id,
            short_description,
            ExecCleanupTargetKind::Runtime,
            outcome,
        );
    }
    if let Some(runtime) = target.runtime {
        let (response_tx, response_rx) = oneshot::channel();
        let outcome = if runtime
            .control_tx
            .send(ExecProcessCommand::Kill {
                response: response_tx,
            })
            .await
            .is_err()
        {
            runtime.terminal.notify_waiters();
            ExecCleanupOutcome::Stopped
        } else {
            match tokio::time::timeout(timeout, response_rx).await {
                Ok(Ok(Ok(_))) => ExecCleanupOutcome::Stopped,
                Ok(Ok(Err(message))) => ExecCleanupOutcome::Failed {
                    message,
                    child: None,
                },
                Ok(Err(_)) => ExecCleanupOutcome::Stopped,
                Err(_) => ExecCleanupOutcome::TimedOut {
                    message: format!(
                        "timed out while stopping terminal runtime process after {:.3}s",
                        timeout.as_secs_f64()
                    ),
                    child: None,
                },
            }
        };
        return (
            process_id,
            short_description,
            ExecCleanupTargetKind::Runtime,
            outcome,
        );
    }
    let Some(mut child) = target.child else {
        return (
            process_id,
            short_description,
            ExecCleanupTargetKind::NoChild,
            ExecCleanupOutcome::NoChild,
        );
    };

    if timeout.is_zero() {
        #[cfg(unix)]
        {
            if let Some(pid) = child.id() {
                let _ = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
        }
        #[cfg(windows)]
        {
            let _ = child.start_kill();
        }
        return (
            process_id,
            short_description,
            ExecCleanupTargetKind::Child,
            ExecCleanupOutcome::TimedOut {
                message: "timed out while stopping child process after 0.000s".to_string(),
                child: Some(child),
            },
        );
    }
    let mut kill_error = None;
    #[cfg(unix)]
    {
        if target.process_group_isolated {
            if let Some(pid) = child.id() {
                if let Err(message) = send_sigkill_to_group(pid) {
                    kill_error = Some(message);
                }
            }
        }
    }
    if let Err(err) = child.start_kill() {
        append_cleanup_message(&mut kill_error, err.to_string());
    }
    let wait_result = tokio::time::timeout(timeout, child.wait()).await;
    let (outcome, child) = match wait_result {
        Ok(Ok(_)) => (ExecCleanupOutcome::Stopped, None),
        Ok(Err(err)) => (
            ExecCleanupOutcome::Failed {
                message: err.to_string(),
                child: None,
            },
            None,
        ),
        Err(_) => (
            ExecCleanupOutcome::TimedOut {
                message: format!(
                    "timed out while stopping child process after {:.3}s",
                    timeout.as_secs_f64()
                ),
                child: None,
            },
            Some(child),
        ),
    };
    let outcome = match (outcome, kill_error) {
        (ExecCleanupOutcome::Stopped, Some(message)) => ExecCleanupOutcome::Failed {
            message,
            child,
        },
        (ExecCleanupOutcome::Stopped, None) => ExecCleanupOutcome::Stopped,
        (_, Some(message)) => ExecCleanupOutcome::Failed {
            message,
            child,
        },
        (
            ExecCleanupOutcome::Failed {
                message, ..
            },
            None,
        ) => ExecCleanupOutcome::Failed {
            message,
            child,
        },
        (
            ExecCleanupOutcome::TimedOut {
                message, ..
            },
            None,
        ) => ExecCleanupOutcome::TimedOut {
            message,
            child,
        },
        (ExecCleanupOutcome::NoChild, None) => ExecCleanupOutcome::NoChild,
    };
    (
        process_id,
        short_description,
        ExecCleanupTargetKind::Child,
        outcome,
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::spill::SpillTarget;
    use crate::transcript::DEFAULT_MAX_BYTES;

    /// macOS refuses this signal with EPERM; the listing shows only the exited leader.
    #[cfg(unix)]
    #[test]
    fn group_sigkill_to_an_exited_unreaped_leader_succeeds() {
        let mut leader = crate::spawn::tests::exited_unreaped_group_leader();
        assert_eq!(send_sigkill_to_group(leader.id()), Ok(()));
        leader.wait().unwrap();
    }
    use crate::types::{ExecMode, ExecOwnerMeta};

    struct DropSignal(Arc<AtomicBool>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn meta(process_id: &str, mode: ExecMode, command: &str) -> ExecProcessMeta {
        ExecProcessMeta::new(mode, command.to_string())
            .with_process_id(ExecProcessId(process_id.to_string()))
    }

    fn long_running_command() -> String {
        if cfg!(target_os = "windows") {
            "[Console]::Out.WriteLine('ready'); Start-Sleep -Seconds 30".to_string()
        } else {
            "printf ready; sleep 30".to_string()
        }
    }

    #[cfg(unix)]
    fn process_exists(process_id: u32) -> bool {
        unsafe { libc::kill(process_id as i32, 0) == 0 }
    }

    #[cfg(unix)]
    async fn wait_until_process_exits(process_id: u32) -> bool {
        for _ in 0..200 {
            if !process_exists(process_id) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        !process_exists(process_id)
    }

    #[tokio::test]
    async fn test_register_does_not_overwrite_active_record() {
        let registry = ExecRegistry::new();
        let first = registry
            .register(
                meta("exec_duplicate", ExecMode::Background, "sleep 1").with_chat_id("chat-a"),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let process_id = first.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();

        let second = registry
            .register(
                meta("exec_duplicate", ExecMode::Background, "echo replacement")
                    .with_chat_id("chat-b"),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let stored = registry.get(&process_id).await.unwrap();

        assert_eq!(second, stored);
        assert_eq!(stored.status, ExecStatus::Running);
        assert_eq!(stored.meta.command, "sleep 1");
        assert_eq!(stored.meta.owner.chat_id.as_deref(), Some("chat-a"));
    }

    #[tokio::test]
    async fn disk_snapshot_and_next_cursor_do_not_duplicate_concurrent_appends() {
        let root = tempfile::tempdir().unwrap();
        let registry = ExecRegistry::with_spill_root(root.path().to_owned());
        let id = registry
            .register(
                meta("cursor", ExecMode::Background, "test").with_chat_id("chat"),
                16,
            )
            .await
            .meta
            .process_id;
        let first = "x".repeat(DEFAULT_SPILL_THRESHOLD_BYTES + 1);
        registry
            .append_output(&id, ExecOutputStream::Stdout, first.clone())
            .await
            .unwrap();
        let read = registry.read_for_disk(&id, 0).await.unwrap();
        let path = read.disk_log_path.unwrap();
        let snapshot = DiskSnapshot::open(&path).await.unwrap();
        registry
            .append_output(&id, ExecOutputStream::Stdout, "later".into())
            .await
            .unwrap();
        assert_eq!(snapshot.read().await.unwrap(), first);
        let next = registry.read_for_disk(&id, read.next_seq).await.unwrap();
        assert_eq!(next.chunks.len(), 1);
        assert_eq!(next.chunks[0].text, "later");
        let snapshot = DiskSnapshot::open(&path).await.unwrap();
        tokio::fs::write(path, "short").await.unwrap();
        assert!(snapshot.read().await.unwrap_err().contains("shortened"));
    }

    #[tokio::test]
    async fn explicit_disk_read_rejects_stale_path_after_later_spill_failure() {
        let root = tempfile::tempdir().unwrap();
        let registry = ExecRegistry::with_spill_root(root.path().to_owned());
        let id = registry
            .register(
                meta("stale", ExecMode::Background, "test").with_chat_id("chat"),
                16,
            )
            .await
            .meta
            .process_id;
        let original = "x".repeat(DEFAULT_SPILL_THRESHOLD_BYTES + 1);
        registry
            .append_output(&id, ExecOutputStream::Stdout, original.clone())
            .await
            .unwrap();
        let path = registry
            .read_for_disk(&id, 0)
            .await
            .unwrap()
            .disk_log_path
            .unwrap();
        // A regular file cannot be a spill directory. The old path remains readable.
        registry
            .set_spill_target_for_test(&id, SpillTarget::with_root(path.clone(), "chat", &id))
            .await
            .unwrap();
        registry
            .append_output(&id, ExecOutputStream::Stdout, "new".into())
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(registry.disk_log_path(&id).await, Some(path));
        for since in [0, 1] {
            let error = registry.read_for_disk(&id, since).await.unwrap_err();
            assert!(
                error.contains("failed to persist process output to disk"),
                "{error}"
            );
        }
        assert_eq!(
            registry.read_complete(&id, 1, None).await.unwrap().chunks[0].text,
            "new"
        );
    }

    #[tokio::test]
    async fn spill_logs_go_under_the_registry_spill_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("exec");
        let registry = ExecRegistry::with_spill_root(root.clone());
        let process = registry
            .register(
                meta("exec_spill_root", ExecMode::Background, "noisy").with_chat_id("chat-root"),
                16,
            )
            .await;
        let process_id = process.meta.process_id.clone();
        let text = "z".repeat(DEFAULT_SPILL_THRESHOLD_BYTES + 1);
        registry
            .append_output(&process_id, ExecOutputStream::Stdout, text.clone())
            .await
            .unwrap();
        let path = registry
            .disk_log_path(&process_id)
            .await
            .expect("spill path");
        assert_eq!(
            path,
            SpillTarget::with_root(root, "chat-root", &process_id).path()
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }

    #[tokio::test]
    async fn test_service_restart_spill_log_is_truncated() {
        let registry = ExecRegistry::new();
        let first = registry
            .register(
                meta("exec_service_reused", ExecMode::Service, "server")
                    .with_chat_id("chat-service")
                    .with_service_name("api"),
                16,
            )
            .await;
        let process_id = first.meta.process_id.clone();
        let temp = tempfile::tempdir().unwrap();
        let spill_target =
            SpillTarget::with_root(temp.path().to_path_buf(), "chat-service", &process_id);
        registry
            .set_spill_target_for_test(&process_id, spill_target.clone())
            .await
            .unwrap();
        let old_text = format!(
            "old log line\n{}",
            "x".repeat(DEFAULT_SPILL_THRESHOLD_BYTES)
        );
        registry
            .append_output(&process_id, ExecOutputStream::Stdout, old_text)
            .await
            .unwrap();
        let first_path = registry
            .disk_log_path(&process_id)
            .await
            .expect("first spill path");
        registry.mark_exited(&process_id, Some(0)).await.unwrap();

        let second = registry
            .register(
                meta("exec_service_reused", ExecMode::Service, "server")
                    .with_chat_id("chat-service")
                    .with_service_name("api"),
                16,
            )
            .await;
        assert_eq!(second.meta.process_id, process_id);
        registry
            .set_spill_target_for_test(&process_id, spill_target.clone())
            .await
            .unwrap();
        let new_text = format!(
            "new log line\n{}",
            "y".repeat(DEFAULT_SPILL_THRESHOLD_BYTES)
        );
        registry
            .append_output(&process_id, ExecOutputStream::Stdout, new_text.clone())
            .await
            .unwrap();
        let second_path = registry
            .disk_log_path(&process_id)
            .await
            .expect("second spill path");

        assert_eq!(first_path, spill_target.path());
        assert_eq!(second_path, spill_target.path());
        let persisted = std::fs::read_to_string(second_path).unwrap();
        assert_eq!(persisted, new_text);
        assert!(!persisted.contains("old log line"));
    }

    #[tokio::test]
    async fn test_output_append_and_read_cursor() {
        let registry = ExecRegistry::new();
        let snapshot = registry
            .register(meta("exec_out", ExecMode::Foreground, "echo hi"), 4096)
            .await;
        let process_id = snapshot.meta.process_id;

        let first = registry
            .append_output(&process_id, ExecOutputStream::Stdout, "hello".to_string())
            .await
            .unwrap();
        let second = registry
            .append_output(&process_id, ExecOutputStream::Stderr, "warn".to_string())
            .await
            .unwrap();
        assert_eq!(first.seq, 0);
        assert_eq!(second.seq, 1);

        let all = registry.read(&process_id, 0, None).await;
        assert!(all.found);
        assert_eq!(all.chunks.len(), 2);
        assert_eq!(all.next_seq, 2);
        assert_eq!(all.latest_seq, 2);

        let partial = registry.read(&process_id, 1, Some(1)).await;
        assert_eq!(partial.chunks, vec![second]);
        assert_eq!(partial.next_seq, 2);
    }

    #[tokio::test]
    async fn complete_read_replays_evicted_streams_and_respects_requested_range() {
        let root = tempfile::tempdir().unwrap();
        let registry = ExecRegistry::with_spill_root(root.path().to_owned());
        let id = registry
            .register(meta("replay", ExecMode::Background, "test"), 8)
            .await
            .meta
            .process_id;
        let wide = format!(
            "prefix{}suffix\r\n",
            "λ".repeat(DEFAULT_SPILL_THRESHOLD_BYTES)
        );
        for (stream, text) in [
            (ExecOutputStream::Stdout, "first"),
            (ExecOutputStream::Stderr, wide.as_str()),
            (ExecOutputStream::Stdout, "last"),
        ] {
            registry
                .append_output(&id, stream, text.into())
                .await
                .unwrap();
        }
        assert!(registry.read(&id, 0, None).await.is_truncated);
        let full = registry.read_complete(&id, 0, None).await.unwrap();
        assert!(!full.is_truncated);
        assert_eq!(full.chunks.len(), 3);
        assert_eq!(full.chunks[0].text, "first");
        assert_eq!(full.chunks[1].stream, ExecOutputStream::Stderr);
        assert_eq!(full.chunks[1].text, wide);
        assert_eq!(full.chunks[2].text, "last");
        let page = registry.read_complete(&id, 1, Some(1)).await.unwrap();
        assert_eq!(page.chunks, full.chunks[1..2]);
        assert_eq!(page.next_seq, 2);
    }

    #[tokio::test]
    async fn complete_read_reports_capture_failure_instead_of_returning_the_ring() {
        let root = tempfile::NamedTempFile::new().unwrap();
        let registry = ExecRegistry::with_spill_root(root.path().to_owned());
        let id = registry
            .register(meta("failed", ExecMode::Background, "test"), 8)
            .await
            .meta
            .process_id;
        registry
            .append_output(
                &id,
                ExecOutputStream::Stdout,
                "x".repeat(DEFAULT_SPILL_THRESHOLD_BYTES),
            )
            .await
            .unwrap();
        let error = registry.read_complete(&id, 0, None).await.unwrap_err();
        assert!(
            error.contains("failed to capture process output"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn append_with_raw_keeps_exact_bytes_for_tty_and_cursor_advances() {
        let registry = ExecRegistry::new();
        let snapshot = registry
            .register(
                meta("exec_tty_raw", ExecMode::Interactive, "bash -l").with_tty(true),
                4096,
            )
            .await;
        let process_id = snapshot.meta.process_id;

        registry
            .append_output_with_raw(
                &process_id,
                ExecOutputStream::Combined,
                "a\nred\n".to_string(),
                "a\r\n\x1b[31mred\x1b[0m\r\n",
            )
            .await
            .unwrap();

        let first = registry.read_raw_since(&process_id, 0, None).await.unwrap();
        assert_eq!(first.text, "a\r\n\x1b[31mred\x1b[0m\r\n");
        assert_eq!(first.start_offset, 0);
        assert_eq!(first.new_offset, first.text.len() as u64);

        registry
            .append_output_with_raw(
                &process_id,
                ExecOutputStream::Combined,
                "b\n".to_string(),
                "b\r\n",
            )
            .await
            .unwrap();
        let second = registry
            .read_raw_since(&process_id, first.new_offset, None)
            .await
            .unwrap();
        assert_eq!(second.text, "b\r\n");
        assert_eq!(second.start_offset, first.new_offset);

        let transcript = registry.read(&process_id, 0, None).await;
        let transcript_text = transcript
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<String>();
        assert_eq!(transcript_text, "a\nred\nb\n");
        let output = registry.read_raw_capture(&process_id).await.unwrap();
        assert_eq!(output.stdout, transcript_text);
        assert!(output.stderr.is_empty());
    }

    #[tokio::test]
    async fn process_completion_broadcasts_background_terminal_status_with_chat_id() {
        let registry = ExecRegistry::new();
        let mut rx = registry.subscribe_completion();
        let snapshot = registry
            .register(
                meta("exec_notify_background", ExecMode::Background, "sleep 1")
                    .with_chat_id("chat-notify")
                    .with_short_description("notify background".to_string()),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let process_id = snapshot.meta.process_id;

        registry.mark_started(&process_id).await.unwrap();
        registry.mark_exited(&process_id, Some(7)).await.unwrap();

        let event = rx.recv().await.unwrap();
        assert_eq!(event.process_id, process_id);
        assert_eq!(event.chat_id, "chat-notify");
        assert_eq!(
            event.status,
            ExecStatus::Exited {
                exit_code: Some(7)
            }
        );
        assert_eq!(event.exit_code, Some(7));
        assert!(event.duration_ms.is_some());
        assert_eq!(event.short_description, "notify background");
        assert_eq!(event.mode, ExecMode::Background);
    }

    #[tokio::test]
    async fn process_spawn_does_not_broadcast_without_chat_id() {
        let registry = ExecRegistry::new();
        let mut rx = registry.subscribe_spawn();
        let snapshot = registry
            .register(
                meta("exec_spawn_no_chat", ExecMode::Background, "sleep 1"),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let started = registry
            .mark_started(&snapshot.meta.process_id)
            .await
            .unwrap();
        registry.notify_spawn(&started);

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn process_completion_does_not_broadcast_foreground_terminal_status() {
        let registry = ExecRegistry::new();
        let mut rx = registry.subscribe_completion();
        let snapshot = registry
            .register(
                meta("exec_notify_foreground", ExecMode::Foreground, "true")
                    .with_chat_id("chat-foreground"),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let process_id = snapshot.meta.process_id;

        registry.mark_started(&process_id).await.unwrap();
        registry.mark_exited(&process_id, Some(0)).await.unwrap();

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn process_completion_broadcasts_only_once() {
        let registry = ExecRegistry::new();
        let mut rx = registry.subscribe_completion();
        let snapshot = registry
            .register(
                meta("exec_notify_once", ExecMode::Background, "sleep 1").with_chat_id("chat-once"),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let process_id = snapshot.meta.process_id;

        registry.mark_started(&process_id).await.unwrap();
        registry.mark_exited(&process_id, Some(0)).await.unwrap();
        registry
            .mark_failed(&process_id, "late".to_string())
            .await
            .unwrap();

        let event = rx.recv().await.unwrap();
        assert_eq!(event.process_id, process_id);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_terminal_status_transition_is_idempotent() {
        let registry = ExecRegistry::new();
        let snapshot = registry
            .register(
                meta("exec_race", ExecMode::Background, "sleep 1"),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let process_id = snapshot.meta.process_id;

        let exited = registry.mark_exited(&process_id, Some(0)).await.unwrap();
        let ended_at = exited.meta.ended_at_ms;
        let killed = registry.mark_killed(&process_id).await.unwrap();
        let failed = registry
            .mark_failed(&process_id, "late failure".to_string())
            .await
            .unwrap();

        assert_eq!(
            killed.status,
            ExecStatus::Exited {
                exit_code: Some(0)
            }
        );
        assert_eq!(
            failed.status,
            ExecStatus::Exited {
                exit_code: Some(0)
            }
        );
        assert_eq!(failed.meta.ended_at_ms, ended_at);
    }

    #[tokio::test]
    async fn test_wait_marks_closed_runtime_terminal() {
        let registry = ExecRegistry::new();
        let mut rx = registry.subscribe_completion();
        let snapshot = registry
            .register(
                meta("exec_dead_runtime", ExecMode::Background, "sleep 1")
                    .with_chat_id("chat-dead-runtime"),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let (control_tx, control_rx) = mpsc::channel(1);
        drop(control_rx);
        registry
            .attach_runtime(
                &snapshot.meta.process_id,
                ExecProcessRuntime {
                    control_tx,
                    terminal: Arc::new(Notify::new()),
                    stdin_writer: None,
                },
            )
            .await
            .unwrap();
        registry
            .mark_started(&snapshot.meta.process_id)
            .await
            .unwrap();

        let waited = tokio::time::timeout(
            Duration::from_millis(100),
            registry.wait(&snapshot.meta.process_id),
        )
        .await
        .expect("wait should not hang")
        .unwrap();

        assert!(waited.status.is_terminal());
        assert_eq!(
            waited.status,
            ExecStatus::Failed {
                message: "process runtime stopped before terminal status".to_string()
            }
        );

        let event = tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .expect("completion event should be emitted")
            .expect("completion event should be received");
        assert_eq!(event.process_id, snapshot.meta.process_id);
        assert_eq!(event.chat_id, "chat-dead-runtime");
        assert_eq!(event.status, waited.status);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn tool_process_write_stdin_waits_for_delayed_chunks_until_quiet_period() {
        let registry = ExecRegistry::new();
        let snapshot = registry
            .register(
                meta(
                    "exec_delayed_chunks",
                    ExecMode::Background,
                    "delayed chunks",
                ),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let process_id = snapshot.meta.process_id.clone();
        let (control_tx, _control_rx) = mpsc::channel(1);
        registry
            .attach_runtime(
                &process_id,
                ExecProcessRuntime {
                    control_tx,
                    terminal: Arc::new(Notify::new()),
                    stdin_writer: Some(Arc::new(Mutex::new(Box::new(Vec::<u8>::new())))),
                },
            )
            .await
            .unwrap();
        registry.mark_started(&process_id).await.unwrap();
        let writer_registry = registry.clone();
        let writer_process_id = process_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            writer_registry
                .append_output(
                    &writer_process_id,
                    ExecOutputStream::Combined,
                    "one\n".to_string(),
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            writer_registry
                .append_output(
                    &writer_process_id,
                    ExecOutputStream::Combined,
                    "two\n".to_string(),
                )
                .await
                .unwrap();
        });

        let result = registry.write_stdin(&process_id, "", 300).await.unwrap();

        let text = result
            .read
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<String>();
        assert_eq!(text, "one\ntwo\n");
        assert_eq!(result.chunks_returned, 2);
    }

    #[tokio::test]
    async fn test_finish_process_marks_closed_runtime_killed() {
        let registry = ExecRegistry::new();
        let snapshot = registry
            .register(
                meta("exec_dead_runtime_kill", ExecMode::Background, "sleep 1"),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let (control_tx, control_rx) = mpsc::channel(1);
        drop(control_rx);
        registry
            .attach_runtime(
                &snapshot.meta.process_id,
                ExecProcessRuntime {
                    control_tx,
                    terminal: Arc::new(Notify::new()),
                    stdin_writer: None,
                },
            )
            .await
            .unwrap();
        registry
            .mark_started(&snapshot.meta.process_id)
            .await
            .unwrap();

        let killed = tokio::time::timeout(
            Duration::from_millis(100),
            registry.kill(&snapshot.meta.process_id),
        )
        .await
        .expect("kill should not hang")
        .unwrap();

        assert_eq!(killed.status, ExecStatus::Killed);
    }

    #[tokio::test]
    async fn test_service_name_lookup_scopes_by_owner_and_workspace() {
        let registry = ExecRegistry::new();
        let first = meta("exec_service_a", ExecMode::Service, "server")
            .with_chat_id("chat-a")
            .with_service_name("api")
            .with_workspace(PathBuf::from("/workspace-a"));
        let second = meta("exec_service_b", ExecMode::Service, "server")
            .with_chat_id("chat-b")
            .with_service_name("api")
            .with_workspace(PathBuf::from("/workspace-b"));
        registry.register(first, DEFAULT_MAX_BYTES).await;
        registry.register(second, DEFAULT_MAX_BYTES).await;

        let found = registry
            .find_service(
                ExecServiceLookup::new("api")
                    .with_chat_id("chat-b")
                    .with_workspace(PathBuf::from("/workspace-b")),
            )
            .await
            .expect("service found");
        assert_eq!(
            found.meta.process_id,
            ExecProcessId("exec_service_b".to_string())
        );

        let missing = registry
            .find_service(
                ExecServiceLookup::new("api")
                    .with_chat_id("chat-a")
                    .with_workspace(PathBuf::from("/workspace-b")),
            )
            .await;
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn remove_by_owner_kills_active_processes() {
        let registry = ExecRegistry::new();
        let first = registry
            .spawn(
                crate::ExecSpawnRequest::background(long_running_command()).with_owner(
                    ExecOwnerMeta {
                        chat_id: Some("chat-drop".to_string()),
                        ..ExecOwnerMeta::default()
                    },
                ),
            )
            .await
            .unwrap();
        let second = registry
            .spawn(
                crate::ExecSpawnRequest::background(long_running_command()).with_owner(
                    ExecOwnerMeta {
                        chat_id: Some("chat-drop".to_string()),
                        ..ExecOwnerMeta::default()
                    },
                ),
            )
            .await
            .unwrap();

        let removed = registry
            .remove_by_owner(ExecProcessFilter {
                chat_id: Some("chat-drop".to_string()),
                ..ExecProcessFilter::default()
            })
            .await
            .unwrap();

        assert_eq!(removed.len(), 2);
        assert!(removed
            .iter()
            .all(|snapshot| snapshot.status == ExecStatus::Killed));
        assert!(registry
            .get(&first.snapshot.meta.process_id)
            .await
            .is_none());
        assert!(registry
            .get(&second.snapshot.meta.process_id)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn cleanup_shutdown_aborts_and_joins_monitor_tasks() {
        let registry = ExecRegistry::new();
        let dropped = Arc::new(AtomicBool::new(false));
        let task_dropped = dropped.clone();
        registry
            .track_monitor_task(async move {
                let _signal = DropSignal(task_dropped);
                std::future::pending::<()>().await;
            })
            .await;
        tokio::task::yield_now().await;

        let summary = registry.cleanup_shutdown(Duration::from_millis(10)).await;

        assert_eq!(summary.monitor_joined_count, 0);
        assert_eq!(summary.monitor_aborted_count, 1);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_cleanup_shutdown_kills_registered_child() {
        let registry = ExecRegistry::new();
        let mut command = if cfg!(target_os = "windows") {
            let mut command = tokio::process::Command::new("powershell.exe");
            command
                .arg("-NoProfile")
                .arg("-Command")
                .arg("Start-Sleep -Seconds 30");
            command
        } else {
            let mut command = tokio::process::Command::new("sh");
            command.arg("-c").arg("sleep 30");
            command
        };
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn child");
        let snapshot = registry
            .register_isolated_child(
                meta("exec_cleanup_child", ExecMode::Background, "sleep 30"),
                DEFAULT_MAX_BYTES,
                child,
            )
            .await
            .unwrap();
        registry
            .mark_started(&snapshot.meta.process_id)
            .await
            .unwrap();

        let summary = registry.cleanup_shutdown(Duration::from_secs(2)).await;

        assert_eq!(summary.removed_count, 1);
        assert_eq!(summary.child_stop_attempts, 1);
        assert_eq!(summary.child_stopped_count, 1);
        assert_eq!(summary.child_failed_count, 0);
        assert_eq!(summary.child_timed_out_count, 0);
        assert!(registry.get(&snapshot.meta.process_id).await.is_none());
    }

    #[tokio::test]
    async fn cleanup_timeout_keeps_record() {
        let registry = ExecRegistry::new();
        let mut command = if cfg!(target_os = "windows") {
            let mut command = tokio::process::Command::new("powershell.exe");
            command.arg("-Command").arg("Start-Sleep -Seconds 30");
            command
        } else {
            let mut command = tokio::process::Command::new("sleep");
            command.arg("30");
            command
        };
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn child");
        let child_id = child.id().expect("child id");
        let snapshot = registry
            .register_isolated_child(
                meta(
                    &format!("exec_cleanup_timeout_pid_{child_id}"),
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                child,
            )
            .await
            .unwrap();
        registry
            .mark_started(&snapshot.meta.process_id)
            .await
            .unwrap();

        let summary = registry.cleanup_shutdown(Duration::ZERO).await;
        let retained = registry.get(&snapshot.meta.process_id).await.unwrap();

        assert_eq!(summary.removed_count, 0);
        assert_eq!(summary.child_stop_attempts, 1);
        assert_eq!(summary.child_stopped_count, 0);
        assert_eq!(summary.child_timed_out_count, 1);
        assert!(matches!(retained.status, ExecStatus::Failed { .. }));
        #[cfg(not(unix))]
        let _ = child_id;
        #[cfg(unix)]
        assert!(process_exists(child_id));
        let _ = registry.remove(&snapshot.meta.process_id).await;
    }

    #[tokio::test]
    async fn test_cleanup_shutdown_kills_runtime_background_process() {
        let registry = ExecRegistry::new();
        let result = registry
            .spawn(crate::ExecSpawnRequest::background(long_running_command()))
            .await
            .unwrap();
        let process_id = result.snapshot.meta.process_id.clone();
        assert_eq!(result.snapshot.status, ExecStatus::Running);

        // Generous grace so spawn -> SIGKILL -> reap completes even on slow emulated CI
        // runners (e.g. cross/QEMU aarch64), where a 2s window races the process teardown.
        let summary = registry.cleanup_shutdown(Duration::from_secs(30)).await;

        assert_eq!(summary.removed_count, 1);
        assert_eq!(summary.runtime_stop_attempts, 1);
        assert_eq!(summary.runtime_stopped_count, 1);
        assert_eq!(summary.runtime_failed_count, 0);
        assert_eq!(summary.runtime_timed_out_count, 0);
        assert_eq!(
            summary.monitor_joined_count + summary.monitor_aborted_count,
            1
        );
        assert!(registry.get(&process_id).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remove_kills_registered_child() {
        let registry = ExecRegistry::new();
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("sleep 30");
        unsafe {
            command.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn child");
        let child_pid = child.id().expect("child pid");
        let snapshot = registry
            .register_isolated_child(
                meta("exec_remove_child", ExecMode::Background, "sleep 30"),
                DEFAULT_MAX_BYTES,
                child,
            )
            .await
            .unwrap();
        registry
            .mark_started(&snapshot.meta.process_id)
            .await
            .unwrap();

        assert!(process_exists(child_pid));
        registry.remove(&snapshot.meta.process_id).await.unwrap();
        assert!(!process_exists(child_pid));
        assert!(registry.get(&snapshot.meta.process_id).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remove_group_kill_failure_is_not_reported_as_success() {
        let registry = ExecRegistry::new();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("30");
        let child = command.spawn().expect("spawn child");
        let child_pid = child.id().expect("child pid");
        let snapshot = registry
            .register_isolated_child(
                meta(
                    "exec_remove_group_kill_fail",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                child,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();

        let error = registry.remove(&process_id).await.unwrap_err();

        assert!(error.contains("No such process") || error.contains("not found"));
        assert!(wait_until_process_exits(child_pid).await);
        let retained = registry.get(&process_id).await.unwrap();
        assert!(matches!(retained.status, ExecStatus::Failed { .. }));
        let _ = registry.remove(&process_id).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_group_kill_failure_is_not_reported_as_success() {
        let registry = ExecRegistry::new();
        let mut command = tokio::process::Command::new("sleep");
        command.arg("30");
        let child = command.spawn().expect("spawn child");
        let child_pid = child.id().expect("child pid");
        let snapshot = registry
            .register_isolated_child(
                meta(
                    "exec_shutdown_group_kill_fail",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                child,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();

        let summary = registry.cleanup_shutdown(Duration::from_secs(2)).await;

        assert_eq!(summary.removed_count, 0);
        assert_eq!(summary.child_stop_attempts, 1);
        assert_eq!(summary.child_stopped_count, 0);
        assert_eq!(summary.child_failed_count, 1);
        assert!(wait_until_process_exits(child_pid).await);
        let retained = registry.get(&process_id).await.unwrap();
        assert!(matches!(retained.status, ExecStatus::Failed { .. }));
        let _ = registry.remove(&process_id).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_failed_with_child_is_killed_on_remove() {
        let registry = ExecRegistry::new();
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("sleep 30");
        unsafe {
            command.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn child");
        let child_pid = child.id().expect("child pid");
        let snapshot = registry
            .register_isolated_child(
                meta("exec_terminal_child", ExecMode::Background, "sleep 30"),
                DEFAULT_MAX_BYTES,
                child,
            )
            .await
            .unwrap();
        registry
            .mark_started(&snapshot.meta.process_id)
            .await
            .unwrap();
        let summary = registry.cleanup_shutdown(Duration::ZERO).await;
        assert_eq!(summary.child_timed_out_count, 1);
        let retained = registry.get(&snapshot.meta.process_id).await.unwrap();
        assert!(matches!(retained.status, ExecStatus::Failed { .. }));
        assert!(process_exists(child_pid));

        registry.remove(&snapshot.meta.process_id).await.unwrap();
        assert!(!process_exists(child_pid));
        assert!(registry.get(&snapshot.meta.process_id).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keep_remove_failure_restores_child_for_retry() {
        let registry = ExecRegistry::new();
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("sleep 30");
        unsafe {
            command.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let child = command.spawn().expect("spawn child");
        let child_pid = child.id().expect("child pid");
        let snapshot = registry
            .register_isolated_child(
                meta("exec_restore_child_retry", ExecMode::Background, "sleep 30"),
                DEFAULT_MAX_BYTES,
                child,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();

        let target = registry.remove_target(&process_id).await.unwrap();
        let extracted_child = target.child;

        registry
            .keep_remove_failure(&process_id, "remove timed out".to_string(), extracted_child)
            .await;

        let retained = registry.get(&process_id).await.unwrap();
        assert!(matches!(retained.status, ExecStatus::Failed { .. }));
        assert!(process_exists(child_pid));

        registry.remove(&process_id).await.unwrap();
        assert!(registry.get(&process_id).await.is_none());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!process_exists(child_pid));
    }

    #[tokio::test]
    async fn detached_foreground_completion_is_once_in_either_terminal_order() {
        for terminal_first in [false, true] {
            let registry = ExecRegistry::new();
            let mut events = registry.subscribe_completion();
            let snapshot = registry
                .register(
                    meta("exec_detach_race", ExecMode::Foreground, "sensitive-output")
                        .with_chat_id("chat"),
                    DEFAULT_MAX_BYTES,
                )
                .await;
            let id = snapshot.meta.process_id;
            registry.mark_started(&id).await.unwrap();
            if terminal_first {
                registry.mark_exited(&id, Some(0)).await.unwrap();
            }
            registry.detach_foreground(&id).await.unwrap();
            if !terminal_first {
                registry.mark_exited(&id, Some(0)).await.unwrap();
            }
            registry.detach_foreground(&id).await.unwrap();
            registry.mark_exited(&id, Some(0)).await.unwrap();
            let event = events.try_recv().unwrap();
            assert_eq!(event.process_id, id);
            assert_eq!(event.mode, ExecMode::Foreground);
            assert_eq!(event.exit_code, Some(0));
            assert!(events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn register_does_not_overwrite_terminal_record_with_retained_child() {
        let registry = ExecRegistry::new();
        let snapshot = registry
            .register(
                meta(
                    "exec_retain_overwrite_guard",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();

        let mut command = if cfg!(target_os = "windows") {
            let mut cmd = tokio::process::Command::new("powershell.exe");
            cmd.arg("-Command").arg("Start-Sleep 30");
            cmd
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg("sleep 30");
            cmd
        };
        let child = command.spawn().expect("spawn child");
        registry
            .keep_cleanup_failure(&process_id, "timed out".to_string(), Some(child))
            .await;

        let retained = registry.get(&process_id).await.unwrap();
        assert!(matches!(retained.status, ExecStatus::Failed { .. }));

        let replacement = registry
            .register(
                meta(
                    "exec_retain_overwrite_guard",
                    ExecMode::Background,
                    "echo replacement",
                ),
                DEFAULT_MAX_BYTES,
            )
            .await;

        let stored = registry.get(&process_id).await.unwrap();
        assert_eq!(replacement.meta.command, "sleep 30");
        assert_eq!(stored.meta.command, "sleep 30");
        let _ = registry.remove(&process_id).await;
    }

    #[tokio::test]
    async fn register_new_with_runtime_rejects_retained_cleanup_record() {
        let registry = ExecRegistry::new();
        let snapshot = registry
            .register(
                meta(
                    "exec_runtime_retain_guard",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
            )
            .await;
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();

        let mut command = if cfg!(target_os = "windows") {
            let mut cmd = tokio::process::Command::new("powershell.exe");
            cmd.arg("-Command").arg("Start-Sleep 30");
            cmd
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg("sleep 30");
            cmd
        };
        let child = command.spawn().expect("spawn child");
        registry
            .keep_cleanup_failure(&process_id, "timed out".to_string(), Some(child))
            .await;

        let (control_tx, _control_rx) = mpsc::channel(1);
        let runtime = ExecProcessRuntime {
            control_tx,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let result = registry
            .register_new_with_runtime(
                meta(
                    "exec_runtime_retain_guard",
                    ExecMode::Background,
                    "echo replacement",
                ),
                DEFAULT_MAX_BYTES,
                runtime,
                false,
            )
            .await;

        assert!(result.is_err());
        let stored = registry.get(&process_id).await.unwrap();
        assert_eq!(stored.meta.command, "sleep 30");
        let _ = registry.remove(&process_id).await;
    }

    #[tokio::test]
    async fn register_does_not_overwrite_terminal_record_with_retained_runtime() {
        let registry = ExecRegistry::new();
        let (control_tx, _control_rx) = mpsc::channel(1);
        let runtime = ExecProcessRuntime {
            control_tx,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let snapshot = registry
            .register_new_with_runtime(
                meta(
                    "exec_runtime_retain_reg_guard",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                runtime,
                false,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();
        registry
            .mark_failed(&process_id, "simulated failure".to_string())
            .await
            .unwrap();

        let retained = registry.get(&process_id).await.unwrap();
        assert!(matches!(retained.status, ExecStatus::Failed { .. }));

        let replacement = registry
            .register(
                meta(
                    "exec_runtime_retain_reg_guard",
                    ExecMode::Background,
                    "echo replacement",
                ),
                DEFAULT_MAX_BYTES,
            )
            .await;

        let stored = registry.get(&process_id).await.unwrap();
        assert_eq!(replacement.meta.command, "sleep 30");
        assert_eq!(stored.meta.command, "sleep 30");
    }

    #[tokio::test]
    async fn register_new_with_runtime_rejects_retained_runtime_record() {
        let registry = ExecRegistry::new();
        let (control_tx, _control_rx) = mpsc::channel(1);
        let runtime = ExecProcessRuntime {
            control_tx,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let snapshot = registry
            .register_new_with_runtime(
                meta(
                    "exec_runtime_retain_rwr_guard",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                runtime,
                false,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();
        registry
            .mark_failed(&process_id, "simulated failure".to_string())
            .await
            .unwrap();

        let retained = registry.get(&process_id).await.unwrap();
        assert!(matches!(retained.status, ExecStatus::Failed { .. }));

        let (control_tx2, _control_rx2) = mpsc::channel(1);
        let runtime2 = ExecProcessRuntime {
            control_tx: control_tx2,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let result = registry
            .register_new_with_runtime(
                meta(
                    "exec_runtime_retain_rwr_guard",
                    ExecMode::Background,
                    "echo replacement",
                ),
                DEFAULT_MAX_BYTES,
                runtime2,
                false,
            )
            .await;

        assert!(result.is_err());
        let stored = registry.get(&process_id).await.unwrap();
        assert_eq!(stored.meta.command, "sleep 30");
    }

    #[tokio::test]
    async fn terminal_failed_runtime_remove_sends_kill_and_retains_on_no_response() {
        let registry = ExecRegistry::new();
        let (control_tx, mut control_rx) = mpsc::channel::<ExecProcessCommand>(1);
        let runtime = ExecProcessRuntime {
            control_tx,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let snapshot = registry
            .register_new_with_runtime(
                meta(
                    "exec_terminal_runtime_kill",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                runtime,
                false,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();
        registry
            .mark_failed(&process_id, "simulated failure".to_string())
            .await
            .unwrap();

        let result = registry.remove(&process_id).await;

        let kill_received = matches!(control_rx.try_recv(), Ok(ExecProcessCommand::Kill { .. }));
        assert!(
            kill_received,
            "Kill command must be sent to runtime on remove"
        );
        assert!(
            result.is_err(),
            "remove must fail when runtime does not respond"
        );
        assert!(
            registry.get(&process_id).await.is_some(),
            "record must be retained after failed remove"
        );
    }

    #[tokio::test]
    async fn kill_terminal_failed_runtime_returns_cleanup_error() {
        let registry = ExecRegistry::new();
        let (control_tx, _control_rx) = mpsc::channel::<ExecProcessCommand>(1);
        let runtime = ExecProcessRuntime {
            control_tx,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let snapshot = registry
            .register_new_with_runtime(
                meta(
                    "exec_terminal_runtime_kill_error",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                runtime,
                false,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();
        registry
            .mark_failed(&process_id, "simulated failure".to_string())
            .await
            .unwrap();

        let error = registry.kill(&process_id).await.unwrap_err();

        assert!(error.contains("already terminal"));
        assert!(error.contains("remove()"));
        assert!(registry.get(&process_id).await.is_some());
        drop(_control_rx);
        let _ = registry.remove(&process_id).await;
    }

    #[tokio::test]
    async fn cleanup_shutdown_terminal_failed_runtime_retains_on_kill_error() {
        let registry = ExecRegistry::new();
        let (control_tx, mut control_rx) = mpsc::channel::<ExecProcessCommand>(1);
        let runtime = ExecProcessRuntime {
            control_tx,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let snapshot = registry
            .register_new_with_runtime(
                meta("exec_td_rt_fail_cleanup", ExecMode::Background, "sleep 30"),
                DEFAULT_MAX_BYTES,
                runtime,
                false,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();
        registry
            .mark_failed(&process_id, "simulated failure".to_string())
            .await
            .unwrap();

        let responder = tokio::spawn(async move {
            match control_rx.recv().await {
                Some(ExecProcessCommand::Kill {
                    response,
                }) => {
                    let _ = response.send(Err("already stopped".to_string()));
                    true
                }
                _ => false,
            }
        });

        let summary = registry.cleanup_shutdown(Duration::from_millis(500)).await;

        assert!(
            responder.await.unwrap(),
            "Kill must be sent to terminal runtime"
        );
        assert_eq!(summary.runtime_stop_attempts, 1);
        assert_eq!(summary.runtime_stopped_count, 0);
        assert_eq!(summary.runtime_failed_count, 1);
        assert_eq!(summary.removed_count, 0);
        let retained = registry.get(&process_id).await.unwrap();
        assert!(matches!(
            retained.status,
            ExecStatus::Failed { message } if message == "already stopped"
        ));
    }

    #[tokio::test]
    async fn cleanup_shutdown_terminal_timed_out_runtime_retains_on_no_response() {
        let registry = ExecRegistry::new();
        let (control_tx, _control_rx) = mpsc::channel::<ExecProcessCommand>(1);
        let runtime = ExecProcessRuntime {
            control_tx,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let snapshot = registry
            .register_new_with_runtime(
                meta(
                    "exec_td_rt_timeout_cleanup",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                runtime,
                false,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();
        registry.mark_timed_out(&process_id).await.unwrap();

        let summary = registry.cleanup_shutdown(Duration::from_millis(10)).await;

        assert_eq!(summary.runtime_stop_attempts, 1);
        assert_eq!(summary.runtime_timed_out_count, 1);
        assert_eq!(summary.removed_count, 0);
        let retained = registry.get(&process_id).await;
        assert!(retained.is_some());
        assert!(matches!(
            retained.unwrap().status,
            ExecStatus::Failed { .. }
        ));
    }

    #[tokio::test]
    async fn terminal_runtime_remove_can_retry_after_timeout() {
        let registry = ExecRegistry::new();
        let (control_tx, mut control_rx) = mpsc::channel::<ExecProcessCommand>(2);
        let runtime = ExecProcessRuntime {
            control_tx,
            terminal: Arc::new(Notify::new()),
            stdin_writer: None,
        };
        let snapshot = registry
            .register_new_with_runtime(
                meta(
                    "exec_terminal_runtime_retry",
                    ExecMode::Background,
                    "sleep 30",
                ),
                DEFAULT_MAX_BYTES,
                runtime,
                false,
            )
            .await
            .unwrap();
        let process_id = snapshot.meta.process_id.clone();
        registry.mark_started(&process_id).await.unwrap();
        registry
            .mark_failed(&process_id, "simulated failure".to_string())
            .await
            .unwrap();

        let first_result = registry.remove(&process_id).await;
        assert!(
            first_result.is_err(),
            "first remove must fail when runtime does not respond"
        );
        assert!(
            registry.get(&process_id).await.is_some(),
            "record must be retained after first failed remove"
        );

        let _ = control_rx.try_recv();
        drop(control_rx);

        let second_result = registry.remove(&process_id).await;
        assert!(
            second_result.unwrap().is_some(),
            "second remove must succeed when runtime channel is closed"
        );
        assert!(
            registry.get(&process_id).await.is_none(),
            "record must be gone after second remove"
        );
    }
    #[derive(Debug)]
    struct CountSettlement(std::sync::atomic::AtomicUsize);
    impl crate::types::ExecLifecycleGuard for CountSettlement {
        fn settle(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn execution_guard_waits_for_monitor_not_terminal_and_rejects_old_control() {
        let registry = ExecRegistry::new();
        let (meta, tx, _rx) = registry.lifecycle_test_runtime("guard-control").await;
        let handle = registry.execution_handle(&meta).await.unwrap();
        registry.mark_started(&meta.process_id).await.unwrap();
        let guard = Arc::new(CountSettlement(std::sync::atomic::AtomicUsize::new(0)));
        let mut wrong_owner = handle.clone();
        wrong_owner.meta.owner.tool_call_id = Some("other-tool".into());
        let mut wrong_mode = handle.clone();
        wrong_mode.meta.mode = ExecMode::Background;
        let mut wrong_incarnation = handle.clone();
        wrong_incarnation.meta.created_at_ms += 1;
        for invalid in [wrong_owner, wrong_mode, wrong_incarnation] {
            assert!(registry
                .attach_execution_guard(&invalid, guard.clone())
                .await
                .is_err());
        }
        assert_eq!(guard.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        registry
            .attach_execution_guard(&handle, guard.clone())
            .await
            .unwrap();
        registry
            .complete_status(&meta.process_id, &tx, ExecStatus::Killed)
            .await
            .unwrap();
        assert_eq!(guard.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        let (other, _other_rx) = mpsc::channel(8);
        registry.monitor_quiesced(&meta.process_id, &other).await;
        assert_eq!(guard.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        registry.monitor_quiesced(&meta.process_id, &tx).await;
        assert_eq!(guard.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        let late = Arc::new(CountSettlement(std::sync::atomic::AtomicUsize::new(0)));
        registry
            .attach_execution_guard(&handle, late.clone())
            .await
            .unwrap();
        assert_eq!(late.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        registry
            .attach_runtime(
                &meta.process_id,
                ExecProcessRuntime {
                    control_tx: other,
                    terminal: Arc::new(Notify::new()),
                    stdin_writer: None,
                },
            )
            .await
            .unwrap();
        assert!(registry
            .attach_execution_guard(&handle, late.clone())
            .await
            .is_err());
        assert_eq!(late.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
