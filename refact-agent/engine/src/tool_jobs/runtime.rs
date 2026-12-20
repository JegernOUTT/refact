use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::call_validation::{ChatMessage, ContextFile};
use crate::feeds::registry::{ResultFeeds, RESULT_FEEDS};

#[derive(Clone, Debug)]
pub struct ScopedJobAuthorization {
    pub(crate) owner: std::sync::Weak<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
    pub(crate) binding: crate::yaml_configs::mode_scope::ScopeBinding,
    pub(crate) scope: crate::yaml_configs::mode_scope::ModeScope,
    pub(crate) publication: u64,
    pub(crate) mode: String,
}

impl PartialEq for ScopedJobAuthorization {
    fn eq(&self, other: &Self) -> bool {
        self.owner.ptr_eq(&other.owner)
            && self.binding == other.binding
            && self.scope == other.scope
            && self.publication == other.publication
            && self.mode == other.mode
    }
}

impl Eq for ScopedJobAuthorization {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobBinding {
    /// Backend-only authority captured before execution. Never accepted from a receipt.
    #[serde(skip)]
    pub scoped_authorization: Option<ScopedJobAuthorization>,
    /// Backend-only canonical domains; never serialize execution roots to clients.
    #[serde(skip)]
    pub scope_keys: Vec<super::ScopeKey>,
    pub chat_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub model: String,
    /// Frozen turn identity, not the mutable chat's current turn.
    pub turn_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Accepted,
    Running,
    CancelRequested,
    Succeeded,
    Failed,
    /// Executor explicitly established quiescence without successful completion.
    Cancelled,
    /// Effects may have happened. Never replay automatically.
    Unknown,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        self.terminal()
    }

    fn terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Unknown
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct JobResult {
    pub had_corrections: bool,
    pub messages: Vec<ChatMessage>,
    pub context_files: Vec<ContextFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobReceipt {
    pub job_id: String,
    #[serde(flatten)]
    pub binding: JobBinding,
    pub status: JobStatus,
    pub result_url: String,
    pub cancel_url: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub receipt: JobReceipt,
    pub status: JobStatus,
    pub revision: u64,
    pub result: Option<JobResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub result_released: bool,
}

/// Budget for retained results, measured as their serialized JSON size, not process memory.
pub const RESULT_RETENTION_BYTES: usize = 256 * 1024 * 1024;
/// Terminal records beyond this are evicted oldest first, consumed records only.
pub const TERMINAL_RECORD_CAP: usize = 4096;
/// Last-resort cap on undelivered terminal records, evicted oldest first.
pub const UNDELIVERED_RECORD_CAP: usize = 65_536;
pub const RESULT_NOT_KEPT: &str =
    "result no longer kept: released to bound engine memory; the call was not retried";

struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_size(result: &JobResult) -> usize {
    let mut count = ByteCount(0);
    serde_json::to_writer(&mut count, result).map_or(0, |()| count.0)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobEvent {
    pub job_id: String,
    #[serde(flatten)]
    pub binding: JobBinding,
    pub status: JobStatus,
    pub revision: u64,
    pub result_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JobBusStatus {
    pub job_id: String,
    pub chat_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub model: String,
    pub turn_id: String,
    pub status: JobStatus,
    pub revision: u64,
}

pub enum Submission {
    Inline(JobResult),
    Accepted(JobReceipt),
    Interrupted,
}

/// Delivery candidate without the native payload; landing loads it through its checked path.
#[derive(Clone)]
pub struct TerminalRef {
    pub receipt: JobReceipt,
    pub revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Undecided,
    Inline,
    Interrupted,
    Background,
    InternalReadiness,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct McpJobTarget {
    pub(crate) provider: String,
    pub(crate) tool: String,
    pub(crate) config_path: String,
}

#[derive(Clone, Default)]
pub(crate) enum McpJobDispatch {
    #[default]
    NotDispatched,
    Dispatched(Option<McpJobTarget>),
}

tokio::task_local! {
    static MCP_JOB_DISPATCH: Option<std::cell::RefCell<McpJobDispatch>>;
}

pub(crate) fn mark_mcp_job_dispatched(target: Option<McpJobTarget>) {
    let _ = MCP_JOB_DISPATCH.try_with(|slot| {
        if let Some(slot) = slot {
            let mut dispatch = slot.borrow_mut();
            if matches!(*dispatch, McpJobDispatch::NotDispatched) {
                *dispatch = McpJobDispatch::Dispatched(target);
            }
        }
    });
}

struct Record {
    feeds: ResultFeeds,
    mcp_dispatch: Option<McpJobDispatch>,
    receipt: JobReceipt,
    status: JobStatus,
    revision: u64,
    result: Option<JobResult>,
    owner: Owner,
    cancel: Arc<AtomicBool>,
    cancellation: CancellationToken,
    task: Option<JoinHandle<()>>,
    consumed: bool,
    unavailable: Option<String>,
    result_bytes: usize,
    released: bool,
    finished: u64,
    claiming: bool,
}

fn undispatched_mcp_notice(tool_call_id: String) -> JobResult {
    let mut notice = ChatMessage::new(
        "tool".into(),
        "Background MCP call ended before dispatch. It was not retried.".into(),
    );
    notice.tool_failed = Some(true);
    notice.tool_call_id = tool_call_id;
    JobResult {
        had_corrections: false,
        messages: vec![notice],
        context_files: vec![],
    }
}

impl Record {
    // If completion won the race against detachment, the raw result was
    // retained for a possible inline claim. Replace it before publishing a
    // background terminal event. Return the corresponding budget adjustment.
    fn sanitize_on_detach(&mut self) -> (usize, usize) {
        if matches!(self.mcp_dispatch, Some(McpJobDispatch::NotDispatched))
            && self.status.terminal()
            && self.status != JobStatus::Succeeded
            && self.result.is_some()
        {
            let notice = undispatched_mcp_notice(self.receipt.binding.tool_call_id.clone());
            let notice_bytes = serialized_size(&notice);
            self.result = Some(notice);
            (
                std::mem::replace(&mut self.result_bytes, notice_bytes),
                notice_bytes,
            )
        } else {
            (0, 0)
        }
    }

    fn request_cancel(&mut self) {
        if !self.status.terminal() && self.status != JobStatus::CancelRequested {
            self.cancel.store(true, Ordering::Release);
            self.cancellation.cancel();
            self.status = JobStatus::CancelRequested;
            self.revision += 1;
        }
    }
}

struct State {
    records: HashMap<String, Record>,
    invocation_ids: HashMap<String, String>,
    closed: bool,
    retained_bytes: usize,
    finished: u64,
}

pub struct JobRuntime {
    #[cfg(any(test, feature = "test-support"))]
    test_inline_budget: std::sync::Mutex<Option<Option<Duration>>>,
    /// Set by [`Self::set_test_inline_budget`]; until then a submit never takes the lock above.
    #[cfg(any(test, feature = "test-support"))]
    test_inline_budget_set: AtomicBool,
    pub scopes: Arc<super::ScopeCoordinator>,
    namespace: std::path::PathBuf,
    state: Mutex<State>,
    retention_bytes: usize,
    record_cap: usize,
    undelivered_cap: usize,
    events: broadcast::Sender<JobEvent>,
    status_changes: broadcast::Sender<(String, String)>,
    changed: tokio::sync::Notify,
    #[cfg(test)]
    delivery_ack_count: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    claim_detach_swaps: std::sync::atomic::AtomicUsize,
    transition: tokio::sync::Mutex<()>,
    bridge: Mutex<Option<(tokio::sync::watch::Sender<bool>, JoinHandle<()>)>>,
    bridge_shutdown: AtomicBool,
    pub(crate) delivery_destinations: broadcast::Sender<String>,
}

struct ForegroundClaim {
    runtime: std::sync::Weak<JobRuntime>,
    job_id: String,
    execution_abort: Option<Arc<AtomicBool>>,
}

impl ForegroundClaim {
    fn cancel_if_interrupted(&self, record: &mut Record) -> bool {
        if record.owner != Owner::Undecided
            || !self
                .execution_abort
                .as_ref()
                .is_some_and(|abort| abort.load(Ordering::SeqCst))
        {
            return false;
        }
        record.owner = Owner::Interrupted;
        record.consumed = true;
        record.request_cancel();
        true
    }
}

impl Drop for ForegroundClaim {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.upgrade() {
            let mut state = runtime.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut budget_adjustment = (0, 0);
            let mut interrupted = ResultFeeds::default();
            if let Some(record) = state.records.get_mut(&self.job_id) {
                record.claiming = false;
                if self.cancel_if_interrupted(record) {
                    interrupted = std::mem::take(&mut record.feeds);
                } else if record.owner == Owner::Undecided {
                    record.owner = Owner::Background;
                    budget_adjustment = record.sanitize_on_detach();
                    #[cfg(test)]
                    if budget_adjustment != (0, 0) {
                        runtime.claim_detach_swaps.fetch_add(1, Ordering::Relaxed);
                    }
                    runtime.status_changed(record);
                    if record.status.terminal() {
                        let _ = runtime.events.send(JobRuntime::event(record));
                    }
                }
            }
            state.retained_bytes = state
                .retained_bytes
                .saturating_sub(budget_adjustment.0)
                .saturating_add(budget_adjustment.1);
            runtime.enforce_retention(&mut state);
            drop(state);
            drop(interrupted);
        }
    }
}

impl JobRuntime {
    pub fn new(event_capacity: usize, retention_bytes: usize) -> Arc<Self> {
        Self::with_namespace(
            std::path::PathBuf::from("/isolated-tool-job-runtime"),
            event_capacity,
            retention_bytes,
        )
    }

    pub fn with_namespace(
        namespace: std::path::PathBuf,
        event_capacity: usize,
        retention_bytes: usize,
    ) -> Arc<Self> {
        Self::with_limits(
            namespace,
            event_capacity,
            retention_bytes,
            TERMINAL_RECORD_CAP,
            UNDELIVERED_RECORD_CAP,
        )
    }

    pub(crate) fn with_limits(
        namespace: std::path::PathBuf,
        event_capacity: usize,
        retention_bytes: usize,
        record_cap: usize,
        undelivered_cap: usize,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(event_capacity.max(1));
        Arc::new(Self {
            #[cfg(any(test, feature = "test-support"))]
            test_inline_budget: std::sync::Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            test_inline_budget_set: AtomicBool::new(false),
            scopes: Arc::new(super::ScopeCoordinator::default()),
            namespace,
            state: Mutex::new(State {
                records: HashMap::new(),
                invocation_ids: HashMap::new(),
                closed: false,
                retained_bytes: 0,
                finished: 0,
            }),
            retention_bytes,
            record_cap,
            undelivered_cap,
            events,
            status_changes: broadcast::channel(event_capacity.max(1)).0,
            changed: tokio::sync::Notify::new(),
            #[cfg(test)]
            delivery_ack_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            claim_detach_swaps: std::sync::atomic::AtomicUsize::new(0),
            transition: tokio::sync::Mutex::new(()),
            bridge: Mutex::new(None),
            bridge_shutdown: AtomicBool::new(false),
            delivery_destinations: broadcast::channel(event_capacity.max(1)).0,
        })
    }

    pub fn install_completion_bridge(
        &self,
        factory: impl FnOnce(tokio::sync::watch::Receiver<bool>) -> JoinHandle<()>,
    ) {
        let mut bridge = self.bridge.lock().unwrap_or_else(|e| e.into_inner());
        // A bridge that stopped on its own (for example, failed to start) is replaced.
        if bridge.as_ref().is_some_and(|(_, task)| task.is_finished()) {
            *bridge = None;
        }
        if !self.bridge_shutdown.load(Ordering::Acquire) && bridge.is_none() {
            let (stop, receiver) = tokio::sync::watch::channel(false);
            *bridge = Some((stop, factory(receiver)));
        }
    }

    fn enforce_retention(&self, state: &mut State) {
        self.enforce_retention_within(state, self.retention_bytes, self.undelivered_cap);
    }

    #[cfg(test)]
    pub(crate) fn release_results_over(&self, budget: usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.enforce_retention_within(&mut state, budget, self.undelivered_cap);
    }

    /// Applies the hard cap on undelivered records as if it were `cap`.
    #[cfg(test)]
    pub(crate) fn evict_undelivered_over(&self, cap: usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.enforce_retention_within(&mut state, self.retention_bytes, cap);
    }

    fn enforce_retention_within(&self, state: &mut State, budget: usize, undelivered_cap: usize) {
        let order = |state: &State, consumed: bool, payload: bool| {
            let mut ids = state
                .records
                .iter()
                .filter(|(_, record)| {
                    record.status.terminal()
                        && !record.claiming
                        && record.consumed == consumed
                        && (!payload || record.result.is_some())
                })
                .map(|(id, record)| (record.finished, id.clone()))
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
        };
        if state.retained_bytes > budget {
            for consumed in [true, false] {
                for id in order(state, consumed, true) {
                    if state.retained_bytes <= budget {
                        break;
                    }
                    if let Some(record) = state.records.get_mut(&id) {
                        record.result = None;
                        record.released = true;
                        record.unavailable = Some(RESULT_NOT_KEPT.into());
                        state.retained_bytes =
                            state.retained_bytes.saturating_sub(record.result_bytes);
                        if !record.consumed && record.owner == Owner::Background {
                            let _ = self.events.send(Self::event(record));
                        }
                    }
                }
            }
        }
        let (consumed, undelivered) = state
            .records
            .values()
            .filter(|record| record.status.terminal() && !record.claiming)
            .fold((0usize, 0usize), |(consumed, undelivered), record| {
                if record.consumed {
                    (consumed + 1, undelivered)
                } else {
                    (consumed, undelivered + 1)
                }
            });
        let consumed_excess = (consumed + undelivered)
            .saturating_sub(self.record_cap)
            .min(consumed);
        let undelivered_excess = undelivered.saturating_sub(undelivered_cap);
        let mut evicted = Vec::new();
        if consumed_excess > 0 {
            evicted.extend(order(state, true, false).into_iter().take(consumed_excess));
        }
        if undelivered_excess > 0 {
            evicted.extend(
                order(state, false, false)
                    .into_iter()
                    .take(undelivered_excess),
            );
        }
        for id in evicted {
            if let Some(record) = state.records.remove(&id) {
                self.status_changed(&record);
                if record.result.is_some() {
                    state.retained_bytes = state.retained_bytes.saturating_sub(record.result_bytes);
                }
                // An undelivered result may have a parked envelope: its chat settles it now.
                if !record.consumed && record.owner == Owner::Background {
                    let _ = self
                        .delivery_destinations
                        .send(record.receipt.binding.chat_id.clone());
                }
            }
        }
    }

    pub async fn get_result(
        &self,
        chat_id: &str,
        job_id: &str,
    ) -> Result<Option<JobSnapshot>, String> {
        Ok(self.snapshot(chat_id, job_id, true))
    }

    pub(crate) fn result_landed(&self, chat_id: &str, job_id: &str, revision: u64) {
        let feeds = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(record) = state.records.get_mut(job_id) else {
                return;
            };
            if record.receipt.binding.chat_id != chat_id
                || record.revision != revision
                || record.result.is_none()
                || !Self::is_pending_background_terminal(record)
            {
                return;
            }
            std::mem::take(&mut record.feeds)
        };
        feeds.landed();
    }

    pub async fn ack_delivered(
        &self,
        chat_id: &str,
        job_id: &str,
        revision: u64,
    ) -> Result<(), String> {
        let _transition = self.transition.lock().await;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let record = state
            .records
            .get_mut(job_id)
            .filter(|record| record.receipt.binding.chat_id == chat_id)
            .ok_or("tool job not found")?;
        if !record.status.terminal() || record.revision != revision {
            return Err("terminal revision mismatch".into());
        }
        record.consumed = true;
        let undelivered = std::mem::take(&mut record.feeds);
        self.enforce_retention(&mut state);
        drop(state);
        drop(undelivered);
        #[cfg(test)]
        {
            self.delivery_ack_count.fetch_add(1, Ordering::Relaxed);
            self.changed.notify_waiters();
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn delivery_ack_count(&self) -> usize {
        self.delivery_ack_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn completion_bridge_finished(&self) -> bool {
        let bridge = self.bridge.lock().unwrap_or_else(|e| e.into_inner());
        bridge.as_ref().is_some_and(|(_, task)| task.is_finished())
    }

    /// Waits until the background job's result is acknowledged, under the tests' diagnostic
    /// watchdog: a wall-clock bound that adds no tokio timer, so tests on a paused clock can use
    /// it too.
    #[cfg(test)]
    pub(crate) async fn wait_background_ack_for_test(&self, chat_id: &str, job_id: &str) {
        crate::chat::tool_job_delivery::tests::watch(async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if !self.background_terminal_refs().iter().any(|job| {
                    job.receipt.job_id == job_id && job.receipt.binding.chat_id == chat_id
                }) {
                    return;
                }
                changed.await;
            }
        })
        .await
        .expect("tool-job acknowledgement did not settle");
    }

    fn terminal_ref(record: &Record) -> TerminalRef {
        TerminalRef {
            receipt: record.receipt.clone(),
            revision: record.revision,
        }
    }

    pub fn chat_scope_key(&self, chat_id: &str) -> super::ScopeKey {
        super::ScopeKey::Chat {
            project: self.namespace.clone(),
            chat_id: chat_id.to_string(),
        }
    }

    pub async fn begin_scope_change(
        self: &Arc<Self>,
        keys: &[super::ScopeKey],
    ) -> Result<super::ScopeChangeGuard, super::ScopeChangeError> {
        self.scopes.begin_scope_change(keys).await
    }

    pub fn subscribe(&self) -> broadcast::Receiver<JobEvent> {
        self.events.subscribe()
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<(String, String)> {
        self.status_changes.subscribe()
    }

    fn status_changed(&self, record: &Record) {
        let _ = self.status_changes.send((
            record.receipt.binding.chat_id.clone(),
            record.receipt.job_id.clone(),
        ));
    }

    pub fn bus_status(
        &self,
        chat_id: &str,
        job_id: &str,
    ) -> Option<(JobBusStatus, Vec<super::ScopeKey>)> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let record = state.records.get(job_id)?;
        let binding = &record.receipt.binding;
        if binding.chat_id != chat_id
            || record.claiming
            || !matches!(record.owner, Owner::Background | Owner::InternalReadiness)
            || !binding.scope_keys.contains(&self.chat_scope_key(chat_id))
        {
            return None;
        }
        Some((
            JobBusStatus {
                job_id: record.receipt.job_id.clone(),
                chat_id: binding.chat_id.clone(),
                tool_call_id: binding.tool_call_id.clone(),
                tool_name: binding.tool_name.clone(),
                model: binding.model.clone(),
                turn_id: binding.turn_id.clone(),
                status: record.status,
                revision: record.revision,
            },
            binding.scope_keys.clone(),
        ))
    }

    pub fn bus_job_ids(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .records
            .values()
            .filter(|record| {
                !record.claiming
                    && matches!(record.owner, Owner::Background | Owner::InternalReadiness)
            })
            .map(|record| {
                (
                    record.receipt.binding.chat_id.clone(),
                    record.receipt.job_id.clone(),
                )
            })
            .collect()
    }

    fn event(record: &Record) -> JobEvent {
        JobEvent {
            job_id: record.receipt.job_id.clone(),
            binding: record.receipt.binding.clone(),
            status: record.status,
            revision: record.revision,
            result_available: record.result.is_some(),
        }
    }

    /// Moves ONE invocation into runtime ownership before polling it. The inline
    /// timeout borrows only its completion receiver; it cannot drop/recreate work.
    /// `work` must retain its validated execution lease until it settles.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_inline_budget(&self, budget: Option<Duration>) {
        *self.test_inline_budget.lock().unwrap() = Some(budget);
        self.test_inline_budget_set.store(true, Ordering::Release);
    }

    /// The inline budget of a submit: `budget`, unless a test replaced it with
    /// [`Self::set_test_inline_budget`].
    fn inline_budget(&self, budget: Duration) -> Option<Duration> {
        #[cfg(any(test, feature = "test-support"))]
        if self.test_inline_budget_set.load(Ordering::Acquire) {
            if let Some(budget) = *self.test_inline_budget.lock().unwrap() {
                return budget;
            }
        }
        Some(budget)
    }

    #[cfg(test)]
    pub(crate) async fn submit<F, Make>(
        self: &Arc<Self>,
        binding: JobBinding,
        budget: Duration,
        make: Make,
    ) -> Result<Submission, String>
    where
        F: Future<Output = (JobStatus, JobResult)> + Send + 'static,
        Make: FnOnce(Arc<AtomicBool>) -> F,
    {
        let budget = self.inline_budget(budget);
        self.submit_owned(binding, budget, false, false, None, None, |flag, _| {
            make(flag)
        })
        .await
    }

    pub(crate) async fn submit_with_cancellation<F, Make>(
        self: &Arc<Self>,
        binding: JobBinding,
        budget: Duration,
        abort: CancellationToken,
        shutdown: CancellationToken,
        execution_abort: Option<Arc<AtomicBool>>,
        make: Make,
    ) -> Result<Submission, String>
    where
        F: Future<Output = (JobStatus, JobResult)> + Send + 'static,
        Make: FnOnce(Arc<AtomicBool>, CancellationToken) -> F,
    {
        let budget = self.inline_budget(budget);
        self.submit_owned(
            binding,
            budget,
            false,
            false,
            Some((abort, shutdown)),
            execution_abort,
            make,
        )
        .await
    }

    pub(crate) async fn submit_unbounded_with_cancellation<F, Make>(
        self: &Arc<Self>,
        binding: JobBinding,
        abort: CancellationToken,
        shutdown: CancellationToken,
        make: Make,
    ) -> Result<Submission, String>
    where
        F: Future<Output = (JobStatus, JobResult)> + Send + 'static,
        Make: FnOnce(Arc<AtomicBool>, CancellationToken) -> F,
    {
        self.submit_owned(
            binding,
            None,
            false,
            true,
            Some((abort, shutdown)),
            None,
            make,
        )
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn submit_background<F, Make>(
        self: &Arc<Self>,
        binding: JobBinding,
        make: Make,
    ) -> Result<JobReceipt, String>
    where
        F: Future<Output = (JobStatus, JobResult)> + Send + 'static,
        Make: FnOnce(Arc<AtomicBool>) -> F,
    {
        match self
            .submit_owned(binding, None, false, false, None, None, |flag, _| {
                make(flag)
            })
            .await?
        {
            Submission::Accepted(receipt) => Ok(receipt),
            Submission::Inline(_) | Submission::Interrupted => unreachable!(),
        }
    }

    pub async fn submit_readiness_with_token<F, Make>(
        self: &Arc<Self>,
        binding: JobBinding,
        make: Make,
    ) -> Result<JobReceipt, String>
    where
        F: Future<Output = (JobStatus, JobResult)> + Send + 'static,
        Make: FnOnce(Arc<AtomicBool>, CancellationToken) -> F,
    {
        match self
            .submit_owned(binding, None, true, false, None, None, make)
            .await?
        {
            Submission::Accepted(receipt) => Ok(receipt),
            Submission::Inline(_) | Submission::Interrupted => unreachable!(),
        }
    }

    pub async fn ack_readiness(
        &self,
        chat_id: &str,
        job_id: &str,
        revision: u64,
    ) -> Result<(), String> {
        let internal = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .records
            .get(job_id)
            .is_some_and(|record| record.owner == Owner::InternalReadiness);
        if !internal {
            return Err("not a private readiness owner".into());
        }
        self.ack_delivered(chat_id, job_id, revision).await
    }

    fn scope_error(&self, error: super::scope::ScopeChangeError) -> String {
        if error == super::scope::ScopeChangeError::Closed {
            self.scopes.shutdown_description()
        } else {
            format!("Tool execution scope unavailable: {error}")
        }
    }

    async fn submit_owned<F, Make>(
        self: &Arc<Self>,
        binding: JobBinding,
        budget: Option<Duration>,
        internal_readiness: bool,
        wait_until_terminal: bool,
        cancellation: Option<(CancellationToken, CancellationToken)>,
        execution_abort: Option<Arc<AtomicBool>>,
        make: Make,
    ) -> Result<Submission, String>
    where
        F: Future<Output = (JobStatus, JobResult)> + Send + 'static,
        Make: FnOnce(Arc<AtomicBool>, CancellationToken) -> F,
    {
        let mut binding = binding;
        let chat_key = self.chat_scope_key(&binding.chat_id);
        let python_scope = matches!(binding.scope_keys.as_slice(), [super::ScopeKey::PythonRun {chat_id, ..}] if chat_id == &binding.chat_id)
            && binding.tool_name != "python";
        if !python_scope && !binding.scope_keys.contains(&chat_key) {
            binding.scope_keys.push(chat_key);
        }
        let invocation_id = serde_json::to_string(&binding).map_err(|error| error.to_string())?;
        let job_id = format!("tooljob_{}", uuid::Uuid::new_v4());
        let base = format!("/v1/chats/{}/tool-jobs/{job_id}", binding.chat_id);
        let receipt = JobReceipt {
            job_id: job_id.clone(),
            binding,
            status: JobStatus::Accepted,
            result_url: format!("{base}/result"),
            cancel_url: format!("{base}/cancel"),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let job_cancellation = CancellationToken::new();
        let (tx, mut rx) = oneshot::channel();
        let cancelled = async {
            let Some((abort, shutdown)) = cancellation.as_ref() else {
                return std::future::pending::<String>().await;
            };
            tokio::select! {
                biased;
                _ = self.scopes.shutdown_requested() => self.scopes.shutdown_description(),
                _ = shutdown.cancelled() => "Engine shutdown requested; tool calls are refused. Restart the engine if it does not exit".into(),
                _ = abort.cancelled() => "Aborted while waiting for tool admission".into(),
            }
        };
        tokio::pin!(cancelled);
        let (transition, lease) = loop {
            tokio::select! {
                biased;
                error = &mut cancelled => return Err(error),
                result = self.scopes.wait_open(&receipt.binding.scope_keys) => {
                    result.map_err(|error| self.scope_error(error))?;
                },
            }
            let transition = tokio::select! {
                biased;
                error = &mut cancelled => return Err(error),
                guard = self.transition.lock() => guard,
            };
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return Err("tool job runtime is shut down".into());
            }
            if state.invocation_ids.contains_key(&invocation_id) {
                return Err(
                    "tool invocation already owned; inspect existing result, do not replay".into(),
                );
            }
            let lease = match self.scopes.acquire_with_cancellation(
                &receipt.binding.scope_keys,
                cancel.clone(),
                Some(job_cancellation.clone()),
            ) {
                Ok(lease) => lease,
                Err(super::scope::ScopeChangeError::Busy) => continue,
                Err(error) => return Err(self.scope_error(error)),
            };
            lease.label(format!(
                "tool={} chat={} job={}",
                receipt.binding.tool_name, receipt.binding.chat_id, job_id
            ));
            state.invocation_ids.insert(invocation_id, job_id.clone());
            state.records.insert(
                job_id.clone(),
                Record {
                    feeds: ResultFeeds::default(),
                    mcp_dispatch: None,
                    receipt: receipt.clone(),
                    status: JobStatus::Running,
                    revision: 1,
                    result: None,
                    owner: if internal_readiness {
                        Owner::InternalReadiness
                    } else {
                        Owner::Undecided
                    },
                    cancel: cancel.clone(),
                    cancellation: job_cancellation.clone(),
                    task: None,
                    consumed: false,
                    unavailable: None,
                    result_bytes: 0,
                    released: false,
                    finished: 0,
                    claiming: true,
                },
            );
            break (transition, lease);
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let runtime = Arc::downgrade(self);
            let id = job_id.clone();
            // Construction itself may perform effects and panic. Keep that
            // failure inside the same owned terminal path as a polling panic.
            let future = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                make(cancel.clone(), job_cancellation.clone())
            }));
            let proxy = receipt.binding.tool_name == "mcp_call";
            let python = receipt.binding.tool_name == "python";
            let task = tokio::spawn(MCP_JOB_DISPATCH.scope(
                proxy.then(Default::default),
                async move {
                    use futures::FutureExt;
                    let execute = async move {
                        match future {
                            Ok(future) => std::panic::AssertUnwindSafe(future).catch_unwind().await,
                            Err(panic) => Err(panic),
                        }
                    };
                    let (completed, feeds) = if python {
                        RESULT_FEEDS
                            .scope(Default::default(), async move {
                                (execute.await, RESULT_FEEDS.with(|slot| slot.take()))
                            })
                            .await
                    } else {
                        (execute.await, ResultFeeds::default())
                    };
                    let mcp_dispatch =
                        MCP_JOB_DISPATCH.with(|slot| slot.as_ref().map(|slot| slot.take()));
                    drop(lease);
                    let Some(runtime) = runtime.upgrade() else {
                        return;
                    };
                    let (mut status, result) = match completed {
                        Ok(value) => value,
                        Err(_) => (
                            JobStatus::Unknown,
                            JobResult {
                                had_corrections: false,
                                messages: vec![],
                                context_files: vec![],
                            },
                        ),
                    };
                    if !status.terminal() {
                        status = JobStatus::Unknown;
                    }
                    let result_bytes = serialized_size(&result);
                    let _transition = runtime.transition.lock().await;
                    let mut state = runtime.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.finished += 1;
                    let finished = state.finished;
                    let mut retained = 0;
                    if let Some(record) = state.records.get_mut(&id) {
                        if !record.status.terminal() {
                            record.status = status;
                            record.mcp_dispatch = mcp_dispatch;
                            if record.owner != Owner::Interrupted {
                                record.feeds = feeds;
                            }
                            record.result = Some(result);
                            record.result_bytes = result_bytes;
                            record.finished = finished;
                            if record.owner == Owner::Background {
                                record.sanitize_on_detach();
                            }
                            retained = record.result_bytes;
                            record.revision += 1;
                            runtime.status_changed(record);
                            if record.owner == Owner::Background {
                                let _ = runtime.events.send(Self::event(record));
                            }
                        }
                    }
                    state.retained_bytes = state.retained_bytes.saturating_add(retained);
                    runtime.enforce_retention(&mut state);
                    drop(state);
                    runtime.changed.notify_waiters();
                    let _ = tx.send(());
                },
            ));
            state.records.get_mut(&job_id).expect("inserted job").task = Some(task);
        }
        drop(transition);
        let claim = ForegroundClaim {
            runtime: Arc::downgrade(self),
            job_id: job_id.clone(),
            execution_abort,
        };
        let completed_inline = match budget {
            Some(budget) => tokio::time::timeout(budget, &mut rx).await.is_ok(),
            None if wait_until_terminal => {
                tokio::select! {
                    _ = &mut rx => {},
                    _ = &mut cancelled => {
                        cancel.store(true, Ordering::Release);
                        job_cancellation.cancel();
                        let _ = rx.await;
                    }
                }
                true
            }
            None => false,
        };
        let _transition = self.transition.lock().await;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let record = state.records.get_mut(&job_id).ok_or("job ownership lost")?;
        record.claiming = false;
        // A timeout is not a detach until this ownership decision.
        let mut budget_adjustment = (0, 0);
        let submission = if claim.cancel_if_interrupted(record) {
            Submission::Interrupted
        } else if let Some(result) = record.result.as_ref().filter(|_| completed_inline) {
            record.owner = Owner::Inline;
            record.consumed = true;
            Submission::Inline(result.clone())
        } else {
            if !internal_readiness {
                record.owner = Owner::Background;
                budget_adjustment = record.sanitize_on_detach();
                #[cfg(test)]
                if budget_adjustment != (0, 0) {
                    self.claim_detach_swaps.fetch_add(1, Ordering::Relaxed);
                }
            }
            if record.status.terminal() && record.owner == Owner::Background {
                let _ = self.events.send(Self::event(record));
            }
            self.status_changed(record);
            Submission::Accepted(receipt)
        };
        let feeds = match record.owner {
            Owner::Inline | Owner::Interrupted => std::mem::take(&mut record.feeds),
            _ => ResultFeeds::default(),
        };
        state.retained_bytes = state
            .retained_bytes
            .saturating_sub(budget_adjustment.0)
            .saturating_add(budget_adjustment.1);
        self.enforce_retention(&mut state);
        drop(state);
        drop(_transition);
        if matches!(submission, Submission::Inline(_)) {
            feeds.landed();
        }
        Ok(submission)
    }

    #[cfg(test)]
    pub(crate) fn jobs_for_chat(&self, chat: &str) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .records
            .values()
            .filter(|record| record.receipt.binding.chat_id == chat)
            .count()
    }

    #[cfg(test)]
    pub(crate) fn evict_record_for_test(&self, job_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = state.records.remove(job_id) {
            if record.result.is_some() {
                state.retained_bytes = state.retained_bytes.saturating_sub(record.result_bytes);
            }
        }
    }

    pub(crate) fn knows(&self, chat_id: &str, job_id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .records
            .get(job_id)
            .is_some_and(|record| record.receipt.binding.chat_id == chat_id)
    }

    pub(crate) fn mcp_dispatch(
        &self,
        chat_id: &str,
        job_id: &str,
        revision: u64,
    ) -> Option<McpJobDispatch> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let record = state.records.get(job_id)?;
        if record.receipt.binding.chat_id != chat_id || record.revision != revision {
            return None;
        }
        record.mcp_dispatch.clone()
    }

    pub fn get(&self, chat_id: &str, job_id: &str) -> Option<JobSnapshot> {
        self.snapshot(chat_id, job_id, false)
    }

    fn snapshot(&self, chat_id: &str, job_id: &str, for_inspection: bool) -> Option<JobSnapshot> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let record = state.records.get(job_id)?;
        if record.receipt.binding.chat_id != chat_id {
            return None;
        }
        Some(JobSnapshot {
            receipt: record.receipt.clone(),
            status: record.status,
            revision: record.revision,
            result: if for_inspection
                && record.owner != Owner::Background
                && matches!(record.mcp_dispatch, Some(McpJobDispatch::NotDispatched))
                && record.status != JobStatus::Succeeded
            {
                record
                    .result
                    .as_ref()
                    .map(|_| undispatched_mcp_notice(record.receipt.binding.tool_call_id.clone()))
            } else {
                record.result.clone()
            },
            result_unavailable_reason: record.unavailable.clone(),
            result_released: record.released,
        })
    }

    /// Jobs of one chat, or of every chat, without result payloads; the flag says whether a result is kept.
    pub fn list(&self, chat_id: Option<&str>) -> Vec<(JobSnapshot, bool)> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .records
            .values()
            .filter(|record| chat_id.is_none_or(|id| record.receipt.binding.chat_id == id))
            .map(|record| {
                (
                    JobSnapshot {
                        receipt: record.receipt.clone(),
                        status: record.status,
                        revision: record.revision,
                        result: None,
                        result_unavailable_reason: record.unavailable.clone(),
                        result_released: record.released,
                    },
                    record.result.is_some(),
                )
            })
            .collect()
    }

    /// Race-free completion wait; ownership is checked on every read. Waiting
    /// never consumes a result, changes delivery ownership or replays work.
    pub async fn wait_terminal(&self, chat_id: &str, job_id: &str) -> Option<JobSnapshot> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let snapshot = self.get(chat_id, job_id)?;
            if snapshot.status.terminal() {
                return Some(snapshot);
            }
            notified.await;
        }
    }

    /// Broadcast is only a wake hint. Retained terminal records are the source
    /// of truth, including completion-before-subscribe and lagged receivers.
    pub(crate) fn background_terminal_ref(
        &self,
        chat_id: &str,
        job_id: &str,
    ) -> Option<TerminalRef> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .records
            .get(job_id)
            .filter(|record| {
                record.receipt.binding.chat_id == chat_id
                    && Self::is_pending_background_terminal(record)
            })
            .map(Self::terminal_ref)
    }

    pub fn background_terminal_refs(&self) -> Vec<TerminalRef> {
        self.pending_background_terminals(None)
    }

    pub(crate) fn background_terminal_refs_for_chat(&self, chat_id: &str) -> Vec<TerminalRef> {
        self.pending_background_terminals(Some(chat_id))
    }

    fn pending_background_terminals(&self, chat_id: Option<&str>) -> Vec<TerminalRef> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .records
            .values()
            .filter(|record| {
                chat_id.is_none_or(|id| record.receipt.binding.chat_id == id)
                    && Self::is_pending_background_terminal(record)
            })
            .map(Self::terminal_ref)
            .collect()
    }

    fn is_pending_background_terminal(record: &Record) -> bool {
        record.owner == Owner::Background && record.status.terminal() && !record.consumed
    }

    #[cfg(test)]
    pub(crate) fn background_terminals(&self) -> Vec<JobSnapshot> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .records
            .values()
            .filter(|record| {
                record.owner == Owner::Background && record.status.terminal() && !record.consumed
            })
            .map(|record| JobSnapshot {
                receipt: record.receipt.clone(),
                status: record.status,
                revision: record.revision,
                result: record.result.clone(),
                result_unavailable_reason: record.unavailable.clone(),
                result_released: record.released,
            })
            .collect()
    }

    pub fn cancel(&self, chat_id: &str, job_id: &str) -> Option<JobStatus> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let record = state.records.get_mut(job_id)?;
        if record.receipt.binding.chat_id != chat_id {
            return None;
        }
        let revision = record.revision;
        record.request_cancel();
        if revision != record.revision {
            self.status_changed(record);
        }
        Some(record.status)
    }

    pub async fn shutdown(&self) {
        let bridge = {
            let mut bridge = self.bridge.lock().unwrap_or_else(|e| e.into_inner());
            self.bridge_shutdown.store(true, Ordering::Release);
            bridge.take()
        };
        if let Some((stop, task)) = bridge {
            let _ = stop.send(true);
            let _ = task.await;
        }
        let transition = self.transition.lock().await;
        self.scopes.begin_shutdown();
        let tasks = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state
                .records
                .values_mut()
                .filter_map(|record| {
                    record.cancel.store(true, Ordering::Release);
                    record.cancellation.cancel();
                    record.task.take()
                })
                .collect::<Vec<_>>()
        };
        drop(transition);
        // Cooperative cancellation only: joining retains spawn_blocking/owned
        // effect lifetimes. Abort is not proof that their side effects ceased.
        for task in tasks {
            let _ = task.await;
        }
        let _ = self.scopes.drain_shutdown().await;
    }
}

impl Drop for JobRuntime {
    fn drop(&mut self) {
        if let Some((stop, task)) = self
            .bridge
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = stop.send(true);
            task.abort();
        }
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        for record in state.records.values_mut() {
            record.cancel.store(true, Ordering::Release);
            record.cancellation.cancel();
            if let Some(task) = record.task.take() {
                task.abort();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn binding() -> JobBinding {
        JobBinding {
            scoped_authorization: None,
            scope_keys: vec![super::super::ScopeKey::Chat {
                project: "/project".into(),
                chat_id: "chat".into(),
            }],
            chat_id: "chat".into(),
            tool_call_id: "call".into(),
            tool_name: "tool".into(),
            model: "provider/model".into(),
            turn_id: "turn".into(),
        }
    }
    #[test]
    fn scoped_job_authorization_cannot_be_read_or_written_on_the_wire() {
        let mut binding = binding();
        binding.scoped_authorization = Some(ScopedJobAuthorization {
            owner: std::sync::Weak::new(),
            binding: crate::yaml_configs::mode_scope::ScopeBinding::default(),
            scope: crate::yaml_configs::mode_scope::ModeScope::Global,
            publication: 9,
            mode: "agent".into(),
        });
        let mut wire = serde_json::to_value(&binding).unwrap();
        assert!(wire.get("scoped_authorization").is_none());
        wire["scoped_authorization"] = serde_json::json!({"mode":"agent", "publication":9});
        let decoded: JobBinding = serde_json::from_value(wire).unwrap();
        assert!(decoded.scoped_authorization.is_none());
    }

    #[test]
    fn inline_budget_is_the_submitted_one_until_a_test_sets_it() {
        let runtime = JobRuntime::new(4, 65536);
        let budget = Duration::from_secs(7);
        // Unarmed: a submit keeps its own budget and never takes the override's lock.
        assert!(!runtime.test_inline_budget_set.load(Ordering::Acquire));
        assert_eq!(runtime.inline_budget(budget), Some(budget));
        runtime.set_test_inline_budget(None);
        assert_eq!(runtime.inline_budget(budget), None);
        runtime.set_test_inline_budget(Some(Duration::from_millis(5)));
        assert_eq!(
            runtime.inline_budget(budget),
            Some(Duration::from_millis(5))
        );
    }

    fn result() -> JobResult {
        JobResult {
            had_corrections: false,
            messages: vec![ChatMessage::new("tool".into(), "plain, not JSON".into())],
            context_files: vec![],
        }
    }

    #[tokio::test]
    async fn inline_undispatched_mcp_keeps_original_diagnostic_and_corrections() {
        let runtime = JobRuntime::new(4, 65536);
        let binding = JobBinding {
            tool_name: "mcp_call".into(),
            ..binding()
        };
        let submission = runtime
            .submit(binding, Duration::from_secs(60), |_| async {
                (
                    JobStatus::Failed,
                    JobResult {
                        had_corrections: true,
                        ..result()
                    },
                )
            })
            .await
            .unwrap();
        let Submission::Inline(result) = submission else {
            panic!("expected inline failure")
        };
        assert!(result.had_corrections);
        assert_eq!(
            result.messages[0].content.content_text_only(),
            "plain, not JSON"
        );
        assert!(runtime.background_terminal_refs().is_empty());
        runtime.shutdown().await;
    }

    fn raw_proxy_failure() -> JobResult {
        JobResult {
            had_corrections: false,
            messages: vec![ChatMessage::new(
                "tool".into(),
                "raw proxy diagnostic".into(),
            )],
            context_files: vec![],
        }
    }

    fn assert_detached_with_notice_only(runtime: &JobRuntime, job_id: &str) {
        let notice = undispatched_mcp_notice("call".into());
        let state = runtime.state.lock().unwrap();
        let record = &state.records[job_id];
        assert!(record.owner == Owner::Background);
        let result = record.result.as_ref().unwrap();
        assert_eq!(result.messages.len(), 1);
        assert_eq!(
            result.messages[0].content.content_text_only(),
            notice.messages[0].content.content_text_only(),
        );
        assert_eq!(record.result_bytes, serialized_size(&notice));
        assert_eq!(state.retained_bytes, serialized_size(&notice));
    }

    #[tokio::test(start_paused = true)]
    async fn completion_before_a_timed_out_claim_detaches_only_the_notice() {
        let runtime = JobRuntime::new(4, 65536);
        let binding = JobBinding {
            scoped_authorization: None,
            tool_name: "mcp_call".into(),
            ..binding()
        };
        let (release, released) = oneshot::channel::<()>();
        let mut submit =
            Box::pin(
                runtime.submit(binding, Duration::from_secs(1), |_| async move {
                    released.await.unwrap();
                    (JobStatus::Failed, raw_proxy_failure())
                }),
            );
        assert!(futures::poll!(&mut submit).is_pending());
        assert_eq!(
            runtime.jobs_for_chat("chat"),
            1,
            "the claim must be waiting inline"
        );
        // Hold the ownership decision so completion queues before the timed-out claim.
        let decision = runtime.transition.lock().await;
        release.send(()).unwrap();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(futures::poll!(&mut submit).is_pending());
        drop(decision);
        let Submission::Accepted(receipt) = submit.await.unwrap() else {
            panic!("a timed-out claim must detach");
        };
        // The claim's own decision swapped the payload, so completion came first.
        assert_eq!(runtime.claim_detach_swaps.load(Ordering::Relaxed), 1);
        assert_detached_with_notice_only(&runtime, &receipt.job_id);
        assert!(runtime
            .background_terminal_ref("chat", &receipt.job_id)
            .is_some());
        runtime.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn completion_before_a_dropped_claim_detaches_only_the_notice() {
        let runtime = JobRuntime::new(4, 65536);
        let binding = JobBinding {
            scoped_authorization: None,
            tool_name: "mcp_call".into(),
            ..binding()
        };
        let (release, released) = oneshot::channel::<()>();
        let mut submit =
            Box::pin(
                runtime.submit(binding, Duration::from_secs(60), |_| async move {
                    released.await.unwrap();
                    (JobStatus::Failed, raw_proxy_failure())
                }),
            );
        assert!(futures::poll!(&mut submit).is_pending());
        assert_eq!(
            runtime.jobs_for_chat("chat"),
            1,
            "the claim must be waiting inline"
        );
        release.send(()).unwrap();
        let job_id = loop {
            let terminal = runtime
                .state
                .lock()
                .unwrap()
                .records
                .values()
                .find(|record| record.status.terminal())
                .map(|record| record.receipt.job_id.clone());
            if let Some(job_id) = terminal {
                break job_id;
            }
            tokio::task::yield_now().await;
        };
        assert!(
            runtime.background_terminal_refs().is_empty(),
            "the claim still owns it"
        );
        drop(submit);
        assert_eq!(runtime.claim_detach_swaps.load(Ordering::Relaxed), 1);
        assert_detached_with_notice_only(&runtime, &job_id);
        assert_eq!(runtime.background_terminal_refs().len(), 1);
        runtime.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn token_stop_requests_cancellation_but_still_waits_for_terminal() {
        let runtime = JobRuntime::new(4, 65536);
        let abort = CancellationToken::new();
        let (entered, entered_rx) = oneshot::channel();
        let (finish, finish_rx) = oneshot::channel();
        let submit = runtime.submit_unbounded_with_cancellation(
            binding(),
            abort.clone(),
            CancellationToken::new(),
            move |cancel, _| async move {
                entered.send(cancel).unwrap();
                finish_rx.await.unwrap();
                (JobStatus::Cancelled, result())
            },
        );
        tokio::pin!(submit);
        assert!(futures::poll!(&mut submit).is_pending());
        let cancel = entered_rx.await.unwrap();
        let now = tokio::time::Instant::now();
        abort.cancel();
        assert!(futures::poll!(&mut submit).is_pending());
        assert!(cancel.load(Ordering::Acquire));
        finish.send(()).unwrap();
        assert!(matches!(submit.await.unwrap(), Submission::Inline(_)));
        assert_eq!(tokio::time::Instant::now(), now);
    }

    #[tokio::test(start_paused = true)]
    async fn aborted_turn_waiter_never_constructs_execution() {
        let runtime = JobRuntime::new(4, 65536);
        let binding = binding();
        let _guard = runtime
            .scopes
            .begin_scope_change(&binding.scope_keys)
            .await
            .unwrap();
        let abort = CancellationToken::new();
        let mut pending = Box::pin(runtime.submit_with_cancellation(
            binding,
            Duration::ZERO,
            abort.clone(),
            CancellationToken::new(),
            None,
            |_, _| async {
                panic!("aborted admission must not execute");
            },
        ));
        assert!(futures::poll!(&mut pending).is_pending());
        abort.cancel();
        assert!(pending
            .await
            .err()
            .unwrap()
            .contains("Aborted while waiting for tool admission"));
        assert!(runtime.state.lock().unwrap().records.is_empty());
        assert!(runtime.state.lock().unwrap().invocation_ids.is_empty());
    }

    #[tokio::test]
    async fn abort_after_admission_returns_owned_inline_result_only() {
        let runtime = JobRuntime::new(4, 65536);
        runtime.set_test_inline_budget(Some(Duration::from_secs(3600)));
        let abort = CancellationToken::new();
        let (release, released) = oneshot::channel();
        let mut pending = Box::pin(runtime.submit_with_cancellation(
            binding(),
            Duration::ZERO,
            abort.clone(),
            CancellationToken::new(),
            None,
            |_, _| async move {
                released.await.unwrap();
                (JobStatus::Succeeded, result())
            },
        ));
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(runtime.state.lock().unwrap().records.len(), 1);
        abort.cancel();
        release.send(()).unwrap();
        assert!(matches!(pending.await.unwrap(), Submission::Inline(_)));
        assert!(runtime
            .state
            .lock()
            .unwrap()
            .records
            .values()
            .all(|record| record.consumed));
        assert!(runtime.background_terminal_refs().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn interrupted_attached_observer_cancels_without_background_delivery() {
        for (opt_in, interrupted) in [(true, true), (true, false), (false, true)] {
            let runtime = JobRuntime::new(4, 65536);
            let execution_abort = Arc::new(AtomicBool::new(false));
            let (release, released) = oneshot::channel();
            let mut events = runtime.subscribe();
            let mut pending = Box::pin(runtime.submit_with_cancellation(
                binding(),
                Duration::from_secs(60),
                CancellationToken::new(),
                CancellationToken::new(),
                opt_in.then(|| execution_abort.clone()),
                |cancel, _| async move {
                    released.await.unwrap();
                    let status = if cancel.load(Ordering::Acquire) {
                        JobStatus::Cancelled
                    } else {
                        JobStatus::Succeeded
                    };
                    (status, result())
                },
            ));
            assert!(futures::poll!(&mut pending).is_pending());
            let jobs = runtime.list(Some("chat"));
            let [(running, _)] = jobs.as_slice() else {
                panic!("expected exactly one admitted job");
            };
            assert_eq!(running.status, JobStatus::Running);
            let id = &running.receipt.job_id;

            execution_abort.store(interrupted, Ordering::SeqCst);
            drop(pending);
            let cancelled = opt_in && interrupted;
            assert_eq!(
                runtime.get("chat", id).unwrap().status,
                if cancelled {
                    JobStatus::CancelRequested
                } else {
                    JobStatus::Running
                },
            );
            release.send(()).unwrap();
            let terminal = runtime.wait_terminal("chat", id).await.unwrap();
            assert_eq!(
                terminal.status,
                if cancelled {
                    JobStatus::Cancelled
                } else {
                    JobStatus::Succeeded
                },
            );
            assert_eq!(terminal.result.unwrap().messages.len(), 1);
            let refs = runtime.background_terminal_refs();
            if cancelled {
                assert!(refs.is_empty());
            } else {
                assert_eq!(refs.len(), 1);
                assert_eq!(&refs[0].receipt.job_id, id);
                assert_eq!(&events.try_recv().unwrap().job_id, id);
            }
            assert!(matches!(
                events.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn interruption_before_timeout_handoff_is_not_a_detach() {
        for interrupt_before_handoff in [true, false] {
            let runtime = JobRuntime::new(4, 65536);
            let execution_abort = Arc::new(AtomicBool::new(false));
            let (release, released) = oneshot::channel();
            let budget = Duration::from_secs(60);
            let mut pending = Box::pin(runtime.submit_with_cancellation(
                binding(),
                budget,
                CancellationToken::new(),
                CancellationToken::new(),
                Some(execution_abort.clone()),
                |cancel, _| async move {
                    released.await.unwrap();
                    let status = if cancel.load(Ordering::Acquire) {
                        JobStatus::Cancelled
                    } else {
                        JobStatus::Succeeded
                    };
                    (status, result())
                },
            ));
            assert!(futures::poll!(&mut pending).is_pending());
            let jobs = runtime.list(Some("chat"));
            let [(running, _)] = jobs.as_slice() else {
                panic!("expected exactly one admitted job");
            };
            let id = &running.receipt.job_id;

            let transition = runtime.transition.lock().await;
            tokio::time::advance(budget).await;
            assert!(futures::poll!(&mut pending).is_pending());
            if interrupt_before_handoff {
                execution_abort.store(true, Ordering::SeqCst);
            }
            drop(transition);
            let submission = pending.await.unwrap();
            let expected = if interrupt_before_handoff {
                assert!(matches!(submission, Submission::Interrupted));
                JobStatus::Cancelled
            } else {
                let Submission::Accepted(receipt) = submission else {
                    panic!("timeout should detach an uninterrupted invocation");
                };
                assert_eq!(&receipt.job_id, id);
                execution_abort.store(true, Ordering::SeqCst);
                JobStatus::Succeeded
            };
            release.send(()).unwrap();
            assert_eq!(
                runtime.wait_terminal("chat", id).await.unwrap().status,
                expected
            );
            assert_eq!(
                runtime.background_terminal_refs().len(),
                usize::from(!interrupt_before_handoff)
            );
        }
    }

    #[tokio::test]
    async fn fence_cancellation_unwinds_nested_admission_without_deadlock() {
        let runtime = JobRuntime::new(4, 65536);
        let (enter, entered) = oneshot::channel();
        let nested_runtime = runtime.clone();
        let outer = runtime
            .submit_owned(
                binding(),
                None,
                false,
                false,
                None,
                None,
                move |_, outer_cancel| async move {
                    entered.await.unwrap();
                    let mut nested_binding = binding();
                    nested_binding.tool_call_id = "nested".into();
                    let nested = nested_runtime
                        .submit_with_cancellation(
                            nested_binding,
                            Duration::ZERO,
                            outer_cancel,
                            CancellationToken::new(),
                            None,
                            |_, _| async {
                                panic!("cancelled nested admission must not execute");
                            },
                        )
                        .await;
                    assert!(nested
                        .err()
                        .unwrap()
                        .contains("Aborted while waiting for tool admission"));
                    (JobStatus::Cancelled, result())
                },
            )
            .await
            .unwrap();
        let Submission::Accepted(outer) = outer else {
            panic!("background receipt required")
        };
        let keys = binding().scope_keys;
        let mut fence = Box::pin(runtime.scopes.begin_scope_change(&keys));
        assert!(futures::poll!(&mut fence).is_pending());
        enter.send(()).unwrap();
        let guard = fence.await.unwrap();
        runtime.wait_terminal("chat", &outer.job_id).await.unwrap();
        assert_eq!(runtime.state.lock().unwrap().records.len(), 1);
        drop(guard);
    }

    #[tokio::test]
    async fn fenced_duplicate_submissions_execute_once_and_drop_leaves_no_record() {
        let runtime = JobRuntime::new(4, 65536);
        let binding = binding();
        let guard = runtime
            .scopes
            .begin_scope_change(&binding.scope_keys)
            .await
            .unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let first_runs = runs.clone();
        let mut first = Box::pin(
            runtime.submit_background(binding.clone(), move |_| async move {
                first_runs.fetch_add(1, Ordering::SeqCst);
                (JobStatus::Succeeded, result())
            }),
        );
        let second_runs = runs.clone();
        let mut second = Box::pin(runtime.submit_background(
            binding.clone(),
            move |_| async move {
                second_runs.fetch_add(1, Ordering::SeqCst);
                (JobStatus::Succeeded, result())
            },
        ));
        let mut dropped = Box::pin(runtime.submit_background(binding.clone(), |_| async {
            panic!("dropped waiter must never execute");
        }));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        assert!(futures::poll!(&mut dropped).is_pending());
        drop(dropped);
        assert!(runtime.state.lock().unwrap().records.is_empty());
        assert!(runtime.state.lock().unwrap().invocation_ids.is_empty());
        drop(guard);
        let receipt = first.await.unwrap();
        assert!(second.await.unwrap_err().contains("already owned"));
        runtime
            .wait_terminal("chat", &receipt.job_id)
            .await
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.state.lock().unwrap().records.len(), 1);
    }

    #[tokio::test]
    async fn readiness_owner_is_private_and_external_same_name_is_not() {
        let runtime = JobRuntime::new(4, 65536);
        let mut private = binding();
        private.tool_name = "review_readiness".into();
        let receipt = runtime
            .submit_readiness_with_token(private.clone(), |_, _| async {
                (JobStatus::Succeeded, result())
            })
            .await
            .unwrap();
        let terminal = runtime
            .wait_terminal("chat", &receipt.job_id)
            .await
            .unwrap();
        assert!(runtime.background_terminals().is_empty());
        private.tool_call_id = "external-call".into();
        let external = runtime
            .submit_background(private, |_| async { (JobStatus::Succeeded, result()) })
            .await
            .unwrap();
        runtime
            .wait_terminal("chat", &external.job_id)
            .await
            .unwrap();
        assert_eq!(runtime.background_terminals().len(), 1);
        assert_eq!(
            runtime.background_terminals()[0].receipt.job_id,
            external.job_id
        );
        assert!(runtime
            .ack_readiness("chat", &external.job_id, terminal.revision)
            .await
            .is_err());
        runtime
            .ack_readiness("chat", &receipt.job_id, terminal.revision)
            .await
            .unwrap();
        assert!(runtime.state.lock().unwrap().records[&receipt.job_id].consumed);
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn completion_bridge_installs_once_and_shutdown_joins() {
        let runtime = JobRuntime::new(2, 65536);
        let stopped = Arc::new(AtomicBool::new(false));
        let done = stopped.clone();
        runtime.install_completion_bridge(move |mut stop| {
            tokio::spawn(async move {
                while !*stop.borrow_and_update() {
                    if stop.changed().await.is_err() {
                        break;
                    }
                }
                done.store(true, Ordering::Release);
            })
        });
        runtime.install_completion_bridge(|_| panic!("bridge installed twice"));
        runtime.shutdown().await;
        assert!(stopped.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn completion_bridge_cannot_reinstall_during_or_after_shutdown() {
        let runtime = JobRuntime::new(2, 65536);
        let (stopping, stopped) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        runtime.install_completion_bridge(move |mut stop| {
            tokio::spawn(async move {
                stop.changed().await.unwrap();
                stopping.send(()).unwrap();
                released.await.unwrap();
            })
        });
        let shutting_down = runtime.clone();
        let shutdown = tokio::spawn(async move { shutting_down.shutdown().await });
        tokio::time::timeout(Duration::from_secs(10), stopped)
            .await
            .unwrap()
            .unwrap();
        runtime.install_completion_bridge(|_| panic!("bridge restarted during shutdown"));
        assert!(!shutdown.is_finished());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), shutdown)
            .await
            .unwrap()
            .unwrap();
        runtime.install_completion_bridge(|_| panic!("bridge restarted after shutdown"));
        assert!(runtime.bridge.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn fast_results_reclaim_active_capacity_without_losing_dedup() {
        let runtime = JobRuntime::new(2, 65536);
        for index in 0..300 {
            let mut call = binding();
            call.tool_call_id = format!("fast-{index}");
            assert!(matches!(
                runtime
                    .submit(call, Duration::from_secs(60), |_| async {
                        (JobStatus::Succeeded, result())
                    })
                    .await
                    .unwrap(),
                Submission::Inline(_)
            ));
        }
        assert_eq!(
            runtime
                .state
                .lock()
                .unwrap()
                .records
                .values()
                .filter(|r| !r.consumed)
                .count(),
            0
        );
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn factory_construction_panic_records_unknown_without_poisoning_scope() {
        let runtime = JobRuntime::new(2, 65536);
        let effects = Arc::new(AtomicUsize::new(0));
        let counter = effects.clone();
        let receipt = runtime
            .submit_background(
                binding(),
                move |_| -> std::future::Ready<(JobStatus, JobResult)> {
                    counter.fetch_add(1, Ordering::SeqCst);
                    // This is construction, not a panic while polling an async block.
                    panic!("factory performed an effect before constructing its future");
                },
            )
            .await
            .unwrap();
        let terminal = runtime
            .wait_terminal("chat", &receipt.job_id)
            .await
            .unwrap();
        assert_eq!(terminal.status, JobStatus::Unknown);
        assert_eq!(runtime.background_terminals().len(), 1);
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert!(runtime.state.lock().unwrap().records[&receipt.job_id]
            .task
            .is_some());
        drop(
            runtime
                .begin_scope_change(&receipt.binding.scope_keys)
                .await
                .unwrap(),
        );
        assert!(runtime
            .submit_background(receipt.binding.clone(), |_| async {
                panic!("must not replay")
            })
            .await
            .is_err());
        runtime
            .scopes
            .acquire(
                &receipt.binding.scope_keys,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap()
            .settle();
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn inline_is_once_and_never_emits_background_completion() {
        let runtime = JobRuntime::new(2, 65536);
        let mut events = runtime.subscribe();
        let output = runtime
            .submit(binding(), Duration::from_secs(60), |_| async {
                (JobStatus::Succeeded, result())
            })
            .await
            .unwrap();
        let Submission::Inline(output) = output else {
            panic!("expected inline");
        };
        assert_eq!(
            output.messages[0].content.content_text_only(),
            "plain, not JSON"
        );
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(runtime
            .submit(binding(), Duration::ZERO, |_| async {
                panic!("duplicate must never run");
            })
            .await
            .is_err());
        let mut same_invocation = binding();
        same_invocation.scope_keys = vec![super::super::ScopeKey::Worktree {
            project: "/other-project".into(),
            root: "/other-worktree".into(),
        }];
        assert!(runtime
            .submit(same_invocation, Duration::ZERO, |_| async {
                panic!("scope provenance must not change invocation identity");
            })
            .await
            .is_err());
        assert_eq!(runtime.state.lock().unwrap().invocation_ids.len(), 1);
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn timeout_preserves_one_future_and_cancel_is_not_success_or_quiescence() {
        let runtime = JobRuntime::new(2, 65536);
        let mut events = runtime.subscribe();
        let calls = Arc::new(AtomicUsize::new(0));
        let (release, released) = oneshot::channel();
        let counter = calls.clone();
        let output = runtime
            .submit(binding(), Duration::ZERO, move |cancel| async move {
                counter.fetch_add(1, Ordering::SeqCst);
                released.await.unwrap();
                assert!(cancel.load(Ordering::Acquire));
                (JobStatus::Unknown, result())
            })
            .await
            .unwrap();
        let Submission::Accepted(receipt) = output else {
            panic!("expected receipt");
        };
        assert!(runtime.get("other-chat", &receipt.job_id).is_none());
        assert_eq!(
            runtime.cancel("chat", &receipt.job_id),
            Some(JobStatus::CancelRequested)
        );
        release.send(()).unwrap();
        let event = events.recv().await.unwrap();
        assert_eq!(event.status, JobStatus::Unknown);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.cancel("chat", &receipt.job_id),
            Some(JobStatus::Unknown)
        );
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn active_jobs_have_no_ceiling_and_shutdown_and_restart_never_replay() {
        let runtime = JobRuntime::new(1, 65536);
        let effects = Arc::new(AtomicUsize::new(0));
        let mut receipts = Vec::new();
        for call_id in ["call", "other"] {
            let mut call = binding();
            call.tool_call_id = call_id.into();
            let (started, ready) = oneshot::channel();
            let counter = effects.clone();
            let output = runtime
                .submit(call, Duration::ZERO, move |cancel| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async move {
                        started.send(()).unwrap();
                        while !cancel.load(Ordering::Acquire) {
                            tokio::task::yield_now().await;
                        }
                        (JobStatus::Unknown, result())
                    }
                })
                .await
                .unwrap();
            ready.await.unwrap();
            let Submission::Accepted(receipt) = output else {
                panic!("expected receipt");
            };
            receipts.push(receipt);
        }
        assert_eq!(effects.load(Ordering::SeqCst), 2);
        for receipt in &receipts {
            assert!(runtime
                .submit(receipt.binding.clone(), Duration::ZERO, |_| async {
                    panic!("pending duplicate must never run");
                })
                .await
                .is_err());
        }
        runtime.shutdown().await;
        for receipt in &receipts {
            assert_eq!(
                runtime.get("chat", &receipt.job_id).unwrap().status,
                JobStatus::Unknown
            );
        }
        assert!(runtime
            .submit(binding(), Duration::ZERO, |_| async {
                panic!("closed runtime must not run");
            })
            .await
            .is_err());
        let mut fresh = binding();
        fresh.tool_call_id = "fresh-after-shutdown".into();
        assert!(runtime
            .submit(fresh, Duration::ZERO, |_| async {
                panic!("closed runtime must not run");
            })
            .await
            .is_err());
        assert_eq!(effects.load(Ordering::SeqCst), 2);
        let restarted = JobRuntime::new(1, 65536);
        for receipt in &receipts {
            assert!(restarted.get("chat", &receipt.job_id).is_none());
        }
        restarted.shutdown().await;
    }

    #[tokio::test]
    async fn admission_accepts_over_256_pending_jobs_and_lag_recovers_from_records() {
        const JOBS: usize = 300;
        let runtime = JobRuntime::new(4, 65536);
        let mut events = runtime.subscribe();
        let effects = Arc::new(AtomicUsize::new(0));
        let mut releases = Vec::with_capacity(JOBS);
        let mut receipts = Vec::with_capacity(JOBS);
        for index in 0..JOBS {
            let mut call = binding();
            call.tool_call_id = format!("pending-{index}");
            let (started, ready) = oneshot::channel();
            let (release, released) = oneshot::channel::<()>();
            let counter = effects.clone();
            let receipt = runtime
                .submit_background(call, move |_| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async move {
                        started.send(()).unwrap();
                        released.await.unwrap();
                        (
                            JobStatus::Succeeded,
                            JobResult {
                                had_corrections: false,
                                messages: vec![ChatMessage::new(
                                    "tool".into(),
                                    format!("result-{index}"),
                                )],
                                context_files: vec![],
                            },
                        )
                    }
                })
                .await
                .unwrap();
            ready.await.unwrap();
            releases.push(release);
            receipts.push(receipt);
        }
        assert_eq!(effects.load(Ordering::SeqCst), JOBS);
        let ids = receipts
            .iter()
            .map(|receipt| receipt.job_id.clone())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(), JOBS);
        {
            let state = runtime.state.lock().unwrap();
            assert_eq!(state.records.len(), JOBS);
            assert!(state
                .records
                .values()
                .all(|record| !record.consumed && !record.status.terminal()));
        }
        assert!(runtime.background_terminals().is_empty());
        for receipt in [&receipts[0], &receipts[JOBS - 1]] {
            assert!(runtime
                .submit_background(receipt.binding.clone(), |_| async {
                    panic!("pending duplicate must never run")
                })
                .await
                .is_err());
        }
        let mut extra = binding();
        extra.tool_call_id = format!("pending-{JOBS}");
        let extra = runtime
            .submit_background(extra, |_| async { (JobStatus::Succeeded, result()) })
            .await
            .unwrap();
        let extra = runtime.wait_terminal("chat", &extra.job_id).await.unwrap();
        runtime
            .ack_delivered("chat", &extra.receipt.job_id, extra.revision)
            .await
            .unwrap();
        for release in releases {
            release.send(()).unwrap();
        }
        for receipt in &receipts {
            let terminal = runtime
                .wait_terminal("chat", &receipt.job_id)
                .await
                .unwrap();
            assert_eq!(terminal.status, JobStatus::Succeeded);
        }
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        let notices = runtime.background_terminals();
        assert_eq!(notices.len(), JOBS);
        assert_eq!(
            notices
                .iter()
                .map(|notice| notice.receipt.job_id.clone())
                .collect::<std::collections::HashSet<_>>(),
            ids
        );
        for notice in &notices {
            let index = notice
                .receipt
                .binding
                .tool_call_id
                .strip_prefix("pending-")
                .unwrap();
            assert_eq!(
                notice.receipt.job_id,
                receipts[index.parse::<usize>().unwrap()].job_id
            );
            assert_eq!(
                notice.result.as_ref().unwrap().messages[0]
                    .content
                    .content_text_only(),
                format!("result-{index}")
            );
            runtime
                .ack_delivered("chat", &notice.receipt.job_id, notice.revision)
                .await
                .unwrap();
        }
        assert!(runtime.background_terminals().is_empty());
        assert_eq!(effects.load(Ordering::SeqCst), JOBS);
        assert_eq!(runtime.state.lock().unwrap().records.len(), JOBS + 1);
        runtime.shutdown().await;
    }

    fn sized(call: &str, bytes: usize) -> (JobBinding, JobResult) {
        let mut call_binding = binding();
        call_binding.tool_call_id = call.into();
        let result = JobResult {
            had_corrections: false,
            messages: vec![ChatMessage::new("tool".into(), "x".repeat(bytes))],
            context_files: vec![],
        };
        (call_binding, result)
    }

    async fn finish_background(runtime: &Arc<JobRuntime>, call: &str, bytes: usize) -> JobSnapshot {
        let (call, result) = sized(call, bytes);
        let receipt = runtime
            .submit_background(call, move |_| async move { (JobStatus::Succeeded, result) })
            .await
            .unwrap();
        runtime
            .wait_terminal("chat", &receipt.job_id)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn retention_releases_consumed_payloads_before_undelivered_ones() {
        let runtime = JobRuntime::with_limits(
            "/project".into(),
            64,
            3000,
            TERMINAL_RECORD_CAP,
            UNDELIVERED_RECORD_CAP,
        );
        let consumed = finish_background(&runtime, "consumed", 1000).await;
        runtime
            .ack_delivered("chat", &consumed.receipt.job_id, consumed.revision)
            .await
            .unwrap();
        let older = finish_background(&runtime, "older-undelivered", 1000).await;
        let newer = finish_background(&runtime, "newer-undelivered", 1000).await;
        assert!(
            runtime
                .get("chat", &consumed.receipt.job_id)
                .unwrap()
                .result_released
        );
        assert!(runtime
            .get("chat", &older.receipt.job_id)
            .unwrap()
            .result
            .is_some());
        assert!(runtime
            .get("chat", &newer.receipt.job_id)
            .unwrap()
            .result
            .is_some());
        let latest = finish_background(&runtime, "latest-undelivered", 1000).await;
        let older = runtime.get("chat", &older.receipt.job_id).unwrap();
        assert!(older.result.is_none() && older.result_released);
        assert_eq!(
            older.result_unavailable_reason.as_deref(),
            Some(RESULT_NOT_KEPT)
        );
        assert!(runtime
            .get("chat", &newer.receipt.job_id)
            .unwrap()
            .result
            .is_some());
        assert!(runtime
            .get("chat", &latest.receipt.job_id)
            .unwrap()
            .result
            .is_some());
        assert!(runtime.state.lock().unwrap().retained_bytes <= 3000);
        let refs = runtime
            .background_terminal_refs()
            .into_iter()
            .map(|job| job.receipt.job_id)
            .collect::<std::collections::HashSet<_>>();
        assert!(refs.contains(&older.receipt.job_id));
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn retention_never_releases_an_inline_result_before_it_is_returned() {
        let runtime = JobRuntime::with_limits(
            "/project".into(),
            8,
            10,
            TERMINAL_RECORD_CAP,
            UNDELIVERED_RECORD_CAP,
        );
        let (call, result) = sized("big-inline", 1000);
        let Submission::Inline(output) = runtime
            .submit(call, Duration::from_secs(60), move |_| async move {
                (JobStatus::Succeeded, result)
            })
            .await
            .unwrap()
        else {
            panic!("expected inline result");
        };
        assert_eq!(output.messages[0].content.content_text_only().len(), 1000);
        assert_eq!(runtime.state.lock().unwrap().retained_bytes, 0);
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn record_cap_evicts_only_consumed_records_and_undelivered_have_their_own_cap() {
        let runtime = JobRuntime::with_limits("/project".into(), 64, usize::MAX, 3, 4);
        let first = finish_background(&runtime, "first", 1).await;
        let second = finish_background(&runtime, "second", 1).await;
        assert!(runtime
            .background_terminal_refs_for_chat("other")
            .is_empty());
        assert!(runtime
            .background_terminal_ref("other", &first.receipt.job_id)
            .is_none());
        assert_eq!(runtime.background_terminal_refs_for_chat("chat").len(), 2);
        runtime
            .ack_delivered("chat", &second.receipt.job_id, second.revision)
            .await
            .unwrap();
        assert!(runtime.get("chat", &second.receipt.job_id).is_some());
        assert!(runtime
            .background_terminal_ref("chat", &second.receipt.job_id)
            .is_none());
        assert_eq!(runtime.background_terminal_refs_for_chat("chat").len(), 1);
        let third = finish_background(&runtime, "third", 1).await;
        runtime
            .ack_delivered("chat", &third.receipt.job_id, third.revision)
            .await
            .unwrap();
        let fourth = finish_background(&runtime, "fourth", 1).await;
        assert!(runtime.get("chat", &second.receipt.job_id).is_none());
        assert!(runtime.get("chat", &third.receipt.job_id).is_some());
        assert!(runtime.get("chat", &first.receipt.job_id).is_some());
        let fifth = finish_background(&runtime, "fifth", 1).await;
        assert!(runtime.get("chat", &third.receipt.job_id).is_none());
        let sixth = finish_background(&runtime, "sixth", 1).await;
        assert!(
            runtime.knows("chat", &first.receipt.job_id),
            "the ordinary cap must never evict an undelivered record"
        );
        assert_eq!(runtime.state.lock().unwrap().records.len(), 4);
        let seventh = finish_background(&runtime, "seventh", 1).await;
        assert!(!runtime.knows("chat", &first.receipt.job_id));
        assert!(runtime
            .background_terminal_ref("chat", &first.receipt.job_id)
            .is_none());
        assert_eq!(runtime.background_terminal_refs_for_chat("chat").len(), 4);
        for kept in [&fourth, &fifth, &sixth, &seventh] {
            assert!(runtime.get("chat", &kept.receipt.job_id).is_some());
        }
        assert_eq!(runtime.state.lock().unwrap().records.len(), 4);
        assert_eq!(runtime.state.lock().unwrap().invocation_ids.len(), 7);
        assert!(runtime
            .submit_background(first.receipt.binding.clone(), |_| async {
                panic!("an evicted record must not make its invocation replayable")
            })
            .await
            .is_err());
        runtime.shutdown().await;
    }

    #[test]
    fn retention_size_is_the_serialized_size_without_a_copy() {
        let (_, result) = sized("measured", 1234);
        assert_eq!(
            serialized_size(&result),
            serde_json::to_vec(&result).unwrap().len()
        );
        assert!(serialized_size(&result) > 1234);
    }

    #[tokio::test]
    async fn knows_checks_existence_and_chat_without_a_payload() {
        let runtime = JobRuntime::with_limits(
            "/project".into(),
            8,
            usize::MAX,
            TERMINAL_RECORD_CAP,
            UNDELIVERED_RECORD_CAP,
        );
        let done = finish_background(&runtime, "known", 10).await;
        assert!(runtime.knows("chat", &done.receipt.job_id));
        assert!(!runtime.knows("other-chat", &done.receipt.job_id));
        assert!(!runtime.knows("chat", "missing"));
        runtime.shutdown().await;
    }
}

#[cfg(test)]
mod python_scope_tests {
    use super::*;
    #[tokio::test]
    async fn python_scope_is_augmented_with_chat_scope() {
        let runtime = JobRuntime::new(16, 1024 * 1024);
        let receipt = runtime
            .submit_background(
                JobBinding {
                    scoped_authorization: None,
                    chat_id: "python-chat".into(),
                    tool_call_id: "python-call".into(),
                    tool_name: "python".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                    scope_keys: vec![super::super::ScopeKey::PythonRun {
                        chat_id: "python-chat".into(),
                        tool_call_id: "python-call".into(),
                    }],
                },
                |_| async {
                    (
                        JobStatus::Succeeded,
                        JobResult {
                            had_corrections: false,
                            messages: vec![],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        assert_eq!(receipt.binding.scope_keys.len(), 2);
        assert!(matches!(
            receipt.binding.scope_keys[0],
            super::super::ScopeKey::PythonRun { .. }
        ));
        runtime
            .wait_terminal("python-chat", &receipt.job_id)
            .await
            .unwrap();
    }
}
