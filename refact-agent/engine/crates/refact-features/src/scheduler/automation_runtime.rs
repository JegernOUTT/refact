use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};

use refact_scheduler_core::automation::{
    legacy_job_digest, AutomationJournal, ProjectAutomationLease, RunClaim, RunStatus,
};
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::files_correction::get_active_project_path;
use crate::global_context::SharedGlobalContext;

use super::types::Job;

pub(crate) struct ExecutionOwner {
    pub capacity: Arc<Semaphore>,
    durable: Option<(AutomationJournal, Arc<ProjectAutomationLease>)>,
    active_jobs: Mutex<HashMap<String, ()>>,
    pub delivery_lock: tokio::sync::Mutex<()>,
}

pub(crate) struct Admission {
    owner: Arc<ExecutionOwner>,
    job_id: String,
    pub claim: Option<RunClaim>,
    _permit: OwnedSemaphorePermit,
    started: AtomicBool,
    completed: AtomicBool,
}

impl Drop for Admission {
    fn drop(&mut self) {
        if self.started.load(Ordering::Relaxed) && !self.completed.load(Ordering::Relaxed) {
            if let (Some((journal, _)), Some(claim)) = (&self.owner.durable, &self.claim) {
                let _ = journal.finish_run(
                    claim,
                    RunStatus::Unknown,
                    None,
                    Some("execution interrupted after effect start"),
                );
            }
        }
        if let Ok(mut active) = self.owner.active_jobs.lock() {
            active.remove(&self.job_id);
        }
    }
}

impl ExecutionOwner {
    pub async fn retry_deliveries(&self, gcx: &SharedGlobalContext) {
        let Ok(_guard) = self.delivery_lock.try_lock() else {
            return;
        };
        let Some((journal, _lease)) = &self.durable else {
            return;
        };
        let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let pending =
            match journal.pending_deliveries_for_targets(&["legacy_cron".to_string()], 256, now) {
                Ok(pending) => pending,
                Err(error) => {
                    tracing::warn!("scheduler delivery recovery unavailable: {error}");
                    return;
                }
            };
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        for delivery in pending.into_iter().filter(|d| d.target == "legacy_cron") {
            let result = async {
                let id = delivery.data["job_id"]
                    .as_str()
                    .ok_or("missing delivery job")?;
                let jobs = journal.load_legacy_jobs()?;
                let snapshot: Job = serde_json::from_value(delivery.data["job"].clone())
                    .map_err(|e| e.to_string())?;
                let mut job = jobs.into_iter().find(|j| j.id == id).unwrap_or(snapshot);
                if delivery.data["config_digest"].as_str()
                    != Some(legacy_job_digest(&job)?.as_str())
                {
                    return Err("delivery configuration changed; needs review".to_string());
                }
                job.last_status = delivery.data["status"].as_str().map(str::to_string);
                job.last_fired_at_ms = delivery.data["fired_at_ms"].as_u64();
                super::delivery::deliver(
                    &app,
                    &job,
                    delivery.data["output"].as_str().unwrap_or_default(),
                )
                .await
            }
            .await;
            match result {
                Ok(()) => {
                    let _ = journal.acknowledge_delivery(delivery.event_seq, &delivery.target);
                }
                Err(error) => {
                    let _ = journal.retry_delivery(
                        delivery.event_seq,
                        &delivery.target,
                        now.saturating_add(60_000),
                        &error,
                    );
                }
            }
        }
    }

    /// A successful agent run records queue acceptance, not LLM completion.
    /// A retry of that exact occurrence is accepted without sending it again.
    pub fn agent_enqueue_accepted(&self, job: &Job, occurrence: &str) -> Result<bool, String> {
        if job.command_spec().is_some() {
            return Ok(false);
        }
        match &self.durable {
            Some((journal, lease)) => journal.is_run_succeeded(
                &job.id,
                occurrence,
                &legacy_job_digest(job)?,
                lease.epoch(),
            ),
            None => Ok(false),
        }
    }

    pub fn admit(self: &Arc<Self>, job: &Job, occurrence: &str) -> Result<Admission, String> {
        let permit = self
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| "scheduler at capacity".to_string())?;
        let mut active = self
            .active_jobs
            .lock()
            .map_err(|_| "scheduler admission poisoned")?;
        if active.contains_key(&job.id) {
            return Err("scheduled task already executing".into());
        }
        let claim = if let Some((journal, lease)) = &self.durable {
            if !job.durable {
                journal.put_session_job(job, lease.epoch())?;
            }
            let digest = legacy_job_digest(job)?;
            journal
                .claim_run_explicit(
                    &job.id,
                    occurrence,
                    &digest,
                    lease.epoch(),
                    false,
                    job.trigger_at_ms.is_some(),
                )?
                .ok_or_else(|| {
                    "scheduled occurrence already claimed or held for review".to_string()
                })?
                .into()
        } else {
            None
        };
        active.insert(job.id.clone(), ());
        Ok(Admission {
            owner: self.clone(),
            job_id: job.id.clone(),
            claim,
            _permit: permit,
            started: AtomicBool::new(false),
            completed: AtomicBool::new(false),
        })
    }
}

impl Admission {
    pub fn started(&self) -> Result<(), String> {
        if let (Some((journal, _)), Some(claim)) = (&self.owner.durable, &self.claim) {
            if !journal.mark_effect_started(claim)? {
                return Err("scheduled execution authorization changed before start".into());
            }
        }
        self.started.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// The chat queue explicitly refused this agent turn before inserting it.
    /// Never use this for command failures, cancellation, or an ambiguous error.
    pub fn rejected_agent_enqueue(&self) -> Result<(), String> {
        if let (Some((journal, _)), Some(claim)) = (&self.owner.durable, &self.claim) {
            if !journal.release_rejected_agent_enqueue(claim)? {
                return Err("scheduled execution owner changed before queue rejection".into());
            }
        }
        self.completed.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub fn finish(&self, success: bool, result: Option<&Value>) -> Result<(), String> {
        self.finish_status(
            if success {
                RunStatus::Succeeded
            } else {
                RunStatus::Failed
            },
            result,
        )
    }

    pub fn finish_status(&self, status: RunStatus, result: Option<&Value>) -> Result<(), String> {
        if let (Some((journal, _)), Some(claim)) = (&self.owner.durable, &self.claim) {
            if !journal.finish_run(claim, status, result, None)? {
                return Err("scheduled execution owner changed before completion".into());
            }
        }
        self.completed.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub fn delivered(&self, sequence: Option<i64>) -> Result<(), String> {
        if let (Some((journal, _)), Some(sequence)) = (&self.owner.durable, sequence) {
            journal.acknowledge_delivery(sequence, "legacy_cron")?;
        }
        Ok(())
    }

    pub fn complete_with_delivery(
        &self,
        status: RunStatus,
        payload: &Value,
    ) -> Result<Option<i64>, String> {
        match (&self.owner.durable, &self.claim) {
            (Some((journal, _)), Some(claim)) => {
                if !journal.complete_run_and_enqueue_delivery(
                    claim,
                    status,
                    Some(payload),
                    None,
                    Some((payload, "legacy_cron")),
                )? {
                    return Err("scheduled execution owner changed before completion".into());
                }
                self.completed.store(true, Ordering::Relaxed);
                let sequence = journal.run_delivery_id(claim)?;
                if sequence.is_none() {
                    return Err("committed delivery awaits recovery".into());
                }
                Ok(sequence)
            }
            _ => {
                self.completed.store(true, Ordering::Relaxed);
                Ok(None)
            }
        }
    }
}

/// A project's execution owner, or the start that opens its journal.
///
/// Owners are process-wide on purpose: an owner holds its project's automation lease, which is
/// one per process, so engines in one process share it and a published owner stays for the
/// process. A start is tied to the engines that ask for it: it commits (and then activates the
/// journal and publishes the owner) only while one of them is admitted, and it never outlives its
/// own task.
enum OwnerSlot {
    Ready(Arc<ExecutionOwner>),
    Starting(OwnerStart),
}

/// One start per project: a task of its own that opens the journal on the blocking pool, commits
/// while an engine that asked for it is admitted, and then publishes the owner whether or not
/// anyone still waits for it.
struct OwnerStart {
    id: u64,
    started: crate::owned::SharedOutcome<Arc<ExecutionOwner>>,
    /// The engines that asked for this owner while it started.
    engines: Vec<Engine>,
}

impl OwnerStart {
    /// Whether an engine that asked for this owner is admitted.
    fn wanted(&self) -> bool {
        self.engines.iter().any(Engine::admitted)
    }

    fn asked_by(&self, engine: &Engine) -> bool {
        self.engines.iter().any(|asked| asked.is(engine))
    }
}

/// An engine as the owner registry sees it.
#[derive(Clone)]
struct Engine {
    shutdown: Arc<AtomicBool>,
    admission: Arc<OwnerAdmission>,
}

/// An engine's owner admission, kept in a slot of its context: the engine's shutdown closes it when
/// it settles the engine's owner starts ([`settle_owner_starts`]). Read and changed only under the
/// registry lock.
#[derive(Default)]
struct OwnerAdmission {
    closed: AtomicBool,
}

impl Engine {
    fn of(gcx: &SharedGlobalContext) -> Self {
        Self {
            shutdown: gcx.shutdown_flag.clone(),
            admission: gcx.slots.get_or_default(),
        }
    }

    /// Whether this engine may get an owner, or start, join or commit an owner start: it is not
    /// shutting down, and its shutdown has not settled its starts. Asked only under the registry
    /// lock, which the engine's shutdown takes to settle its starts after raising its flag: an
    /// admission or a commit decided under that lock comes before that settle (which then waits
    /// for it) or after it (and is refused).
    fn admitted(&self) -> bool {
        !self.shutdown.load(Ordering::Acquire) && !self.admission.closed.load(Ordering::Relaxed)
    }

    fn is(&self, other: &Engine) -> bool {
        Arc::ptr_eq(&self.admission, &other.admission)
    }
}

const SHUTTING_DOWN: &str = "scheduler is shutting down";
const ABANDONED: &str = "every engine waiting for the scheduler owner shut down";

fn owners() -> &'static Mutex<HashMap<PathBuf, OwnerSlot>> {
    static OWNERS: OnceLock<Mutex<HashMap<PathBuf, OwnerSlot>>> = OnceLock::new();
    OWNERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The registry key of an engine without a project.
fn session_key(gcx: &SharedGlobalContext) -> PathBuf {
    PathBuf::from(format!("session:{:p}", Arc::as_ptr(gcx)))
}

/// The execution owner of the active project (or of this session without one). A project's
/// journal opens once, as a task of its own off the async workers: callers for the project join
/// that open, a cancelled caller leaves it to finish, and the registry is not locked meanwhile.
/// An engine that is shutting down gets no owner and starts nothing.
pub(crate) async fn execution_owner(
    gcx: &SharedGlobalContext,
) -> Result<Arc<ExecutionOwner>, String> {
    if gcx.shutdown_flag.load(Ordering::Acquire) {
        return Err(SHUTTING_DOWN.into());
    }
    let engine = Engine::of(gcx);
    let root = get_active_project_path(gcx.clone()).await;
    let key = match &root {
        Some(root) => {
            let root = root.clone();
            crate::owned::blocking(move || {
                std::fs::canonicalize(root)
                    .map_err(|e| format!("scheduler project unavailable: {e}"))
            })
            .await?
        }
        None => session_key(gcx),
    };
    #[cfg(test)]
    tests::admitting(&key).await;
    let max_runs = gcx.scheduler_config.max_concurrent_runs.max(1);
    let (started, start) = {
        let mut owners = owners()
            .lock()
            .map_err(|_| "scheduler owner registry poisoned")?;
        // Admission is decided here, under the lock the engine's shutdown takes to settle its
        // starts: a caller that passed the check above and then waited for its project while its
        // engine shut down gets nothing, in every branch; a caller admitted here is in that
        // settle's snapshot.
        if !engine.admitted() {
            return Err(SHUTTING_DOWN.into());
        }
        match owners.get_mut(&key) {
            Some(OwnerSlot::Ready(owner)) => return Ok(owner.clone()),
            Some(OwnerSlot::Starting(start)) => {
                if !start.asked_by(&engine) {
                    start.engines.push(engine);
                }
                (start.started.clone(), None)
            }
            // A session owner has no journal to open.
            None if root.is_none() => {
                let owner = ExecutionOwner::new(None, Arc::new(Semaphore::new(max_runs)));
                owners.insert(key, OwnerSlot::Ready(owner.clone()));
                return Ok(owner);
            }
            None => {
                static NEXT_START: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let id = NEXT_START.fetch_add(1, Ordering::Relaxed);
                let (place, started) = crate::owned::unspawned();
                owners.insert(
                    key.clone(),
                    OwnerSlot::Starting(OwnerStart {
                        id,
                        started: started.clone(),
                        engines: vec![engine],
                    }),
                );
                (started, Some((place, id)))
            }
        }
    };
    if let Some((place, id)) = start {
        // Spawned once the registry lock is released, with the guard that forgets the start
        // already in it: a start whose task never runs (dropped at once by this spawn, or later by
        // its runtime shutting down) leaves no entry behind either.
        let forget = ForgetStart {
            key,
            id,
        };
        place.spawn(open_and_publish(forget, max_runs));
    }
    crate::owned::wait(started).await
}

/// Engine shutdown settles the owner starts its engine asked for, after raising the engine's
/// flag: under the registry lock it closes the engine's admission and takes those starts, then
/// waits for them. A start committed by then has published its owner (or failed) when this returns;
/// one that was not commits only for another engine that is still admitted; and the engine gets no
/// owner and starts or joins nothing afterwards.
pub(crate) async fn settle_owner_starts(gcx: &SharedGlobalContext) {
    let engine = Engine::of(gcx);
    let starts: Vec<_> = {
        let owners = owners().lock().unwrap_or_else(|e| e.into_inner());
        engine.admission.closed.store(true, Ordering::Relaxed);
        owners
            .values()
            .filter_map(|slot| match slot {
                OwnerSlot::Starting(start) if start.asked_by(&engine) => {
                    Some(start.started.clone())
                }
                _ => None,
            })
            .collect()
    };
    #[cfg(test)]
    tests::settling(&engine, starts.len());
    for started in starts {
        let _ = started.await;
    }
}

/// The start `id` of `key` commits, before it activates the journal: from here it activates and
/// publishes the owner, whatever becomes of the engines that asked for it. It commits only while
/// one of them is admitted, decided under the registry lock: an engine's shutdown, settling its
/// starts under that lock, either finds the start committed (and waits for its owner) or has
/// closed the engine's admission before the start tries to commit. A start that cannot commit is
/// forgotten at once, so no caller joins it any more.
fn commit_start(key: &Path, id: u64) -> Result<(), String> {
    let mut owners = owners()
        .lock()
        .map_err(|_| "scheduler owner registry poisoned")?;
    let wanted = match owners.get(key) {
        Some(OwnerSlot::Starting(start)) if start.id == id => start.wanted(),
        _ => return Err(ABANDONED.into()),
    };
    if wanted {
        return Ok(());
    }
    owners.remove(key);
    Err(ABANDONED.into())
}

/// Forgets the start `id` of `key` when its task ends without publishing, however it ends (an
/// error, a panic, its runtime shutting down, even before the task first ran): it is made before
/// the start is spawned and moves into the start's task, so a start entry never outlives its task.
/// It takes the registry lock: it is never dropped under it.
struct ForgetStart {
    key: PathBuf,
    id: u64,
}

impl Drop for ForgetStart {
    fn drop(&mut self) {
        let mut owners = owners().lock().unwrap_or_else(|e| e.into_inner());
        if matches!(owners.get(&self.key), Some(OwnerSlot::Starting(start)) if start.id == self.id)
        {
            owners.remove(&self.key);
        }
    }
}

/// Opens the journal of `forget`'s project on the blocking pool, commits, then activates the
/// journal and publishes the project's execution owner. A start that cannot commit, or fails, is
/// forgotten.
async fn open_and_publish(
    forget: ForgetStart,
    max_runs: usize,
) -> Result<Arc<ExecutionOwner>, String> {
    let (journal, lease) = crate::owned::blocking({
        let (key, id) = (forget.key.clone(), forget.id);
        move || {
            let lease = ProjectAutomationLease::acquire(&key)?;
            #[cfg(test)]
            tests::reached(tests::Point::OpeningJournal, &key);
            let journal = AutomationJournal::open(&key)?;
            // Activation and recovery change the journal: only once the start committed.
            commit_start(&key, id)?;
            #[cfg(test)]
            tests::reached(tests::Point::Committed, &key);
            journal.activate_owner(&lease)?;
            journal.recover_inflight(lease.epoch())?;
            Ok((journal, lease))
        }
    })
    .await?;
    let mut owners = owners()
        .lock()
        .map_err(|_| "scheduler owner registry poisoned")?;
    // Committed, the start publishes whatever became of the engines since; only its own guard
    // forgets a committed start, so its entry is still there.
    let published = match owners.get(&forget.key) {
        Some(OwnerSlot::Starting(start)) if start.id == forget.id => {
            let capacity = lease.capacity("execution", max_runs);
            let owner = ExecutionOwner::new(Some((journal, lease)), capacity);
            owners.insert(forget.key.clone(), OwnerSlot::Ready(owner.clone()));
            Ok(owner)
        }
        _ => Err(ABANDONED.into()),
    };
    // `forget` takes the registry lock when it drops, after this.
    drop(owners);
    published
}

impl ExecutionOwner {
    fn new(
        durable: Option<(AutomationJournal, Arc<ProjectAutomationLease>)>,
        capacity: Arc<Semaphore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            durable,
            active_jobs: Mutex::new(HashMap::new()),
            delivery_lock: tokio::sync::Mutex::new(()),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::time::Duration;

    use super::*;

    /// A bound on every wait in these tests: a broken start fails them instead of hanging.
    const WATCHDOG: Duration = Duration::from_secs(120);

    /// The points an owner start passes on the blocking pool.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Point {
        /// The project's lease is held; the journal opens next.
        OpeningJournal,
        /// The start committed; the journal activates next.
        Committed,
    }

    type PointHook = Arc<dyn Fn(Point, &Path) + Send + Sync>;
    type SettleHook = Arc<dyn Fn(&Engine, usize) + Send + Sync>;
    /// The arrival and the release of the first caller for a key held at admission.
    type AdmissionHold = (
        PathBuf,
        Arc<
            Mutex<
                Option<(
                    tokio::sync::oneshot::Sender<()>,
                    tokio::sync::oneshot::Receiver<()>,
                )>,
            >,
        >,
    );

    static POINT_HOOKS: Mutex<Vec<(u64, PointHook)>> = Mutex::new(Vec::new());
    static SETTLE_HOOKS: Mutex<Vec<(u64, SettleHook)>> = Mutex::new(Vec::new());
    static ADMISSION_HOLDS: Mutex<Vec<(u64, AdmissionHold)>> = Mutex::new(Vec::new());

    /// An installed test hook, removed from its list when this drops.
    struct Installed<T: 'static> {
        id: u64,
        list: &'static Mutex<Vec<(u64, T)>>,
    }

    impl<T: 'static> Drop for Installed<T> {
        fn drop(&mut self) {
            self.list
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(id, _)| *id != self.id);
        }
    }

    fn install<T: 'static>(list: &'static Mutex<Vec<(u64, T)>>, hook: T) -> Installed<T> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        list.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, hook));
        Installed {
            id,
            list,
        }
    }

    fn installed<T: Clone>(list: &Mutex<Vec<(u64, T)>>) -> Vec<T> {
        list.lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, hook)| hook.clone())
            .collect()
    }

    pub(super) fn reached(point: Point, root: &Path) {
        for hook in installed(&POINT_HOOKS) {
            hook(point, root);
        }
    }

    pub(super) fn settling(engine: &Engine, starts: usize) {
        for hook in installed(&SETTLE_HOOKS) {
            hook(engine, starts);
        }
    }

    /// A caller for `key` about to take the registry lock, its project resolved: the first one a
    /// test holds there announces itself and waits until the test releases it.
    pub(super) async fn admitting(key: &Path) {
        let held = installed(&ADMISSION_HOLDS)
            .into_iter()
            .filter(|(project, _)| project == key)
            .find_map(|(_, hold)| hold.lock().unwrap().take());
        if let Some((arrived, release)) = held {
            let _ = arrived.send(());
            let _ = tokio::time::timeout(WATCHDOG, release).await;
        }
    }

    /// Lets a held start go on.
    struct Release(std::sync::mpsc::Sender<()>);

    impl Release {
        fn release(self) {
            let _ = self.0.send(());
        }
    }

    /// The owner starts of one project at one point: counted, and the first one held there until
    /// the test releases it (unless they are only counted).
    struct Held {
        count: Arc<AtomicUsize>,
        /// Whether the held start was released (rather than given up by the watchdog).
        released_in_time: Arc<Mutex<Option<bool>>>,
        arrived: Option<tokio::sync::oneshot::Receiver<()>>,
        release: Option<Release>,
        _hook: Installed<PointHook>,
    }

    impl Held {
        /// Holds the first start of `root` that reaches `point`.
        fn at(point: Point, root: &Path) -> Self {
            Self::new(point, root, true)
        }

        /// Counts the starts of `root` that reach `point`.
        fn counting(point: Point, root: &Path) -> Self {
            Self::new(point, root, false)
        }

        fn new(point: Point, root: &Path, hold: bool) -> Self {
            let count = Arc::new(AtomicUsize::new(0));
            let released_in_time = Arc::new(Mutex::new(None));
            let (entered, arrived) = tokio::sync::oneshot::channel::<()>();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let hook: PointHook = Arc::new({
                let (root, count, released_in_time) =
                    (root.to_path_buf(), count.clone(), released_in_time.clone());
                let entered = Mutex::new(hold.then_some(entered));
                let released = Mutex::new(released);
                move |at: Point, project: &Path| {
                    if at != point || project != root {
                        return;
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                    if let Some(entered) = entered.lock().unwrap().take() {
                        let _ = entered.send(());
                        let outcome = released.lock().unwrap().recv_timeout(WATCHDOG);
                        *released_in_time.lock().unwrap() = Some(outcome.is_ok());
                    }
                }
            });
            Self {
                count,
                released_in_time,
                arrived: Some(arrived),
                release: Some(Release(release)),
                _hook: install(&POINT_HOOKS, hook),
            }
        }

        /// Waits until the first start is held.
        async fn held(&mut self) {
            tokio::time::timeout(WATCHDOG, self.arrived.take().unwrap())
                .await
                .expect("watchdog: no owner start reached the held point")
                .unwrap();
        }

        /// The release of the held start, for whatever is to let it go on.
        fn releaser(&mut self) -> Release {
            self.release.take().unwrap()
        }

        fn release(&mut self) {
            self.releaser().release();
        }

        fn count(&self) -> usize {
            self.count.load(Ordering::SeqCst)
        }
    }

    /// The first caller for a key that reaches admission, held there until the test releases it.
    struct HeldAdmission {
        arrived: Option<tokio::sync::oneshot::Receiver<()>>,
        release: Option<tokio::sync::oneshot::Sender<()>>,
        _hook: Installed<AdmissionHold>,
    }

    impl HeldAdmission {
        fn of(key: &Path) -> Self {
            let (entered, arrived) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let hold = Arc::new(Mutex::new(Some((entered, released))));
            Self {
                arrived: Some(arrived),
                release: Some(release),
                _hook: install(&ADMISSION_HOLDS, (key.to_path_buf(), hold)),
            }
        }

        /// Waits until the caller is held: it passed the shutdown check and resolved its project.
        async fn held(&mut self) {
            tokio::time::timeout(WATCHDOG, self.arrived.take().unwrap())
                .await
                .expect("watchdog: no caller reached admission")
                .unwrap();
        }

        fn release(&mut self) {
            let _ = self.release.take().unwrap().send(());
        }
    }

    /// Settles `gcx`'s owner starts (its shutdown's settle) while its one start is held: polled
    /// once, the settle must have taken that start and wait for it, since the held start cannot
    /// end (a settle that does not wait returns right away). Then lets the start go on and waits
    /// for the settle to return.
    async fn settle_while_held(gcx: &SharedGlobalContext, held: Release) {
        let took = Arc::new(Mutex::new(None));
        let engine = Engine::of(gcx);
        let _hook = install(
            &SETTLE_HOOKS,
            Arc::new({
                let took = took.clone();
                move |settling: &Engine, starts: usize| {
                    if settling.is(&engine) {
                        *took.lock().unwrap() = Some(starts);
                    }
                }
            }) as SettleHook,
        );
        let mut settle = Box::pin(settle_owner_starts(gcx));
        assert!(
            futures::poll!(settle.as_mut()).is_pending(),
            "the shutdown's settle returned while its engine's start was in flight"
        );
        assert_eq!(
            *took.lock().unwrap(),
            Some(1),
            "the shutdown's settle did not take its engine's start"
        );
        held.release();
        tokio::time::timeout(WATCHDOG, settle)
            .await
            .expect("watchdog: the shutdown's settle never returned");
    }

    async fn project_gcx(project: &Path) -> SharedGlobalContext {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.to_path_buf()];
        gcx
    }

    fn owner_of(
        gcx: &SharedGlobalContext,
    ) -> tokio::task::JoinHandle<Result<Arc<ExecutionOwner>, String>> {
        let gcx = gcx.clone();
        tokio::spawn(async move { execution_owner(&gcx).await })
    }

    async fn joined<T>(task: tokio::task::JoinHandle<T>) -> Result<T, tokio::task::JoinError> {
        tokio::time::timeout(WATCHDOG, task)
            .await
            .expect("watchdog: the task never finished")
    }

    /// The published owner of `root`, if any.
    fn ready(root: &Path) -> Option<Arc<ExecutionOwner>> {
        match owners().lock().unwrap().get(root) {
            Some(OwnerSlot::Ready(owner)) => Some(owner.clone()),
            _ => None,
        }
    }

    fn starting(key: &Path) -> bool {
        matches!(
            owners().lock().unwrap().get(key),
            Some(OwnerSlot::Starting(_))
        )
    }

    /// Whether the registry has neither an owner nor a start for `key`.
    fn vacant(key: &Path) -> bool {
        owners().lock().unwrap().get(key).is_none()
    }

    /// A project's execution owner opens its journal (SQLite and its fsync) once, on the
    /// blocking pool and under no registry lock: while that open is held, this single-threaded
    /// runtime keeps running and another project's owner opens. Its only caller cancelled, the
    /// start publishes the owner by itself, and a retry gets that owner.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn an_owner_opens_once_off_the_worker_and_publishes_by_itself() {
        let held = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let held_root = std::fs::canonicalize(held.path()).unwrap();
        let held_gcx = project_gcx(held.path()).await;
        let other_gcx = project_gcx(other.path()).await;
        let mut opens = Held::at(Point::OpeningJournal, &held_root);
        let first = owner_of(&held_gcx);
        opens.held().await;
        first.abort();
        assert!(matches!(joined(first).await, Err(error) if error.is_cancelled()));
        let other_owner = tokio::time::timeout(WATCHDOG, execution_owner(&other_gcx))
            .await
            .expect("watchdog: another project's owner waited for the held open")
            .unwrap();
        // Nobody waits for the held start any more: released, it publishes by itself.
        opens.release();
        let published = tokio::time::timeout(WATCHDOG, async {
            loop {
                if let Some(owner) = ready(&held_root) {
                    return owner;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("watchdog: the start never published its owner without a waiter");
        assert_eq!(
            *opens.released_in_time.lock().unwrap(),
            Some(true),
            "the journal open blocked the async worker"
        );
        assert_eq!(
            opens.count(),
            1,
            "the project's journal opened more than once"
        );
        let again = tokio::time::timeout(WATCHDOG, execution_owner(&held_gcx))
            .await
            .expect("watchdog: the retry never got the owner")
            .unwrap();
        assert!(Arc::ptr_eq(&published, &again));
        assert!(!Arc::ptr_eq(&published, &other_owner));
        assert_eq!(opens.count(), 1);
    }

    /// A start whose runtime shuts down in the middle leaves no entry behind: a fresh runtime and
    /// engine for the same project start an owner of their own instead of waiting for a start
    /// that no longer runs.
    #[cfg(unix)]
    #[test]
    fn a_start_cut_short_by_its_runtime_leaves_nothing_behind() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let mut opens = Held::at(Point::OpeningJournal, &root);
        let first = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        first.block_on(async {
            let gcx = project_gcx(project.path()).await;
            let _caller = owner_of(&gcx);
            opens.held().await;
        });
        // The runtime goes away with the start in it; its open is still held on the blocking pool.
        first.shutdown_background();
        assert!(vacant(&root), "a start entry outlived its task");
        opens.release();
        // Released, the start's blocking open goes on without its runtime until it gives the
        // project's lease up. A fresh engine's start overlapping that could meet the lease in the
        // middle of its drop (its last reference gone, its file lock not yet released) and fail to
        // take it, which is not what this test is about: wait until the lease is released.
        let lingering = std::time::Instant::now();
        loop {
            match ProjectAutomationLease::acquire_exclusive(&root) {
                Ok(probe) => break drop(probe),
                Err(_) if lingering.elapsed() < WATCHDOG => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(error) => {
                    panic!("watchdog: the cut-short start never released the lease: {error}")
                }
            }
        }
        let second = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        second.block_on(async {
            let gcx = project_gcx(project.path()).await;
            tokio::time::timeout(WATCHDOG, execution_owner(&gcx))
                .await
                .expect("watchdog: the fresh engine's owner never started")
                .expect("a fresh engine could not start the project's owner");
        });
        assert_eq!(opens.count(), 2);
    }

    /// A start whose task never runs (its runtime shut down before polling it) leaves no entry
    /// behind either: its guard is in the task from the spawn on, so dropping the unpolled task
    /// forgets the start, and a later engine starts the owner instead of joining a start that
    /// never ran.
    #[cfg(unix)]
    #[test]
    fn a_start_dropped_before_its_first_poll_leaves_nothing_behind() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let opens = Held::counting(Point::OpeningJournal, &root);
        let first = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        first.block_on(async {
            let gcx = project_gcx(project.path()).await;
            let mut caller = Box::pin(execution_owner(&gcx));
            // Polled by hand until it registered (and spawned) its start; this future then ends
            // within the same poll, so the runtime never polls the start's task.
            tokio::time::timeout(WATCHDOG, async {
                loop {
                    assert!(futures::poll!(caller.as_mut()).is_pending());
                    if starting(&root) {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("watchdog: the caller never registered its start");
        });
        assert!(
            starting(&root),
            "the unpolled start is registered until its task goes"
        );
        drop(first);
        assert!(vacant(&root), "a start that never ran outlived its task");
        assert_eq!(opens.count(), 0, "the dropped start ran");
        let second = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        second.block_on(async {
            let gcx = project_gcx(project.path()).await;
            tokio::time::timeout(WATCHDOG, execution_owner(&gcx))
                .await
                .expect("watchdog: the later engine's owner never started")
                .expect("a later engine could not start the project's owner");
        });
        assert_eq!(opens.count(), 1);
    }

    /// An engine that shuts down while its owner start opens the journal, before the start
    /// commits, settles that start, which then commits nothing: no journal activated, no owner
    /// published for an engine that is gone, and the settle returns only once the start ended.
    /// The engine gets no owner afterwards; a new engine opens its own.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn an_engine_shut_down_before_its_start_committed_starts_nothing() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let gcx = project_gcx(project.path()).await;
        let mut opens = Held::at(Point::OpeningJournal, &root);
        let commits = Held::counting(Point::Committed, &root);
        let caller = owner_of(&gcx);
        opens.held().await;
        // Engine shutdown: the flag goes up, the scheduler task is aborted, the shutdown hook
        // settles the start, which goes on only once the settle waits for it.
        gcx.request_shutdown();
        caller.abort();
        let _ = joined(caller).await;
        settle_while_held(&gcx, opens.releaser()).await;
        assert!(
            vacant(&root),
            "the start outlived the shutdown that settled it, or published an owner"
        );
        assert_eq!(
            commits.count(),
            0,
            "the start committed for an engine that shut down"
        );
        assert_eq!(
            execution_owner(&gcx).await.err(),
            Some(SHUTTING_DOWN.to_string())
        );
        let fresh = project_gcx(project.path()).await;
        tokio::time::timeout(WATCHDOG, execution_owner(&fresh))
            .await
            .expect("watchdog: the new engine's owner never started")
            .expect("a new engine could not start the project's owner");
        assert_eq!(opens.count(), 2);
        assert_eq!(commits.count(), 1);
    }

    /// A start that committed before its engine's shutdown activates the journal and publishes the
    /// owner, and the shutdown's settle returns only once it did: the commit and the settle are
    /// ordered by the registry lock, so the flag going up after the commit changes nothing. The
    /// engine gets no owner afterwards.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_start_committed_before_its_engine_shut_down_publishes_before_the_settle_returns() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let gcx = project_gcx(project.path()).await;
        let mut committed = Held::at(Point::Committed, &root);
        let caller = owner_of(&gcx);
        committed.held().await;
        gcx.request_shutdown();
        settle_while_held(&gcx, committed.releaser()).await;
        let owner = ready(&root)
            .expect("the settle returned before the committed start published its owner");
        let got = joined(caller)
            .await
            .unwrap()
            .expect("the committed start failed");
        assert!(Arc::ptr_eq(&got, &owner));
        assert_eq!(
            execution_owner(&gcx).await.err(),
            Some(SHUTTING_DOWN.to_string())
        );
    }

    /// A caller that passed the shutdown check and was still resolving its project when its
    /// engine shut down and settled its starts is refused under the registry lock: nothing is
    /// registered after that settle, and no lease or journal opens for an engine that is gone.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_caller_admitted_after_its_engine_settled_starts_nothing() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let gcx = project_gcx(project.path()).await;
        let opens = Held::counting(Point::OpeningJournal, &root);
        let mut admitting = HeldAdmission::of(&root);
        let caller = owner_of(&gcx);
        admitting.held().await;
        gcx.request_shutdown();
        tokio::time::timeout(WATCHDOG, settle_owner_starts(&gcx))
            .await
            .expect("watchdog: the shutdown never settled");
        admitting.release();
        assert_eq!(
            joined(caller).await.unwrap().err(),
            Some(SHUTTING_DOWN.to_string())
        );
        assert!(
            vacant(&root),
            "a start was registered after its engine settled its starts"
        );
        assert_eq!(
            opens.count(),
            0,
            "the project's journal opened after its engine shut down"
        );
    }

    /// The same for an engine without a project: no session owner is published for an engine
    /// whose shutdown settled its starts.
    #[tokio::test(flavor = "current_thread")]
    async fn a_session_caller_admitted_after_its_engine_settled_gets_no_owner() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let key = session_key(&gcx);
        let mut admitting = HeldAdmission::of(&key);
        let caller = owner_of(&gcx);
        admitting.held().await;
        gcx.request_shutdown();
        tokio::time::timeout(WATCHDOG, settle_owner_starts(&gcx))
            .await
            .expect("watchdog: the shutdown never settled");
        admitting.release();
        assert_eq!(
            joined(caller).await.unwrap().err(),
            Some(SHUTTING_DOWN.to_string())
        );
        assert!(
            vacant(&key),
            "a session owner was published after its engine settled its starts"
        );
    }

    /// A test process keeps private automation runtime state under its temporary root (relocated
    /// from `refact-lsp`'s `home_isolation_tests`, whose guard runs it with an empty HOME:
    /// `relocated_tests::home_isolation`). Off Unix the private runtime fails closed instead
    /// (`scheduler::tests::non_unix_durable_project_store_fails_closed_without_private_runtime`).
    #[cfg(unix)]
    #[tokio::test]
    async fn automation_runtime_stays_under_the_test_process_root() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let project = crate::test_paths::tempdir();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().to_path_buf()];
        execution_owner(&gcx).await.unwrap();
        let journal = refact_scheduler_core::automation::journal_path(project.path()).unwrap();
        assert!(journal.is_file(), "{}", journal.display());
        // The runtime base is canonical; the process root is spelled as the temporary directory
        // is, which can be a symlink (macOS `/var` -> `/private/var`).
        let journal = dunce::canonicalize(&journal).unwrap();
        let root = dunce::canonicalize(refact_lsp::test_tmp::process_root()).unwrap();
        assert!(
            journal.starts_with(&root),
            "{} is outside {}",
            journal.display(),
            root.display()
        );
    }
}
