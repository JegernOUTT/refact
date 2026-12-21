//! Worker supervisor for daemon-managed projects.
//!
//! Integration tests and downstream cards can set `REFACT_DAEMON_WORKER_CMD` to a fake worker command.
//! The supervisor appends the normal worker flags to that command, so `tests/fake_worker.py` can
//! exercise readiness, graceful shutdown, and crash-loop handling without launching the full engine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures::stream::{self, StreamExt};
use parking_lot::{Mutex as SyncMutex, RwLock as SyncRwLock};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::process::Child;
use tokio::sync::{watch, Mutex, RwLock};
use tokio::task::{JoinHandle, JoinSet};

use crate::daemon::events::EventBus;
use super::event_bus::{self, FeedStatus, WorkerFeed};
use refact_lsp::event_bus::hub::Hub;
use refact_runtime_api::event_bus::payload::WorkerState as Health;
use crate::daemon::lock::{
    probe_workspace_lease, WorkspaceLeaseConflict, WORKSPACE_BUSY_EXIT_CODE, WORKSPACE_BUSY_MARKER,
};
use crate::daemon::ports::PortPair;
use crate::daemon::projects::{ProjectEntry, ProjectSettings};
use crate::daemon::state::{now_ms, ProxyActivity};

const READINESS_POLL: Duration = Duration::from_millis(250);
const READINESS_TIMEOUT: Duration = Duration::from_secs(120);
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_ALL_CONCURRENCY: usize = 8;
const CRASH_WINDOW_MS: u64 = 10 * 60 * 1000;
/// How long `spawn_worker` keeps waiting for a lease still held by a child this supervisor owns.
/// A worker that outlived `KILL_WAIT_TIMEOUT` is being reaped in the background, so the lease is
/// about to be released; latching `Failed { workspace busy }` here would lock the daemon out of
/// its own project until an external `ensure_worker` arrived.
const SELF_HELD_LEASE_WAIT: Duration = Duration::from_secs(15);
const SELF_HELD_LEASE_POLL: Duration = Duration::from_millis(100);
const MAX_PORT_BUSY_RETRIES: usize = 3;
const MAX_RESTART_DELAY_MS: u64 = 8_000;
const MAX_RESTART_JITTER_MS: u64 = 500;

fn observed_identity(
    record: &WorkerRecord,
) -> Option<crate::daemon::buddy_reconciliation::ObservedIdentity> {
    use sha2::{Digest, Sha256};
    if !matches!(
        record.info.state,
        WorkerState::Ready | WorkerState::Starting
    ) {
        return None;
    }
    Some(crate::daemon::buddy_reconciliation::ObservedIdentity {
        pid: record.info.pid?,
        generation: record.generation,
        instance_digest: format!(
            "{:x}",
            Sha256::digest(record.instance_token.as_ref()?.as_bytes())
        ),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Stopped,
    Starting,
    Ready,
    Stopping,
    Crashed,
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceBusyInfo {
    pub project_id: String,
    pub root: PathBuf,
    pub holder: String,
    pub lease_path: PathBuf,
    pub observed_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder_http_port: Option<u16>,
}

impl WorkspaceBusyInfo {
    pub fn same_holder(&self, other: &Self) -> bool {
        self.root == other.root
            && self.lease_path == other.lease_path
            && self.holder == other.holder
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub project_id: String,
    pub pid: Option<u32>,
    pub http_port: u16,
    pub lsp_port: u16,
    pub state: WorkerState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
struct WorkerLaunchSpec {
    project_id: String,
    root: PathBuf,
    settings: ProjectSettings,
}

impl From<&ProjectEntry> for WorkerLaunchSpec {
    fn from(entry: &ProjectEntry) -> Self {
        Self {
            project_id: entry.id.clone(),
            root: entry.root.clone(),
            settings: entry.settings.clone(),
        }
    }
}

struct WorkerRecord {
    info: WorkerInfo,
    child: Option<Child>,
    instance_token: Option<String>,
    broker_secret: Option<String>,
    generation: u64,
    wake_only: bool,
    crash_history: VecDeque<u64>,
    restart_not_before_ms: u64,
    monitor_task: Option<JoinHandle<()>>,
    feed: Option<WorkerFeed>,
    lsp_bound: bool,
    exit_signal: ChildExitSignal,
}

#[derive(Debug, Clone, Default)]
struct WorkerLiveness {
    pinned: bool,
    last_activity_ms: u64,
}

struct ProxyRestartTracker {
    tasks: JoinSet<(String, u64)>,
    in_flight: HashMap<String, u64>,
}

impl Default for ProxyRestartTracker {
    fn default() -> Self {
        Self {
            tasks: JoinSet::new(),
            in_flight: HashMap::new(),
        }
    }
}

struct WorkerSlot {
    op_lock: Mutex<()>,
    record: Mutex<WorkerRecord>,
    feed_guard: Arc<SyncMutex<()>>,
    ready_changes: watch::Sender<u64>,
}

pub(super) struct WorkerTransport {
    callback: Option<SocketAddr>,
    pub(super) proxy: reqwest::Client,
    pub(super) stream: reqwest::Client,
    bus: reqwest::Client,
    stop: reqwest::Client,
}

impl WorkerTransport {
    fn new(tls: Option<(SocketAddr, &[u8])>) -> reqwest::Result<Self> {
        let builder = || refact_lsp::daemon_link::worker_client_builder(tls.map(|(_, ca)| ca));
        let proxy_connect = Duration::from_secs(5);
        Ok(Self {
            callback: tls.map(|(addr, _)| addr),
            proxy: builder()?
                .connect_timeout(proxy_connect)
                .timeout(Duration::from_secs(300))
                .build()?,
            stream: builder()?.connect_timeout(proxy_connect).build()?,
            bus: builder()?.connect_timeout(Duration::from_secs(2)).build()?,
            stop: builder()?
                .timeout(Duration::from_secs(2))
                .pool_max_idle_per_host(0)
                .build()?,
        })
    }

    pub(super) fn scheme(&self) -> &'static str {
        if self.callback.is_some() {
            "https"
        } else {
            "http"
        }
    }

    pub(super) fn origin(&self, port: u16) -> String {
        format!("{}://127.0.0.1:{port}", self.scheme())
    }
}

pub struct Supervisor {
    pub(crate) native_exec: Arc<refact_lsp::exec::ExecRegistry>,
    pub(crate) native_shutdown: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) native_lifecycle: Arc<tokio::sync::Mutex<()>>,
    workers: RwLock<HashMap<String, Arc<WorkerSlot>>>,
    wake_fences: SyncMutex<HashMap<String, u64>>,
    automation_suspended: SyncMutex<HashSet<String>>,
    wake_shutdown: std::sync::atomic::AtomicBool,
    installation_fence: Arc<tokio::sync::RwLock<()>>,
    events: EventBus,
    bus_hub: Arc<Hub>,
    bus_chats: event_bus::ManagedChats,
    bus_updates: watch::Sender<u64>,
    bus_access: watch::Sender<u64>,
    transport: OnceLock<WorkerTransport>,
    daemon_dir: PathBuf,
    daemon_auth_token: Option<String>,
    worker_forward_key: [u8; 32],
    daemon_port: RwLock<u16>,
    daemon_bind: SyncRwLock<String>,
    cron_pending: Arc<SyncRwLock<HashMap<String, u64>>>,
    reserved_ports: Arc<SyncMutex<HashSet<u16>>>,
    project_liveness: RwLock<HashMap<String, WorkerLiveness>>,
    busy_workspaces: Arc<SyncRwLock<HashMap<String, WorkspaceBusyInfo>>>,
    proxy_activity: Arc<SyncRwLock<HashMap<String, ProxyActivity>>>,
    proxy_restarts: Mutex<ProxyRestartTracker>,
    child_reap_tasks: Mutex<JoinSet<()>>,
    /// Pids of children this supervisor started and is still reaping. A worker that outlived
    /// `KILL_WAIT_TIMEOUT` keeps its workspace lease until the kernel actually tears it down, so
    /// `spawn_worker` must be able to tell "my own dying worker" from "a foreign engine".
    reaping_child_pids: Arc<SyncRwLock<HashSet<u32>>>,
    /// Lets regression tests hold the lease until the restart actually waits at the probe.
    #[cfg(test)]
    self_held_lease_wait_started: tokio::sync::Notify,
    #[cfg(test)]
    test_port_pairs: SyncMutex<VecDeque<PortPair>>,
    idle_timeout_secs: u64,
    worker_executable: Result<PathBuf, String>,
    shutdown_tx: watch::Sender<Option<String>>,
}

impl Supervisor {
    pub fn new(events: EventBus, daemon_dir: PathBuf, daemon_port: u16) -> Arc<Self> {
        Self::new_with_cron_pending(
            events,
            daemon_dir,
            daemon_port,
            Arc::new(SyncRwLock::new(HashMap::new())),
            Arc::new(SyncRwLock::new(HashMap::new())),
            crate::daemon::config::DaemonConfig::default().idle_timeout_secs,
            None,
            crate::daemon::state::resolve_current_executable(),
        )
    }

    pub(crate) fn new_with_cron_pending(
        events: EventBus,
        daemon_dir: PathBuf,
        daemon_port: u16,
        cron_pending: Arc<SyncRwLock<HashMap<String, u64>>>,
        proxy_activity: Arc<SyncRwLock<HashMap<String, ProxyActivity>>>,
        idle_timeout_secs: u64,
        daemon_auth_token: Option<String>,
        worker_executable: Result<PathBuf, String>,
    ) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(None);
        Arc::new(Self {
            native_exec: Arc::new(refact_lsp::exec::ExecRegistry::new()),
            native_shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            native_lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            workers: RwLock::new(HashMap::new()),
            wake_fences: SyncMutex::new(HashMap::new()),
            automation_suspended: SyncMutex::new(HashSet::new()),
            wake_shutdown: std::sync::atomic::AtomicBool::new(false),
            installation_fence: Arc::new(tokio::sync::RwLock::new(())),
            events,
            bus_hub: Arc::new(Hub::new()),
            bus_chats: event_bus::ManagedChats::new(SyncRwLock::new(Default::default())),
            bus_updates: watch::channel(0).0,
            bus_access: watch::channel(0).0,
            transport: OnceLock::new(),
            daemon_dir,
            daemon_auth_token,
            worker_forward_key: rand::random(),
            daemon_port: RwLock::new(daemon_port),
            daemon_bind: SyncRwLock::new("127.0.0.1".into()),
            cron_pending,
            reserved_ports: Arc::new(SyncMutex::new(HashSet::new())),
            project_liveness: RwLock::new(HashMap::new()),
            busy_workspaces: Arc::new(SyncRwLock::new(HashMap::new())),
            proxy_activity,
            proxy_restarts: Mutex::new(ProxyRestartTracker::default()),
            child_reap_tasks: Mutex::new(JoinSet::new()),
            reaping_child_pids: Arc::new(SyncRwLock::new(HashSet::new())),
            #[cfg(test)]
            self_held_lease_wait_started: tokio::sync::Notify::new(),
            #[cfg(test)]
            test_port_pairs: SyncMutex::new(VecDeque::new()),
            idle_timeout_secs,
            worker_executable,
            shutdown_tx,
        })
    }

    pub(super) fn enable_worker_https(
        &self,
        callback_addr: SocketAddr,
        ca_der: &[u8],
    ) -> Result<(), String> {
        if callback_addr.ip() != Ipv4Addr::LOCALHOST || callback_addr.port() == 0 {
            return Err("worker HTTPS callback must bind to 127.0.0.1 on a nonzero port".into());
        }
        let tls = std::env::var_os("REFACT_DAEMON_WORKER_CMD")
            .is_none()
            .then_some((callback_addr, ca_der));
        let transport =
            WorkerTransport::new(tls).map_err(|e| format!("build daemon worker transport: {e}"))?;
        self.transport
            .set(transport)
            .map_err(|_| "worker transport already configured".into())
    }

    pub(super) fn worker_transport(&self) -> &WorkerTransport {
        self.transport
            .get()
            .expect("worker launch established transport")
    }

    fn custom_worker_transport(&self) -> &WorkerTransport {
        // In-process harnesses can install a custom worker without a daemon startup.
        self.transport.get_or_init(|| {
            WorkerTransport::new(None).expect("failed to build custom worker HTTP clients")
        })
    }

    pub(super) fn daemon_bus(&self) -> event_bus::DaemonBus {
        event_bus::DaemonBus::new(
            self.bus_hub.clone(),
            self.bus_chats.clone(),
            self.bus_updates.clone(),
            self.bus_access.clone(),
        )
    }

    pub(super) async fn seed_offline_health(&self, project: &str) {
        let workers = self.workers.read().await;
        let key = refact_runtime_api::event_bus::TopicKey {
            topic: refact_runtime_api::event_bus::Topic::WorkerHealth,
            scope: refact_runtime_api::event_bus::Scope::project(project),
        };
        if let Some(slot) = workers.get(project) {
            let _record = slot.record.lock().await;
            if self
                .bus_hub
                .cursor(&refact_lsp::event_bus::hub::Partition::Project, &key)
                .is_none()
            {
                event_bus::publish_health(&self.bus_hub, project, Health::Offline, None);
            }
        } else if self
            .bus_hub
            .cursor(&refact_lsp::event_bus::hub::Partition::Project, &key)
            .is_none()
        {
            event_bus::publish_health(&self.bus_hub, project, Health::Offline, None);
        }
    }

    pub(super) async fn bus_live(&self, project: &str) -> bool {
        let Some(slot) = self.get_slot(project).await else {
            return false;
        };
        let record = slot.record.lock().await;
        record
            .feed
            .as_ref()
            .is_some_and(|feed| *feed.status.borrow() == FeedStatus::Live)
    }

    pub(super) async fn mark_lsp_bound(&self, project: &str, pid: u32, nonce: &str) -> bool {
        let Some(slot) = self.get_slot(project).await else {
            return false;
        };
        let mut record = slot.record.lock().await;
        if !matches!(
            record.info.state,
            WorkerState::Starting | WorkerState::Ready
        ) || record.info.pid != Some(pid)
            || !record
                .instance_token
                .as_ref()
                .is_some_and(|expected| super::auth::token_matches(nonce, expected))
        {
            return false;
        }
        record.lsp_bound = true;
        slot.notify_readiness();
        true
    }

    fn start_feed(&self, slot: &WorkerSlot, record: &mut WorkerRecord, nonce: &str) {
        record.exit_signal = ChildExitSignal::new(record.info.pid);
        let _guard = slot.feed_guard.lock();
        record.feed.take();
        record.lsp_bound = false;
        event_bus::publish_health(
            &self.bus_hub,
            &record.info.project_id,
            Health::Starting,
            Some(event_bus::worker_instance(nonce)),
        );
        let transport = self.worker_transport();
        record.feed = Some(WorkerFeed::start(
            self.bus_hub.clone(),
            slot.feed_guard.clone(),
            transport.bus.clone(),
            record.info.project_id.clone(),
            transport.origin(record.info.http_port),
            nonce,
            record.broker_secret.as_deref().unwrap_or_default(),
            self.bus_chats.clone(),
            self.bus_updates.clone(),
            self.bus_access.subscribe(),
        ));
        slot.notify_readiness();
        event_bus::signal_change(&self.bus_updates);
    }

    fn mark_feed_ready(&self, slot: &WorkerSlot, record: &WorkerRecord) {
        let _guard = slot.feed_guard.lock();
        if let Some(feed) = &record.feed {
            feed.mark_ready();
            if *feed.status.borrow() == FeedStatus::Live {
                event_bus::publish_health(
                    &self.bus_hub,
                    &record.info.project_id,
                    Health::Ready,
                    record
                        .instance_token
                        .as_deref()
                        .map(event_bus::worker_instance),
                );
            }
        }
        slot.notify_readiness();
        event_bus::signal_change(&self.bus_updates);
    }

    fn stop_feed(&self, slot: &WorkerSlot, record: &mut WorkerRecord, health: Health) {
        let _guard = slot.feed_guard.lock();
        record.feed.take();
        record.lsp_bound = false;
        self.bus_chats.write().remove(&record.info.project_id);
        event_bus::signal_change(&self.bus_updates);
        event_bus::invalidate_worker(&self.bus_hub, &record.info.project_id);
        event_bus::publish_health(&self.bus_hub, &record.info.project_id, health, None);
        slot.notify_readiness();
    }

    pub fn request_shutdown(&self, reason: String) {
        self.native_shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _fence = self.wake_fences.lock();
        self.wake_shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.shutdown_tx.send_replace(Some(reason));
    }

    /// No candidate may drain its own evaluator. A user must stop workers first;
    /// this fence blocks every native spawn until installation consumption ends.
    pub(crate) async fn installation_drained(
        &self,
    ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, String> {
        let guard = self
            .installation_fence
            .clone()
            .try_write_owned()
            .map_err(|_| "worker startup active; drain first")?;
        for slot in self.workers.read().await.values() {
            let record = slot.record.lock().await;
            if record.child.is_some()
                || record.info.pid.is_some()
                || record.info.state != WorkerState::Stopped
            {
                return Err(
                    "native installation requires all managed workers already stopped".into(),
                );
            }
        }
        if !self.child_reap_tasks.lock().await.is_empty() {
            return Err("native installation requires all child reapers drained".into());
        }
        Ok(guard)
    }

    pub fn workspace_busy(&self, project_id: &str) -> Option<WorkspaceBusyInfo> {
        self.busy_workspaces.read().get(project_id).cloned()
    }

    pub fn busy_workspaces(&self) -> Vec<WorkspaceBusyInfo> {
        let mut rows = self
            .busy_workspaces
            .read()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        rows.sort_by(|a, b| a.project_id.cmp(&b.project_id));
        rows
    }

    fn clear_workspace_busy(&self, project_id: &str) {
        self.busy_workspaces.write().remove(project_id);
    }

    /// Returns whether the holder differs from the one already recorded for this project.
    fn record_workspace_busy(
        &self,
        project_id: &str,
        conflict: &WorkspaceLeaseConflict,
    ) -> (WorkspaceBusyInfo, bool) {
        let info = WorkspaceBusyInfo {
            project_id: project_id.to_string(),
            root: conflict.root.clone(),
            holder: conflict.holder_description(),
            lease_path: conflict.path.clone(),
            observed_at_ms: now_ms(),
            holder_pid: conflict.holder.as_ref().map(|holder| holder.pid),
            holder_http_port: conflict
                .holder
                .as_ref()
                .map(|holder| holder.http_port)
                .filter(|port| *port != 0),
        };
        let previous = self
            .busy_workspaces
            .write()
            .insert(project_id.to_string(), info.clone());
        let changed = previous.map_or(true, |previous| !previous.same_holder(&info));
        (info, changed)
    }

    async fn mark_workspace_busy(
        &self,
        slot: &Arc<WorkerSlot>,
        spec: &WorkerLaunchSpec,
        conflict: &WorkspaceLeaseConflict,
    ) -> WorkerInfo {
        let (busy, changed) = self.record_workspace_busy(&spec.project_id, conflict);
        let reason = format!("{WORKSPACE_BUSY_MARKER}: {}", busy.holder);
        let info = self.mark_failed(slot, &spec.project_id, reason).await;
        if !changed {
            tracing::debug!("{} is still served by {}", busy.root.display(), busy.holder);
            return info;
        }
        let _ = self
            .events
            .emit(
                "worker_workspace_busy",
                Some(spec.project_id.clone()),
                json!({
                    "root": busy.root.to_string_lossy(),
                    "holder": busy.holder,
                    "holder_pid": busy.holder_pid,
                    "holder_http_port": busy.holder_http_port,
                    "lease_path": busy.lease_path.to_string_lossy(),
                    "observed_at_ms": busy.observed_at_ms,
                }),
            )
            .await;
        tracing::warn!(
            "not spawning a worker for {}: {} is already served by {}",
            spec.project_id,
            busy.root.display(),
            busy.holder
        );
        info
    }

    pub(super) fn set_daemon_bind(&self, bind: String) {
        *self.daemon_bind.write() = bind;
    }

    #[cfg(test)]
    pub async fn set_daemon_port(&self, port: u16) {
        *self.daemon_port.write().await = port;
    }

    pub async fn ensure_worker(
        self: &Arc<Self>,
        entry: &ProjectEntry,
    ) -> Result<WorkerInfo, String> {
        if entry.automation_suspended || self.automation_suspended.lock().contains(&entry.id) {
            return Err(
                "project explicitly stopped; open or restart it to resume automation".into(),
            );
        }
        let fence = self.buddy_wake_fence(&entry.id);
        self.set_project_liveness(&entry.id, entry.pinned, now_ms())
            .await;
        let spec = WorkerLaunchSpec::from(entry);
        let slot = self.slot_for(&spec.project_id).await;
        {
            let _guard = slot.op_lock.lock().await;
            if let Some(info) = self.reusable_info(&slot).await {
                return Ok(info);
            }
        }
        self.spawn_worker(slot.clone(), spec, "ensure", fence, None)
            .await
    }

    /// Background callers cannot clear operator intent, even with a stale registry snapshot.
    pub async fn ensure_worker_auto(
        self: &Arc<Self>,
        entry: &ProjectEntry,
    ) -> Result<WorkerInfo, String> {
        self.ensure_worker(entry).await
    }

    /// Call after a durable registry update, or while initially loading the registry.
    pub(crate) fn set_automation_suspended(&self, id: &str, suspended: bool) {
        let mut fences = self.wake_fences.lock();
        let mut holds = self.automation_suspended.lock();
        let changed = if suspended {
            holds.insert(id.into())
        } else {
            holds.remove(id)
        };
        if changed {
            let epoch = fences.entry(id.into()).or_default();
            *epoch = epoch.saturating_add(1);
        }
    }

    pub(crate) fn invalidate_buddy_wake(&self, id: &str) {
        let mut fences = self.wake_fences.lock();
        let value = fences.entry(id.into()).or_default();
        *value = value.saturating_add(1);
    }

    pub(crate) fn buddy_wake_fence(&self, id: &str) -> u64 {
        self.wake_fences.lock().get(id).copied().unwrap_or(0)
    }

    /// Single native start. No port retries or crash-budget auto restarts.
    pub(crate) async fn buddy_wake<F, Fut>(
        self: &Arc<Self>,
        entry: &ProjectEntry,
        fence: u64,
        expires_at_ms: u64,
        consume: F,
    ) -> Result<Option<WorkerInfo>, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<bool, String>>,
    {
        let _installation = self.installation_fence.read().await;
        let slot = self.slot_for(&entry.id).await;
        let reservation = self.reserve_port_pair()?;
        let ports = reservation.ports();
        let nonce = uuid::Uuid::new_v4().to_string();
        let spec = WorkerLaunchSpec::from(entry);
        let (pid, generation) = {
            let _op = slot.op_lock.lock().await;
            if entry.automation_suspended
                || self.buddy_wake_fence(&entry.id) != fence
                || self.automation_suspended.lock().contains(&entry.id)
            {
                return Ok(None);
            }
            {
                let record = slot.record.lock().await;
                if !record.crash_history.is_empty()
                    && (now_ms() < record.restart_not_before_ms
                        || next_restart_delay_from_window(&record.crash_history, now_ms())
                            .is_none())
                {
                    return Ok(None);
                }
            }
            if matches!(
                slot.record.lock().await.info.state,
                WorkerState::Ready | WorkerState::Starting | WorkerState::Stopping
            ) {
                return Ok(None);
            }
            if !consume().await? {
                return Ok(None);
            }
            let broker_secret = event_bus::new_broker_secret();
            let child = self
                .spawn_child_fenced(
                    &spec,
                    ports,
                    &nonce,
                    &broker_secret,
                    Some((fence, expires_at_ms)),
                )
                .await?;
            let pid = child.id();
            let mut record = slot.record.lock().await;
            abort_task(&mut record.monitor_task);
            record.generation = record.generation.saturating_add(1);
            record.wake_only = true;
            record.child = Some(child);
            record.instance_token = Some(nonce.clone());
            record.broker_secret = Some(broker_secret);
            record.info = WorkerInfo {
                project_id: entry.id.clone(),
                pid,
                http_port: ports.http_port,
                lsp_port: ports.lsp_port,
                state: WorkerState::Starting,
                last_error: None,
            };
            self.start_feed(&slot, &mut record, &nonce);
            (pid, record.generation)
        };
        match self
            .wait_until_ready_or_exit(
                &slot,
                generation,
                pid,
                ports.http_port,
                ports.lsp_port,
                &nonce,
            )
            .await?
        {
            ReadinessOutcome::Ready => {
                let mut record = slot.record.lock().await;
                if record.generation == generation {
                    record.info.state = WorkerState::Ready;
                    self.mark_feed_ready(&slot, &record);
                    record.monitor_task = Some(self.monitor_handle(slot.clone(), spec, generation));
                }
                Ok(Some(record.info.clone()))
            }
            ReadinessOutcome::Superseded(info) => Ok(Some(info)),
            _ => {
                let _op = slot.op_lock.lock().await;
                if slot.record.lock().await.generation == generation {
                    self.stop_slot_locked(&slot, &entry.id, false).await?;
                }
                Err("wake startup unconfirmed or failed; budget consumed".into())
            }
        }
    }

    pub async fn ensure_ready_worker(
        self: &Arc<Self>,
        entry: &ProjectEntry,
    ) -> Result<WorkerInfo, String> {
        let info = self.ensure_worker(entry).await?;
        match &info.state {
            WorkerState::Ready => Ok(info),
            WorkerState::Starting => self.wait_for_ready_state(&entry.id).await,
            _ => Err(worker_unavailable_reason(&info)),
        }
    }

    pub async fn restart_worker(
        self: &Arc<Self>,
        entry: &ProjectEntry,
    ) -> Result<WorkerInfo, String> {
        if entry.automation_suspended || self.automation_suspended.lock().contains(&entry.id) {
            return Err(
                "project explicitly stopped; open or restart it to resume automation".into(),
            );
        }
        let fence = self.buddy_wake_fence(&entry.id);
        self.set_project_liveness(&entry.id, entry.pinned, now_ms())
            .await;
        let spec = WorkerLaunchSpec::from(entry);
        let slot = self.slot_for(&spec.project_id).await;
        {
            let _guard = slot.op_lock.lock().await;
            self.stop_slot_locked(&slot, &spec.project_id, false)
                .await?;
            let mut record = slot.record.lock().await;
            record.crash_history.clear();
            record.restart_not_before_ms = 0;
        }
        self.spawn_worker(slot.clone(), spec, "manual_restart", fence, None)
            .await
    }

    async fn restart_worker_if_generation(
        self: &Arc<Self>,
        entry: &ProjectEntry,
        expected_generation: u64,
    ) -> Result<WorkerInfo, String> {
        let fence = self.buddy_wake_fence(&entry.id);
        self.set_project_liveness(&entry.id, entry.pinned, now_ms())
            .await;
        let spec = WorkerLaunchSpec::from(entry);
        let slot = self.slot_for(&spec.project_id).await;
        {
            let _guard = slot.op_lock.lock().await;
            {
                let record = slot.record.lock().await;
                if record.generation != expected_generation
                    || self.automation_suspended.lock().contains(&entry.id)
                    || (!record.crash_history.is_empty()
                        && (now_ms() < record.restart_not_before_ms
                            || next_restart_delay_from_window(&record.crash_history, now_ms())
                                .is_none()))
                {
                    return Ok(record.info.clone());
                }
            }
            self.stop_slot_locked(&slot, &spec.project_id, false)
                .await?;
        }
        self.spawn_worker(slot.clone(), spec, "proxy_restart", fence, None)
            .await
    }

    pub async fn stop_worker(&self, project_id: &str) -> Result<Option<WorkerInfo>, String> {
        self.invalidate_buddy_wake(project_id);
        let Some(slot) = self.get_slot(project_id).await else {
            return Ok(None);
        };
        let _guard = slot.op_lock.lock().await;
        let info = self.stop_slot_locked(&slot, project_id, true).await?;
        Ok(Some(info))
    }

    pub(crate) async fn stop_worker_if<F, Fut>(
        &self,
        project_id: &str,
        predicate: F,
    ) -> Result<Option<WorkerInfo>, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = bool>,
    {
        let Some(slot) = self.get_slot(project_id).await else {
            return Ok(None);
        };
        let _guard = slot.op_lock.lock().await;
        if !predicate().await {
            return Ok(None);
        }
        let info = self.stop_slot_locked(&slot, project_id, true).await?;
        Ok(Some(info))
    }

    pub(crate) async fn forget_worker(&self, project_id: &str) -> Result<(), String> {
        self.invalidate_buddy_wake(project_id);
        if let Some(slot) = self.get_slot(project_id).await {
            let _guard = slot.op_lock.lock().await;
            let _ = self.stop_slot_locked(&slot, project_id, false).await?;
        }
        self.workers.write().await.remove(project_id);
        self.project_liveness.write().await.remove(project_id);
        self.cron_pending.write().remove(project_id);
        Ok(())
    }

    pub async fn stop_all(self: &Arc<Self>) {
        self.native_shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let stage = std::time::Instant::now();
        self.native_exec
            .cleanup_shutdown(Duration::from_secs(5))
            .await;
        let _native_drained = self.native_lifecycle.lock().await;
        tracing::info!(
            "stop all workers: native exec cleaned up in {:?}",
            stage.elapsed()
        );
        self.abort_proxy_restart_tasks().await;
        let ids: Vec<String> = self.workers.read().await.keys().cloned().collect();
        tracing::info!("stop all workers: stopping {} worker(s)", ids.len());
        stream::iter(ids)
            .for_each_concurrent(STOP_ALL_CONCURRENCY, |id| {
                let supervisor = self.clone();
                async move {
                    let stage = std::time::Instant::now();
                    let result = supervisor.stop_worker(&id).await;
                    tracing::info!(
                        "stop all workers: worker {id} stop returned in {:?} ({})",
                        stage.elapsed(),
                        match &result {
                            Ok(Some(info)) => format!("{:?}", info.state),
                            Ok(None) => "no worker".to_string(),
                            Err(error) => format!("error: {error}"),
                        }
                    );
                }
            })
            .await;
        let stage = std::time::Instant::now();
        self.drain_child_reap_tasks().await;
        tracing::info!(
            "stop all workers: child reap tasks drained in {:?}",
            stage.elapsed()
        );
    }

    fn forward_token(&self, nonce: &str) -> String {
        use hmac::{Hmac, KeyInit, Mac};
        let mut mac =
            Hmac::<sha2_observation::Sha256>::new_from_slice(&self.worker_forward_key).unwrap();
        mac.update(b"refact project browser worker forward v1\0");
        mac.update(nonce.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    pub(super) async fn worker_forward_token(&self, worker: &WorkerInfo) -> Option<String> {
        let slot = self.get_slot(&worker.project_id).await?;
        let record = slot.record.lock().await;
        if record.info.http_port != worker.http_port
            || record.info.pid != worker.pid
            || record.info.state != WorkerState::Ready
        {
            return None;
        }
        Some(self.forward_token(record.instance_token.as_deref()?))
    }

    pub async fn worker_info(&self, project_id: &str) -> Option<WorkerInfo> {
        let slot = self.get_slot(project_id).await?;
        let info = slot.record.lock().await.info.clone();
        Some(info)
    }

    pub async fn worker_infos(&self) -> Vec<WorkerInfo> {
        let slots = self
            .workers
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut infos = Vec::with_capacity(slots.len());
        for slot in slots {
            infos.push(slot.record.lock().await.info.clone());
        }
        infos
    }

    async fn worker_generation_for_proxy_failure(
        &self,
        project_id: &str,
        failed_pid: Option<u32>,
    ) -> Option<u64> {
        let slot = self.get_slot(project_id).await?;
        let record = slot.record.lock().await;
        if failed_pid.is_some() && record.info.pid != failed_pid {
            return None;
        }
        Some(record.generation)
    }

    pub async fn worker_identity_matches(
        &self,
        project_id: &str,
        pid: u32,
        instance_token: &str,
    ) -> bool {
        if instance_token.is_empty() {
            return false;
        }
        let Some(slot) = self.get_slot(project_id).await else {
            return false;
        };
        let record = slot.record.lock().await;
        matches!(
            record.info.state,
            WorkerState::Ready | WorkerState::Starting
        ) && record.info.pid == Some(pid)
            && record.instance_token.as_deref() == Some(instance_token)
    }

    pub(crate) async fn observed_worker_identity(
        &self,
        project_id: &str,
    ) -> Option<crate::daemon::buddy_reconciliation::ObservedIdentity> {
        let slot = self.get_slot(project_id).await?;
        let record = slot.record.lock().await;
        observed_identity(&record)
    }

    pub(crate) async fn with_observed_worker_identity<F, Fut, T>(
        &self,
        project_id: &str,
        consume: F,
    ) -> T
    where
        F: FnOnce(Option<crate::daemon::buddy_reconciliation::ObservedIdentity>) -> Fut,
        Fut: Future<Output = T>,
    {
        let slot = self.slot_for(project_id).await;
        let _guard = slot.op_lock.lock().await;
        let record = slot.record.lock().await;
        let result = consume(observed_identity(&record)).await;
        drop(record);
        result
    }

    /// Hold both owner fences through the observation commit. A monitor exit,
    /// restart, or stop cannot replace the identity between check and commit.
    pub(crate) async fn with_worker_identity<F, Fut, T>(
        &self,
        project_id: &str,
        pid: u32,
        instance_token: &str,
        consume: F,
    ) -> Result<T, String>
    where
        F: FnOnce(crate::daemon::buddy_reconciliation::ObservedIdentity) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        let slot = self
            .get_slot(project_id)
            .await
            .ok_or("worker unavailable")?;
        let _operation = slot.op_lock.lock().await;
        let record = slot.record.lock().await;
        if instance_token.is_empty()
            || record.info.pid != Some(pid)
            || record.instance_token.as_deref() != Some(instance_token)
        {
            return Err("projection does not match the current worker".into());
        }
        let identity = observed_identity(&record).ok_or("worker is offline")?;
        let result = consume(identity).await;
        drop(record);
        result
    }

    #[cfg(test)]
    pub(crate) fn test_daemon_auth_token(&self) -> Option<String> {
        self.daemon_auth_token.clone()
    }

    #[cfg(test)]
    pub(crate) async fn test_worker_instance_token(&self, project_id: &str) -> Option<String> {
        let slot = self.get_slot(project_id).await?;
        let record = slot.record.lock().await;
        record.instance_token.clone()
    }

    #[cfg(test)]
    pub(crate) async fn set_test_worker_info(
        &self,
        project_id: &str,
        pid: u32,
        state: WorkerState,
        instance_token: &str,
    ) {
        self.custom_worker_transport();
        let slot = self.slot_for(project_id).await;
        let mut record = slot.record.lock().await;
        record.generation = record.generation.saturating_add(1);
        record.instance_token = Some(instance_token.to_string());
        record.info = WorkerInfo {
            project_id: project_id.to_string(),
            pid: Some(pid),
            http_port: 1,
            lsp_port: 2,
            state,
            last_error: None,
        };
    }

    #[cfg(test)]
    pub(crate) async fn set_test_worker_http_port(&self, project_id: &str, port: u16) {
        let slot = self.get_slot(project_id).await.expect("test worker");
        slot.record.lock().await.info.http_port = port;
    }

    pub async fn notify_proxy_unreachable(
        self: &Arc<Self>,
        entry: ProjectEntry,
        shutting_down: bool,
        failed_pid: Option<u32>,
    ) {
        if shutting_down {
            return;
        }
        let project_id = entry.id.clone();
        let Some(generation) = self
            .worker_generation_for_proxy_failure(&project_id, failed_pid)
            .await
        else {
            return;
        };
        if self.bus_live(&project_id).await {
            return;
        }
        let supervisor = self.clone();
        let mut restarts = self.proxy_restarts.lock().await;
        drain_proxy_restart_tasks(&mut restarts);
        if restarts.in_flight.contains_key(&project_id) {
            return;
        }
        restarts.in_flight.insert(project_id.clone(), generation);
        restarts.tasks.spawn(async move {
            if let Err(error) = supervisor
                .restart_worker_if_generation(&entry, generation)
                .await
            {
                tracing::warn!("proxy-triggered restart failed for {project_id}: {error}");
            }
            (project_id, generation)
        });
    }

    pub async fn worker_count(&self) -> u64 {
        let slots: Vec<Arc<WorkerSlot>> = self.workers.read().await.values().cloned().collect();
        let mut count = 0;
        for slot in slots {
            let state = slot.record.lock().await.info.state.clone();
            if !matches!(state, WorkerState::Stopped) {
                count += 1;
            }
        }
        count
    }

    pub fn cron_pending(&self, project_id: &str) -> Option<u64> {
        self.cron_pending.read().get(project_id).copied()
    }

    async fn abort_proxy_restart_tasks(&self) {
        let mut restarts = self.proxy_restarts.lock().await;
        restarts.tasks.abort_all();
        while let Some(result) = restarts.tasks.join_next().await {
            if let Err(error) = result {
                if !error.is_cancelled() {
                    tracing::warn!("proxy restart task failed during shutdown: {error}");
                }
            }
        }
        restarts.in_flight.clear();
    }

    async fn drain_child_reap_tasks(&self) {
        let mut tasks = self.child_reap_tasks.lock().await;
        drain_child_reap_tasks(&mut tasks);
    }

    pub(crate) async fn set_project_liveness(
        &self,
        project_id: &str,
        pinned: bool,
        last_activity_ms: u64,
    ) {
        let mut liveness = self.project_liveness.write().await;
        let entry = liveness.entry(project_id.to_string()).or_default();
        entry.pinned = pinned;
        entry.last_activity_ms = entry.last_activity_ms.max(last_activity_ms);
    }

    pub(crate) async fn note_project_activity(&self, project_id: &str, activity_ms: u64) {
        let mut liveness = self.project_liveness.write().await;
        let entry = liveness.entry(project_id.to_string()).or_default();
        entry.last_activity_ms = entry.last_activity_ms.max(activity_ms);
    }

    pub(crate) async fn with_project_op_lock<F, Fut, T>(&self, project_id: &str, f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let slot = self.slot_for(project_id).await;
        let _guard = slot.op_lock.lock().await;
        f().await
    }

    pub(crate) async fn with_existing_project_op_lock<F, Fut, T>(&self, project_id: &str, f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        match self.get_slot(project_id).await {
            Some(slot) => {
                let _guard = slot.op_lock.lock().await;
                f().await
            }
            None => f().await,
        }
    }

    async fn wants_alive(&self, project_id: &str) -> bool {
        if self.automation_suspended.lock().contains(project_id) {
            return false;
        }
        let now = now_ms();
        if self
            .cron_pending(project_id)
            .map(|next_fire_ms| {
                crate::daemon::idle::cron_pending_blocks_idle_stop(next_fire_ms, now)
            })
            .unwrap_or(false)
        {
            return true;
        }
        if self
            .proxy_activity
            .read()
            .get(project_id)
            .map(|activity| activity.live_proxy_streams > 0)
            .unwrap_or(false)
        {
            return true;
        }
        let liveness = self.project_liveness.read().await.get(project_id).cloned();
        let Some(liveness) = liveness else {
            return false;
        };
        if liveness.pinned {
            return true;
        }
        if self.idle_timeout_secs == 0 {
            return true;
        }
        now.saturating_sub(liveness.last_activity_ms) < self.idle_timeout_secs.saturating_mul(1000)
    }

    async fn slot_for(&self, project_id: &str) -> Arc<WorkerSlot> {
        if let Some(slot) = self.workers.read().await.get(project_id).cloned() {
            return slot;
        }
        let mut workers = self.workers.write().await;
        workers
            .entry(project_id.to_string())
            .or_insert_with(|| Arc::new(WorkerSlot::new(project_id.to_string())))
            .clone()
    }

    async fn get_slot(&self, project_id: &str) -> Option<Arc<WorkerSlot>> {
        self.workers.read().await.get(project_id).cloned()
    }

    async fn reusable_info(&self, slot: &Arc<WorkerSlot>) -> Option<WorkerInfo> {
        let record = slot.record.lock().await;
        // Demand polling must not skip monitor backoff or reopen an exhausted crash budget.
        if !record.crash_history.is_empty()
            && (now_ms() < record.restart_not_before_ms
                || next_restart_delay_from_window(&record.crash_history, now_ms()).is_none())
        {
            return Some(record.info.clone());
        }
        match record.info.state.clone() {
            WorkerState::Ready => {
                // The monitor owns exit accounting; demand must not reap a crash unseen.
                Some(record.info.clone())
            }
            WorkerState::Starting => Some(record.info.clone()),
            WorkerState::Stopping => Some(record.info.clone()),
            WorkerState::Crashed => None,
            WorkerState::Stopped
            | WorkerState::Failed {
                ..
            } => None,
        }
    }

    /// True when the lease holder is a child this supervisor started and is still reaping.
    ///
    /// Only `handoff_generation_child_to_reaper` publishes into `reaping_child_pids`, and the reap
    /// task removes the pid the moment `child.wait()` returns, so a pid is present exactly while
    /// the OS process (and therefore its flock) can still be alive.
    fn lease_holder_is_our_dying_child(&self, conflict: &WorkspaceLeaseConflict) -> bool {
        let Some(holder_pid) = conflict.holder.as_ref().map(|holder| holder.pid) else {
            // An unreadable or absent holder record could be anyone's; treat it as foreign.
            return false;
        };
        self.reaping_child_pids.read().contains(&holder_pid)
    }

    /// Probes the workspace lease, but does not report a conflict while the holder is a worker this
    /// supervisor is still tearing down.
    ///
    /// `stop_slot_locked` returns `Ok` as soon as a child that outlived `KILL_WAIT_TIMEOUT` is
    /// handed to the background reaper, so `restart_worker` can reach this probe while the previous
    /// generation is still alive and still holding the lease. Without this wait the restart would
    /// mark the worker `Failed { workspace busy }` with no retry scheduled, and the daemon would
    /// stay locked out of its own project until an unrelated `ensure_worker` arrived.
    async fn probe_foreign_workspace_lease(&self, root: &Path) -> Option<WorkspaceLeaseConflict> {
        let lease_root = workspace_lease_root(root);
        let deadline = Instant::now() + SELF_HELD_LEASE_WAIT;
        loop {
            let probe_root = lease_root.clone();
            let conflict = tokio::task::spawn_blocking(move || probe_workspace_lease(&probe_root))
                .await
                .expect("workspace lease probe task panicked")?;
            if !self.lease_holder_is_our_dying_child(&conflict) {
                return Some(conflict);
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    "workspace lease for {} is still held by our own exiting worker (pid {:?}) \
                     after {:?}; reporting it as busy",
                    lease_root.display(),
                    conflict.holder.as_ref().map(|holder| holder.pid),
                    SELF_HELD_LEASE_WAIT
                );
                return Some(conflict);
            }
            #[cfg(test)]
            self.self_held_lease_wait_started.notify_one();
            tokio::time::sleep(SELF_HELD_LEASE_POLL).await;
        }
    }

    async fn spawn_worker(
        self: &Arc<Self>,
        slot: Arc<WorkerSlot>,
        spec: WorkerLaunchSpec,
        reason: &str,
        fence: u64,
        resumed_generation: Option<u64>,
    ) -> Result<WorkerInfo, String> {
        let _installation = self.installation_fence.read().await;
        if resumed_generation.is_none()
            && self.wake_shutdown.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("worker start rejected during daemon shutdown".into());
        }
        let conflict = self.probe_foreign_workspace_lease(&spec.root).await;
        let mut retry_generation = resumed_generation;
        for attempt in 1..=MAX_PORT_BUSY_RETRIES {
            let (pid, generation, reservation, nonce) = {
                let _guard = slot.op_lock.lock().await;
                let resuming = retry_generation.take();
                if let Some(expected_generation) = resuming {
                    let record = slot.record.lock().await;
                    if record.generation != expected_generation
                        || record.info.state != WorkerState::Starting
                        || record.child.is_some()
                        || record.info.pid.is_some()
                    {
                        return Ok(record.info.clone());
                    }
                } else if let Some(info) = self.reusable_info(&slot).await {
                    return Ok(info);
                }
                if self.wake_shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                    let error = "worker start rejected during daemon shutdown".to_string();
                    if resuming.is_some() {
                        self.mark_failed(&slot, &spec.project_id, error.clone())
                            .await;
                    }
                    return Err(error);
                }
                if resuming.is_some()
                    && (self.buddy_wake_fence(&spec.project_id) != fence
                        || self.automation_suspended.lock().contains(&spec.project_id))
                {
                    let error = "wake cancelled before spawn; budget consumed".to_string();
                    self.mark_failed(&slot, &spec.project_id, error.clone())
                        .await;
                    return Err(error);
                }
                if let Some(conflict) = &conflict {
                    return Ok(self.mark_workspace_busy(&slot, &spec, conflict).await);
                }
                self.clear_workspace_busy(&spec.project_id);
                let reservation = match self.reserve_port_pair() {
                    Ok(reservation) => reservation,
                    Err(error) => {
                        if resuming.is_some() {
                            self.mark_failed(&slot, &spec.project_id, error.clone())
                                .await;
                        }
                        return Err(error);
                    }
                };
                let ports = reservation.ports();
                let nonce = uuid::Uuid::new_v4().to_string();
                let broker_secret = event_bus::new_broker_secret();
                let child = match self
                    .spawn_child_fenced(
                        &spec,
                        ports,
                        &nonce,
                        &broker_secret,
                        Some((fence, u64::MAX)),
                    )
                    .await
                {
                    Ok(child) => child,
                    Err(error) => {
                        self.mark_failed(&slot, &spec.project_id, error.clone())
                            .await;
                        return Err(format!("failed to spawn worker: {error}"));
                    }
                };
                let pid = child.id();
                let mut record = slot.record.lock().await;
                abort_task(&mut record.monitor_task);
                record.generation = record.generation.saturating_add(1);
                record.wake_only = false;
                record.child = Some(child);
                record.instance_token = Some(nonce.clone());
                record.broker_secret = Some(broker_secret);
                record.info = WorkerInfo {
                    project_id: spec.project_id.clone(),
                    pid,
                    http_port: ports.http_port,
                    lsp_port: ports.lsp_port,
                    state: WorkerState::Starting,
                    last_error: None,
                };
                self.start_feed(&slot, &mut record, &nonce);
                (pid, record.generation, reservation, nonce)
            };
            let ports = reservation.ports();
            let _ = self
                .events
                .emit(
                    "worker_starting",
                    Some(spec.project_id.clone()),
                    json!({
                        "pid": pid,
                        "http_port": ports.http_port,
                        "lsp_port": ports.lsp_port,
                        "reason": reason,
                    }),
                )
                .await;

            match self
                .wait_until_ready_or_exit(
                    &slot,
                    generation,
                    pid,
                    ports.http_port,
                    ports.lsp_port,
                    &nonce,
                )
                .await?
            {
                ReadinessOutcome::Superseded(info) => return Ok(info),
                ReadinessOutcome::ForeignResponder => {
                    let _guard = slot.op_lock.lock().await;
                    if let Some(info) = info_if_generation_changed(&slot, generation).await {
                        return Ok(info);
                    }
                    let exit = self.kill_generation_child(&slot, generation).await?;
                    if matches!(exit, GenerationExit::Timeout) {
                        self.handoff_generation_child_to_reaper(
                            &slot,
                            &spec.project_id,
                            generation,
                            false,
                        )
                        .await;
                    }
                    let info = self
                        .mark_failed(
                            &slot,
                            &spec.project_id,
                            "worker port held by another service".to_string(),
                        )
                        .await;
                    let _ = self.events.emit(
                        "worker_exited", Some(spec.project_id.clone()),
                        json!({"reason": "foreign_responder", "retrying_ports": attempt < MAX_PORT_BUSY_RETRIES}),
                    ).await;
                    if attempt < MAX_PORT_BUSY_RETRIES {
                        continue;
                    }
                    return Ok(info);
                }
                ReadinessOutcome::Ready => {
                    let monitor = self.monitor_handle(slot.clone(), spec.clone(), generation);
                    let info = {
                        let mut record = slot.record.lock().await;
                        if record.generation == generation {
                            abort_task(&mut record.monitor_task);
                            record.monitor_task = Some(monitor);
                            record.info.state = WorkerState::Ready;
                            self.mark_feed_ready(&slot, &record);
                            record.info.last_error = None;
                            record.info.clone()
                        } else {
                            monitor.abort();
                            record.info.clone()
                        }
                    };
                    let _ = self
                        .events
                        .emit(
                            "worker_ready",
                            Some(spec.project_id.clone()),
                            json!({
                                "pid": info.pid,
                                "http_port": info.http_port,
                                "lsp_port": info.lsp_port,
                            }),
                        )
                        .await;
                    return Ok(info);
                }
                ReadinessOutcome::Exited(exit_code) if is_workspace_busy_exit(exit_code) => {
                    let conflict = workspace_busy_conflict(&spec.root).await;
                    return Ok(self.mark_workspace_busy(&slot, &spec, &conflict).await);
                }
                ReadinessOutcome::Exited(exit_code) if is_port_busy_exit(exit_code) => {
                    let retrying_ports = attempt < MAX_PORT_BUSY_RETRIES;
                    let _ = self
                        .events
                        .emit(
                            "worker_exited",
                            Some(spec.project_id.clone()),
                            json!({
                                "exit_code": exit_code,
                                "during_startup": true,
                                "retrying_ports": retrying_ports,
                                "attempt": attempt,
                            }),
                        )
                        .await;
                    if retrying_ports {
                        retry_generation = Some(generation);
                        continue;
                    }
                    let info = self
                        .mark_generation_failed(
                            &slot,
                            &spec.project_id,
                            generation,
                            "worker port allocation retry limit reached".to_string(),
                        )
                        .await;
                    return Ok(info);
                }
                ReadinessOutcome::Exited(exit_code) => {
                    let (info, delay) = self
                        .record_unexpected_exit(
                            &slot,
                            &spec.project_id,
                            generation,
                            exit_code,
                            "worker exited before readiness".to_string(),
                        )
                        .await;
                    self.emit_exit_or_crash(&info, exit_code, true, delay).await;
                    if let Some(delay) = delay {
                        let monitor = self.delayed_restart_handle(
                            slot.clone(),
                            spec.clone(),
                            generation,
                            delay,
                        );
                        let mut record = slot.record.lock().await;
                        if record.generation == generation {
                            abort_task(&mut record.monitor_task);
                            record.monitor_task = Some(monitor);
                        } else {
                            monitor.abort();
                        }
                    }
                    return Ok(info);
                }
                ReadinessOutcome::Timeout => {
                    let exit = self.kill_generation_child(&slot, generation).await?;
                    if matches!(exit, GenerationExit::Timeout) {
                        self.handoff_generation_child_to_reaper(
                            &slot,
                            &spec.project_id,
                            generation,
                            false,
                        )
                        .await;
                    }
                    let info = self
                        .mark_generation_failed(
                            &slot,
                            &spec.project_id,
                            generation,
                            "worker readiness timed out".to_string(),
                        )
                        .await;
                    let _ = self
                        .events
                        .emit(
                            "worker_exited",
                            Some(spec.project_id.clone()),
                            json!({"reason": "readiness_timeout", "will_restart": false}),
                        )
                        .await;
                    return Ok(info);
                }
                ReadinessOutcome::Shutdown => {
                    let exit = self.kill_generation_child(&slot, generation).await?;
                    if matches!(exit, GenerationExit::Timeout) {
                        self.handoff_generation_child_to_reaper(
                            &slot,
                            &spec.project_id,
                            generation,
                            false,
                        )
                        .await;
                    }
                    let info = self
                        .mark_generation_failed(
                            &slot,
                            &spec.project_id,
                            generation,
                            "worker startup cancelled by daemon shutdown".to_string(),
                        )
                        .await;
                    return Ok(info);
                }
            }
        }
        let info = self
            .mark_failed(
                &slot,
                &spec.project_id,
                "worker port allocation retry limit reached".to_string(),
            )
            .await;
        Ok(info)
    }

    fn reserve_port_pair(&self) -> Result<PortReservation, String> {
        for _ in 0..32 {
            #[cfg(test)]
            let ports = self.test_port_pairs.lock().pop_front();
            #[cfg(not(test))]
            let ports: Option<PortPair> = None;
            let ports = ports
                .map(Ok)
                .unwrap_or_else(crate::daemon::ports::allocate_port_pair)?;
            let mut reserved = self.reserved_ports.lock();
            if reserved.contains(&ports.http_port) || reserved.contains(&ports.lsp_port) {
                continue;
            }
            reserved.insert(ports.http_port);
            reserved.insert(ports.lsp_port);
            return Ok(PortReservation {
                ports,
                reserved_ports: self.reserved_ports.clone(),
            });
        }
        Err("failed to allocate unreserved worker ports".to_string())
    }

    async fn wait_for_ready_state(&self, project_id: &str) -> Result<WorkerInfo, String> {
        let slot = self
            .get_slot(project_id)
            .await
            .ok_or("worker unavailable")?;
        let mut changes = slot.ready_changes.subscribe();
        let mut shutdown = self.shutdown_tx.subscribe();
        let wait = async {
            loop {
                let info = slot.record.lock().await.info.clone();
                match &info.state {
                    WorkerState::Ready => return Ok(info),
                    WorkerState::Starting => {}
                    _ => return Err(worker_unavailable_reason(&info)),
                }
                tokio::select! {
                    _ = shutdown_requested(&mut shutdown) => return Err("worker startup cancelled by daemon shutdown".into()),
                    _ = changes.changed() => {},
                }
            }
        };
        tokio::time::timeout(READINESS_TIMEOUT, wait)
            .await
            .map_err(|_| "worker readiness timed out".to_string())?
    }

    async fn spawn_child_fenced(
        &self,
        spec: &WorkerLaunchSpec,
        ports: PortPair,
        nonce: &str,
        broker_secret: &str,
        fence: Option<(u64, u64)>,
    ) -> Result<Child, String> {
        let log_path = self.worker_log_path(spec)?;
        let mut command = self
            .worker_command(spec, ports, nonce, broker_secret, &log_path)
            .await?;
        let _ = std::fs::create_dir_all(log_path.parent().unwrap_or(&self.daemon_dir));
        if let Ok(stdout_log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            command.stdout(Stdio::from(stdout_log));
        } else {
            command.stdout(Stdio::null());
        }
        if let Ok(stderr_log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            command.stderr(Stdio::from(stderr_log));
        } else {
            command.stderr(Stdio::null());
        }
        command.stdin(Stdio::null());
        command.kill_on_drop(true);
        // Revocation and stop fence changes linearize against the actual OS spawn.
        let fences = self.wake_fences.lock();
        if fence.is_some_and(|(expected_epoch, expires_at_ms)| {
            self.wake_shutdown.load(std::sync::atomic::Ordering::SeqCst)
                || self.automation_suspended.lock().contains(&spec.project_id)
                || fences.get(&spec.project_id).copied().unwrap_or(0) != expected_epoch
                || now_ms() >= expires_at_ms
        }) {
            return Err("wake cancelled before spawn; budget consumed".into());
        }
        command
            .spawn()
            .map_err(|error| format!("failed to spawn worker command: {error}"))
    }

    fn worker_log_path(&self, spec: &WorkerLaunchSpec) -> Result<PathBuf, String> {
        if !spec.root.is_absolute() {
            return Err("worker project root must be absolute".into());
        }
        let daemon_dir = std::path::absolute(&self.daemon_dir)
            .map_err(|error| format!("failed to resolve worker log directory: {error}"))?;
        Ok(super::paths::project_worker_log_path(
            &daemon_dir,
            &spec.project_id,
            &spec.root,
        ))
    }

    async fn worker_command(
        &self,
        spec: &WorkerLaunchSpec,
        ports: PortPair,
        nonce: &str,
        broker_secret: &str,
        log_path: &Path,
    ) -> Result<tokio::process::Command, String> {
        let mut command = self.worker_command_base()?;
        let daemon_endpoint = match self.worker_transport().callback {
            Some(addr) => format!("https://{addr}"),
            None => {
                let daemon_port = *self.daemon_port.read().await;
                let daemon_host = super::chat_client::connect_host(&self.daemon_bind.read());
                let addr = format!("{daemon_host}:{daemon_port}");
                if !addr
                    .parse::<SocketAddr>()
                    .is_ok_and(|a| a.ip().is_loopback())
                {
                    return Err("custom HTTP worker callbacks require a loopback address".into());
                }
                format!("http://{addr}")
            }
        };
        command.args(worker_args(spec, ports, nonce, &daemon_endpoint, log_path));
        command.env(event_bus::BROKER_SECRET_ENV, broker_secret);
        command.env(super::proxy::WORKER_FORWARD_ENV, self.forward_token(nonce));
        if let Some(token) = &self.daemon_auth_token {
            command.env("REFACT_DAEMON_TOKEN", token);
        }
        if std::env::var_os("RUST_LOG").is_none() {
            command.env("RUST_LOG", crate::daemon::default_log_filter_directives());
        }
        let daemon_dir_env = super::paths::DAEMON_DIR_ENV;
        if let Some(path) = std::env::var_os(daemon_dir_env).filter(|path| !path.is_empty()) {
            // Changing cwd must not move a relative daemon/account-store override into the project.
            let path = std::path::absolute(path).map_err(|error| {
                format!("failed to resolve {daemon_dir_env} for worker: {error}")
            })?;
            command.env(daemon_dir_env, path);
        }
        command.current_dir(&spec.root);
        Ok(command)
    }

    fn worker_command_base(&self) -> Result<tokio::process::Command, String> {
        if let Ok(command) = std::env::var("REFACT_DAEMON_WORKER_CMD") {
            if self.custom_worker_transport().callback.is_some() {
                return Err("cannot switch worker transport after startup".into());
            }
            let parts = shell_words::split(&command)
                .map_err(|error| format!("failed to parse REFACT_DAEMON_WORKER_CMD: {error}"))?;
            let Some((program, args)) = parts.split_first() else {
                return Err("REFACT_DAEMON_WORKER_CMD is empty".to_string());
            };
            let mut cmd = tokio::process::Command::new(program);
            cmd.args(args);
            return Ok(cmd);
        }
        if self.transport.get().and_then(|t| t.callback).is_none() {
            return Err("worker HTTPS callback was not initialized".into());
        }
        if let Some((path, selection)) = super::engine_update::selected(&self.daemon_dir)? {
            if !selection.worker_https {
                return Err("Selected engine predates verified worker HTTPS; use `refact update engine` to install a compatible build before opening projects".into());
            }
            let mut command = tokio::process::Command::new(path);
            if !selection.direct {
                command.arg("worker");
            }
            return Ok(command);
        }
        let executable = self
            .worker_executable
            .as_ref()
            .map_err(|error| error.clone())?;
        let mut cmd = tokio::process::Command::new(executable);
        cmd.arg("worker");
        Ok(cmd)
    }

    async fn wait_until_ready_or_exit(
        &self,
        slot: &Arc<WorkerSlot>,
        generation: u64,
        pid: Option<u32>,
        _http_port: u16,
        _lsp_port: u16,
        _nonce: &str,
    ) -> Result<ReadinessOutcome, String> {
        let deadline = tokio::time::Instant::now() + READINESS_TIMEOUT;
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let mut changes = slot.ready_changes.subscribe();
        let (mut feed, exit_signal) = {
            let record = slot.record.lock().await;
            let Some(feed) = &record.feed else {
                return Ok(ReadinessOutcome::Superseded(record.info.clone()));
            };
            (feed.status.clone(), record.exit_signal.clone())
        };
        loop {
            if self.wake_shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(ReadinessOutcome::Shutdown);
            }
            if let Some(exit_code) = take_exited_child(self, slot, generation).await? {
                return Ok(ReadinessOutcome::Exited(exit_code));
            }
            {
                let record = slot.record.lock().await;
                if record.generation != generation || record.info.pid != pid {
                    return Ok(ReadinessOutcome::Superseded(record.info.clone()));
                }
                match *feed.borrow() {
                    FeedStatus::Live if record.lsp_bound => return Ok(ReadinessOutcome::Ready),
                    FeedStatus::Foreign => return Ok(ReadinessOutcome::ForeignResponder),
                    _ => {}
                }
            }
            tokio::select! {
                _ = shutdown_requested(&mut shutdown_rx) => return Ok(ReadinessOutcome::Shutdown),
                _ = tokio::time::sleep_until(deadline) => return Ok(ReadinessOutcome::Timeout),
                _ = changes.changed() => {},
                _ = feed.changed() => {},
                _ = exit_signal.wait() => {},
            }
        }
    }

    fn monitor_handle(
        self: &Arc<Self>,
        slot: Arc<WorkerSlot>,
        spec: WorkerLaunchSpec,
        generation: u64,
    ) -> JoinHandle<()> {
        let supervisor = self.clone();
        tokio::spawn(async move {
            supervisor.monitor_worker(slot, spec, generation).await;
        })
    }

    fn delayed_restart_handle(
        self: &Arc<Self>,
        slot: Arc<WorkerSlot>,
        spec: WorkerLaunchSpec,
        generation: u64,
        delay: Duration,
    ) -> JoinHandle<()> {
        let supervisor = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            supervisor.restart_after_delay(slot, spec, generation).await;
        })
    }

    async fn restart_after_delay(
        self: Arc<Self>,
        slot: Arc<WorkerSlot>,
        spec: WorkerLaunchSpec,
        generation: u64,
    ) {
        let fence = self.buddy_wake_fence(&spec.project_id);
        {
            let _guard = slot.op_lock.lock().await;
            let mut record = slot.record.lock().await;
            if record.generation != generation
                || !matches!(record.info.state.clone(), WorkerState::Starting)
                || record.child.is_some()
                || record.info.pid.is_some()
            {
                return;
            }
            record.monitor_task = None;
        }
        let _ = self
            .spawn_worker(
                slot.clone(),
                spec.clone(),
                "auto_restart",
                fence,
                Some(generation),
            )
            .await;
    }

    async fn monitor_worker(
        self: Arc<Self>,
        slot: Arc<WorkerSlot>,
        spec: WorkerLaunchSpec,
        generation: u64,
    ) {
        let mut changes = slot.ready_changes.subscribe();
        let exit_signal = slot.record.lock().await.exit_signal.clone();
        loop {
            tokio::select! {
                _ = exit_signal.wait() => {},
                _ = changes.changed() => if !self.generation_is_active(&slot, generation).await { return; },
            }
            let exit_code = match take_exited_child(&self, &slot, generation).await {
                Ok(Some(exit_code)) => exit_code,
                Ok(None) => {
                    if !self.generation_is_active(&slot, generation).await {
                        return;
                    }
                    continue;
                }
                Err(error) => {
                    tracing::warn!("worker monitor failed for {}: {error}", spec.project_id);
                    return;
                }
            };
            if self
                .record_stopped_if_requested(&slot, &spec.project_id, generation)
                .await
            {
                return;
            }
            if is_workspace_busy_exit(exit_code) {
                let conflict = workspace_busy_conflict(&spec.root).await;
                self.mark_workspace_busy(&slot, &spec, &conflict).await;
                return;
            }
            let (info, delay) = self
                .record_unexpected_exit(
                    &slot,
                    &spec.project_id,
                    generation,
                    exit_code,
                    "worker exited".to_string(),
                )
                .await;
            self.emit_exit_or_crash(&info, exit_code, false, delay)
                .await;
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
                self.restart_after_delay(slot.clone(), spec.clone(), generation)
                    .await;
            }
            return;
        }
    }

    async fn generation_is_active(&self, slot: &Arc<WorkerSlot>, generation: u64) -> bool {
        let record = slot.record.lock().await;
        record.generation == generation && record.child.is_some()
    }

    async fn record_stopped_if_requested(
        &self,
        slot: &Arc<WorkerSlot>,
        project_id: &str,
        generation: u64,
    ) -> bool {
        let info = {
            let mut record = slot.record.lock().await;
            if record.generation != generation
                || !matches!(record.info.state.clone(), WorkerState::Stopping)
            {
                return false;
            }
            record.info.pid = None;
            record.instance_token = None;
            record.info.state = WorkerState::Stopped;
            record.info.last_error = None;
            record.info.clone()
        };
        let _ = self
            .events
            .emit(
                "worker_stopped",
                Some(project_id.to_string()),
                json!({"pid": info.pid}),
            )
            .await;
        true
    }

    async fn record_unexpected_exit(
        &self,
        slot: &Arc<WorkerSlot>,
        project_id: &str,
        generation: u64,
        exit_code: Option<i32>,
        reason: String,
    ) -> (WorkerInfo, Option<Duration>) {
        let now = now_ms();
        let wants_alive = self.wants_alive(project_id).await;
        let mut record = slot.record.lock().await;
        if record.generation != generation {
            return (record.info.clone(), None);
        }
        push_crash(&mut record.crash_history, now);
        let delay =
            next_restart_delay_from_window(&record.crash_history, now).map(runtime_restart_delay);
        record.restart_not_before_ms = delay
            .map(|delay| now.saturating_add(delay.as_millis() as u64))
            .unwrap_or(0);
        record.child = None;
        record.instance_token = None;
        record.info.pid = None;
        record.info.last_error = Some(match exit_code {
            Some(code) => format!("{reason} (exit code {code})"),
            None => format!("{reason} (signal)"),
        });
        let wants_alive = wants_alive && !record.wake_only;
        if delay.is_some() && wants_alive {
            record.info.state = WorkerState::Starting;
        } else if delay.is_none() {
            record.info.state = WorkerState::Crashed;
        } else {
            record.info.state = WorkerState::Stopped;
        }
        // The exit already stopped the feed, which woke readiness waiters while the state still
        // said `Starting`; one that looked then must be woken again by the state the exit settled
        // on, or it sleeps until the readiness timeout.
        slot.notify_readiness();
        (record.info.clone(), delay.filter(|_| wants_alive))
    }

    async fn emit_exit_or_crash(
        &self,
        info: &WorkerInfo,
        exit_code: Option<i32>,
        during_startup: bool,
        delay: Option<Duration>,
    ) {
        let will_restart = delay.is_some();
        let _ = self
            .events
            .emit(
                "worker_exited",
                Some(info.project_id.clone()),
                json!({
                    "exit_code": exit_code,
                    "during_startup": during_startup,
                    "will_restart": will_restart,
                    "restart_delay_ms": delay.map(|d| d.as_millis() as u64),
                }),
            )
            .await;
        if will_restart || matches!(info.state.clone(), WorkerState::Crashed) {
            let _ = self
                .events
                .emit(
                    "worker_crashed",
                    Some(info.project_id.clone()),
                    json!({
                        "last_error": info.last_error,
                        "exit_code": exit_code,
                        "during_startup": during_startup,
                        "restarting": will_restart,
                        "restart_delay_ms": delay.map(|d| d.as_millis() as u64),
                    }),
                )
                .await;
        }
        if matches!(info.state.clone(), WorkerState::Crashed)
            && self.cron_pending(&info.project_id).is_some()
        {
            let _ = self
                .events
                .emit(
                    "cron_worker_crashed",
                    Some(info.project_id.clone()),
                    json!({"next_fire_ms": self.cron_pending(&info.project_id)}),
                )
                .await;
        }
    }

    fn worker_shutdown_request(&self, port: u16) -> reqwest::RequestBuilder {
        let transport = self.worker_transport();
        let request = transport
            .stop
            .post(format!("{}/v1/graceful-shutdown", transport.origin(port)));
        match (transport.callback, &self.daemon_auth_token) {
            (Some(_), Some(token)) => request.bearer_auth(token),
            _ => request,
        }
    }

    async fn stop_slot_locked(
        &self,
        slot: &Arc<WorkerSlot>,
        project_id: &str,
        emit_event: bool,
    ) -> Result<WorkerInfo, String> {
        let (generation, was_ready) = {
            let mut record = slot.record.lock().await;
            abort_task(&mut record.monitor_task);
            record.generation = record.generation.saturating_add(1);
            let was_ready = matches!(record.info.state, WorkerState::Ready);
            record.info.state = if record.child.is_some() {
                WorkerState::Stopping
            } else {
                WorkerState::Stopped
            };
            let health = if record.info.state == WorkerState::Stopping {
                Health::Draining
            } else {
                Health::Offline
            };
            self.stop_feed(slot, &mut record, health);
            (record.generation, was_ready)
        };
        let (http_port, had_child, pid) = {
            let record = slot.record.lock().await;
            (
                record.info.http_port,
                record.child.is_some(),
                record.info.pid,
            )
        };
        let mut exit = if had_child {
            GenerationExit::Timeout
        } else {
            GenerationExit::NoChild
        };
        if had_child && was_ready {
            tracing::info!("worker {project_id} (pid {pid:?}): requesting graceful shutdown");
            let stage = std::time::Instant::now();
            let answer = match self.worker_shutdown_request(http_port).send().await {
                Ok(response) => response.status().to_string(),
                Err(error) => error.to_string(),
            };
            tracing::info!(
                "worker {project_id} (pid {pid:?}): graceful shutdown request answered in {:?} ({answer})",
                stage.elapsed()
            );
            exit = self
                .wait_for_generation_exit(slot, generation, GRACEFUL_STOP_TIMEOUT)
                .await?;
            tracing::info!(
                "worker {project_id} (pid {pid:?}): graceful stop {} after {:?}",
                exit.label(),
                stage.elapsed()
            );
            if matches!(exit, GenerationExit::Timeout) {
                let stage = std::time::Instant::now();
                exit = self.kill_generation_child(slot, generation).await?;
                tracing::info!(
                    "worker {project_id} (pid {pid:?}): kill {} after {:?}",
                    exit.label(),
                    stage.elapsed()
                );
            }
        } else if had_child {
            let stage = std::time::Instant::now();
            exit = self.kill_generation_child(slot, generation).await?;
            tracing::info!(
                "worker {project_id} (pid {pid:?}, not ready): kill {} after {:?}",
                exit.label(),
                stage.elapsed()
            );
        }
        if matches!(exit, GenerationExit::Timeout) {
            let handed_off = self
                .handoff_generation_child_to_reaper(slot, project_id, generation, emit_event)
                .await;
            tracing::info!(
                "worker {project_id} (pid {pid:?}): outlived the kill wait; handed to the reaper: {handed_off}"
            );
            let record = slot.record.lock().await;
            if handed_off {
                return Ok(record.info.clone());
            }
        }
        let info = {
            let mut record = slot.record.lock().await;
            record.child = None;
            record.instance_token = None;
            record.info.pid = None;
            record.info.state = WorkerState::Stopped;
            record.info.last_error = None;
            self.stop_feed(slot, &mut record, Health::Offline);
            record.info.clone()
        };
        if emit_event {
            let _ = self
                .events
                .emit("worker_stopped", Some(project_id.to_string()), json!({}))
                .await;
        }
        Ok(info)
    }

    async fn wait_for_generation_exit(
        &self,
        slot: &Arc<WorkerSlot>,
        generation: u64,
        timeout: Duration,
    ) -> Result<GenerationExit, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        let exit_signal = slot.record.lock().await.exit_signal.clone();
        loop {
            match poll_generation_child(self, slot, generation).await? {
                ChildPoll::Exited(_) => return Ok(GenerationExit::Exited),
                ChildPoll::NoChild => return Ok(GenerationExit::NoChild),
                ChildPoll::Superseded => return Ok(GenerationExit::Superseded),
                ChildPoll::Running => {}
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return Ok(GenerationExit::Timeout),
                _ = exit_signal.wait() => {},
            }
        }
    }

    async fn kill_generation_child(
        &self,
        slot: &Arc<WorkerSlot>,
        generation: u64,
    ) -> Result<GenerationExit, String> {
        {
            let mut record = slot.record.lock().await;
            if record.generation != generation {
                return Ok(GenerationExit::Superseded);
            }
            let Some(child) = record.child.as_mut() else {
                return Ok(GenerationExit::NoChild);
            };
            if let Err(error) = child.start_kill() {
                tracing::warn!("failed to request worker kill: {error}");
            }
        }
        self.wait_for_generation_exit(slot, generation, KILL_WAIT_TIMEOUT)
            .await
    }

    async fn handoff_generation_child_to_reaper(
        &self,
        slot: &Arc<WorkerSlot>,
        project_id: &str,
        generation: u64,
        emit_stopped: bool,
    ) -> bool {
        let child = {
            let mut record = slot.record.lock().await;
            if record.generation != generation {
                return false;
            }
            record.child.take()
        };
        let Some(mut child) = child else {
            return false;
        };
        // The child keeps its workspace lease until it actually dies. Publish its pid so
        // `spawn_worker` recognises the holder as one of ours and waits instead of latching
        // `Failed { workspace busy }` and blaming a foreign engine.
        let reaping_pid = child.id();
        if let Some(pid) = reaping_pid {
            self.reaping_child_pids.write().insert(pid);
        }
        let reaping_child_pids = self.reaping_child_pids.clone();
        let slot = slot.clone();
        let project_id = project_id.to_string();
        let events = self.events.clone();
        let mut tasks = self.child_reap_tasks.lock().await;
        drain_child_reap_tasks(&mut tasks);
        tasks.spawn(async move {
            let _ = child.wait().await;
            if let Some(pid) = reaping_pid {
                reaping_child_pids.write().remove(&pid);
            }
            let stopped = {
                let mut record = slot.record.lock().await;
                if record.generation != generation {
                    return;
                }
                record.info.pid = None;
                record.instance_token = None;
                if matches!(record.info.state, WorkerState::Stopping) {
                    record.info.state = WorkerState::Stopped;
                    record.info.last_error = None;
                    true
                } else {
                    false
                }
            };
            if emit_stopped && stopped {
                let _ = events
                    .emit("worker_stopped", Some(project_id), json!({}))
                    .await;
            }
        });
        true
    }

    async fn mark_failed(
        &self,
        slot: &Arc<WorkerSlot>,
        project_id: &str,
        reason: String,
    ) -> WorkerInfo {
        let mut record = slot.record.lock().await;
        record.child = None;
        record.instance_token = None;
        record.info = WorkerInfo {
            project_id: project_id.to_string(),
            pid: None,
            http_port: record.info.http_port,
            lsp_port: record.info.lsp_port,
            state: WorkerState::Failed {
                reason: reason.clone(),
            },
            last_error: Some(reason),
        };
        self.stop_feed(slot, &mut record, Health::Offline);
        record.info.clone()
    }

    async fn mark_generation_failed(
        &self,
        slot: &Arc<WorkerSlot>,
        project_id: &str,
        generation: u64,
        reason: String,
    ) -> WorkerInfo {
        let mut record = slot.record.lock().await;
        if record.generation != generation {
            return record.info.clone();
        }
        let pid = record.info.pid;
        record.info = WorkerInfo {
            project_id: project_id.to_string(),
            pid,
            http_port: record.info.http_port,
            lsp_port: record.info.lsp_port,
            state: WorkerState::Failed {
                reason: reason.clone(),
            },
            last_error: Some(reason),
        };
        self.stop_feed(slot, &mut record, Health::Offline);
        record.info.clone()
    }
}

impl WorkerSlot {
    fn notify_readiness(&self) {
        self.ready_changes
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    fn new(project_id: String) -> Self {
        Self {
            op_lock: Mutex::new(()),
            feed_guard: Arc::new(SyncMutex::new(())),
            ready_changes: watch::channel(0).0,
            record: Mutex::new(WorkerRecord {
                info: WorkerInfo {
                    project_id,
                    pid: None,
                    http_port: 0,
                    lsp_port: 0,
                    state: WorkerState::Stopped,
                    last_error: None,
                },
                child: None,
                instance_token: None,
                broker_secret: None,
                generation: 0,
                wake_only: false,
                crash_history: VecDeque::new(),
                restart_not_before_ms: 0,
                monitor_task: None,
                feed: None,
                lsp_bound: false,
                exit_signal: ChildExitSignal::default(),
            }),
        }
    }
}

struct PortReservation {
    ports: PortPair,
    reserved_ports: Arc<SyncMutex<HashSet<u16>>>,
}

impl PortReservation {
    fn ports(&self) -> PortPair {
        self.ports
    }
}

impl Drop for PortReservation {
    fn drop(&mut self) {
        let mut reserved = self.reserved_ports.lock();
        reserved.remove(&self.ports.http_port);
        reserved.remove(&self.ports.lsp_port);
    }
}

enum ReadinessOutcome {
    Superseded(WorkerInfo),
    ForeignResponder,
    Ready,
    Exited(Option<i32>),
    Timeout,
    Shutdown,
}

enum ChildPoll {
    Running,
    Exited(Option<i32>),
    NoChild,
    Superseded,
}

enum GenerationExit {
    Exited,
    NoChild,
    Superseded,
    Timeout,
}

impl GenerationExit {
    fn label(&self) -> &'static str {
        match self {
            GenerationExit::Exited => "exited",
            GenerationExit::NoChild => "found no child",
            GenerationExit::Superseded => "was superseded",
            GenerationExit::Timeout => "timed out",
        }
    }
}

fn worker_args(
    spec: &WorkerLaunchSpec,
    ports: PortPair,
    nonce: &str,
    daemon_endpoint: &str,
    log_path: &Path,
) -> Vec<OsString> {
    let mut args = vec![
        "--workspace-folder".into(),
        spec.root.to_string_lossy().into_owned().into(),
        "--http-port".into(),
        ports.http_port.to_string().into(),
        "--http-host".into(),
        "127.0.0.1".into(),
        "--lsp-port".into(),
        ports.lsp_port.to_string().into(),
        "--ping-message".into(),
        nonce.into(),
        "--project-id".into(),
        spec.project_id.clone().into(),
        "--daemon-endpoint".into(),
        daemon_endpoint.into(),
        "--logs-to-file".into(),
        log_path.as_os_str().to_owned(),
    ];
    if spec.settings.ast {
        args.push("--ast".into());
        args.push("--ast-max-files".into());
        args.push(spec.settings.ast_max_files.to_string().into());
    }
    args
}

#[derive(Clone, Default)]
struct ChildExitSignal {
    #[cfg(target_os = "linux")]
    pidfd: Option<Arc<tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>>>,
}

impl ChildExitSignal {
    fn new(_pid: Option<u32>) -> Self {
        #[cfg(target_os = "linux")]
        if let Some(pid) = _pid {
            use std::os::fd::{FromRawFd, OwnedFd};
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0_u32) };
            if fd >= 0 {
                let fd = unsafe { OwnedFd::from_raw_fd(fd as _) };
                // SAFETY: `fd` owns the pidfd opened above, so it stays open and names the same
                // file description for as long as the AsyncFd holds it.
                if let Ok(pidfd) = unsafe { tokio::io::unix::AsyncFd::register(fd) } {
                    return Self {
                        pidfd: Some(Arc::new(pidfd)),
                    };
                }
            }
        }
        Self::default()
    }

    async fn wait(&self) {
        #[cfg(target_os = "linux")]
        if let Some(pidfd) = &self.pidfd {
            if pidfd.readable().await.is_ok() {
                return;
            }
        }
        tokio::time::sleep(READINESS_POLL).await;
    }
}

async fn take_exited_child(
    supervisor: &Supervisor,
    slot: &Arc<WorkerSlot>,
    generation: u64,
) -> Result<Option<Option<i32>>, String> {
    match poll_generation_child(supervisor, slot, generation).await? {
        ChildPoll::Exited(exit_code) => Ok(Some(exit_code)),
        ChildPoll::Running | ChildPoll::NoChild | ChildPoll::Superseded => Ok(None),
    }
}

async fn poll_generation_child(
    supervisor: &Supervisor,
    slot: &Arc<WorkerSlot>,
    generation: u64,
) -> Result<ChildPoll, String> {
    let mut record = slot.record.lock().await;
    if record.generation != generation {
        return Ok(ChildPoll::Superseded);
    }
    let Some(child) = record.child.as_mut() else {
        return Ok(ChildPoll::NoChild);
    };
    match child.try_wait() {
        Ok(Some(status)) => {
            let code = status.code();
            record.child = None;
            record.instance_token = None;
            record.info.pid = None;
            supervisor.stop_feed(slot, &mut record, Health::Offline);
            Ok(ChildPoll::Exited(code))
        }
        Ok(None) => Ok(ChildPoll::Running),
        Err(error) => Err(format!("failed to poll worker child: {error}")),
    }
}

async fn info_if_generation_changed(slot: &Arc<WorkerSlot>, generation: u64) -> Option<WorkerInfo> {
    let record = slot.record.lock().await;
    (record.generation != generation).then(|| record.info.clone())
}

async fn shutdown_requested(shutdown_rx: &mut watch::Receiver<Option<String>>) {
    loop {
        let already_requested = shutdown_rx.borrow().is_some();
        if already_requested {
            return;
        }
        if shutdown_rx.changed().await.is_err() {
            return;
        }
    }
}

fn worker_unavailable_reason(info: &WorkerInfo) -> String {
    match &info.state {
        WorkerState::Failed {
            reason,
        } => reason.clone(),
        WorkerState::Crashed => info
            .last_error
            .clone()
            .unwrap_or_else(|| "worker crashed".to_string()),
        WorkerState::Stopped => "worker stopped".to_string(),
        WorkerState::Stopping => "worker stopping".to_string(),
        WorkerState::Starting => "worker starting".to_string(),
        WorkerState::Ready => "worker unavailable".to_string(),
    }
}

fn abort_task(task: &mut Option<JoinHandle<()>>) {
    if let Some(task) = task.take() {
        task.abort();
    }
}

fn drain_proxy_restart_tasks(restarts: &mut ProxyRestartTracker) {
    while let Some(result) = restarts.tasks.try_join_next() {
        match result {
            Ok((project_id, generation)) => {
                if restarts
                    .in_flight
                    .get(&project_id)
                    .is_some_and(|in_flight_generation| *in_flight_generation == generation)
                {
                    restarts.in_flight.remove(&project_id);
                }
            }
            Err(error) => {
                tracing::warn!("proxy restart task failed: {error}");
                restarts.in_flight.clear();
            }
        }
    }
}

fn drain_child_reap_tasks(tasks: &mut JoinSet<()>) {
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result {
            tracing::warn!("worker reap task failed: {error}");
        }
    }
}

fn is_port_busy_exit(exit_code: Option<i32>) -> bool {
    matches!(exit_code, Some(48) | Some(98) | Some(10048))
}

fn is_workspace_busy_exit(exit_code: Option<i32>) -> bool {
    exit_code == Some(WORKSPACE_BUSY_EXIT_CODE)
}

fn workspace_lease_root(root: &Path) -> PathBuf {
    crate::daemon::lock::normalize_workspace_roots(
        &crate::daemon::paths::cache_root(),
        std::slice::from_ref(&root.to_path_buf()),
    )
    .into_iter()
    .next()
    .unwrap_or_else(|| root.to_path_buf())
}

async fn workspace_busy_conflict(root: &Path) -> WorkspaceLeaseConflict {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let root = workspace_lease_root(&root);
        probe_workspace_lease(&root).unwrap_or_else(|| WorkspaceLeaseConflict {
            path: crate::daemon::lock::workspace_lease_path(&root),
            root,
            holder: None,
        })
    })
    .await
    .expect("workspace lease probe task panicked")
}

fn push_crash(history: &mut VecDeque<u64>, now: u64) {
    while history
        .front()
        .map(|ts| now.saturating_sub(*ts) > CRASH_WINDOW_MS)
        .unwrap_or(false)
    {
        history.pop_front();
    }
    history.push_back(now);
}

pub fn next_restart_delay(crash_history: &[u64], now: u64) -> Option<Duration> {
    let recent = crash_history
        .iter()
        .copied()
        .filter(|ts| now.saturating_sub(*ts) <= CRASH_WINDOW_MS)
        .collect::<Vec<_>>();
    let recent_count = recent.len();
    if recent_count > 5 {
        return None;
    }
    let exponent = recent_count.saturating_sub(1).min(3) as u32;
    let base_ms = (1_000u64 << exponent).min(MAX_RESTART_DELAY_MS);
    Some(Duration::from_millis(
        base_ms + restart_jitter_ms(&recent, now, base_ms),
    ))
}

fn restart_jitter_ms(crash_history: &[u64], now: u64, base_ms: u64) -> u64 {
    if crash_history.is_empty() {
        return 0;
    }
    let cap = (base_ms / 4).min(MAX_RESTART_JITTER_MS);
    if cap == 0 {
        return 0;
    }
    let seed = crash_history.iter().fold(now, |acc, ts| {
        acc.wrapping_mul(1_099_511_628_211).wrapping_add(*ts)
    });
    seed % (cap + 1)
}

fn next_restart_delay_from_window(history: &VecDeque<u64>, now: u64) -> Option<Duration> {
    let values: Vec<u64> = history.iter().copied().collect();
    next_restart_delay(&values, now)
}

fn runtime_restart_delay(delay: Duration) -> Duration {
    std::env::var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(delay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::events::DaemonEvent;
    use tokio::sync::broadcast;

    const HANG_GUARD: Duration =
        Duration::from_secs(READINESS_TIMEOUT.as_secs() + KILL_WAIT_TIMEOUT.as_secs());

    struct RestoreDaemonDir(Option<OsString>);

    impl Drop for RestoreDaemonDir {
        fn drop(&mut self) {
            let key = super::super::paths::DAEMON_DIR_ENV;
            match self.0.take() {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    struct EnvGuard {
        keys: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn bundled_worker() -> Self {
            let key = "REFACT_DAEMON_WORKER_CMD";
            let value = std::env::var(key).ok();
            std::env::remove_var(key);
            Self {
                keys: vec![(key, value)],
            }
        }

        fn fake_worker() -> Option<Self> {
            let python = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".to_string());
            if std::process::Command::new(&python)
                .arg("--version")
                .output()
                .is_err()
            {
                return None;
            }
            let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("tests")
                .join("fake_worker.py");
            let keys = vec![
                (
                    "REFACT_DAEMON_WORKER_CMD",
                    std::env::var("REFACT_DAEMON_WORKER_CMD").ok(),
                ),
                (
                    "REFACT_DAEMON_SUPERVISOR_BACKOFF_MS",
                    std::env::var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS").ok(),
                ),
                ("FAKE_WORKER_CRASH", std::env::var("FAKE_WORKER_CRASH").ok()),
                (
                    "FAKE_WORKER_DELAY_READY",
                    std::env::var("FAKE_WORKER_DELAY_READY").ok(),
                ),
            ];
            std::env::set_var(
                "REFACT_DAEMON_WORKER_CMD",
                shell_words::join([python.as_str(), script.to_string_lossy().as_ref()]),
            );
            std::env::set_var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1");
            std::env::remove_var("FAKE_WORKER_CRASH");
            std::env::remove_var("FAKE_WORKER_DELAY_READY");
            Some(Self {
                keys,
            })
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.keys.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    async fn enable_https(
        supervisor: &Supervisor,
        dir: &Path,
    ) -> refact_server::http::https::Listener {
        let listener = refact_server::http::https::Listener::internal(0, dir)
            .await
            .unwrap();
        supervisor
            .enable_worker_https(listener.local_addr(), listener.ca_der())
            .unwrap();
        listener
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn worker_https_verifies_the_local_ca_and_refuses_redirects_and_plaintext() {
        use axum::{response::Redirect, routing::get, Router};
        use refact_server::http::https::Listener;
        use tokio_util::task::AbortOnDropHandle;

        let _worker_command = EnvGuard::bundled_worker();
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            8488,
        );
        let callback = enable_https(&supervisor, dir.path()).await;
        assert!(supervisor
            .enable_worker_https(callback.local_addr(), callback.ca_der())
            .is_err());
        let worker = Listener::internal(0, dir.path()).await.unwrap();
        let other = Listener::internal(0, &dir.path().join("other"))
            .await
            .unwrap();
        let transport = supervisor.worker_transport();
        let endpoint = transport.origin(worker.local_addr().port());
        let untrusted = transport.origin(other.local_addr().port());
        let other_client = refact_lsp::daemon_link::worker_client_builder(Some(other.ca_der()))
            .unwrap()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let callback_client = {
            use refact_lsp::daemon_link::daemon_callback_client;
            let key = super::super::paths::DAEMON_DIR_ENV;
            let _restore = RestoreDaemonDir(std::env::var_os(key));
            std::env::set_var(key, dir.path().join("missing"));
            assert!(daemon_callback_client(&endpoint).await.is_err());
            std::env::set_var(key, dir.path());
            daemon_callback_client(&endpoint).await.unwrap()
        };
        let router = Router::new()
            .route("/", get(|| async { Redirect::temporary("/redirected") }))
            .route("/redirected", get(|| async { "redirect followed" }));
        let _worker = AbortOnDropHandle::new(tokio::spawn(
            worker.serve_internal(router.clone(), std::future::pending()),
        ));
        let _other = AbortOnDropHandle::new(tokio::spawn(
            other.serve_internal(router, std::future::pending()),
        ));
        let server = axum::Server::try_bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let plain = format!("http://{}", server.local_addr());
        let plain_router = Router::new().route("/", get(|| async { "plaintext accepted" }));
        let _plain =
            AbortOnDropHandle::new(tokio::spawn(server.serve(plain_router.into_make_service())));
        assert_eq!(
            other_client.get(&untrusted).send().await.unwrap().status(),
            307
        );
        let legacy = refact_lsp::daemon_link::daemon_callback_client(&plain)
            .await
            .unwrap();
        assert_eq!(legacy.get(&plain).send().await.unwrap().status(), 200);
        let clients = [
            &transport.proxy,
            &transport.stream,
            &transport.bus,
            &transport.stop,
            &callback_client,
        ];
        for client in clients {
            let get = |url: &str| client.get(url).timeout(Duration::from_secs(5)).send();
            assert_eq!(get(&endpoint).await.unwrap().status(), 307);
            assert!(get(&untrusted).await.unwrap_err().is_connect());
            assert!(get(&plain).await.is_err());
        }
    }

    fn test_launch_spec(root: PathBuf) -> WorkerLaunchSpec {
        WorkerLaunchSpec {
            project_id: "project".to_string(),
            root,
            settings: ProjectSettings::default(),
        }
    }

    #[test]
    fn worker_launch_never_forwards_retired_vecdb_flags() {
        let mut spec = test_launch_spec(PathBuf::from("project"));
        spec.settings = serde_json::from_value(serde_json::json!({
            "ast": true,
            "ast_max_files": 17,
            "vecdb": true,
            "vecdb_max_files": 999,
        }))
        .unwrap();
        let args = worker_args(
            &spec,
            PortPair {
                http_port: 8001,
                lsp_port: 8002,
            },
            "nonce",
            "http://127.0.0.1:8000",
            Path::new("daemon/logs/test.log"),
        );
        assert!(args.iter().any(|arg| arg == "--ast"));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--ast-max-files", "17"]));
        assert!(!args
            .iter()
            .any(|arg| arg.as_encoded_bytes().starts_with(b"--vecdb") || arg == "--wait-vecdb"));
    }

    #[test]
    fn worker_log_path_rejects_relative_project_root() {
        let dir = tempfile::tempdir().unwrap();
        let daemon_dir = dir.path().join("daemon");
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            daemon_dir,
            0,
        );
        let spec = test_launch_spec(PathBuf::from("relative/project"));

        assert_eq!(
            supervisor.worker_log_path(&spec).unwrap_err(),
            "worker project root must be absolute"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(daemon, runtime_settings)]
    async fn worker_log_native_path_survives_command_dispatch_and_writing() {
        use crate::cli_dispatch::{parse_from, RefactCliCommand};
        use crate::daemon::test_support::{keeps_native_marker, native_file_name};
        use refact_server::http::routers::v1::bug_report::{read_redacted_lines, resolve_engine_log};
        use std::io::Write;

        let _worker_command = EnvGuard::bundled_worker();
        let dir = tempfile::tempdir().unwrap();
        let daemon_dir = dir.path().join(native_file_name("daemon-", ""));
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            daemon_dir.clone(),
            0,
        );
        let _listener = enable_https(&supervisor, dir.path()).await;
        let spec = test_launch_spec(dir.path().join("project"));
        let path = supervisor.worker_log_path(&spec).unwrap();
        let logs_dir = daemon_dir.join("logs");
        assert_eq!(path.parent(), Some(logs_dir.as_path()));
        assert!(path.is_absolute());
        assert!(keeps_native_marker(&path));
        #[cfg(not(target_os = "macos"))]
        assert!(path.to_str().is_none());

        let command = supervisor
            .worker_command(
                &spec,
                PortPair {
                    http_port: 0,
                    lsp_port: 0,
                },
                "nonce",
                "broker-secret",
                &path,
            )
            .await
            .unwrap();
        assert_eq!(
            command.as_std().get_current_dir(),
            Some(spec.root.as_path())
        );
        let RefactCliCommand::Worker(cmdline) = parse_from(
            [command.as_std().get_program()]
                .into_iter()
                .chain(command.as_std().get_args()),
        )
        .unwrap() else {
            panic!("expected worker dispatch");
        };
        assert_eq!(cmdline.logs_to_file, path);

        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::write(&path, b"output before tracing\n").unwrap();
        let (mut writer, guard) =
            crate::daemon::non_blocking_bounded_log_writer(&cmdline.logs_to_file);
        writer.write_all(b"tracing token=fixture-secret\n").unwrap();
        drop(guard);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"output before tracing\ntracing token=fixture-secret\n"
        );

        let source = resolve_engine_log(&cmdline.logs_to_file, dir.path()).await;
        assert_eq!(source.path, path);
        let (exists, lines, error) = read_redacted_lines(&source, 2).await;
        assert!(exists);
        assert_eq!(error, None);
        assert_eq!(lines, ["output before tracing", "tracing [REDACTED]"]);
    }

    /// The crash that ends a crash loop is the waiters' last state change. The exit stops the feed
    /// (waking waiters) a moment before it records the crash; a waiter that read the state in
    /// between, still `Starting`, used to sleep until the readiness timeout and report that
    /// instead of the crash.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_readiness_waiter_sees_the_crash_that_ends_a_crash_loop() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            0,
        );
        let slot = supervisor.slot_for("crash-loop").await;
        {
            let mut record = slot.record.lock().await;
            record.generation = 7;
            record.info.state = WorkerState::Starting;
            let now = now_ms();
            for _ in 0..5 {
                push_crash(&mut record.crash_history, now);
            }
        }
        let waiter = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.wait_for_ready_state("crash-loop").await }
        });
        // The waiter reads `Starting` and waits, as one woken by the feed stopping would.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let (info, delay) = supervisor
            .record_unexpected_exit(
                &slot,
                "crash-loop",
                7,
                Some(1),
                "worker exited before readiness".to_string(),
            )
            .await;
        assert_eq!(info.state, WorkerState::Crashed);
        assert_eq!(delay, None);
        // On the paused clock a waiter nobody wakes reaches its readiness timeout at once.
        let error = waiter.await.unwrap().unwrap_err();
        assert!(
            error.contains("worker exited before readiness"),
            "the waiter did not see the crash: {error}"
        );
    }

    #[test]
    fn restart_delay_follows_backoff_schedule() {
        assert_eq!(next_restart_delay(&[], 100), Some(Duration::from_secs(1)));
        assert_eq!(
            next_restart_delay(&[100], 100),
            Some(Duration::from_millis(
                1_000 + restart_jitter_ms(&[100], 100, 1_000)
            ))
        );
        assert_eq!(
            next_restart_delay(&[100, 200], 200),
            Some(Duration::from_millis(
                2_000 + restart_jitter_ms(&[100, 200], 200, 2_000)
            ))
        );
        assert_eq!(
            next_restart_delay(&[100, 200, 300], 300),
            Some(Duration::from_millis(
                4_000 + restart_jitter_ms(&[100, 200, 300], 300, 4_000)
            ))
        );
        assert_eq!(
            next_restart_delay(&[100, 200, 300, 400, 500], 500),
            Some(Duration::from_millis(
                8_000 + restart_jitter_ms(&[100, 200, 300, 400, 500], 500, 8_000)
            ))
        );
        assert_eq!(
            next_restart_delay(&[100, 200, 300, 400, 500, 600], 600),
            None
        );
    }

    #[test]
    fn port_busy_exit_matrix_excludes_clean_exit() {
        assert!(!is_port_busy_exit(Some(0)));
        assert!(!is_port_busy_exit(Some(1)));
        assert!(!is_port_busy_exit(None));
        assert!(is_port_busy_exit(Some(48)));
        assert!(is_port_busy_exit(Some(98)));
        assert!(is_port_busy_exit(Some(10048)));
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn worker_command_preserves_relative_daemon_dir_across_project_cwd() {
        const KEY: &str = super::super::paths::DAEMON_DIR_ENV;
        let _restore = RestoreDaemonDir(std::env::var_os(KEY));
        let _worker_command = EnvGuard::bundled_worker();
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            8488,
        );
        let _listener = enable_https(&supervisor, dir.path()).await;
        let spec = test_launch_spec(dir.path().join("project"));
        let log = supervisor.worker_log_path(&spec).unwrap();
        let ports = PortPair {
            http_port: 8111,
            lsp_port: 8112,
        };
        let relative = Path::new("custom-daemon-fixture");
        let absolute = std::path::absolute(relative).unwrap();
        for (override_dir, expected) in [
            (Some(relative), Some(absolute.as_path())),
            (Some(absolute.as_path()), Some(absolute.as_path())),
            (Some(Path::new("")), None),
            (None, None),
        ] {
            match override_dir {
                Some(value) => std::env::set_var(KEY, value),
                None => std::env::remove_var(KEY),
            }
            let command = supervisor
                .worker_command(&spec, ports, "nonce", "broker-secret", &log)
                .await
                .unwrap();
            assert_eq!(
                command.as_std().get_current_dir(),
                Some(spec.root.as_path())
            );
            assert_eq!(
                command.as_std().get_envs().find(|(name, _)| *name == KEY),
                expected.map(|path| (std::ffi::OsStr::new(KEY), Some(path.as_os_str())))
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn worker_command_sets_daemon_auth_token_env() {
        let _worker_command = EnvGuard::bundled_worker();
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new_with_cron_pending(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            8488,
            Arc::new(SyncRwLock::new(HashMap::new())),
            Arc::new(SyncRwLock::new(HashMap::new())),
            crate::daemon::config::DaemonConfig::default().idle_timeout_secs,
            Some("secret-token".to_string()),
            crate::daemon::state::resolve_current_executable(),
        );
        assert!(supervisor.worker_command_base().is_err());
        let listener = enable_https(&supervisor, dir.path()).await;
        let spec = test_launch_spec(dir.path().join("project"));
        let log_path = supervisor.worker_log_path(&spec).unwrap();
        let command = supervisor
            .worker_command(
                &spec,
                PortPair {
                    http_port: 8111,
                    lsp_port: 8112,
                },
                "nonce",
                "broker-secret",
                &log_path,
            )
            .await
            .unwrap();

        let token = command.as_std().get_envs().find_map(|(key, value)| {
            (key == "REFACT_DAEMON_TOKEN")
                .then(|| value.map(|value| value.to_string_lossy().to_string()))
                .flatten()
        });
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();

        assert_eq!(token.as_deref(), Some("secret-token"));
        assert!(!args.iter().any(|arg| arg.contains("secret-token")));
        let endpoint = format!("https://{}", listener.local_addr());
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--daemon-endpoint" && pair[1] == endpoint));
        let shutdown = supervisor.worker_shutdown_request(8111).build().unwrap();
        assert_eq!(
            shutdown.url().as_str(),
            "https://127.0.0.1:8111/v1/graceful-shutdown"
        );
        assert_eq!(shutdown.headers()["authorization"], "Bearer secret-token");
        assert_eq!(
            args.windows(2)
                .find(|pair| pair[0] == "--logs-to-file")
                .map(|pair| Path::new(&pair[1])),
            Some(log_path.as_path())
        );
        let env = |name: &str| {
            command.as_std().get_envs().find_map(|(key, value)| {
                (key == name).then(|| value.map(|value| value.to_string_lossy().to_string()))
            })
        };
        assert_eq!(
            env(event_bus::BROKER_SECRET_ENV),
            Some(Some("broker-secret".into()))
        );
        assert_eq!(env("REFACT_EVENT_BUS_BROKER_TOKEN"), None);
        assert!(!args.iter().any(|arg| arg.contains("broker-secret")));
        std::env::set_var("REFACT_DAEMON_WORKER_CMD", "custom-worker");
        assert!(supervisor.worker_command_base().is_err());
        let custom = Supervisor::new(
            EventBus::new(dir.path().join("custom-events.jsonl")),
            dir.path().join("custom"),
            8488,
        );
        custom
            .enable_worker_https(listener.local_addr(), listener.ca_der())
            .unwrap();
        let custom_command = custom.worker_command_base().unwrap();
        assert_eq!(custom_command.as_std().get_program(), "custom-worker");
        assert_eq!(
            custom.worker_transport().origin(8111),
            "http://127.0.0.1:8111"
        );
        std::env::remove_var("REFACT_DAEMON_WORKER_CMD");
        assert!(custom.worker_command_base().is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn worker_command_rejects_pre_https_selection_before_spawn() {
        use std::os::unix::fs::PermissionsExt;
        let _worker_command = EnvGuard::bundled_worker();
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let installed = root.join("installed-engine");
        std::fs::create_dir(&installed).unwrap();
        std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o700)).unwrap();
        let hash = "a".repeat(64);
        std::fs::write(installed.join(format!("engine-{hash}")), b"old").unwrap();
        std::fs::write(
            installed.join("selected.json"),
            serde_json::json!({"version":"8.8.0","sha256":hash,"direct":true}).to_string(),
        )
        .unwrap();
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            root.clone(),
            8488,
        );
        let _callback = enable_https(&supervisor, dir.path()).await;
        let (_, legacy) = super::super::engine_update::selected(&root)
            .unwrap()
            .unwrap();
        assert!(!legacy.worker_https);
        let error = supervisor.worker_command_base().unwrap_err();
        assert!(error.contains("refact update engine"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn worker_command_uses_supplied_executable_after_atomic_replacement() {
        let _worker_command = EnvGuard::bundled_worker();
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("refact-agent");
        let replacement = dir.path().join("refact-agent.new");
        std::fs::write(&executable, b"old").unwrap();
        std::fs::write(&replacement, b"new").unwrap();
        let stable_path = executable.canonicalize().unwrap();
        let supervisor = Supervisor::new_with_cron_pending(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            8488,
            Arc::new(SyncRwLock::new(HashMap::new())),
            Arc::new(SyncRwLock::new(HashMap::new())),
            crate::daemon::config::DaemonConfig::default().idle_timeout_secs,
            None,
            Ok(stable_path.clone()),
        );

        let _listener = enable_https(&supervisor, dir.path()).await;
        std::fs::rename(&replacement, &executable).unwrap();
        let command = supervisor.worker_command_base().unwrap();

        assert_eq!(command.as_std().get_program(), stable_path.as_os_str());
        assert_eq!(
            std::fs::read(command.as_std().get_program()).unwrap(),
            b"new"
        );
    }

    fn test_entry(root: PathBuf) -> ProjectEntry {
        ProjectEntry {
            id: "project".to_string(),
            slug: "project".to_string(),
            root,
            pinned: false,
            automation_suspended: false,
            last_active_ms: now_ms(),
            settings: ProjectSettings::default(),
        }
    }

    async fn supervisor_with_callbacks(
        dir: &tempfile::TempDir,
        events: EventBus,
    ) -> (
        Arc<Supervisor>,
        tokio_util::task::AbortOnDropHandle<Result<(), hyper::Error>>,
    ) {
        let state = crate::daemon::state::DaemonState::new_with_daemon_dir(
            crate::daemon::config::DaemonConfig::default(),
            events,
            None,
            dir.path().join("daemon"),
            0,
        );
        let (_, server) = crate::daemon::test_support::serve_worker_callbacks(&state).await;
        (state.supervisor.clone(), server)
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn auto_restart_keeps_readiness_pending_while_installation_is_fenced() {
        let _env = EnvGuard::fake_worker().expect("python is required for the restart regression");
        let dir = tempfile::tempdir().unwrap();
        let (supervisor, _server) =
            supervisor_with_callbacks(&dir, EventBus::new(dir.path().join("events.jsonl"))).await;
        let entry = test_entry(dir.path().to_path_buf());
        let slot = supervisor.slot_for(&entry.id).await;
        supervisor
            .set_project_liveness(&entry.id, true, now_ms())
            .await;
        let (info, delay) = supervisor
            .record_unexpected_exit(&slot, &entry.id, 0, Some(1), "worker exited".into())
            .await;
        assert_eq!(info.state, WorkerState::Starting);
        assert!(delay.is_some());
        slot.record.lock().await.restart_not_before_ms = 0;
        let gate = supervisor.installation_fence.write().await;
        let mut before = Box::pin(supervisor.wait_for_ready_state(&entry.id));
        assert!(futures::poll!(&mut before).is_pending());
        let mut restart = Box::pin(supervisor.clone().restart_after_delay(
            slot.clone(),
            WorkerLaunchSpec::from(&entry),
            0,
        ));
        assert!(futures::poll!(&mut restart).is_pending());
        let mut during = Box::pin(supervisor.wait_for_ready_state(&entry.id));
        assert!(
            futures::poll!(&mut during).is_pending(),
            "readiness must remain pending while automatic restart waits for installation"
        );
        assert_eq!(slot.record.lock().await.generation, 0);
        drop(gate);
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(restart, before, during)
        })
        .await;
        supervisor.stop_all().await;
        let (_, before, during) = result.expect("automatic restart must finish");
        let before = before.unwrap();
        assert_eq!(before.state, WorkerState::Ready);
        assert!(before.pid.is_some());
        assert_eq!(during.unwrap(), before);
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn auto_restart_preserves_terminal_and_superseding_authority() {
        let _locks = EngineLocksDirGuard::set();
        for case in [
            "stop", "newer", "lease", "shutdown", "ports", "command", "suspend", "pid",
        ] {
            let _env = EnvGuard::fake_worker().expect("python is required for restart coverage");
            let dir = tempfile::tempdir().unwrap();
            let events = EventBus::new(dir.path().join("events.jsonl"));
            let supervisor = Supervisor::new(events.clone(), dir.path().join("daemon"), 0);
            let entry = test_entry(dir.path().to_path_buf());
            let slot = supervisor.slot_for(&entry.id).await;
            slot.record.lock().await.info.state = WorkerState::Starting;
            let gate = supervisor.installation_fence.write().await;
            let mut restart = Box::pin(supervisor.clone().restart_after_delay(
                slot.clone(),
                WorkerLaunchSpec::from(&entry),
                0,
            ));
            assert!(futures::poll!(&mut restart).is_pending(), "{case}");
            let mut lease = None;
            match case {
                "stop" => {
                    supervisor.stop_worker(&entry.id).await.unwrap();
                }
                "newer" => {
                    supervisor
                        .set_test_worker_info(&entry.id, 42, WorkerState::Ready, "newer")
                        .await;
                }
                "lease" => {
                    lease = Some(hold_lease_as(&workspace_lease_root(&entry.root), 424_242));
                }
                "shutdown" => supervisor.request_shutdown("test".into()),
                "ports" => {
                    let ports = PortPair {
                        http_port: 1,
                        lsp_port: 2,
                    };
                    supervisor.reserved_ports.lock().extend([1, 2]);
                    supervisor
                        .test_port_pairs
                        .lock()
                        .extend(std::iter::repeat_n(ports, 32));
                }
                "command" => std::env::set_var("REFACT_DAEMON_WORKER_CMD", "'"),
                "suspend" => {
                    supervisor.set_automation_suspended(&entry.id, true);
                    lease = Some(hold_lease_as(&workspace_lease_root(&entry.root), 424_242));
                }
                "pid" => slot.record.lock().await.info.pid = Some(42),
                _ => unreachable!(),
            }
            let prior = slot.record.lock().await.info.clone();
            drop(gate);
            let result = tokio::time::timeout(Duration::from_secs(5), restart).await;
            let (info, generation, has_child, crash_history) = {
                let record = slot.record.lock().await;
                (
                    record.info.clone(),
                    record.generation,
                    record.child.is_some(),
                    record.crash_history.clone(),
                )
            };
            let busy = supervisor.workspace_busy(&entry.id);
            let emitted = events.snapshot().await;
            drop(lease);
            supervisor.stop_all().await;
            result.expect(case);
            assert!(!has_child, "{case}");
            assert!(crash_history.is_empty(), "{case}");
            match case {
                "stop" | "newer" | "pid" => assert_eq!(info, prior, "{case}"),
                _ => {
                    let expected = match case {
                        "lease" => {
                            format!("{WORKSPACE_BUSY_MARKER}: {}", busy.as_ref().unwrap().holder)
                        }
                        "shutdown" => "worker start rejected during daemon shutdown".into(),
                        "ports" => "failed to allocate unreserved worker ports".into(),
                        "command" => {
                            "failed to parse REFACT_DAEMON_WORKER_CMD: missing closing quote".into()
                        }
                        "suspend" => "wake cancelled before spawn; budget consumed".into(),
                        _ => unreachable!(),
                    };
                    assert_eq!(
                        info.state,
                        WorkerState::Failed {
                            reason: expected.clone()
                        },
                        "{case}"
                    );
                    assert_eq!(info.last_error, Some(expected), "{case}");
                    assert_eq!(info.pid, None, "{case}");
                }
            }
            assert_eq!(
                generation,
                if matches!(case, "stop" | "newer") {
                    1
                } else {
                    0
                },
                "{case}"
            );
            assert!(
                !emitted.iter().any(|event| matches!(
                    event.kind.as_str(),
                    "worker_starting" | "worker_crashed"
                )),
                "{case}"
            );
            assert_eq!(busy.is_some(), case == "lease", "{case}");
        }
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn automatic_wake_honors_crash_window_and_manual_restart_resets_it() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (supervisor, _server) =
            supervisor_with_callbacks(&dir, EventBus::new(dir.path().join("events.jsonl"))).await;
        let entry = test_entry(dir.path().to_path_buf());
        let slot = supervisor.slot_for(&entry.id).await;
        {
            let mut record = slot.record.lock().await;
            record.info.state = WorkerState::Crashed;
            record.crash_history = std::iter::repeat_n(now_ms(), 6).collect();
        }
        for _ in 0..3 {
            let info = supervisor.ensure_worker_auto(&entry).await.unwrap();
            assert_eq!(info.state, WorkerState::Crashed);
            assert_eq!(info.pid, None);
        }
        assert_eq!(slot.record.lock().await.generation, 0);
        let ready =
            tokio::time::timeout(Duration::from_secs(15), supervisor.restart_worker(&entry))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(ready.state, WorkerState::Ready);
        supervisor.stop_all().await;
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn automatic_wake_preserves_backoff_and_idle_stop_is_not_suspension() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (supervisor, _server) =
            supervisor_with_callbacks(&dir, EventBus::new(dir.path().join("events.jsonl"))).await;
        let entry = test_entry(dir.path().to_path_buf());
        let slot = supervisor.slot_for(&entry.id).await;
        {
            let mut record = slot.record.lock().await;
            record.info.state = WorkerState::Starting;
            record.crash_history.push_back(now_ms());
            record.restart_not_before_ms = now_ms() + 60_000;
        }
        assert_eq!(
            supervisor.ensure_worker_auto(&entry).await.unwrap().state,
            WorkerState::Starting
        );
        assert_eq!(slot.record.lock().await.generation, 0);
        slot.record.lock().await.crash_history.clear();
        supervisor
            .stop_worker_if(&entry.id, || async { true })
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(15),
                supervisor.ensure_worker_auto(&entry)
            )
            .await
            .unwrap()
            .unwrap()
            .state,
            WorkerState::Ready
        );
        supervisor.stop_all().await;
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn stale_auto_wake_is_fenced_by_explicit_stop_at_spawn() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            0,
        );
        let entry = test_entry(dir.path().to_path_buf());
        let fence = supervisor.buddy_wake_fence(&entry.id);
        supervisor.set_automation_suspended(&entry.id, true);
        supervisor.stop_worker(&entry.id).await.unwrap();
        assert!(supervisor.ensure_worker_auto(&entry).await.is_err());
        assert!(supervisor.ensure_worker(&entry).await.is_err());
        // Even an already prepared command carrying the pre-stop epoch cannot spawn.
        let result = supervisor
            .spawn_child_fenced(
                &WorkerLaunchSpec::from(&entry),
                PortPair {
                    http_port: 1,
                    lsp_port: 2,
                },
                "stale",
                "broker-secret",
                Some((fence, u64::MAX)),
            )
            .await;
        assert!(result.unwrap_err().contains("wake cancelled before spawn"));
        assert!(supervisor.worker_info(&entry.id).await.is_none());
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn concurrent_stop_fences_an_automatic_start_waiting_for_installation() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            0,
        );
        let entry = test_entry(dir.path().to_path_buf());
        let gate = supervisor.installation_fence.write().await;
        let wake = tokio::spawn({
            let supervisor = supervisor.clone();
            let entry = entry.clone();
            async move { supervisor.ensure_worker_auto(&entry).await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while supervisor.get_slot(&entry.id).await.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        supervisor.set_automation_suspended(&entry.id, true);
        supervisor.stop_worker(&entry.id).await.unwrap();
        drop(gate);
        assert!(tokio::time::timeout(Duration::from_secs(5), wake)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert!(supervisor
            .worker_info(&entry.id)
            .await
            .unwrap()
            .pid
            .is_none());
    }

    async fn without_hanging<F: Future>(future: F, what: &str) -> F::Output {
        match tokio::time::timeout(HANG_GUARD, future).await {
            Ok(output) => output,
            Err(_) => panic!(
                "{what} never finished within {HANG_GUARD:?}, so the supervisor outlived its own readiness bound of {READINESS_TIMEOUT:?}"
            ),
        }
    }

    async fn wait_for_starting(
        events: &mut broadcast::Receiver<DaemonEvent>,
        start: &mut JoinHandle<Result<WorkerInfo, String>>,
        project_id: &str,
    ) {
        loop {
            tokio::select! {
                event = events.recv() => match event {
                    Ok(event) => {
                        if event.kind == "worker_starting"
                            && event.project_id.as_deref() == Some(project_id)
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        panic!("daemon event bus dropped {skipped} events before worker_starting");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("daemon event bus closed before worker_starting");
                    }
                },
                joined = &mut *start => {
                    panic!("worker startup returned before it ever reported startup: {joined:?}");
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    async fn foreign_readiness_responder_reallocates_or_fails_without_waiting() {
        use hyper::service::{make_service_fn, service_fn};
        use hyper::{Body, Response, Server, StatusCode};
        use std::convert::Infallible;

        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let foreign_port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let service = make_service_fn(|_| async {
            Ok::<_, Infallible>(service_fn(|_| async {
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .body(Body::from("Proxy key is incorrect"))
                        .unwrap(),
                )
            }))
        });
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(
            Server::from_tcp(listener)
                .unwrap()
                .serve(service)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                }),
        );
        let python = std::env::var("PYTHON3").unwrap_or_else(|_| "python3".to_string());
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("tests/fake_worker.py");
        let wrapper = format!(
            "import runpy, sys, threading\nscript = sys.argv.pop(1)\n\
            if sys.argv[sys.argv.index('--http-port') + 1] == '{foreign_port}':\n    threading.Event().wait()\n\
            runpy.run_path(script, run_name='__main__')\n"
        );
        std::env::set_var(
            "REFACT_DAEMON_WORKER_CMD",
            shell_words::join([
                python.as_str(),
                "-c",
                wrapper.as_str(),
                script.to_str().unwrap(),
            ]),
        );
        for recover in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let events = EventBus::new(dir.path().join("events.jsonl"));
            let (supervisor, _server) = supervisor_with_callbacks(&dir, events.clone()).await;
            let lsp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let ports = PortPair {
                http_port: foreign_port,
                lsp_port: lsp.local_addr().unwrap().port(),
            };
            supervisor
                .test_port_pairs
                .lock()
                .extend(std::iter::repeat_n(
                    ports,
                    if recover { 1 } else { MAX_PORT_BUSY_RETRIES },
                ));
            let entry = test_entry(dir.path().to_path_buf());
            let result =
                tokio::time::timeout(Duration::from_secs(30), supervisor.ensure_worker(&entry))
                    .await;
            let starts = events
                .snapshot()
                .await
                .into_iter()
                .filter(|event| event.kind == "worker_starting")
                .collect::<Vec<_>>();
            supervisor.stop_all().await;
            let info = result
                .expect("foreign responder must not exhaust readiness timeout")
                .unwrap();
            if recover {
                assert_eq!(info.state, WorkerState::Ready);
                assert_ne!(info.http_port, foreign_port);
                assert_ne!(info.lsp_port, ports.lsp_port);
                assert_eq!(starts.len(), 2);
                assert_ne!(starts[0].payload["pid"], starts[1].payload["pid"]);
            } else {
                assert_eq!(
                    info.state,
                    WorkerState::Failed {
                        reason: "worker port held by another service".to_string(),
                    }
                );
                assert_eq!(starts.len(), MAX_PORT_BUSY_RETRIES);
            }
        }
        stop_tx.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    #[cfg_attr(
        windows,
        ignore = "Windows artifact runners can starve fake worker shutdown"
    )]
    async fn stop_worker_can_run_during_stuck_startup() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        std::env::set_var("FAKE_WORKER_DELAY_READY", "30");
        let dir = tempfile::tempdir().unwrap();
        let events = EventBus::new(dir.path().join("events.jsonl"));
        let supervisor = Supervisor::new(events.clone(), dir.path().join("daemon"), 8488);
        let entry = test_entry(dir.path().to_path_buf());
        let mut event_rx = events.subscribe();
        let mut start = tokio::spawn({
            let supervisor = supervisor.clone();
            let entry = entry.clone();
            async move { supervisor.ensure_worker(&entry).await }
        });

        wait_for_starting(&mut event_rx, &mut start, &entry.id).await;
        let stopped = without_hanging(supervisor.stop_worker(&entry.id), "stop_worker")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(stopped.state, WorkerState::Stopped);
        let start_info = without_hanging(start, "worker startup")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            start_info.state,
            WorkerState::Stopping | WorkerState::Stopped
        ));
        assert_eq!(
            supervisor.worker_info(&entry.id).await.unwrap().state,
            WorkerState::Stopped
        );
    }

    struct EngineLocksDirGuard {
        previous: Option<std::ffi::OsString>,
        _dir: tempfile::TempDir,
    }

    impl EngineLocksDirGuard {
        fn set() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let previous = std::env::var_os(crate::daemon::lock::ENGINE_LOCKS_DIR_ENV);
            std::env::set_var(
                crate::daemon::lock::ENGINE_LOCKS_DIR_ENV,
                dir.path().join("engine-locks"),
            );
            Self {
                previous,
                _dir: dir,
            }
        }
    }

    impl Drop for EngineLocksDirGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(crate::daemon::lock::ENGINE_LOCKS_DIR_ENV, value),
                None => std::env::remove_var(crate::daemon::lock::ENGINE_LOCKS_DIR_ENV),
            }
        }
    }

    /// Takes the workspace lease and records `holder_pid` as its owner, exactly as a worker
    /// process that is still shutting down would leave it behind.
    fn hold_lease_as(root: &Path, holder_pid: u32) -> crate::daemon::lock::WorkspaceLease {
        let mut info =
            crate::daemon::lock::WorkspaceLeaseInfo::for_current_process(9101, 9102, "refact-lsp");
        info.pid = holder_pid;
        crate::daemon::lock::try_acquire_workspace_lease(root, &info)
            .expect("the test must be able to take the workspace lease")
    }

    /// Regression for the daemon locking itself out of its own project.
    ///
    /// When a worker outlives `KILL_WAIT_TIMEOUT`, `stop_slot_locked` hands the child to the
    /// background reaper and returns `Ok` while that child is still alive and still holding the
    /// workspace lease. `restart_worker` then reaches `spawn_worker`'s probe, which used to see
    /// the lease, mark the worker `Failed { workspace busy: ... }` blaming a foreign engine, and
    /// schedule no retry at all — a permanent lockout until an unrelated `ensure_worker` arrived.
    ///
    /// This reproduces that exact post-handoff state (pid published in `reaping_child_pids`, lease
    /// held and attributed to that pid) and asserts the restart now waits for our own child and
    /// ends with a running worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    #[cfg_attr(
        windows,
        ignore = "Windows artifact runners can starve fake worker shutdown"
    )]
    async fn restart_waits_out_a_child_that_outlived_the_kill_timeout() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        let _locks = EngineLocksDirGuard::set();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (supervisor, _server) =
            supervisor_with_callbacks(&dir, EventBus::new(dir.path().join("events.jsonl"))).await;
        let entry = test_entry(root.clone());

        let ready = supervisor.ensure_worker(&entry).await.unwrap();
        assert_eq!(ready.state, WorkerState::Ready);
        let dying_pid = u32::MAX - 123;

        supervisor.reaping_child_pids.write().insert(dying_pid);
        let lease = hold_lease_as(&workspace_lease_root(&root), dying_pid);

        let mut restart = tokio::spawn({
            let supervisor = supervisor.clone();
            let entry = entry.clone();
            async move { supervisor.restart_worker(&entry).await }
        });

        // Stopping the old worker can take seconds. A sleep/is_finished check could pass
        // during graceful shutdown and release the lease before the probe ever sees it.
        // Keep the flock held until the probe has recognized our pid and begun waiting.
        // Starting is too late to observe: spawn_worker sets it only after the probe returns.
        let reached_wait = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                _ = supervisor.self_held_lease_wait_started.notified() => {}
                result = &mut restart => {
                    panic!("restart completed before waiting for its own lease: {result:?}");
                }
            }
        })
        .await;
        if reached_wait.is_err() {
            restart.abort();
            let _ = restart.await;
            panic!("restart never reached the self-held lease wait");
        }
        assert!(
            !restart.is_finished(),
            "restart must wait for our own dying child instead of failing immediately"
        );
        assert!(
            supervisor.workspace_busy(&entry.id).is_none(),
            "our own exiting worker must never be recorded as a foreign engine"
        );

        // The child finally dies: the reap task drops the pid and the flock is released.
        supervisor.reaping_child_pids.write().remove(&dying_pid);
        drop(lease);

        let info = tokio::time::timeout(Duration::from_secs(30), restart)
            .await
            .expect("restart must not hang")
            .unwrap()
            .unwrap();
        assert_eq!(
            info.state,
            WorkerState::Ready,
            "restart must end with a running worker, got {:?} / {:?}",
            info.state,
            info.last_error
        );
        assert_ne!(info.pid, Some(dying_pid));
        assert!(supervisor.workspace_busy(&entry.id).is_none());

        supervisor.stop_all().await;
    }

    /// Sensitivity control for the fix above: a lease held by a pid this supervisor does *not* own
    /// must still latch `Failed { workspace busy }`. Without this, the fix could silently degrade
    /// into "never report a busy workspace", which would let two engines write one codegraph store.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    #[cfg_attr(
        windows,
        ignore = "Windows artifact runners can starve fake worker shutdown"
    )]
    async fn restart_still_reports_a_foreign_lease_holder_as_busy() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        let _locks = EngineLocksDirGuard::set();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (supervisor, _server) =
            supervisor_with_callbacks(&dir, EventBus::new(dir.path().join("events.jsonl"))).await;
        let entry = test_entry(root.clone());

        let ready = supervisor.ensure_worker(&entry).await.unwrap();
        assert_eq!(ready.state, WorkerState::Ready);

        // A foreign engine's pid: never published into `reaping_child_pids`.
        let foreign_pid = 424_242;
        assert!(!supervisor.reaping_child_pids.read().contains(&foreign_pid));
        let lease = hold_lease_as(&workspace_lease_root(&root), foreign_pid);

        let info = tokio::time::timeout(Duration::from_secs(30), supervisor.restart_worker(&entry))
            .await
            .expect("a foreign holder must be reported promptly, not waited out")
            .unwrap();

        let WorkerState::Failed {
            ref reason,
        } = info.state
        else {
            panic!("expected a busy failure, got {:?}", info.state);
        };
        assert!(
            reason.contains(WORKSPACE_BUSY_MARKER),
            "reason was {reason}"
        );
        let busy = supervisor
            .workspace_busy(&entry.id)
            .expect("a foreign holder must be recorded as busy");
        assert_eq!(busy.holder_pid, Some(foreign_pid));

        drop(lease);
        supervisor.stop_all().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(daemon)]
    #[cfg_attr(
        windows,
        ignore = "Windows artifact runners can starve fake worker shutdown"
    )]
    async fn readiness_wait_exits_on_shutdown() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        std::env::set_var("FAKE_WORKER_DELAY_READY", "30");
        let dir = tempfile::tempdir().unwrap();
        let events = EventBus::new(dir.path().join("events.jsonl"));
        let supervisor = Supervisor::new(events.clone(), dir.path().join("daemon"), 8488);
        let entry = test_entry(dir.path().to_path_buf());
        let mut event_rx = events.subscribe();
        let mut start = tokio::spawn({
            let supervisor = supervisor.clone();
            let entry = entry.clone();
            async move { supervisor.ensure_worker(&entry).await }
        });

        wait_for_starting(&mut event_rx, &mut start, &entry.id).await;
        supervisor.request_shutdown("test shutdown".to_string());
        let info = without_hanging(start, "worker startup after daemon shutdown")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            info.state,
            WorkerState::Failed {
                reason: "worker startup cancelled by daemon shutdown".to_string()
            }
        );
        assert_eq!(
            info.last_error.as_deref(),
            Some("worker startup cancelled by daemon shutdown")
        );
    }
    #[tokio::test]
    async fn installation_fence_requires_stopped_workers_and_blocks_spawn_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            0,
        );
        let drained = owner.installation_drained().await.unwrap();
        assert!(owner.installation_fence.try_read().is_err());
        drop(drained);
        let start = owner.installation_fence.read().await;
        assert!(owner.installation_drained().await.is_err());
        drop(start);
        owner
            .set_test_worker_info("project", 42, WorkerState::Ready, "fixture")
            .await;
        assert!(owner.installation_drained().await.is_err());
        assert_eq!(owner.worker_info("project").await.unwrap().pid, Some(42));
    }

    #[tokio::test]
    async fn buddy_wake_stop_fence_and_ready_starting_do_not_consume() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::new(
            EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            0,
        );
        let entry = test_entry(dir.path().to_path_buf());
        let queued_fence = supervisor.buddy_wake_fence(&entry.id);
        supervisor.stop_worker(&entry.id).await.unwrap();
        assert!(supervisor
            .buddy_wake(&entry, queued_fence, u64::MAX, || async {
                panic!("stopped queued start must not consume")
            })
            .await
            .unwrap()
            .is_none());
        for state in [WorkerState::Ready, WorkerState::Starting] {
            supervisor
                .set_test_worker_info(&entry.id, 42, state, "fake-identity")
                .await;
            let fence = supervisor.buddy_wake_fence(&entry.id);
            assert!(supervisor
                .buddy_wake(&entry, fence, u64::MAX, || async {
                    panic!("active worker must not consume or spawn")
                })
                .await
                .unwrap()
                .is_none());
        }
    }
}
