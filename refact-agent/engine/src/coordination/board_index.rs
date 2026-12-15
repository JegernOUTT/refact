use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::Mutex as AsyncMutex;
use crate::tasks::types::TaskBoard;
use super::board_rows::{BoardProvenance, rows_from_board};
use super::types::{Freshness, WorkRow};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardIndexFailure {
    Read,
    Parse,
    UnsafePath,
    RowLimit,
    ByteLimit,
    ProjectionLimit,
    Capacity,
    ReloadPending,
}

#[derive(Debug, serde::Serialize)]
pub struct BoardIndexHealth {
    pub coverage: &'static str,
    pub unavailable: bool,
    pub reason: Option<BoardIndexFailure>,
    pub retry: &'static str,
    pub retry_after_ms: Option<u64>,
}

impl BoardIndexHealth {
    pub(crate) fn reload_pending(&self) -> bool {
        self.reason == Some(BoardIndexFailure::ReloadPending)
    }

    pub(crate) fn degraded(&self) -> bool {
        self.unavailable || self.retry == "next_read"
    }
}

pub struct BoardIndexSnapshot {
    pub rows: Vec<WorkRow>,
    pub health: BoardIndexHealth,
}

#[derive(Default)]
pub struct WorkBoardIndex {
    projects: Mutex<BTreeMap<PathBuf, Arc<Project>>>,
}

#[derive(Default)]
struct Project {
    bootstrap_gate: Arc<AsyncMutex<()>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: BTreeMap<PathBuf, Entry>,
    epoch: u64,
    reload_generation: u64,
    full_reload_generation: u64,
    task_reloads: BTreeMap<String, u64>,
    task_fences: BTreeMap<String, u64>,
    // Weak receipts retain no cancelled writes; only accepted scans can flag absence.
    pending_writes: Vec<(String, Weak<AtomicBool>)>,
    membership_generation: u64,
    membership_pending: bool,
    members: std::collections::BTreeSet<String>,
    unavailable: bool,
    initialized: bool,
    bootstrapping: bool,
    attempted_limits: (usize, usize),
    failure: Option<super::board_bootstrap::BootstrapFailure>,
    retry_attempt: u32,
    retry_at: Option<std::time::Instant>,
    check_at: Option<std::time::Instant>,
}

pub(crate) struct InventoryWriteReceipt {
    generation: u64,
    absent: Arc<AtomicBool>,
}

struct Entry {
    epoch: u64,
    rows: Vec<WorkRow>,
    bytes: usize,
    failed: bool,
}

struct BootstrapGuard<'a> {
    project: &'a Project,
    committed: bool,
}

impl Drop for BootstrapGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let mut state = self.project.state.lock().unwrap_or_else(|e| e.into_inner());
            state.unavailable = true;
            state.initialized = false;
            state.bootstrapping = false;
        }
    }
}

impl WorkBoardIndex {
    fn project(&self, root: &Path) -> Option<Arc<Project>> {
        let mut projects = self.projects.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(project) = projects.get(root) {
            return Some(project.clone());
        }
        if projects.len() >= crate::file_activity::settings().max_work_views {
            return None;
        }
        let project = Arc::new(Project::default());
        projects.insert(root.into(), project.clone());
        Some(project)
    }

    fn existing_project(&self, root: &Path) -> Option<Arc<Project>> {
        self.projects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(root)
            .cloned()
    }

    pub(crate) fn revision(&self, root: &Path) -> (u64, u64) {
        self.existing_project(root).map_or((0, 0), |project| {
            let state = project.state.lock().unwrap_or_else(|e| e.into_inner());
            (state.epoch, state.reload_generation)
        })
    }

    pub(crate) async fn inventory_root_for_write(&self, task_dir: &Path) -> Option<PathBuf> {
        if let Some(root) = project_root(task_dir) {
            return Some(root.into());
        }
        let id = task_dir.file_name()?;
        let roots = self
            .projects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .filter(|root| task_dir.starts_with(root))
            .cloned()
            .collect::<Vec<_>>();
        for root in roots {
            let logical = root.join(".refact/tasks").join(id);
            if tokio::fs::canonicalize(logical)
                .await
                .is_ok_and(|path| dunce::simplified(&path) == task_dir)
            {
                return Some(root);
            }
        }
        None
    }

    #[cfg(test)]
    fn write_generation(&self, task_dir: &Path) -> Option<InventoryWriteReceipt> {
        self.write_receipt(project_root(task_dir)?, task_dir)
    }

    pub(crate) fn write_receipt(
        &self,
        root: &Path,
        task_dir: &Path,
    ) -> Option<InventoryWriteReceipt> {
        let project = self.existing_project(root)?;
        let task = task_key(task_dir)?;
        let cap = crate::file_activity::settings().max_work_history_rows;
        let mut state = project.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.pending_writes.len() >= cap {
            state
                .pending_writes
                .retain(|(_, token)| token.strong_count() != 0);
        }
        if state.pending_writes.len() >= cap {
            return None;
        }
        let absent = Arc::new(AtomicBool::new(false));
        state
            .pending_writes
            .push((task.into_owned(), Arc::downgrade(&absent)));
        Some(InventoryWriteReceipt {
            generation: state.reload_generation,
            absent,
        })
    }

    #[cfg(test)]
    fn publish_verified_write(
        &self,
        task_dir: &Path,
        board: &TaskBoard,
        provenance: &BoardProvenance,
        generation: Option<InventoryWriteReceipt>,
    ) {
        if let Some(root) = project_root(task_dir) {
            self.publish_verified_write_at(root, task_dir, board, provenance, generation);
        }
    }

    pub(crate) fn publish_verified_write_at(
        &self,
        root: &Path,
        task_dir: &Path,
        board: &TaskBoard,
        provenance: &BoardProvenance,
        generation: Option<InventoryWriteReceipt>,
    ) {
        if let Some(generation) = generation {
            self.publish_at_generation(root, task_dir, Some((board, provenance)), Some(generation));
        } else {
            // Let the first read load from disk, or invalidate a view that was
            // created while verification was in flight.
            self.mark_for_reload(root, Some(task_dir));
        }
    }

    pub fn publish(&self, task_dir: &Path, board: Option<(&TaskBoard, &BoardProvenance)>) {
        if let Some(root) = project_root(task_dir) {
            self.publish_at_generation(root, task_dir, board, None);
        }
    }

    fn publish_at_generation(
        &self,
        root: &Path,
        task_dir: &Path,
        board: Option<(&TaskBoard, &BoardProvenance)>,
        receipt: Option<InventoryWriteReceipt>,
    ) {
        let Some(project) = self.project(root) else {
            return;
        };
        let settings = crate::file_activity::settings();
        let rows = board
            .map(|(board, provenance)| {
                rows_from_board(
                    root,
                    task_dir.file_name()?.to_str()?,
                    board,
                    provenance,
                    &settings,
                )
            })
            .unwrap_or_else(|| Some(vec![]));
        let mut state = project.state.lock().unwrap_or_else(|e| e.into_inner());
        if receipt.is_some_and(|receipt| {
            receipt.absent.load(Ordering::Relaxed)
                || state.write_superseded(task_dir, receipt.generation)
        }) {
            state.evict_task(task_dir);
            state.mark_for_reload(Some(task_dir), &settings);
            super::catalog_cache::notify_source_change();
            return;
        }
        state.epoch = state.epoch.saturating_add(1);
        let epoch = state.epoch;
        if board.is_none() && state.initialized && !state.bootstrapping {
            state.entries.remove(task_dir);
            super::catalog_cache::notify_source_change();
            return;
        }
        state.insert(task_dir.to_path_buf(), rows, epoch, &settings);
        super::catalog_cache::notify_source_change();
    }

    pub fn mark_for_reload(&self, root: &Path, task_dir: Option<&Path>) {
        self.reload(root, task_dir, false);
    }

    pub fn mark_membership_for_reload(&self, root: &Path) {
        if let Some(project) = self.existing_project(root) {
            let mut state = project
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.reload_generation = state.reload_generation.wrapping_add(1);
            state.membership_generation = state.reload_generation;
            state.membership_pending = true;
        }
        super::catalog_cache::notify_source_change();
    }

    pub(crate) fn invalidate_task(&self, root: &Path, task_dir: &Path) {
        self.reload(root, Some(task_dir), true);
    }

    fn reload(&self, root: &Path, task_dir: Option<&Path>, evict: bool) {
        if let Some(project) = self.existing_project(root) {
            let settings = crate::file_activity::settings();
            let mut state = project
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(task_dir) = task_dir.filter(|_| evict) {
                state.evict_task(task_dir);
            }
            state.mark_for_reload(task_dir, &settings);
        }
        super::catalog_cache::notify_source_change();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn hold_bootstrap_gate(&self, root: &Path) -> tokio::sync::OwnedMutexGuard<()> {
        let project = self.project(root).unwrap();
        project.bootstrap_gate.clone().lock_owned().await
    }

    pub async fn rows(&self, root: &Path) -> (Vec<WorkRow>, bool) {
        let snapshot = self.snapshot(root).await;
        let degraded = snapshot.health.degraded();
        (snapshot.rows, degraded)
    }

    pub async fn snapshot(&self, root: &Path) -> BoardIndexSnapshot {
        let Some(project) = self.project(root) else {
            return BoardIndexSnapshot {
                rows: vec![],
                health: BoardIndexHealth {
                    coverage: "partial",
                    unavailable: true,
                    reason: Some(BoardIndexFailure::Capacity),
                    retry: "capacity_change",
                    retry_after_ms: None,
                },
            };
        };
        let _gate = project.bootstrap_gate.lock().await;
        let settings = crate::file_activity::settings();
        let limits = (
            settings.max_work_history_rows,
            settings.max_work_history_bytes,
        );
        let now = board_now();
        let source = {
            let state = project.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .failure
                .as_ref()
                .filter(|_| state.check_at.is_none_or(|at| now >= at))
                .map(|failure| (failure.source.clone(), failure.stamp.clone()))
        };
        let changed = match source {
            Some((path, stamp)) => {
                let changed = super::board_bootstrap::source_stamp(&path).await != stamp;
                project
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .check_at = Some(now + std::time::Duration::from_secs(1));
                changed
            }
            None => false,
        };
        let bootstrap = {
            let mut state = project.state.lock().unwrap_or_else(|e| e.into_inner());
            let retry = state.failure.as_ref().is_some_and(|failure| {
                changed
                    || (matches!(
                        failure.reason,
                        BoardIndexFailure::Read | BoardIndexFailure::Parse
                    ) && state.retry_at.is_some_and(|at| now >= at))
            });
            let needed = !state.initialized
                || !state.task_reloads.is_empty()
                || state.membership_pending
                || (state.is_unavailable() && state.attempted_limits != limits)
                || retry;
            state.bootstrapping = needed;
            if needed {
                let scoped = state.initialized && !state.is_unavailable() && !retry;
                let skip = scoped.then(|| {
                    state
                        .members
                        .iter()
                        .filter(|id| !state.task_reloads.contains_key(*id))
                        .cloned()
                        .collect()
                });
                state.unavailable = false;
                Some((
                    state.reload_generation,
                    state.full_reload_generation,
                    state.epoch,
                    skip,
                ))
            } else {
                None
            }
        };
        if let Some((generation, full_generation, epoch, skip)) = bootstrap {
            let mut guard = BootstrapGuard {
                project: &project,
                committed: false,
            };
            let (scan, failure) = super::board_bootstrap::scan(root, skip.as_ref()).await;
            #[cfg(any(test, feature = "test-support"))]
            let _ = AFTER_BOOTSTRAP_LOAD.try_with(|hook| hook());
            #[cfg(any(test, feature = "test-support"))]
            if let Ok((entered, resume)) = AFTER_BOOTSTRAP_LOAD_GATE.try_with(Clone::clone) {
                entered.notify_one();
                resume.notified().await;
            }
            let mut state = project.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.full_reload_generation == full_generation {
                state.commit_bootstrap(scan, failure, generation, epoch, skip.as_ref(), &settings);
                state.attempted_limits = limits;
            }
            state.bootstrapping = false;
            guard.committed = true;
        }
        let state = project.state.lock().unwrap_or_else(|e| e.into_inner());
        let settings = crate::file_activity::settings();
        let health = state.health(&settings, board_now());
        if health.unavailable {
            return BoardIndexSnapshot {
                rows: vec![],
                health,
            };
        }
        BoardIndexSnapshot {
            rows: state
                .entries
                .iter()
                .flat_map(|(path, entry)| {
                    let stale = state.membership_pending || state.task_reload_pending(path);
                    entry.rows.iter().cloned().map(move |mut row| {
                        if stale {
                            row.stale = true;
                            row.metadata.freshness = Freshness::Stale;
                        }
                        row
                    })
                })
                .collect(),
            health,
        }
    }
}

impl State {
    fn evict_task(&mut self, task_dir: &Path) {
        let id = task_key(task_dir);
        self.entries.retain(|path, _| task_key(path) != id);
    }

    fn write_superseded(&self, path: &Path, expected: u64) -> bool {
        let changed = |generation: u64| {
            (1..=self.reload_generation.wrapping_sub(expected))
                .contains(&generation.wrapping_sub(expected))
        };
        changed(self.full_reload_generation)
            || task_key(path)
                .and_then(|task| self.task_fences.get(task.as_ref()))
                .is_some_and(|last| changed(*last))
    }

    fn task_reload_pending(&self, path: &Path) -> bool {
        task_key(path).is_some_and(|task| self.task_reloads.contains_key(task.as_ref()))
    }

    fn mark_for_reload(
        &mut self,
        task_dir: Option<&Path>,
        settings: &refact_work_core::CoordinationSettings,
    ) {
        self.reload_generation = self.reload_generation.wrapping_add(1);
        if let Some(task) = task_dir.and_then(task_key).filter(|task| {
            self.task_fences.len() < settings.max_work_history_rows
                || self.task_fences.contains_key(task.as_ref())
        }) {
            self.task_fences
                .insert(task.clone().into_owned(), self.reload_generation);
            self.task_reloads
                .insert(task.into_owned(), self.reload_generation);
        } else {
            self.entries.clear();
            self.task_reloads.clear();
            self.task_fences.clear();
            self.members.clear();
            self.membership_pending = false;
            self.initialized = false;
            self.full_reload_generation = self.reload_generation;
        }
    }

    fn commit_bootstrap(
        &mut self,
        scan: Option<super::board_bootstrap::Scan>,
        failure: Option<super::board_bootstrap::BootstrapFailure>,
        generation: u64,
        epoch: u64,
        skip: Option<&std::collections::BTreeSet<String>>,
        settings: &refact_work_core::CoordinationSettings,
    ) {
        let advanced = self.reload_generation.wrapping_sub(generation);
        let marked_during_load =
            |last: u64| (1..=advanced).contains(&last.wrapping_sub(generation));
        let membership_raced =
            self.membership_pending && marked_during_load(self.membership_generation);
        let (members, loaded) = scan.map_or_else(Default::default, |scan| (scan.ids, scan.rows));
        let accept_membership = self.membership_pending && !membership_raced && failure.is_none();
        let mut recheck = Vec::new();
        self.entries.retain(|path, entry| {
            if failure.is_none() && membership_raced {
                return true;
            }
            let id = task_key(path);
            let mark = id
                .as_ref()
                .and_then(|id| self.task_reloads.get(id.as_ref()))
                .copied();
            let present = id.as_ref().is_some_and(|id| members.contains(id.as_ref()));
            if accept_membership && !present {
                if entry.epoch > epoch {
                    recheck.push(path.clone());
                }
                return false;
            }
            let skipped = id
                .as_ref()
                .is_some_and(|id| skip.is_some_and(|skip| skip.contains(id.as_ref())));
            entry.epoch > epoch
                || (failure.is_none() && present && mark.is_some_and(marked_during_load))
                || (mark.is_none()
                    && entry.epoch > 0
                    && !entry.failed
                    && (!self.membership_pending || present))
                || (failure.is_none() && present && skipped)
        });
        if !membership_raced {
            if accept_membership {
                self.pending_writes.retain(|(task, token)| {
                    let Some(absent) = token.upgrade() else {
                        return false;
                    };
                    if !members.contains(task) {
                        absent.store(true, Ordering::Relaxed);
                    }
                    true
                });
                let removed = self
                    .members
                    .difference(&members)
                    .cloned()
                    .collect::<Vec<_>>();
                if !removed.is_empty() {
                    self.reload_generation = self.reload_generation.wrapping_add(1);
                    for id in removed {
                        if self.task_fences.len() >= settings.max_work_history_rows
                            && !self.task_fences.contains_key(&id)
                        {
                            self.task_fences.clear();
                            self.full_reload_generation = self.reload_generation;
                            break;
                        }
                        self.task_fences.insert(id, self.reload_generation);
                    }
                }
            }
            self.members = members;
            self.membership_pending = false;
        }
        self.task_reloads
            .retain(|_, last| membership_raced || marked_during_load(*last));
        // An invalidated membership scan cannot add, remove or refresh any rows.
        let loaded = if membership_raced {
            vec![]
        } else {
            loaded
                .into_iter()
                .filter(|(path, _)| !self.task_reload_pending(path))
                .collect()
        };
        self.bootstrap(loaded, failure.is_some(), settings);
        self.record_failure(failure, board_now());
        self.initialized = true;
        self.entries
            .retain(|_, entry| entry.failed || !entry.rows.is_empty());
        // A writer may have recreated the source after enumeration. Reload it rather
        // than serving a verified publication unsupported by this membership scan.
        for path in recheck {
            self.mark_for_reload(Some(&path), settings);
        }
    }

    fn record_failure(
        &mut self,
        failure: Option<super::board_bootstrap::BootstrapFailure>,
        now: std::time::Instant,
    ) {
        if failure.is_some() {
            self.retry_attempt = self.retry_attempt.saturating_add(1).min(7);
            let seconds = (1u64 << self.retry_attempt.saturating_sub(1)).min(60);
            self.retry_at = Some(now + std::time::Duration::from_secs(seconds));
            self.check_at = Some(now + std::time::Duration::from_secs(1));
        } else {
            self.retry_attempt = 0;
            self.retry_at = None;
            self.check_at = None;
        }
        self.failure = failure;
    }

    fn health(
        &self,
        settings: &refact_work_core::CoordinationSettings,
        now: std::time::Instant,
    ) -> BoardIndexHealth {
        let hard_failure = self.is_unavailable() || !self.within_limits(settings);
        if !self.initialized || self.membership_pending || !self.task_reloads.is_empty() {
            return BoardIndexHealth {
                coverage: "partial",
                unavailable: !self.initialized || hard_failure || self.entries.is_empty(),
                reason: self
                    .failure
                    .as_ref()
                    .filter(|_| self.initialized)
                    .map_or(Some(BoardIndexFailure::ReloadPending), |failure| {
                        Some(failure.reason)
                    }),
                retry: "next_read",
                retry_after_ms: None,
            };
        }
        let unavailable = hard_failure;
        let reason = self
            .failure
            .as_ref()
            .map(|failure| failure.reason)
            .or_else(|| {
                (self.initialized && unavailable).then_some(BoardIndexFailure::ProjectionLimit)
            });
        let timed = matches!(
            reason,
            Some(BoardIndexFailure::Read | BoardIndexFailure::Parse)
        );
        BoardIndexHealth {
            coverage: "partial",
            unavailable,
            reason,
            retry: if timed {
                "backoff_or_source_change"
            } else if unavailable {
                "source_or_limits_change"
            } else {
                "none"
            },
            retry_after_ms: timed
                .then(|| {
                    self.retry_at.map(|at| {
                        at.saturating_duration_since(now)
                            .as_millis()
                            .min(u64::MAX as u128) as u64
                    })
                })
                .flatten(),
        }
    }

    fn is_unavailable(&self) -> bool {
        self.unavailable || self.entries.values().any(|entry| entry.failed)
    }

    fn bootstrap(
        &mut self,
        loaded: Vec<(PathBuf, Option<Vec<WorkRow>>)>,
        unavailable: bool,
        settings: &refact_work_core::CoordinationSettings,
    ) {
        self.unavailable |= unavailable;
        for (path, rows) in loaded {
            if !self.entries.contains_key(&path) {
                self.insert(path, rows, 0, settings);
            }
        }
    }

    fn within_limits(&self, settings: &refact_work_core::CoordinationSettings) -> bool {
        self.entries.len() <= settings.max_work_history_rows
            && self.entries.values().fold(0usize, |count, entry| {
                count.saturating_add(entry.rows.len())
            }) <= settings.max_work_history_rows
            && self
                .entries
                .values()
                .fold(0usize, |bytes, entry| bytes.saturating_add(entry.bytes))
                <= settings.max_work_history_bytes
    }

    fn insert(
        &mut self,
        path: PathBuf,
        rows: Option<Vec<WorkRow>>,
        epoch: u64,
        settings: &refact_work_core::CoordinationSettings,
    ) {
        if self
            .entries
            .get(&path)
            .is_some_and(|entry| entry.epoch > epoch)
        {
            return;
        }
        let Some(rows) = rows else {
            if self.entries.contains_key(&path)
                || self.entries.len() < settings.max_work_history_rows
            {
                self.entries.insert(
                    path,
                    Entry {
                        epoch,
                        rows: vec![],
                        bytes: 0,
                        failed: true,
                    },
                );
            } else {
                self.unavailable = true;
            }
            return;
        };
        if !self.entries.contains_key(&path) && self.entries.len() >= settings.max_work_history_rows
        {
            self.unavailable = true;
            return;
        }
        let bytes =
            super::bounds::serialized_size(&(&path, &rows), settings.max_work_history_bytes)
                .unwrap_or(usize::MAX);
        self.entries.insert(
            path.clone(),
            Entry {
                epoch,
                rows,
                bytes,
                failed: false,
            },
        );
        if !self.within_limits(settings) {
            self.entries.insert(
                path,
                Entry {
                    epoch,
                    rows: vec![],
                    bytes: 0,
                    failed: true,
                },
            );
        }
    }
}

pub(super) fn task_key(path: &Path) -> Option<Cow<'_, str>> {
    // The watcher supplies a lexical path; the bootstrap returns a canonical path.
    let id = path.file_name()?.to_str()?;
    if cfg!(windows) && id.bytes().any(|c| c.is_ascii_uppercase()) {
        Some(Cow::Owned(id.to_ascii_lowercase()))
    } else {
        Some(Cow::Borrowed(id))
    }
}

pub fn project_root(task_dir: &Path) -> Option<&Path> {
    let tasks = task_dir.parent()?;
    let config = tasks.parent()?;
    (tasks.file_name()? == "tasks" && config.file_name()? == ".refact")
        .then(|| config.parent())
        .flatten()
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub static AFTER_BOOTSTRAP_LOAD: Box<dyn Fn() + Send + Sync>;
    pub static AFTER_BOOTSTRAP_LOAD_GATE:
        (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    /// The instant the board index reads as now, for tests that pin backoff timing.
    pub(super) static BOARD_INDEX_NOW: std::time::Instant;
}

/// The clock the board index times retries with (a test can pin it).
fn board_now() -> std::time::Instant {
    #[cfg(test)]
    if let Ok(now) = BOARD_INDEX_NOW.try_with(|now| *now) {
        return now;
    }
    std::time::Instant::now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_work_core::CoordinationSettings;
    use crate::coordination::board_rows::tests::board;

    #[tokio::test]
    async fn reload_during_bootstrap_does_not_resurrect_stale_rows() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let path = root.path().join(".refact/tasks/task-a");
        tokio::fs::create_dir_all(&path).await.unwrap();
        tokio::fs::write(
            path.join("board.yaml"),
            serde_yaml::to_string(&board()).unwrap(),
        )
        .await
        .unwrap();
        let index = Arc::new(WorkBoardIndex::default());
        let hook_index = index.clone();
        let hook_root = root.path().to_path_buf();
        let hook_path = path.clone();
        let mut replacement = board();
        replacement.cards[0].title = "Replacement title".into();
        let replacement = serde_yaml::to_string(&replacement).unwrap();
        let (rows, unavailable) = AFTER_BOOTSTRAP_LOAD
            .scope(
                Box::new(move || {
                    std::fs::write(hook_path.join("board.yaml"), &replacement).unwrap();
                    hook_index.mark_for_reload(&hook_root, Some(&hook_path));
                }),
                index.rows(root.path()),
            )
            .await;
        assert!(
            unavailable && rows.is_empty(),
            "discard the invalidated bootstrap result"
        );
        let (rows, unavailable) = index.rows(root.path()).await;
        assert!(!unavailable);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title.as_deref(), Some("Replacement title"));
    }

    #[tokio::test]
    async fn repeated_marks_for_every_task_return_last_committed_rows() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let tasks = ["task-a", "task-b"].map(|id| root.path().join(".refact/tasks").join(id));
        let mut committed = board();
        committed.cards[0].title = "Committed".into();
        let committed = serde_yaml::to_string(&committed).unwrap();
        for task in &tasks {
            std::fs::create_dir_all(task).unwrap();
            std::fs::write(task.join("board.yaml"), &committed).unwrap();
        }
        let index = Arc::new(WorkBoardIndex::default());
        assert_eq!(index.rows(root.path()).await.0.len(), 2);

        let mut replacement = board();
        replacement.cards[0].title = "Replacement".into();
        let replacement = serde_yaml::to_string(&replacement).unwrap();
        for task in &tasks {
            std::fs::write(task.join("board.yaml"), &replacement).unwrap();
            index.mark_for_reload(root.path(), Some(task));
        }
        let hook_index = index.clone();
        let hook_root = root.path().to_path_buf();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_attempts = attempts.clone();
        AFTER_BOOTSTRAP_LOAD
            .scope(
                Box::new(move || {
                    hook_attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    for task in &tasks {
                        hook_index.mark_for_reload(&hook_root, Some(task));
                    }
                }),
                async {
                    for _ in 0..3 {
                        let snapshot = index.snapshot(root.path()).await;
                        assert_eq!(snapshot.rows.len(), 2, "every prior task remains visible");
                        assert!(snapshot
                            .rows
                            .iter()
                            .all(|row| row.title.as_deref() == Some("Committed")));
                        assert!(snapshot
                            .rows
                            .iter()
                            .all(|row| row.stale && row.metadata.freshness == Freshness::Stale));
                        assert!(!snapshot.health.unavailable);
                        assert_eq!(
                            snapshot.health.reason,
                            Some(BoardIndexFailure::ReloadPending)
                        );
                        assert_eq!(snapshot.health.coverage, "partial");
                        assert_eq!(snapshot.health.retry, "next_read");
                    }
                },
            )
            .await;
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 3);
        let (rows, unavailable) = index.rows(root.path()).await;
        assert!(!unavailable);
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|row| row.title.as_deref() == Some("Replacement")));
    }

    #[tokio::test]
    async fn scoped_mark_only_discards_rows_for_the_marked_task() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let marked = root.path().join(".refact/tasks/task-a");
        let untouched = marked.with_file_name("task-b");
        let content = serde_yaml::to_string(&board()).unwrap();
        for task in [&marked, &untouched] {
            std::fs::create_dir_all(task).unwrap();
            std::fs::write(task.join("board.yaml"), &content).unwrap();
        }
        let index = Arc::new(WorkBoardIndex::default());
        let hook_index = index.clone();
        let hook_root = root.path().to_path_buf();
        let snapshot = AFTER_BOOTSTRAP_LOAD
            .scope(
                Box::new(move || hook_index.mark_for_reload(&hook_root, Some(&marked))),
                index.snapshot(root.path()),
            )
            .await;
        assert!(!snapshot.health.unavailable);
        assert_eq!(snapshot.health.retry, "next_read");
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0].metadata.task_id.as_deref(), Some("task-b"));
        assert_eq!(snapshot.rows[0].metadata.freshness, Freshness::Unknown);
        let (rows, degraded) = index.rows(root.path()).await;
        assert!(!degraded);
        assert_eq!(rows.len(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scoped_mark_matches_a_bootstrap_through_a_symlinked_config_directory() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let actual = root.path().join("settings/tasks/task-a");
        std::fs::create_dir_all(&actual).unwrap();
        std::os::unix::fs::symlink(root.path().join("settings"), root.path().join(".refact"))
            .unwrap();
        let path = actual.join("board.yaml");
        std::fs::write(path, serde_yaml::to_string(&board()).unwrap()).unwrap();
        let index = Arc::new(WorkBoardIndex::default());
        let hook_index = index.clone();
        let hook_root = root.path().to_path_buf();
        let snapshot = AFTER_BOOTSTRAP_LOAD
            .scope(
                Box::new(move || {
                    let lexical = hook_root.join(".refact/tasks/task-a");
                    hook_index.mark_for_reload(&hook_root, Some(&lexical));
                }),
                index.snapshot(root.path()),
            )
            .await;
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.health.retry, "next_read");
        assert_eq!(index.rows(root.path()).await.0.len(), 1);
    }

    #[tokio::test]
    async fn root_reload_during_bootstrap_does_not_serve_any_old_rows() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let path = root.path().join(".refact/tasks/task-a");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("board.yaml"),
            serde_yaml::to_string(&board()).unwrap(),
        )
        .unwrap();
        let index = Arc::new(WorkBoardIndex::default());
        assert_eq!(index.rows(root.path()).await.0.len(), 1);
        index.mark_for_reload(root.path(), Some(&path));
        let hook_index = index.clone();
        let hook_root = root.path().to_path_buf();
        let snapshot = AFTER_BOOTSTRAP_LOAD
            .scope(
                Box::new(move || hook_index.mark_for_reload(&hook_root, None)),
                index.snapshot(root.path()),
            )
            .await;
        assert!(snapshot.health.unavailable);
        assert_eq!(snapshot.health.retry, "next_read");
        assert!(snapshot.rows.is_empty());
        assert_eq!(index.rows(root.path()).await.0.len(), 1);
    }

    #[tokio::test]
    async fn rejecting_a_write_after_an_unrelated_reload_still_reloads_its_task() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let task = root.path().join(".refact/tasks/task-a");
        let path = task.join("board.yaml");
        let index = WorkBoardIndex::default();
        tokio::fs::create_dir_all(&task).await.unwrap();
        let mut board = board();
        board.cards[0].title = "Old title".into();
        tokio::fs::write(&path, serde_yaml::to_string(&board).unwrap())
            .await
            .unwrap();
        let provenance = BoardProvenance::default();
        index.publish(&task, Some((&board, &provenance)));
        assert_eq!(
            index.rows(root.path()).await.0[0].title.as_deref(),
            Some("Old title")
        );

        let generation = index.write_generation(&task);
        assert!(generation.is_some());
        board.cards[0].title = "New title".into();
        tokio::fs::write(&path, serde_yaml::to_string(&board).unwrap())
            .await
            .unwrap();
        index.mark_for_reload(root.path(), Some(&task.with_file_name("task-b")));
        assert_eq!(
            index.rows(root.path()).await.0[0].title.as_deref(),
            Some("Old title")
        );

        index.publish_verified_write(&task, &board, &provenance, generation);
        let (rows, unavailable) = index.rows(root.path()).await;
        assert!(!unavailable);
        assert_eq!(rows[0].title.as_deref(), Some("New title"));
    }

    #[tokio::test]
    async fn k9_write_receipt_only_rejects_a_mark_on_its_own_task() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let a = root.path().join(".refact/tasks/task-a");
        let b = a.with_file_name("task-b");
        let index = WorkBoardIndex::default();
        let provenance = BoardProvenance::default();
        let mut board = board();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join("board.yaml"), serde_yaml::to_string(&board).unwrap()).unwrap();
        index.publish(&a, Some((&board, &provenance)));
        assert_eq!(index.rows(root.path()).await.0.len(), 1);

        let receipt = index.write_generation(&a);
        index.mark_for_reload(root.path(), Some(&b));
        board.cards[0].title = "Verified title".into();
        index.publish_verified_write(&a, &board, &provenance, receipt);
        assert_eq!(
            index.rows(root.path()).await.0[0].title.as_deref(),
            Some("Verified title")
        );

        let receipt = index.write_generation(&a);
        index.mark_for_reload(root.path(), Some(&a));
        assert_eq!(index.rows(root.path()).await.0.len(), 1);
        index.publish_verified_write(&a, &board, &provenance, receipt);
        assert_ne!(
            index.rows(root.path()).await.0[0].title.as_deref(),
            Some("Verified title")
        );
    }

    #[tokio::test]
    async fn k10_membership_mark_does_not_reject_a_verified_write_for_an_existing_task() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let task = root.path().join(".refact/tasks/task-a");
        std::fs::create_dir_all(&task).unwrap();
        let mut board = board();
        std::fs::write(
            task.join("board.yaml"),
            serde_yaml::to_string(&board).unwrap(),
        )
        .unwrap();
        let index = WorkBoardIndex::default();
        assert_eq!(index.rows(root.path()).await.0.len(), 1);
        let receipt = index.write_generation(&task);
        index.mark_membership_for_reload(root.path());
        board.cards[0].title = "Verified despite membership mark".into();
        index.publish_verified_write(&task, &board, &BoardProvenance::default(), receipt);
        let (rows, degraded) = index.rows(root.path()).await;
        assert!(!degraded);
        assert_eq!(
            rows[0].title.as_deref(),
            Some("Verified despite membership mark")
        );
    }

    #[tokio::test]
    async fn cold_write_does_not_claim_inventory_capacity_and_reloads_a_concurrent_view() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let task = root.path().join(".refact/tasks/task-a");
        let path = task.join("board.yaml");
        let index = WorkBoardIndex::default();
        tokio::fs::create_dir_all(&task).await.unwrap();
        let mut board = board();
        tokio::fs::write(&path, serde_yaml::to_string(&board).unwrap())
            .await
            .unwrap();
        let generation = index.write_generation(&task);
        assert!(generation.is_none());
        assert!(index.projects.lock().unwrap().is_empty());

        // The durable write preceded token capture. A concurrent reader can
        // still finish a snapshot before publication, without an existing mark.
        let local = board.clone();
        assert_eq!(index.rows(root.path()).await.0.len(), 1);
        board.cards[0].title = "Replacement title".into();
        tokio::fs::write(&path, serde_yaml::to_string(&board).unwrap())
            .await
            .unwrap();
        index.publish_verified_write(&task, &local, &BoardProvenance::default(), generation);
        let (rows, unavailable) = index.rows(root.path()).await;
        assert!(!unavailable);
        assert_eq!(rows[0].title.as_deref(), Some("Replacement title"));
    }

    #[tokio::test]
    async fn cancelled_retry_bootstrap_stays_unavailable_and_retries_on_next_read() {
        let root = tempfile::tempdir().unwrap();
        let index = WorkBoardIndex::default();
        let project = index.project(root.path()).unwrap();
        {
            let mut state = project.state.lock().unwrap();
            state.initialized = true;
            state.unavailable = false;
            state.bootstrapping = true;
        }
        let mut suspended = Box::pin(async {
            let _guard = BootstrapGuard {
                project: &project,
                committed: false,
            };
            std::future::pending::<()>().await;
        });
        assert!(matches!(
            futures::poll!(suspended.as_mut()),
            std::task::Poll::Pending
        ));
        drop(suspended);
        {
            let state = project.state.lock().unwrap();
            assert!(state.unavailable);
            assert!(!state.initialized);
            assert!(!state.bootstrapping);
        }
        assert!(!index.rows(root.path()).await.1);
    }

    #[test]
    fn bootstrap_cannot_overwrite_publications_or_resurrect_deleted_tasks() {
        let settings = CoordinationSettings::default();
        let root = Path::new("/project");
        let path = root.join(".refact/tasks/task-a");
        let rows = rows_from_board(
            root,
            "task-a",
            &board(),
            &BoardProvenance::default(),
            &settings,
        )
        .unwrap();
        let mut state = State::default();
        state.insert(path.clone(), Some(rows.clone()), 1, &settings);
        state.bootstrap(vec![(path.clone(), Some(vec![]))], false, &settings);
        assert_eq!(state.entries[&path].rows.len(), 1);
        state.insert(path.clone(), Some(vec![]), 2, &settings);
        state.bootstrap(vec![(path.clone(), Some(rows.clone()))], false, &settings);
        state.insert(path.clone(), Some(rows), 1, &settings);
        assert!(state.entries[&path].rows.is_empty());
        assert_eq!(state.entries[&path].epoch, 2);
    }

    #[test]
    fn concurrent_over_limit_publication_cannot_be_replaced_with_old_bootstrap_rows() {
        let settings = CoordinationSettings::default();
        let path = PathBuf::from("/project/.refact/tasks/task-a");
        let rows = rows_from_board(
            Path::new("/project"),
            "task-a",
            &board(),
            &BoardProvenance::default(),
            &settings,
        )
        .unwrap();
        let mut state = State::default();
        state.insert(path.clone(), None, 1, &settings);
        state.bootstrap(vec![(path.clone(), Some(rows))], false, &settings);
        assert!(state.is_unavailable());
        assert!(state.entries[&path].failed);
        assert!(state.entries[&path].rows.is_empty());
    }

    #[test]
    fn inventory_mark_capacity_overflow_invalidates_existing_write_receipts() {
        let settings = CoordinationSettings {
            max_work_history_rows: 1,
            ..Default::default()
        };
        let mut state = State::default();
        let first = Path::new("/project/.refact/tasks/task-a");
        let second = Path::new("/project/.refact/tasks/task-b");
        state.mark_for_reload(Some(first), &settings);
        let receipt = state.reload_generation;
        state.initialized = true;
        state.bootstrapping = true;
        let scan_generation = state.full_reload_generation;
        state.insert(first.into(), Some(vec![]), 1, &settings);
        assert_eq!(state.entries.len(), 1);
        state.mark_for_reload(Some(second), &settings);
        assert!(!state.initialized);
        assert_ne!(state.full_reload_generation, scan_generation);
        assert!(state.entries.is_empty());
        assert!(state.task_reloads.is_empty());
        assert!(state.task_fences.is_empty());
        assert!(state.write_superseded(first, receipt));
    }

    #[test]
    fn aggregate_limits_fail_closed_and_live_reduction_never_discards_accepted_rows() {
        let settings = CoordinationSettings {
            max_work_history_rows: 1,
            ..Default::default()
        };
        let mut state = State::default();
        state.insert("/a".into(), Some(vec![]), 1, &settings);
        state.insert("/b".into(), Some(vec![]), 2, &settings);
        assert!(state.unavailable);
        assert_eq!(state.entries.len(), 1);
        let narrow = CoordinationSettings {
            max_work_history_bytes: 1,
            ..settings
        };
        assert!(!state.within_limits(&narrow));
        assert_eq!(state.entries.len(), 1);
    }

    #[tokio::test]
    async fn raising_limits_rebuilds_failed_bootstrap_and_completed_deletions_do_not_accumulate() {
        let root = tempfile::tempdir().unwrap();
        let index = WorkBoardIndex::default();
        let project = index.project(root.path()).unwrap();
        {
            let mut state = project.state.lock().unwrap();
            state.initialized = true;
            state.unavailable = true;
            state.attempted_limits = (0, 0);
        }
        assert_eq!(index.rows(root.path()).await.0.len(), 0);
        assert!(!index.rows(root.path()).await.1);
        for id in 0..100 {
            index.publish(&root.path().join(format!(".refact/tasks/task-{id}")), None);
        }
        assert!(project.state.lock().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn deleting_or_repairing_failed_publication_restores_other_boards_without_restart() {
        let root = tempfile::tempdir().unwrap();
        let index = WorkBoardIndex::default();
        assert!(!index.rows(root.path()).await.1);
        let path = root.path().join(".refact/tasks/task-a");
        let project = index.project(root.path()).unwrap();
        let settings = crate::file_activity::settings();
        project
            .state
            .lock()
            .unwrap()
            .insert(path.clone(), None, 1, &settings);
        assert!(index.rows(root.path()).await.1);
        index.publish(&path, None);
        assert!(!index.rows(root.path()).await.1);
        project
            .state
            .lock()
            .unwrap()
            .insert(path.clone(), None, 2, &settings);
        index.publish(&path, Some((&board(), &BoardProvenance::default())));
        assert!(!index.rows(root.path()).await.1);
        assert_eq!(index.rows(root.path()).await.0.len(), 1);
    }

    #[tokio::test]
    async fn repaired_bootstrap_retries_with_backoff_or_source_change_and_stops_scanning_when_healthy(
    ) {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let path = root.path().join(".refact/tasks/task-a");
        tokio::fs::create_dir_all(&path).await.unwrap();
        tokio::fs::write(path.join("board.yaml"), "cards: [")
            .await
            .unwrap();
        let index = WorkBoardIndex::default();
        // The first bootstrap fails at a pinned instant, so its backoff is checked as recorded.
        let failed_at = std::time::Instant::now();
        let first = BOARD_INDEX_NOW
            .scope(failed_at, index.snapshot(root.path()))
            .await;
        assert!(first.rows.is_empty());
        assert_eq!(first.health.reason, Some(BoardIndexFailure::Parse));
        assert_eq!(first.health.retry, "backoff_or_source_change");
        let project = index.project(root.path()).unwrap();
        {
            // Before anything changes the state: the failed bootstrap counted one attempt and
            // backs off one second from the instant it failed.
            let state = project.state.lock().unwrap();
            assert_eq!(
                state.retry_attempt, 1,
                "the failed bootstrap counts one attempt"
            );
            assert!(state.failure.is_some());
            assert_eq!(
                state.retry_at,
                Some(failed_at + std::time::Duration::from_secs(1)),
                "the bootstrap's retry time is one second after its failure"
            );
        }
        assert_eq!(first.health.retry_after_ms, Some(1000));
        // A read half a second later serves the failure without retrying.
        let early = BOARD_INDEX_NOW
            .scope(
                failed_at + std::time::Duration::from_millis(500),
                index.rows(root.path()),
            )
            .await;
        assert!(early.1);
        assert_eq!(project.state.lock().unwrap().retry_attempt, 1);
        for _ in 0..10 {
            project.state.lock().unwrap().retry_at = Some(std::time::Instant::now());
            assert!(index.rows(root.path()).await.1);
        }
        {
            let state = project.state.lock().unwrap();
            assert_eq!(state.retry_attempt, 7);
            assert!(
                state
                    .health(&crate::file_activity::settings(), std::time::Instant::now())
                    .retry_after_ms
                    .unwrap()
                    <= 60_000
            );
        }
        let board_path = path.join("board.yaml");
        tokio::fs::remove_file(&board_path).await.unwrap();
        tokio::fs::create_dir(&board_path).await.unwrap();
        let before = super::super::board_bootstrap::source_stamp(&board_path).await;
        let repaired_body = serde_yaml::to_string(&board()).unwrap();
        let repair_path = board_path.clone();
        project.state.lock().unwrap().retry_at = Some(std::time::Instant::now());
        let failed_during_repair = super::super::board_bootstrap::BEFORE_FAILURE_RETURN
            .scope(
                Box::new(move |failure| {
                    assert_eq!(failure.reason, BoardIndexFailure::UnsafePath);
                    assert_eq!(failure.source, repair_path);
                    std::fs::remove_dir(&repair_path).unwrap();
                    std::fs::write(&repair_path, &repaired_body).unwrap();
                }),
                index.snapshot(root.path()),
            )
            .await;
        assert_eq!(
            failed_during_repair.health.reason,
            Some(BoardIndexFailure::UnsafePath)
        );
        assert_eq!(failed_during_repair.health.retry, "source_or_limits_change");
        assert_eq!(failed_during_repair.health.retry_after_ms, None);
        assert_eq!(
            project
                .state
                .lock()
                .unwrap()
                .failure
                .as_ref()
                .unwrap()
                .stamp,
            before
        );
        assert_ne!(
            super::super::board_bootstrap::source_stamp(&board_path).await,
            before
        );
        project.state.lock().unwrap().retry_at = None;
        project.state.lock().unwrap().check_at = Some(std::time::Instant::now());
        let repaired = index.snapshot(root.path()).await;
        assert!(!repaired.health.unavailable);
        assert_eq!(repaired.rows.len(), 1);
        assert_eq!(repaired.health.reason, None);
        assert_eq!(repaired.health.retry, "none");
        tokio::fs::write(path.join("board.yaml"), "cards: [")
            .await
            .unwrap();
        let cached = index.snapshot(root.path()).await;
        assert!(!cached.health.unavailable);
        assert_eq!(cached.rows.len(), 1);
        assert_eq!(project.state.lock().unwrap().retry_attempt, 0);
        let health = serde_json::to_string(&first.health).unwrap();
        assert!(!health.contains("task-a"));
        assert!(!health.contains(&root.path().to_string_lossy().to_string()));
    }
}
