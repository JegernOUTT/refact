use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use refact_python_kernel::client::{
    running_image_program, ClientEvent, ClientOptions, KernelClient, RunningImageError,
    WorkerCommand,
};
use refact_python_kernel::protocol::{
    KernelCommand, KernelEvent, VariableSize, MAX_CAPTURE_BYTES, SNAPSHOT_CHUNK_BYTES,
};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::task::JoinHandle;

use super::ProjectSettingsRead;
use crate::app_state::AppState;
use super::workspace::{
    interrupted, pause_point, NewState, PersistOutcome, Pin, PinnedState, PythonWorkspace,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonBusy {
    pub job_id: String,
    pub tool_call_id: String,
}
impl std::fmt::Display for PythonBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Python job {} (tool call {}) is still running; its result arrives in this chat by itself and starts your next turn, so do not poll for it. Use tool_job only to cancel it",
            self.job_id, self.tool_call_id
        )
    }
}
impl std::error::Error for PythonBusy {}

#[derive(Debug)]
pub struct SessionStart {
    pub restored: bool,
    pub reset_reason: Option<String>,
    /// What this start tells about the state that is not a reset: variables a fork did not
    /// copy, a closed session's unsaved changes, a saved state that could not be read.
    pub notes: Vec<String>,
}

#[derive(Clone, Copy, Default)]
pub enum WorkerBackend {
    #[default]
    Process,
    InThread,
}

struct QueuedTurn {
    id: u64,
    call: String,
    recovery: bool,
    ready: oneshot::Sender<Result<(), PythonBusy>>,
}

struct Queue {
    active: Option<u64>,
    active_call: Option<String>,
    next: u64,
    background: Option<PythonBusy>,
    waiting: VecDeque<QueuedTurn>,
    used: Instant,
}
struct Session {
    client: Option<KernelClient>,
    workspace: Option<PythonWorkspace>,
    max_state_bytes: u64,
    last_run_id: String,
    reset_reason: Option<String>,
    spawned_root: PathBuf,
    last_bytes: Option<u64>,
    /// A run reached the worker since the last save.
    dirty: bool,
    oversize_capture: Option<u64>,
    /// State size at the last large-state note.
    noted_bytes: Option<u64>,
    /// Notes the next start reports.
    notes: Vec<String>,
    /// The worker started empty because the saved state could not be read: it serves one run
    /// and is never saved over that state.
    keep_saved: bool,
}
impl Session {
    /// The fields that belong to the generation the worker was loaded from.
    fn forget_generation(&mut self) {
        self.last_run_id.clear();
        self.last_bytes = None;
        self.oversize_capture = None;
        self.noted_bytes = None;
    }
}
struct CapturedState {
    workspace: PythonWorkspace,
    generation: u64,
    epoch: u64,
    data: Vec<u8>,
    state: NewState,
}

#[derive(Default)]
struct StatePublication {
    pending: Option<CapturedState>,
    running: bool,
    latest: Option<u64>,
    saved: Option<u64>,
    failed: bool,
}

struct Slot {
    deleted: std::sync::atomic::AtomicBool,
    live: std::sync::atomic::AtomicBool,
    kill: Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>,
    queue: Mutex<Queue>,
    session: Arc<AsyncMutex<Session>>,
    last_reset: Mutex<Option<String>>,
    start_failure: Mutex<Option<(Instant, String)>>,
    last_restored: std::sync::atomic::AtomicBool,
    projection_owner: Mutex<Option<(uuid::Uuid, PathBuf)>>,
    state_epoch: AtomicU64,
    state_publication: Mutex<StatePublication>,
    state_changed: tokio::sync::Notify,
}
impl Slot {
    fn invalidate_publication(&self) {
        self.state_epoch.fetch_add(1, Ordering::AcqRel);
        let mut state = self.state_publication.lock().unwrap();
        state.pending = None;
        state.latest = None;
        state.saved = None;
        state.failed = false;
    }

    fn is_idle_worker(&self, queue: &Queue) -> bool {
        queue.active.is_none() && self.has_live_worker()
    }

    fn has_live_worker(&self) -> bool {
        self.live.load(Ordering::SeqCst)
            && self
                .kill
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|kill| !kill.is_closed())
    }
}

#[derive(Default)]
struct IdleRecycler {
    task: Option<(mpsc::Sender<()>, JoinHandle<()>)>,
    closed: bool,
}
impl Drop for IdleRecycler {
    fn drop(&mut self) {
        if let Some((_, task)) = &self.task {
            task.abort();
        }
    }
}

struct Inner {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    idle_recycler: Mutex<IdleRecycler>,
    idle_cap: AtomicUsize,
    worker_start_failure: Mutex<Option<String>>,
    backend: WorkerBackend,
    changes: super::approvals::WorkspaceChanges,
    workspace_writers: tokio::sync::Semaphore,
    run_writers: Arc<tokio::sync::Semaphore>,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionStatus {
    pub live: bool,
    pub running: bool,
    pub background: bool,
}

#[derive(Clone)]
pub struct KernelRegistry(Arc<Inner>);
impl Default for KernelRegistry {
    fn default() -> Self {
        Self::new(WorkerBackend::Process)
    }
}
impl KernelRegistry {
    pub fn new(backend: WorkerBackend) -> Self {
        Self(Arc::new(Inner {
            slots: Mutex::new(HashMap::new()),
            idle_recycler: Mutex::default(),
            idle_cap: AtomicUsize::new(0),
            worker_start_failure: Mutex::new(None),
            backend,
            changes: Default::default(),
            workspace_writers: tokio::sync::Semaphore::new(4),
            run_writers: Arc::new(tokio::sync::Semaphore::new(32)),
        }))
    }
    pub fn workspace_changes(&self) -> &super::approvals::WorkspaceChanges {
        &self.0.changes
    }
    pub fn workspace_changed(&self, chat_id: &str) {
        let _ = self.workspace_changes().0.send(chat_id.into());
    }

    pub fn run_publication_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.0.run_writers.clone().try_acquire_owned().ok()
    }

    pub(crate) fn state_save_status(&self, chat_id: &str) -> Option<&'static str> {
        let slot = self.0.slots.lock().unwrap().get(chat_id).cloned()?;
        let status = slot.state_publication.lock().unwrap();
        let latest = status.latest?;
        Some(if status.failed {
            "failed"
        } else if status.saved == Some(latest) {
            "saved"
        } else {
            "pending"
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn wait_for_state_publication(&self, chat_id: &str) -> &'static str {
        let slot = self.0.slots.lock().unwrap().get(chat_id).cloned().unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let changed = slot.state_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if let Some(status @ ("saved" | "failed")) = self.state_save_status(chat_id) {
                    return status;
                }
                changed.await;
            }
        })
        .await
        .unwrap()
    }
    pub fn worker_start_failure(&self) -> Option<String> {
        self.0.worker_start_failure.lock().unwrap().clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_worker_start_failure_for_test(&self, _reason: &str) {
        *self.0.worker_start_failure.lock().unwrap() = Some(ENGINE_CHANGED.into());
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_chat_worker_start_failure_for_test(&self, chat_id: &str) {
        let ticket = self.reserve_turn(chat_id, "test-start-failure");
        *ticket.slot.start_failure.lock().unwrap() =
            Some((Instant::now(), CHAT_WORKER_NOT_READY.into()));
    }
    pub fn chat_worker_start_failure(&self, chat_id: &str) -> Option<String> {
        self.chat_worker_start_failure_at(chat_id, Instant::now())
    }
    fn chat_worker_start_failure_at(&self, chat_id: &str, now: Instant) -> Option<String> {
        let slot = self.0.slots.lock().unwrap().get(chat_id).cloned()?;
        let failure = slot.start_failure.lock().unwrap();
        let (recorded_at, message) = failure.as_ref()?;
        (now.saturating_duration_since(*recorded_at) < CHAT_WORKER_START_FAILURE_TTL)
            .then(|| message.clone())
    }
    fn schedule_idle_recycle(&self) {
        let mut recycler = self.0.idle_recycler.lock().unwrap();
        if recycler.closed {
            return;
        }
        if let Some((signal, task)) = &recycler.task {
            if !task.is_finished()
                && !matches!(
                    signal.try_send(()),
                    Err(mpsc::error::TrySendError::Closed(()))
                )
            {
                return;
            }
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if let Some((_, old)) = recycler.task.take() {
            old.abort();
        }
        let (signal, _) = recycler.task.insert({
            let (signal, mut wake) = mpsc::channel(1);
            let registry = Arc::downgrade(&self.0);
            let task = runtime.spawn(async move {
                while wake.recv().await.is_some() {
                    let Some(inner) = registry.upgrade() else {
                        break;
                    };
                    KernelRegistry(inner).recycle_idle().await;
                }
            });
            (signal, task)
        });
        let _ = signal.try_send(());
    }
    async fn recycle_idle(&self) {
        let slots: Vec<_> = self
            .0
            .slots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, slot)| (id.clone(), slot.clone()))
            .collect();
        let mut idle = Vec::new();
        for (id, slot) in &slots {
            let q = slot.queue.lock().unwrap();
            if slot.is_idle_worker(&q) {
                idle.push((q.used, id.clone(), slot.clone()));
            }
        }
        idle.sort_by_key(|(used, _, _)| *used);
        for (used, id, slot) in idle {
            let Ok(mut session) = slot.session.clone().try_lock_owned() else {
                continue;
            };
            let cap = self.0.idle_cap.load(Ordering::Relaxed);
            let other_idle = slots
                .iter()
                .filter(|(_, other)| {
                    if Arc::ptr_eq(other, &slot) {
                        return false;
                    }
                    let Ok(_session) = other.session.try_lock() else {
                        return false;
                    };
                    other.is_idle_worker(&other.queue.lock().unwrap())
                })
                .take(cap)
                .count();
            if other_idle < cap {
                break;
            }
            {
                let q = slot.queue.lock().unwrap();
                let publication = slot.state_publication.lock().unwrap();
                if !slot.is_idle_worker(&q)
                    || q.used != used
                    || publication.running
                    || publication.failed
                {
                    continue;
                }
                slot.live.store(false, Ordering::SeqCst);
            }
            recycle_worker(&mut session, &slot).await;
            if slot.projection_owner.lock().unwrap().is_some() {
                self.workspace_changed(&id);
            }
        }
    }
    pub(super) async fn require_worker_ready(
        &self,
        chat_id: &str,
        root: &Path,
        memory_limit_bytes: u64,
    ) -> Result<(), String> {
        check_worker_cwd(root).map_err(|failure| failure.detail)?;
        let slot = self.0.slots.lock().unwrap().get(chat_id).cloned();
        if let Some(slot) = slot {
            if let Ok(session) = slot.session.try_lock() {
                if slot.has_live_worker() && session.spawned_root == root {
                    return Ok(());
                }
            }
        }
        // Probe the real backend without opening, resetting or consuming the chat’s saved state.
        let mut client = spawn_worker(self.0.backend, root, memory_limit_bytes)
            .map_err(|failure| failure.detail)?;
        ready(&mut client, root)
            .await
            .map_err(|error| format!("Python worker unavailable: {error}"))
    }

    fn spawn_worker(
        &self,
        slot: &Slot,
        root: &Path,
        memory_limit_bytes: u64,
    ) -> Result<KernelClient, String> {
        spawn_worker(self.0.backend, root, memory_limit_bytes)
            .map_err(|failure| self.record_spawn_failure(slot, failure))
    }
    fn record_spawn_failure(&self, slot: &Slot, failure: SpawnFailure) -> String {
        if let Some(summary) = failure.global {
            *self.0.worker_start_failure.lock().unwrap() = Some(summary);
        } else if let Some(summary) = failure.chat {
            *slot.start_failure.lock().unwrap() = Some((Instant::now(), summary));
        }
        failure.detail
    }
    async fn wait_for_worker_ready(
        &self,
        slot: &Slot,
        client: &mut KernelClient,
        dir: &Path,
    ) -> Result<(), String> {
        let result = ready(client, dir)
            .await
            .map_err(|e| format!("Failed to start Python worker: {e}"));
        if result.is_ok() {
            *self.0.worker_start_failure.lock().unwrap() = None;
        }
        *slot.start_failure.lock().unwrap() = result
            .is_err()
            .then(|| (Instant::now(), CHAT_WORKER_NOT_READY.into()));
        result
    }
    pub fn reserve_turn(&self, chat_id: &str, tool_call_id: &str) -> TurnTicket {
        self.reserve(chat_id, tool_call_id, false).0
    }

    pub fn reserve_recovery(
        &self,
        chat_id: &str,
        tool_call_id: &str,
    ) -> (TurnTicket, Option<String>) {
        self.reserve(chat_id, tool_call_id, true)
    }

    fn reserve(
        &self,
        chat_id: &str,
        tool_call_id: &str,
        recovery: bool,
    ) -> (TurnTicket, Option<String>) {
        let slot = self
            .0
            .slots
            .lock()
            .unwrap()
            .entry(chat_id.into())
            .or_insert_with(|| {
                Arc::new(Slot {
                    deleted: std::sync::atomic::AtomicBool::new(false),
                    live: std::sync::atomic::AtomicBool::new(false),
                    kill: Mutex::new(None),
                    queue: Mutex::new(Queue {
                        active: None,
                        active_call: None,
                        next: 0,
                        background: None,
                        waiting: VecDeque::new(),
                        used: Instant::now(),
                    }),
                    last_reset: Mutex::new(None),
                    start_failure: Mutex::new(None),
                    last_restored: std::sync::atomic::AtomicBool::new(false),
                    projection_owner: Mutex::new(None),
                    state_epoch: AtomicU64::new(0),
                    state_publication: Mutex::default(),
                    state_changed: tokio::sync::Notify::new(),
                    session: Arc::new(AsyncMutex::new(Session {
                        client: None,
                        workspace: None,
                        max_state_bytes: 0,
                        last_run_id: String::new(),
                        reset_reason: None,
                        spawned_root: PathBuf::new(),
                        last_bytes: None,
                        dirty: false,
                        oversize_capture: None,
                        noted_bytes: None,
                        notes: vec![],
                        keep_saved: false,
                    })),
                })
            })
            .clone();
        let (tx, rx) = oneshot::channel();
        let (id, interrupted_call) = {
            let mut q = slot.queue.lock().unwrap();
            let id = q.next;
            q.next += 1;
            let interrupted_call = recovery.then(|| q.active_call.clone()).flatten();
            if q.active.is_none() {
                q.active = Some(id);
                q.active_call = Some(tool_call_id.into());
                let _ = tx.send(Ok(()));
            } else if recovery {
                let index = q.waiting.iter().take_while(|turn| turn.recovery).count();
                q.waiting.insert(
                    index,
                    QueuedTurn {
                        id,
                        call: tool_call_id.into(),
                        recovery,
                        ready: tx,
                    },
                );
            } else if let Some(busy) = &q.background {
                let _ = tx.send(Err(busy.clone()));
            } else {
                q.waiting.push_back(QueuedTurn {
                    id,
                    call: tool_call_id.into(),
                    recovery,
                    ready: tx,
                });
            }
            (id, interrupted_call)
        };
        (
            TurnTicket {
                registry: self.clone(),
                slot,
                chat_id: chat_id.into(),
                tool_call_id: tool_call_id.into(),
                id,
                rx: Some(rx),
                transferred: false,
                recovery,
            },
            interrupted_call,
        )
    }
    pub async fn reset_reason(&self, chat_id: &str) -> Option<String> {
        let slot = self.0.slots.lock().unwrap().get(chat_id).cloned()?;
        let reason = slot.last_reset.lock().unwrap().clone();
        reason
    }
    pub fn last_run_restored(&self, chat_id: &str) -> bool {
        self.0
            .slots
            .lock()
            .unwrap()
            .get(chat_id)
            .is_some_and(|slot| slot.last_restored.load(std::sync::atomic::Ordering::SeqCst))
    }
    pub fn session_status(&self, chat_id: &str) -> SessionStatus {
        let slot = self.0.slots.lock().unwrap().get(chat_id).cloned();
        slot.as_deref()
            .map_or_else(SessionStatus::default, Self::slot_status)
    }
    pub(crate) fn bus_status(
        &self,
        chat_id: &str,
        incarnation: uuid::Uuid,
        workspace: &Path,
    ) -> Option<(SessionStatus, bool, bool)> {
        let slot = self.0.slots.lock().unwrap().get(chat_id).cloned()?;
        let owner = slot.projection_owner.lock().unwrap();
        if !owner
            .as_ref()
            .is_some_and(|(id, path)| *id == incarnation && path == workspace)
        {
            return None;
        }
        let status = Self::slot_status(&slot);
        let reset = slot.last_reset.lock().unwrap().is_some();
        let restored = slot.last_restored.load(std::sync::atomic::Ordering::SeqCst);
        Some((status, reset, restored))
    }
    fn slot_status(slot: &Slot) -> SessionStatus {
        let q = slot.queue.lock().unwrap();
        SessionStatus {
            live: slot.has_live_worker(),
            running: q.active.is_some(),
            background: q.background.is_some(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn lose_worker_for_test(&self, chat: &str) {
        let slot = self.0.slots.lock().unwrap().get(chat).cloned().unwrap();
        if let Some(client) = slot.session.lock().await.client.as_mut() {
            let _ = client.kill().await;
        };
    }
    pub async fn drop_chat(&self, chat_id: &str) {
        let slot = self.0.slots.lock().unwrap().remove(chat_id);
        let Some(slot) = slot else {
            return;
        };
        slot.deleted.store(true, Ordering::Release);
        slot.invalidate_publication();
        slot.live.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(kill) = slot.kill.lock().unwrap().take() {
            let _ = kill.send(());
        }
        {
            let mut queue = slot.queue.lock().unwrap();
            queue.active = None;
            queue.active_call = None;
            for turn in queue.waiting.drain(..) {
                let _ = turn.ready.send(Err(PythonBusy {
                    job_id: "chat deleted".into(),
                    tool_call_id: String::new(),
                }));
            }
        }
        if let Ok(mut session) = slot.session.clone().try_lock_owned() {
            if let Some(mut client) = session.client.take() {
                let _ = client.kill().await;
            }
        }
    }
    pub async fn shutdown_all(&self) {
        let recycler_task = {
            let mut recycler = self.0.idle_recycler.lock().unwrap();
            recycler.closed = true;
            recycler.task.take()
        };
        if let Some((_, task)) = recycler_task {
            task.abort();
            let _ = task.await;
        }
        let slots: Vec<_> = self.0.slots.lock().unwrap().values().cloned().collect();
        let shutdown = async {
            for slot in slots {
                slot.live.store(false, std::sync::atomic::Ordering::SeqCst);
                if let Some(kill) = slot.kill.lock().unwrap().take() {
                    let _ = kill.send(());
                }
                if let Ok(mut s) = slot.session.clone().try_lock_owned() {
                    if let Some(mut client) = s.client.take() {
                        let _ = client.kill().await;
                    }
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), shutdown).await;
    }
}
fn release(slot: &Slot, id: u64) -> bool {
    let mut q = slot.queue.lock().unwrap();
    if q.active != Some(id) {
        q.waiting.retain(|turn| turn.id != id);
        return false;
    }
    q.active = None;
    q.active_call = None;
    q.background = None;
    q.used = Instant::now();
    while let Some(turn) = q.waiting.pop_front() {
        if turn.ready.send(Ok(())).is_ok() {
            q.active = Some(turn.id);
            q.active_call = Some(turn.call);
            break;
        }
    }
    q.active.is_none() && slot.has_live_worker()
}
pub struct TurnTicket {
    registry: KernelRegistry,
    slot: Arc<Slot>,
    chat_id: String,
    tool_call_id: String,
    id: u64,
    rx: Option<oneshot::Receiver<Result<(), PythonBusy>>>,
    transferred: bool,
    recovery: bool,
}
impl TurnTicket {
    pub async fn acquire(mut self) -> Result<SessionLease, PythonBusy> {
        self.rx.take().unwrap().await.unwrap_or_else(|_| {
            Err(PythonBusy {
                job_id: "unavailable".into(),
                tool_call_id: self.tool_call_id.clone(),
            })
        })?;
        let session = self.slot.session.clone().lock_owned().await;
        if self.slot.deleted.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(PythonBusy {
                job_id: "chat deleted".into(),
                tool_call_id: self.tool_call_id.clone(),
            });
        }
        let background = self.slot.queue.lock().unwrap().background.clone();
        if let Some(busy) = background.filter(|_| !self.recovery) {
            return Err(busy);
        }
        self.transferred = true;
        Ok(SessionLease {
            registry: self.registry.clone(),
            slot: self.slot.clone(),
            chat_id: self.chat_id.clone(),
            tool_call_id: self.tool_call_id.clone(),
            id: self.id,
            session: Some(session),
            feed_active: false,
        })
    }
}
impl Drop for TurnTicket {
    fn drop(&mut self) {
        if !self.transferred && release(&self.slot, self.id) {
            self.registry.schedule_idle_recycle();
        }
    }
}
pub struct SessionLease {
    registry: KernelRegistry,
    slot: Arc<Slot>,
    chat_id: String,
    tool_call_id: String,
    id: u64,
    session: Option<OwnedMutexGuard<Session>>,
    feed_active: bool,
}
impl Drop for SessionLease {
    fn drop(&mut self) {
        if self.feed_active {
            if let Some(session) = self.session.as_mut() {
                session.client.take();
                session.reset_reason = Some("run exited before cleanup; session lost".into());
                *self.slot.last_reset.lock().unwrap() = session.reset_reason.clone();
                self.slot
                    .live
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.session.take();
        if release(&self.slot, self.id) {
            self.registry.schedule_idle_recycle();
        }
        if self.slot.projection_owner.lock().unwrap().is_some() {
            self.registry.workspace_changed(&self.chat_id);
        }
    }
}
impl SessionLease {
    pub fn recovery_waiting(&self) -> bool {
        self.slot
            .queue
            .lock()
            .unwrap()
            .waiting
            .front()
            .is_some_and(|turn| turn.recovery)
    }

    pub async fn stop_worker_for_recovery(&mut self) -> Result<(), String> {
        let session = self.session.as_mut().unwrap();
        if let Some(client) = session.client.as_mut() {
            client.kill().await.map_err(|error| error.to_string())?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !matches!(client.next_event().await, ClientEvent::Exited { .. }) {}
            })
            .await
            .map_err(|_| "Timed out waiting for the old Python worker to exit")?;
        }
        session.client = None;
        *self.slot.kill.lock().unwrap() = None;
        self.slot.live.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn remember_reset_reason(&self, reason: Option<String>) {
        *self.slot.last_reset.lock().unwrap() = reason;
    }
    pub fn remember_restored(&self, restored: bool) {
        self.slot
            .last_restored
            .store(restored, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn set_feed_active(&mut self, active: bool) {
        self.feed_active = active;
    }
    pub fn has_worker(&self) -> bool {
        self.session.as_ref().unwrap().client.is_some()
    }
    /// A note the next start of this session reports; it is not a reset.
    pub fn note(&mut self, note: String) {
        self.session.as_mut().unwrap().notes.push(note);
    }
    pub fn mark_background(&self, job_id: &str) {
        let mut q = self.slot.queue.lock().unwrap();
        let busy = PythonBusy {
            job_id: job_id.into(),
            tool_call_id: self.tool_call_id.clone(),
        };
        let changed = q.background.as_ref() != Some(&busy);
        q.background = Some(busy.clone());
        for turn in std::mem::take(&mut q.waiting) {
            if turn.recovery {
                q.waiting.push_back(turn);
            } else {
                let _ = turn.ready.send(Err(busy.clone()));
            }
        }
        drop(q);
        if changed {
            self.registry.workspace_changed(&self.chat_id);
        }
    }
    pub fn client(&mut self) -> &mut KernelClient {
        let s = self.session.as_mut().unwrap();
        s.dirty = true;
        s.client
            .as_mut()
            .expect("ensure_ready must succeed before client")
    }
    pub async fn ensure_ready(
        &mut self,
        app: &AppState,
        restart: bool,
    ) -> Result<SessionStart, String> {
        let root = crate::ext::hooks_runner::get_project_dir_string(app.clone()).await;
        self.ensure_ready_at(app, restart, PathBuf::from(root))
            .await
    }

    pub async fn ensure_ready_at(
        &mut self,
        app: &AppState,
        restart: bool,
        root: PathBuf,
    ) -> Result<SessionStart, String> {
        self.ensure_ready_with_policy(app, restart, root, ProjectSettingsRead::Strict)
            .await
    }

    pub async fn ensure_ready_with_policy(
        &mut self,
        app: &AppState,
        restart: bool,
        root: PathBuf,
        policy: ProjectSettingsRead<'_>,
    ) -> Result<SessionStart, String> {
        let session = app.chat.sessions.read().await.get(&self.chat_id).cloned();
        let incarnation = match session {
            Some(session) => Some(session.lock().await.delivery_save_id),
            None => None,
        };
        let workspace = PythonWorkspace::for_chat_with_policy(app, &self.chat_id, policy).await?;
        workspace.ensure_dirs().await?;
        let settings = policy.resolve(app, &root).await?;
        self.registry
            .0
            .idle_cap
            .store(settings.python_max_live_sessions, Ordering::Relaxed);
        let s = self.session.as_mut().unwrap();
        {
            let mut owner = self.slot.projection_owner.lock().unwrap();
            let next_owner = incarnation.map(|id| (id, workspace.dir().to_path_buf()));
            if *owner != next_owner {
                *self.slot.last_reset.lock().unwrap() = None;
                self.slot
                    .last_restored
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                *owner = if s.client.is_none() { next_owner } else { None };
            }
        }
        s.workspace = Some(workspace.clone());
        s.max_state_bytes = settings.python_max_state_bytes;
        if restart {
            self.slot.invalidate_publication();
            crate::chat::trajectory_archive::with_trajectory_mutation_lock(workspace.clear_state())
                .await?;
            s.forget_generation();
            s.dirty = false;
        }
        if s.keep_saved {
            retire(s, &self.slot).await;
        }
        if s.client.is_some() {
            if restart {
                reset(s.client.as_mut().unwrap()).await?;
            }
            return Ok(SessionStart {
                restored: false,
                reset_reason: s.reset_reason.take(),
                notes: std::mem::take(&mut s.notes),
            });
        }
        let spawn = || {
            self.registry
                .spawn_worker(&self.slot, &root, settings.python_max_memory_bytes)
        };
        let client = spawn()?;
        *self.slot.kill.lock().unwrap() = client.kill_handle();
        s.client = Some(client);
        s.dirty = false;
        s.keep_saved = false;
        let (restored, note) =
            match start_worker(s, &self.slot, &workspace, restart, &self.registry, &spawn).await {
                Ok(started) => started,
                Err(e) => {
                    if let Some(mut client) = s.client.take() {
                        let _ = client.kill().await;
                    }
                    self.slot
                        .live
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    return Err(e);
                }
            };
        s.spawned_root = root;
        self.slot.live.store(true, Ordering::SeqCst);
        self.registry.schedule_idle_recycle();
        let start = SessionStart {
            restored,
            reset_reason: s.reset_reason.take(),
            notes: std::mem::take(&mut s.notes)
                .into_iter()
                .chain(note)
                .collect(),
        };
        *self.slot.last_reset.lock().unwrap() = start.reset_reason.clone();
        self.registry.workspace_changed(&self.chat_id);
        Ok(start)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub async fn persist(&mut self, run_id: &str) -> Result<PersistOutcome, String> {
        let s = self.session.as_mut().unwrap();
        s.last_run_id = run_id.into();
        persist_session(s, &self.slot).await
    }
    pub async fn capture_state(&mut self, run_id: &str) -> Result<PersistOutcome, String> {
        let session = self.session.as_mut().unwrap();
        if session.keep_saved {
            retire(session, &self.slot).await;
            return Ok(PersistOutcome::default());
        }
        session.last_run_id = run_id.into();
        let epoch = self.slot.state_epoch.load(Ordering::Acquire);
        let captured = capture_state(session, self.id, epoch).await;
        let (state, outcome) = match captured {
            Ok(value) => value,
            Err(reason) => {
                retire(session, &self.slot).await;
                return Err(reason);
            }
        };
        if let Some(state) = state {
            session.oversize_capture = None;
            let mut publication = self.slot.state_publication.lock().unwrap();
            if self.slot.deleted.load(Ordering::Acquire)
                || self.slot.state_epoch.load(Ordering::Acquire) != state.epoch
            {
                return Err("Python workspace was replaced".into());
            }
            publication.latest = Some(state.generation);
            publication.pending = Some(state);
            if !publication.running {
                publication.running = true;
                tokio::spawn(publish_states(
                    self.registry.clone(),
                    self.slot.clone(),
                    self.chat_id.clone(),
                ));
            }
            session.dirty = false;
        }
        Ok(outcome)
    }

    /// The run that hit the limit reports `reason` itself; the next start restores the
    /// saved snapshot without repeating it.
    pub async fn discard_worker_for_rollback(&mut self, reason: &str) {
        self.discard_worker(reason).await;
        self.session.as_mut().unwrap().reset_reason = None;
    }
    pub async fn discard_worker(&mut self, reason: &str) {
        let s = self.session.as_mut().unwrap();
        if let Some(mut client) = s.client.take() {
            let _ = client.kill().await;
        }
        self.slot
            .live
            .store(false, std::sync::atomic::Ordering::SeqCst);
        s.reset_reason = Some(reason.into());
        *self.slot.last_reset.lock().unwrap() = s.reset_reason.clone();
    }
}
async fn recycle_worker(session: &mut Session, slot: &Slot) {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(workspace) = &session.workspace {
        pause_point(workspace.dir(), "idle_recycle").await;
    }
    if session.dirty {
        let note = match session.oversize_capture.take() {
            Some(bytes) => format!("the session was closed to free a worker and its last changes were not saved ({}); variables come from the last successful save", over_limit(bytes, session.max_state_bytes)),
            None => "the session was closed to free a worker before its last variables could be captured".into(),
        };
        session.notes.push(note);
    }
    *slot.kill.lock().unwrap() = None;
    if let Some(mut client) = session.client.take() {
        let _ = client.kill().await;
    }
}
fn worker_env() -> HashMap<String, String> {
    let mut env = HashMap::new();
    if cfg!(windows) {
        for key in ["SystemRoot", "WINDIR", "SYSTEMDRIVE", "TEMP", "TMP"] {
            if let Ok(value) = std::env::var(key) {
                env.insert(key.into(), value);
            }
        }
    }
    env
}

const CHAT_WORKER_NOT_READY: &str = "The Python worker did not become ready for this chat.";
const CHAT_WORKER_START_FAILURE_TTL: Duration = Duration::from_secs(120);

const ENGINE_CHANGED: &str =
    "The engine binary was replaced or removed since this engine started; restart the engine.";

struct SpawnFailure {
    detail: String,
    global: Option<String>,
    chat: Option<String>,
}

impl SpawnFailure {
    fn exec(detail: String, kind: io::ErrorKind) -> Self {
        Self {
            detail,
            global: Some(format!(
                "The Python worker executable could not be started ({kind:?})."
            )),
            chat: None,
        }
    }

    fn image(error: RunningImageError) -> Self {
        let detail = error.to_string();
        match error {
            RunningImageError::Changed(_) => Self {
                detail,
                global: Some(ENGINE_CHANGED.into()),
                chat: None,
            },
            RunningImageError::Inspect(e) => Self::exec(detail, e.kind()),
        }
    }
}

fn spawn_worker(
    backend: WorkerBackend,
    root: &Path,
    memory_limit_bytes: u64,
) -> Result<KernelClient, SpawnFailure> {
    let options = ClientOptions {
        memory_limit_bytes,
        memory_poll_ms: 250,
    };
    match backend {
        WorkerBackend::Process => spawn_worker_process(process_worker_command(root)?, options),
        WorkerBackend::InThread => KernelClient::spawn_in_thread(
            Box::new(refact_python_kernel::hostfs::HostFs::new(Default::default())),
            options,
        )
        .map_err(|e| SpawnFailure {
            detail: format!("Failed to start Python worker thread: {e}"),
            global: None,
            chat: None,
        }),
    }
}

fn process_worker_command(root: &Path) -> Result<WorkerCommand, SpawnFailure> {
    check_worker_cwd(root)?;
    Ok(WorkerCommand {
        program: running_image_program().map_err(SpawnFailure::image)?,
        args: vec![crate::self_exec::PYTHON_WORKER_ARG.into()],
        env: worker_env(),
        cwd: Some(root.to_path_buf()),
    })
}

fn check_worker_cwd(root: &Path) -> Result<(), SpawnFailure> {
    let metadata = root.metadata().and_then(|metadata| {
        if metadata.is_dir() {
            Ok(())
        } else {
            Err(io::Error::from(io::ErrorKind::NotADirectory))
        }
    });
    #[cfg(unix)]
    let metadata = metadata.and_then(|()| {
        let path = std::ffi::CString::new(root.as_os_str().as_encoded_bytes())?;
        if unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    });
    metadata.map_err(|e| SpawnFailure {
        detail: format!(
            "Cannot use Python worker project directory {}: {e}",
            root.display()
        ),
        global: None,
        chat: None,
    })
}

fn spawn_worker_process(
    command: WorkerCommand,
    options: ClientOptions,
) -> Result<KernelClient, SpawnFailure> {
    let program = command.program.clone();
    let cwd = command.cwd.clone();
    KernelClient::spawn(command, options)
        .map_err(|e| classify_process_spawn_error(program, cwd.as_deref(), e))
}

fn classify_process_spawn_error(
    program: PathBuf,
    cwd: Option<&Path>,
    e: io::Error,
) -> SpawnFailure {
    let kind = e.kind();
    let detail = format!(
        "Failed to start Python worker using {}: {e}",
        program.display()
    );
    #[cfg(unix)]
    let resource_errno = e.raw_os_error().is_some_and(|n| {
        [
            libc::EAGAIN,
            libc::EWOULDBLOCK,
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOMEM,
        ]
        .contains(&n)
    });
    #[cfg(not(unix))]
    let resource_errno = false;
    if resource_errno || matches!(kind, io::ErrorKind::WouldBlock | io::ErrorKind::OutOfMemory) {
        return SpawnFailure { detail, global: None, chat: Some("The Python worker could not start because system resources were temporarily unavailable.".into()) };
    }
    if let Some(root) = cwd {
        if let Err(failure) = check_worker_cwd(root) {
            return failure;
        }
    }
    if kind == io::ErrorKind::NotFound && matches!(program.try_exists(), Ok(false)) {
        return SpawnFailure::image(RunningImageError::Changed(program));
    }
    SpawnFailure::exec(detail, kind)
}
async fn event(client: &mut KernelClient) -> Result<KernelEvent, String> {
    reply(client, Duration::from_secs(5)).await
}
async fn reply(client: &mut KernelClient, wait: Duration) -> Result<KernelEvent, String> {
    match tokio::time::timeout(wait, client.next_event())
        .await
        .map_err(|_| format!("Python worker gave no answer within {} s", wait.as_secs()))?
    {
        ClientEvent::Kernel(event) => Ok(event),
        other => Err(format!("Python worker failure: {other:?}")),
    }
}
async fn ready(client: &mut KernelClient, dir: &Path) -> Result<(), String> {
    if interrupted(dir, "ready_timeout") {
        return Err("Python worker gave no answer within 5 s".into());
    }
    let startup = tokio::time::timeout(Duration::from_secs(5), client.next_event()).await;
    match startup {
        Ok(ClientEvent::Kernel(KernelEvent::Ready {
            ..
        })) => Ok(()),
        Ok(ClientEvent::Kernel(_)) => Err("Python worker did not send Ready".into()),
        Ok(other) => Err(format!("Python worker failure: {other:?}")),
        Err(_) => {
            let _ = client.kill().await;
            let exit = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let event @ ClientEvent::Exited {
                        ..
                    } = client.next_event().await
                    {
                        break event;
                    }
                }
            })
            .await;
            let mut detail = "Python worker gave no answer within 5 s".to_owned();
            if let Ok(
                event @ ClientEvent::Exited {
                    ..
                },
            ) = exit
            {
                detail.push_str(&format!("; {event:?}"));
            }
            Err(detail)
        }
    }
}
/// Writing or reading a whole snapshot gets time in proportion to its size: 100 ms per MiB,
/// at least 10 s and at most 2 minutes; an unknown size gets the most.
fn snapshot_timeout(bytes: Option<u64>) -> Duration {
    bytes.map_or(Duration::from_secs(120), |bytes| {
        Duration::from_millis((bytes >> 20).saturating_mul(100))
            .clamp(Duration::from_secs(10), Duration::from_secs(120))
    })
}
/// Waits for a new worker and loads the published state into it, so its state and run belong
/// to exactly the bytes that were loaded. Returns whether the state was restored and, when it
/// could not be read, the note that it is kept for the next run.
async fn start_worker(
    s: &mut Session,
    slot: &Slot,
    workspace: &PythonWorkspace,
    restart: bool,
    registry: &KernelRegistry,
    spawn: &(dyn Fn() -> Result<KernelClient, String> + Sync),
) -> Result<(bool, Option<String>), String> {
    let client = s.client.as_mut().ok_or("Python worker not initialized")?;
    registry
        .wait_for_worker_ready(slot, client, workspace.dir())
        .await?;
    if restart {
        return Ok((false, None));
    }
    for _ in 0..3 {
        let pinned = match workspace.pin(true, true).await {
            Pin::Nothing => {
                s.forget_generation();
                return Ok((false, None));
            }
            Pin::Unavailable(reason) => return Ok((false, Some(keep_saved(s, &reason)))),
            Pin::Invalid(reason, manifest) => {
                if invalidate(s, workspace, reason.0, &manifest).await? {
                    return Ok((false, None));
                }
                continue;
            }
            Pin::Pinned(pinned) => pinned,
        };
        pause_point(workspace.dir(), "restore_pinned").await;
        let client = s.client.as_mut().ok_or("Python worker not initialized")?;
        match load(client, &pinned, s.max_state_bytes).await {
            Load::Loaded => {
                s.last_run_id = pinned.meta.last_run_id;
                s.last_bytes = Some(pinned.meta.bytes);
                return Ok((true, None));
            }
            Load::Refused(message) => match tokio::fs::symlink_metadata(&pinned.path).await {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let note = keep_saved(s, "its snapshot vanished while it was read");
                    return Ok((false, Some(note)));
                }
                Err(e) => {
                    let note = keep_saved(s, &format!("its snapshot is unreadable: {e}"));
                    return Ok((false, Some(note)));
                }
                Ok(_) => {
                    let reason = format!("snapshot load failed: {message}");
                    if invalidate(s, workspace, reason, &pinned.manifest).await? {
                        return Ok((false, None));
                    }
                }
            },
            Load::WorkerFailed(reason) => {
                if let Some(mut client) = s.client.take() {
                    let _ = client.kill().await;
                }
                let client = spawn()?;
                *slot.kill.lock().unwrap() = client.kill_handle();
                registry
                    .wait_for_worker_ready(slot, s.client.insert(client), workspace.dir())
                    .await?;
                return Ok((false, Some(keep_saved(s, &reason))));
            }
        }
    }
    let note = keep_saved(s, "the saved state changed while it was read");
    Ok((false, Some(note)))
}
enum Load {
    Loaded,
    Refused(String),
    WorkerFailed(String),
}
async fn load(client: &mut KernelClient, pinned: &PinnedState, max_state_bytes: u64) -> Load {
    if let Err(e) = client
        .send(KernelCommand::LoadSnapshot {
            max_state_bytes,
            path: pinned.path.to_string_lossy().into(),
            expected_sha256: pinned.meta.sha256.clone(),
        })
        .await
    {
        return Load::WorkerFailed(e.to_string());
    }
    let wait = snapshot_timeout(Some(pinned.meta.bytes));
    match tokio::time::timeout(wait, client.next_event()).await {
        Ok(ClientEvent::Kernel(KernelEvent::Loaded)) => Load::Loaded,
        Ok(ClientEvent::Kernel(KernelEvent::LoadFailed {
            message,
        })) => Load::Refused(message),
        Ok(other) => Load::WorkerFailed(format!("{other:?}")),
        Err(_) => Load::WorkerFailed(format!(
            "the worker gave no answer within {} s",
            wait.as_secs()
        )),
    }
}
/// The worker serves this run empty; the state it could not read stays for the next start.
fn keep_saved(s: &mut Session, reason: &str) -> String {
    s.keep_saved = true;
    s.forget_generation();
    format!("saved state could not be read ({reason}); it is kept for the next run")
}
/// Clears an invalid state while `manifest` is still the current one; false when it changed
/// meanwhile. The reason is stored first, so it is reported even when clearing fails.
async fn invalidate(
    s: &mut Session,
    workspace: &PythonWorkspace,
    reason: String,
    manifest: &[u8],
) -> Result<bool, String> {
    let pending = s.reset_reason.replace(reason);
    pause_point(workspace.dir(), "before_clear").await;
    let cleared = if interrupted(workspace.dir(), "clear_state") {
        Err("Cannot clear the Python state: injected failure".into())
    } else {
        workspace.clear_if_current(manifest).await
    };
    if !cleared? {
        s.reset_reason = pending;
        return Ok(false);
    }
    s.forget_generation();
    reset(s.client.as_mut().ok_or("Python worker not initialized")?).await?;
    Ok(true)
}
async fn reset(client: &mut KernelClient) -> Result<(), String> {
    client
        .send(KernelCommand::Reset)
        .await
        .map_err(|e| e.to_string())?;
    match event(client).await? {
        KernelEvent::ResetDone => Ok(()),
        other => Err(format!("Python reset failed: {other:?}")),
    }
}
/// Kills the worker and waits briefly for it to exit, so nothing it still writes outlives it.
async fn retire(s: &mut Session, slot: &Slot) {
    if let Some(mut client) = s.client.take() {
        let _ = client.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(client.next_event().await, ClientEvent::Exited { .. }) {}
        })
        .await;
    }
    slot.live.store(false, std::sync::atomic::Ordering::SeqCst);
}
/// A save that fails or gets no answer in time retires the worker, so a late answer can never
/// be read as the reply to a later command, and removes the generation it was writing; the next
/// start loads the last published state. A worker that started empty is never saved.
#[cfg(any(test, feature = "test-support"))]
async fn persist_session(s: &mut Session, slot: &Slot) -> Result<PersistOutcome, String> {
    if s.keep_saved {
        retire(s, slot).await;
        return Ok(PersistOutcome::default());
    }
    let workspace = s
        .workspace
        .clone()
        .ok_or("Python workspace not initialized")?;
    let generation = workspace.new_generation_path();
    let saved = save(s, slot, &workspace, &generation).await;
    if saved.is_err() {
        retire(s, slot).await;
        workspace.discard_generation(&generation).await;
    }
    saved
}
#[cfg(any(test, feature = "test-support"))]
async fn save(
    s: &mut Session,
    slot: &Slot,
    workspace: &PythonWorkspace,
    generation: &Path,
) -> Result<PersistOutcome, String> {
    let client = s.client.as_mut().ok_or("Python worker not initialized")?;
    client
        .send(KernelCommand::Snapshot {
            path: generation.to_string_lossy().into(),
        })
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(any(test, feature = "test-support"))]
    pause_point(workspace.dir(), "snapshot_requested").await;
    let estimate = [s.last_bytes, client.rss_bytes()]
        .into_iter()
        .flatten()
        .max();
    let wait = snapshot_timeout(estimate);
    let answer = if interrupted(workspace.dir(), "snapshot_timeout") {
        Err(format!(
            "Python worker gave no answer within {} s",
            wait.as_secs()
        ))
    } else {
        reply(client, wait).await
    };
    let (bytes, sha256) = match answer? {
        KernelEvent::SnapshotDone {
            bytes,
            sha256,
        } => (bytes, sha256),
        other => return Err(format!("Python snapshot failed: {other:?}")),
    };
    if interrupted(workspace.dir(), "snapshot_done") {
        return Err("interrupted".into());
    }
    if bytes > s.max_state_bytes {
        s.oversize_capture = Some(bytes);
        workspace.discard_generation(generation).await;
        return Ok(PersistOutcome {
            persisted: false,
            bytes,
            not_saved: Some(format!(
                "not saved ({}); variables stay in memory until this session is restarted or evicted; set large variables to None and the next run saves again",
                over_limit(bytes, s.max_state_bytes)
            )),
            ..Default::default()
        });
    }
    if interrupted(workspace.dir(), "generation_cut") {
        std::fs::OpenOptions::new()
            .write(true)
            .open(generation)
            .and_then(|file| file.set_len(bytes / 2))
            .map_err(|e| e.to_string())?;
    }
    let client = s.client.as_mut().ok_or("Python worker not initialized")?;
    client
        .send(KernelCommand::Inspect)
        .await
        .map_err(|e| e.to_string())?;
    let (variables, variables_truncated, variables_total, variables_unknown, largest, unmeasured) =
        match event(client).await? {
            KernelEvent::Variables {
                items,
                truncated,
                total,
                unknown,
                largest,
                unmeasured,
                ..
            } => (items, truncated, total, unknown, largest, unmeasured),
            other => return Err(format!("Python inspection failed: {other:?}")),
        };
    if interrupted(workspace.dir(), "inspected") {
        return Err("interrupted".into());
    }
    if slot.deleted.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("chat deleted".into());
    }
    let outcome = workspace
        .record_snapshot(
            NewState {
                generation: generation.to_path_buf(),
                sha256,
                bytes,
                last_run_id: s.last_run_id.clone(),
                variables,
                variables_truncated,
                variables_total,
                variables_unknown,
            },
            s.max_state_bytes,
        )
        .await?;
    s.last_bytes = Some(bytes);
    s.dirty = false;
    s.oversize_capture = None;
    if bytes < LARGE_STATE_BYTES {
        s.noted_bytes = None;
    }
    let due = bytes >= LARGE_STATE_BYTES
        && s.noted_bytes
            .is_none_or(|noted| bytes as f64 >= noted as f64 * 1.5);
    if due {
        s.noted_bytes = Some(bytes);
    }
    Ok(PersistOutcome {
        note: due.then(|| large_state_note(bytes, variables_unknown, &largest, unmeasured)),
        ..outcome
    })
}

async fn capture_state(
    s: &mut Session,
    generation: u64,
    epoch: u64,
) -> Result<(Option<CapturedState>, PersistOutcome), String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use sha2::{Digest, Sha256};
    let workspace = s
        .workspace
        .clone()
        .ok_or("Python workspace not initialized")?;
    let client = s.client.as_mut().ok_or("Python worker not initialized")?;
    let max_bytes = s.max_state_bytes.min(MAX_CAPTURE_BYTES);
    client
        .send(KernelCommand::CaptureSnapshot {
            generation,
            max_bytes,
        })
        .await
        .map_err(|e| e.to_string())?;
    let wait = snapshot_timeout(
        [s.last_bytes, client.rss_bytes()]
            .into_iter()
            .flatten()
            .max(),
    );
    let capture = async {
        let mut data = Vec::new();
        loop {
            match reply(client, wait).await? {
                KernelEvent::SnapshotChunk {
                    generation: reply,
                    data: chunk,
                } if reply == generation => {
                    if chunk.len() > SNAPSHOT_CHUNK_BYTES.div_ceil(3) * 4 {
                        return Err("Python capture chunk exceeds the frame limit".into());
                    }
                    let bytes = STANDARD
                        .decode(chunk)
                        .map_err(|_| "Invalid Python capture encoding")?;
                    if bytes.len() > SNAPSHOT_CHUNK_BYTES
                        || (data.len() + bytes.len()) as u64 > max_bytes
                    {
                        return Err("Python capture exceeds the state limit".into());
                    }
                    data.extend(bytes);
                }
                KernelEvent::CaptureDone {
                    generation: reply,
                    bytes,
                    sha256,
                    error,
                } if reply == generation => {
                    if let Some(error) = error {
                        return Err(error);
                    }
                    return Ok::<_, String>((data, bytes, sha256));
                }
                _ => return Err("Unexpected Python snapshot capture reply".into()),
            }
        }
    };
    let (data, bytes, digest) = if interrupted(workspace.dir(), "snapshot_timeout") {
        return Err(format!(
            "Python worker gave no answer within {} s",
            wait.as_secs()
        ));
    } else {
        tokio::time::timeout(wait, capture)
            .await
            .map_err(|_| format!("Python worker gave no answer within {} s", wait.as_secs()))??
    };
    if bytes > max_bytes && digest.is_none() && data.is_empty() {
        s.oversize_capture = Some(bytes);
        return Ok((
            None,
            PersistOutcome {
                bytes,
                not_saved: Some(format!(
                    "not saved ({}); variables stay in memory",
                    over_limit(bytes, max_bytes)
                )),
                ..Default::default()
            },
        ));
    }
    let digest = digest.ok_or("Python capture reply has no digest")?;
    if bytes != data.len() as u64 || hex::encode(Sha256::digest(&data)) != digest {
        return Err("Python snapshot capture is incomplete".into());
    }
    client
        .send(KernelCommand::Inspect)
        .await
        .map_err(|e| e.to_string())?;
    let KernelEvent::Variables {
        items,
        truncated,
        total,
        unknown,
        largest,
        unmeasured,
        ..
    } = event(client).await?
    else {
        return Err("Unexpected Python variable inspection reply".into());
    };
    let due = bytes >= LARGE_STATE_BYTES
        && s.noted_bytes
            .is_none_or(|last| bytes as f64 >= last as f64 * 1.5);
    s.last_bytes = Some(bytes);
    if due {
        s.noted_bytes = Some(bytes);
    } else if bytes < LARGE_STATE_BYTES {
        s.noted_bytes = None;
    }
    Ok((
        Some(CapturedState {
            generation,
            epoch,
            data,
            state: NewState {
                generation: workspace.new_generation_path(),
                sha256: digest,
                bytes,
                last_run_id: s.last_run_id.clone(),
                variables: items,
                variables_truncated: truncated,
                variables_total: total,
                variables_unknown: unknown,
            },
            workspace,
        }),
        PersistOutcome {
            pending: true,
            bytes,
            note: due.then(|| large_state_note(bytes, unknown, &largest, unmeasured)),
            ..Default::default()
        },
    ))
}

async fn publish_states(registry: KernelRegistry, slot: Arc<Slot>, chat_id: String) {
    loop {
        let permit = registry
            .0
            .workspace_writers
            .acquire()
            .await
            .expect("workspace lane remains open");
        let captured = {
            let mut state = slot.state_publication.lock().unwrap();
            match state.pending.take() {
                Some(capture) => capture,
                None => {
                    state.running = false;
                    drop(state);
                    registry.schedule_idle_recycle();
                    return;
                }
            }
        };
        let CapturedState {
            workspace,
            generation,
            epoch,
            data,
            state,
        } = captured;
        let candidate = state.generation.clone();
        let current = || {
            !slot.deleted.load(Ordering::Acquire)
                && slot.state_epoch.load(Ordering::Acquire) == epoch
                && slot.state_publication.lock().unwrap().latest == Some(generation)
        };
        let result = async {
            if !current() {
                return Ok(false);
            }
            #[cfg(any(test, feature = "test-support"))]
            pause_point(workspace.dir(), "state_publication").await;
            if !current() {
                return Ok(false);
            }
            workspace.write_capture(&candidate, &data).await?;
            workspace
                .record_snapshot_when(state, data.len() as u64, &current)
                .await
                .map(|outcome| outcome.persisted)
        }
        .await;
        if !matches!(result, Ok(true)) {
            workspace.discard_generation(&candidate).await;
        }
        drop(permit);
        {
            let mut status = slot.state_publication.lock().unwrap();
            if slot.state_epoch.load(Ordering::Acquire) == epoch
                && status.latest == Some(generation)
            {
                match result {
                    Ok(true) => {
                        status.saved = Some(generation);
                        status.failed = false;
                    }
                    Ok(false) => {}
                    Err(ref reason) => {
                        status.failed = true;
                        tracing::warn!(%chat_id, %reason, "Python state publication failed; live interpreter retained");
                    }
                }
            }
        }
        slot.state_changed.notify_waiters();
        registry.workspace_changed(&chat_id);
    }
}

/// From this size on a run tells what holds the state, again each time it grows by half.
const LARGE_STATE_BYTES: u64 = 16 * 1024 * 1024;
fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}
fn over_limit(bytes: u64, max_state_bytes: u64) -> String {
    format!(
        "state is {}, over the limit {}",
        megabytes(bytes),
        megabytes(max_state_bytes)
    )
}
/// `unmeasured_total` counts every variable whose size is unknown, also those `largest` leaves out.
fn large_state_note(
    bytes: u64,
    unknown: bool,
    largest: &[VariableSize],
    unmeasured_total: usize,
) -> String {
    let mut note = format!("the session holds {} of variables", megabytes(bytes));
    if unknown {
        note.push_str("; they could not be measured");
    }
    let measured: Vec<String> = largest
        .iter()
        .filter(|v| v.approx_bytes.is_some_and(|bytes| bytes >= 1_000_000))
        .filter_map(|v| {
            let size = megabytes(v.approx_bytes?);
            Some(match v.len {
                Some(len) => format!("{} {}[{len}] ~{size}", v.name, v.type_name),
                None => format!("{} {} ~{size}", v.name, v.type_name),
            })
        })
        .collect();
    if !measured.is_empty() {
        note.push_str(&format!(". Largest: {}", measured.join(", ")));
    }
    let unmeasured: Vec<String> = largest
        .iter()
        .filter(|v| v.approx_bytes.is_none())
        .map(|v| format!("{} ({})", v.name, v.type_name))
        .collect();
    let more = unmeasured_total.saturating_sub(unmeasured.len());
    if !unmeasured.is_empty() {
        note.push_str(&format!("; size unknown: {}", unmeasured.join(", ")));
        if more > 0 {
            note.push_str(&format!(" and {more} more of unknown size"));
        }
    } else if more > 0 {
        note.push_str(&format!("; {more} variables of unknown size"));
    }
    note.push_str(". Set variables you no longer need to None (del is not supported), or start over with restart=true.");
    note
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
