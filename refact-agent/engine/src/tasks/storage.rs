use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use git2::Repository;
use tokio::fs;
use tracing::warn;
use uuid::Uuid;
use chrono::Utc;

use refact_buddy_core::user_action::UserAction;
use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::files_correction::get_project_dirs;
use super::board_lock::{self, BoardLockGuard, BOARD_LOCK_FILE};
use super::types::{
    BoardCard, BoardReviewAttestation, BoardReviewPolicy, BoardRuleViolation, CardClaim,
    ClaimOutcome, DependencyOverride, TaskBoard, TaskMeta, TaskOwnerId, TaskStatus, TrajectoryInfo,
};
use crate::coordination::error::WorkError;
use super::events::{emit_task_event, emit_task_updated, TaskEvent};
use crate::coordination::board_rows::{self, BoardProvenance};

const TASKS_DIR: &str = "tasks";
const PLANNER_ID_COUNTER_FILE: &str = "planner_next_id";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CardSealState {
    pub column: String,
    pub agent_chat_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BoardStamp {
    modified: std::time::SystemTime,
    len: u64,
}

#[derive(Default)]
struct CachedCardStates {
    stamp: Option<BoardStamp>,
    cards: std::collections::HashMap<String, CardSealState>,
}

impl CachedCardStates {
    fn replace(&mut self, stamp: Option<BoardStamp>, board: &TaskBoard) {
        self.cards = board
            .cards
            .iter()
            .map(|card| {
                (
                    card.id.clone(),
                    CardSealState {
                        column: card.column.clone(),
                        agent_chat_id: card.agent_chat_id.clone(),
                    },
                )
            })
            .collect();
        self.stamp = stamp;
    }
}

#[derive(Default)]
pub struct CardStateCache {
    execution: std::sync::RwLock<std::collections::HashMap<PathBuf, ExecutionProjection>>,
    tasks: std::sync::Mutex<
        std::collections::HashMap<PathBuf, Arc<tokio::sync::Mutex<CachedCardStates>>>,
    >,
    parsed:
        std::sync::Mutex<std::collections::HashMap<PathBuf, (String, TaskBoard, BoardProvenance)>>,
    reconcile_requested: std::sync::Mutex<HashSet<PathBuf>>,
    pub reconcile_changed: Arc<tokio::sync::Notify>,
    #[cfg(any(test, feature = "test-support"))]
    parses: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    execution_changed: tokio::sync::Notify,
}

#[derive(Default)]
struct ExecutionProjection {
    board: Option<Arc<TaskBoard>>,
    publication: Option<Arc<()>>,
}

struct BoardPublication<'a> {
    cache: &'a CardStateCache,
    guard: &'a BoardLockGuard,
    token: Arc<()>,
    previous: Option<Arc<TaskBoard>>,
}

impl BoardPublication<'_> {
    fn verification_failed(&self, gcx: &GlobalContext, error: std::io::Error) {
        let dir = self.guard.dir();
        if source_unavailable(&error) {
            revoke_board(gcx, dir, self.previous.as_ref(), &error).ok();
        }
        self.cache.request_reconcile(dir);
    }

    async fn reconcile_failed_operation(&self, gcx: &GlobalContext) {
        match read_verified_board(gcx, self.guard).await {
            Ok(_) => self.cache.request_reconcile(self.guard.dir()),
            Err(error) => self.verification_failed(gcx, error),
        }
    }

    fn publish(&self, board: &TaskBoard) -> bool {
        let mut entries = self
            .cache
            .execution
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = entries.get_mut(self.guard.dir()) else {
            return false;
        };
        if !entry
            .publication
            .as_ref()
            .is_some_and(|token| Arc::ptr_eq(token, &self.token))
        {
            return false;
        }
        entry.board = Some(Arc::new(board.clone()));
        #[cfg(any(test, feature = "test-support"))]
        self.cache.execution_changed.notify_waiters();
        true
    }
}

impl Drop for BoardPublication<'_> {
    fn drop(&mut self) {
        let mut entries = self
            .cache
            .execution
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(self.guard.dir()) {
            if entry
                .publication
                .as_ref()
                .is_some_and(|token| Arc::ptr_eq(token, &self.token))
            {
                entry.publication = None;
                if entry.board.is_none() {
                    entries.remove(self.guard.dir());
                }
            }
        }
    }
}

impl CardStateCache {
    pub fn take_reconcile_requests(&self) -> HashSet<PathBuf> {
        std::mem::take(
            &mut *self
                .reconcile_requested
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    fn request_reconcile(&self, dir: &Path) {
        self.reconcile_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dir.to_path_buf());
        self.reconcile_changed.notify_one();
    }

    fn begin_execution_publication<'a>(
        &'a self,
        guard: &'a BoardLockGuard,
    ) -> BoardPublication<'a> {
        debug_assert!(guard.guards(BOARD_LOCK_FILE));
        let token = Arc::new(());
        let mut entries = self.execution.write().unwrap_or_else(|e| e.into_inner());
        let entry = entries.entry(guard.dir().to_path_buf()).or_default();
        entry.publication = Some(token.clone());
        BoardPublication {
            cache: self,
            guard,
            token,
            previous: entry.board.clone(),
        }
    }

    pub(crate) fn invalidate_execution(&self, directory: &Path) {
        self.execution
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| !key.starts_with(directory));
        #[cfg(any(test, feature = "test-support"))]
        self.execution_changed.notify_waiters();
    }

    fn projected_tasks(&self, tasks_root: &Path) -> HashSet<String> {
        self.execution
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(task, entry)| entry.board.is_some() && task.parent() == Some(tasks_root))
            .filter_map(|(task, _)| task.file_name()?.to_str().map(str::to_owned))
            .filter(|id| validate_task_id(id).is_ok())
            .collect()
    }

    fn execution_at(&self, task_dir: &Path) -> Option<Arc<TaskBoard>> {
        self.execution
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(task_dir)
            .and_then(|entry| entry.board.clone())
    }

    fn revoke_execution_if_current(
        &self,
        task_dir: &Path,
        expected: Option<&Arc<TaskBoard>>,
    ) -> Result<bool, ()> {
        let mut entries = self.execution.write().unwrap_or_else(|e| e.into_inner());
        let current = entries.get(task_dir).and_then(|entry| entry.board.as_ref());
        match (expected, current) {
            (None, None) => {}
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) => {}
            _ => return Err(()),
        }
        entries.remove(task_dir);
        #[cfg(any(test, feature = "test-support"))]
        self.execution_changed.notify_waiters();
        Ok(expected.is_some())
    }

    pub fn execution_board(
        &self,
        config: &Path,
        source: Option<&Path>,
        id: &str,
    ) -> Option<Arc<TaskBoard>> {
        validate_task_id(id).ok()?;
        let entries = self
            .execution
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let global = entries
            .get(&config.join("tasks").join(id))
            .and_then(|entry| entry.board.as_ref());
        let local = source.and_then(|source| {
            entries
                .get(&source.join(".refact/tasks").join(id))
                .and_then(|entry| entry.board.as_ref())
        });
        match (local, global) {
            (Some(_), Some(_)) => None,
            (Some(board), None) | (None, Some(board)) => Some(board.clone()),
            _ => None,
        }
    }

    fn task(&self, task_dir: &Path) -> Arc<tokio::sync::Mutex<CachedCardStates>> {
        self.tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(task_dir.to_path_buf())
            .or_default()
            .clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn parse_count(&self) -> usize {
        self.parses.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn wait_execution_board(
        &self,
        config: &Path,
        source: &Path,
        id: &str,
        ready: impl Fn(Option<&TaskBoard>) -> bool,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let changed = self.execution_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if ready(self.execution_board(config, Some(source), id).as_deref()) {
                    return;
                }
                changed.await;
            }
        })
        .await
        .expect("board projection did not settle");
    }
}

async fn board_stamp(path: &Path) -> std::io::Result<Option<BoardStamp>> {
    match fs::metadata(path).await {
        Ok(meta) => Ok(Some(BoardStamp {
            modified: meta.modified()?,
            len: meta.len(),
        })),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) async fn card_seal_state(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
) -> Result<Option<CardSealState>, String> {
    let task_dir = find_task_dir(gcx.clone(), task_id).await?;
    let task_dir = board_lock::canonical_dir(&task_dir).await?;
    let board_path = task_dir.join("board.yaml");
    let entry = gcx.task_card_states.task(&task_dir);
    {
        let cached = entry.lock().await;
        if let Some(stamp) = board_stamp(&board_path)
            .await
            .map_err(|error| error.to_string())?
        {
            if cached.stamp.as_ref() == Some(&stamp) {
                return Ok(cached.cards.get(card_id).cloned());
            }
        }
    }
    let _guard = board_lock::acquire_board(&task_dir).await?;
    let mut cached = entry.lock().await;
    let stamp = board_stamp(&board_path)
        .await
        .map_err(|error| error.to_string())?;
    if stamp.is_none() || cached.stamp != stamp {
        let board = read_board_from_dir(&gcx, &task_dir).await?;
        cached.replace(stamp, &board);
    }
    Ok(cached.cards.get(card_id).cloned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardConflict {
    pub expected: u64,
    pub actual: u64,
}

impl BoardConflict {
    pub fn message(&self) -> String {
        format!(
            "Board rev mismatch: expected {}, actual {}",
            self.expected, self.actual
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardSaveError {
    Conflict(BoardConflict),
    Failed(String),
}

impl BoardSaveError {
    pub fn message(&self) -> String {
        match self {
            BoardSaveError::Conflict(conflict) => conflict.message(),
            BoardSaveError::Failed(error) => error.clone(),
        }
    }

    pub fn conflict(&self) -> Option<BoardConflict> {
        match self {
            BoardSaveError::Conflict(conflict) => Some(*conflict),
            BoardSaveError::Failed(_) => None,
        }
    }
}

impl From<String> for BoardSaveError {
    fn from(value: String) -> Self {
        BoardSaveError::Failed(value)
    }
}

impl std::fmt::Display for BoardSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

#[derive(Clone)]
enum TaskPrincipal {
    Internal,
    OwnerPlanner(PlannerProof),
    BoundPlanner(PlannerProof),
}

#[derive(Clone)]
struct PlannerProof {
    principal: String,
    source_root: PathBuf,
    configured_model: String,
    model: crate::caps::BaseModelRecord,
    origin: PlannerOrigin,
}

#[derive(Debug)]
enum PlannerProofError {
    Busy,
    Rejected(String),
}

impl From<String> for PlannerProofError {
    fn from(error: String) -> Self {
        Self::Rejected(error)
    }
}

impl From<&str> for PlannerProofError {
    fn from(error: &str) -> Self {
        Self::Rejected(error.to_string())
    }
}

impl From<PlannerProofError> for String {
    fn from(error: PlannerProofError) -> Self {
        match error {
            PlannerProofError::Busy => {
                static BUSY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
                BUSY.get_or_init(|| {
                    WorkError::new(
                        "planner_busy",
                        "Planner identity is busy; claim retained for retry",
                        true,
                    )
                    .to_string()
                })
                .clone()
            }
            PlannerProofError::Rejected(error) => error,
        }
    }
}

pub(crate) fn planner_proof_busy(error: &str) -> bool {
    error == String::from(PlannerProofError::Busy)
}

#[derive(Clone)]
enum PlannerOrigin {
    Live {
        session: Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>,
        worktree: Option<crate::worktrees::types::WorktreeMeta>,
    },
    Persisted {
        path: PathBuf,
        digest: String,
    },
}

async fn retry_planner_busy<T, F, Fut>(mut operation: F) -> Result<T, PlannerProofError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, PlannerProofError>>,
{
    let mut retry = 0;
    loop {
        match operation().await {
            Err(PlannerProofError::Busy) if retry < 4 => {
                tokio::time::sleep(std::time::Duration::from_millis(25 << retry)).await;
                retry += 1;
            }
            result => return result,
        }
    }
}

impl PlannerProof {
    async fn capture(
        gcx: Arc<GlobalContext>,
        task_id: &str,
        principal: &str,
    ) -> Result<Self, String> {
        retry_planner_busy(|| Self::capture_once(gcx.clone(), task_id, principal))
            .await
            .map_err(String::from)
    }

    async fn capture_once(
        gcx: Arc<GlobalContext>,
        task_id: &str,
        principal: &str,
    ) -> Result<Self, PlannerProofError> {
        if crate::file_activity::current_actor().is_some_and(|actor| actor != principal) {
            return Err("Task principal does not match the authenticated caller".into());
        }
        let live = gcx.chat_sessions.read().await.get(principal).cloned();
        if let Some(live) = live {
            let session = live.try_lock().map_err(|_| PlannerProofError::Busy)?;
            if session.chat_id != principal
                || !session
                    .thread
                    .task_meta
                    .as_ref()
                    .is_some_and(|meta| meta.role == "planner" && meta.task_id == task_id)
            {
                return Err("Task principal is not a bound planner".into());
            }
            let source = crate::coordination::scope::session_source_root(&session)
                .ok_or("Task planner has no authenticated source project")?;
            let worktree = session.thread.worktree.clone();
            let configured_model = session.thread.model.clone();
            let mut normalized_meta = session.thread.task_meta.clone();
            let mode = session.thread.mode.clone();
            let link_type = session.thread.link_type.clone();
            drop(session);
            crate::chat::trajectories::normalize_legacy_planner_copy(
                gcx.clone(),
                principal,
                &mode,
                link_type.as_deref(),
                &mut normalized_meta,
            )
            .await;
            if !normalized_meta
                .as_ref()
                .is_some_and(|meta| meta.role == "planner")
            {
                return Err("Task principal is a nonauthoritative legacy planner copy".into());
            }
            let source_root = crate::coordination::roots::resolve_source_workspace_root(
                gcx.clone(),
                source.to_str(),
            )
            .await?;
            if let Some(worktree) = &worktree {
                let service = crate::worktrees::service::WorktreeService::new_async(
                    gcx.cache_dir.clone(),
                    source_root.clone(),
                )
                .await?;
                if service.validate_worktree_meta_strict(worktree).await? != *worktree {
                    return Err("Task planner checkout identity changed".into());
                }
            }
            let model = Self::effective_model(&gcx, &configured_model).await?;
            return Ok(Self {
                principal: principal.into(),
                source_root,
                configured_model,
                model,
                origin: PlannerOrigin::Live {
                    session: live,
                    worktree,
                },
            });
        }
        if !crate::chat::trajectories::chat_id_is_planner_for_task(gcx.clone(), principal, task_id)
            .await
        {
            return Err("Task finalization requires an authenticated bound planner".into());
        }
        let path = crate::chat::trajectories::find_trajectory_path(gcx.clone(), principal)
            .await
            .ok_or("Task planner trajectory is unavailable")?;
        let app = AppState::from_gcx(gcx.clone()).await;
        let source_root = crate::coordination::scope::restored_source_root(&app, &path)
            .await
            .ok_or("Task planner trajectory has no authenticated source project")?;
        let path = dunce::canonicalize(path).map_err(|error| error.to_string())?;
        require_regular_task_file(&path).await?;
        let body = crate::coordination::board_bootstrap::read_bounded(
            &path,
            &source_root,
            crate::file_activity::settings().max_work_history_bytes,
        )
        .await
        .map_err(|_| "Task planner trajectory cannot be authenticated")?;
        let value: serde_json::Value =
            serde_json::from_str(&body).map_err(|error| error.to_string())?;
        if value.get("id").and_then(serde_json::Value::as_str) != Some(principal)
            || value
                .get("task_meta")
                .and_then(|value| value.get("task_id"))
                .and_then(serde_json::Value::as_str)
                != Some(task_id)
            || value
                .get("task_meta")
                .and_then(|value| value.get("role"))
                .and_then(serde_json::Value::as_str)
                != Some("planner")
        {
            return Err("Task planner saved binding changed".into());
        }
        let configured_model = value
            .get("model")
            .map_or(Ok(""), |model| {
                model.as_str().ok_or("Task planner saved model is invalid")
            })?
            .to_owned();
        let model = Self::effective_model(&gcx, &configured_model).await?;
        Ok(Self {
            principal: principal.into(),
            source_root,
            configured_model,
            model,
            origin: PlannerOrigin::Persisted {
                path,
                digest: crate::file_activity::digest_of(&body),
            },
        })
    }

    async fn effective_model(
        gcx: &Arc<GlobalContext>,
        configured: &str,
    ) -> Result<crate::caps::BaseModelRecord, PlannerProofError> {
        if !configured.is_empty() {
            if configured.trim().is_empty() {
                return Err("Select a valid model in the planner chat and retry".into());
            }
            return Ok(crate::caps::BaseModelRecord {
                id: configured.into(),
                ..Default::default()
            });
        }
        let caps = gcx.caps_state.read().await.caps.clone();
        caps.and_then(|caps| crate::caps::resolve_chat_model(caps, configured).ok())
            .map(|model| model.base.clone())
            .ok_or_else(|| {
                "No default chat model is available. Select a model in the planner chat and retry"
                    .into()
            })
    }

    async fn validate(
        &self,
        gcx: &Arc<GlobalContext>,
        task_id: &str,
        task_dir: &Path,
    ) -> Result<crate::caps::BaseModelRecord, PlannerProofError> {
        let live = gcx.chat_sessions.read().await.get(&self.principal).cloned();
        match (&self.origin, live) {
            (
                PlannerOrigin::Live {
                    session: accepted,
                    worktree,
                },
                Some(current),
            ) if Arc::ptr_eq(accepted, &current) => {
                let session = current.try_lock().map_err(|_| PlannerProofError::Busy)?;
                if session.chat_id != self.principal
                    || !session
                        .thread
                        .task_meta
                        .as_ref()
                        .is_some_and(|meta| meta.role == "planner" && meta.task_id == task_id)
                    || session.thread.model != self.configured_model
                    || &session.thread.worktree != worktree
                    || crate::coordination::scope::session_source_root(&session)
                        .and_then(|path| dunce::canonicalize(path).ok())
                        .as_ref()
                        != Some(&self.source_root)
                {
                    return Err("Task planner source or task binding changed".into());
                }
                drop(session);
                self.validate_effective_model(gcx).await
            }
            (
                PlannerOrigin::Persisted {
                    path,
                    digest,
                },
                None,
            ) => {
                if !path.starts_with(task_dir) {
                    return Err(
                        "Saved planner does not belong to the accepted task directory".into(),
                    );
                }
                require_regular_task_file(path).await?;
                let body = crate::coordination::board_bootstrap::read_bounded(
                    path,
                    task_dir,
                    crate::file_activity::settings().max_work_history_bytes,
                )
                .await
                .map_err(|_| "Saved task planner identity unavailable")?;
                if crate::file_activity::digest_of(&body) != *digest {
                    return Err("Saved task planner revision changed; retry".into());
                }
                self.validate_effective_model(gcx).await
            }
            _ => Err("Task planner live identity changed; retry".into()),
        }
    }

    async fn validate_effective_model(
        &self,
        gcx: &Arc<GlobalContext>,
    ) -> Result<crate::caps::BaseModelRecord, PlannerProofError> {
        let model = Self::effective_model(gcx, &self.configured_model).await?;
        if model.id != self.model.id {
            return Err("Effective planner model changed; retry".into());
        }
        Ok(model)
    }
}

#[derive(Clone)]
pub struct TaskDirectoryBinding {
    task_id: String,
    task_dir: PathBuf,
    source_root: PathBuf,
    source_identity: std::fs::Metadata,
    task_identity: std::fs::Metadata,
    owner: Option<String>,
    owner_epoch: u64,
    actor: Option<String>,
    principal: TaskPrincipal,
    attempt: Option<super::admission::Attempt>,
    claim: Option<AcceptedTaskClaim>,
}

#[derive(Clone)]
struct AcceptedTaskClaim {
    card_id: String,
    agent_id: String,
    variant: Option<&'static str>,
}

impl std::fmt::Debug for TaskDirectoryBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskDirectoryBinding")
            .field("task_id", &self.task_id)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AcceptedTaskAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcceptedTaskAttempt")
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

pub(crate) fn bound_task_matches(task_id: Option<&str>) -> Result<bool, String> {
    match BOUND_TASK.try_with(|access| access.binding.task_id.clone()) {
        Ok(bound) => match task_id {
            Some(task) if bound == task => Ok(true),
            Some(_) => Err("Task transaction does not match the accepted binding".into()),
            None => Ok(false),
        },
        Err(_) => Ok(false),
    }
}

pub fn bound_task_active() -> bool {
    BOUND_TASK.try_with(|_| ()).is_ok()
}

pub(crate) struct TaskPublicationScope {
    binding: Option<BoundTaskAccess>,
    actor: String,
}

impl TaskPublicationScope {
    pub(crate) fn capture() -> Self {
        Self {
            binding: BOUND_TASK.try_with(Clone::clone).ok(),
            actor: crate::file_activity::current_actor().unwrap_or_default(),
        }
    }

    pub(crate) async fn run<T>(
        &self,
        operation: std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + '_>>,
    ) -> T {
        let Some(binding) = self.binding.clone() else {
            return crate::file_activity::TOOL_ACTOR
                .scope(self.actor.clone(), operation)
                .await;
        };
        crate::file_activity::TOOL_ACTOR
            .scope(self.actor.clone(), BOUND_TASK.scope(binding, operation))
            .await
    }
}

#[derive(Clone)]
struct BoundTaskAccess {
    binding: TaskDirectoryBinding,
    reconciliation: bool,
}

tokio::task_local! {
    static BOUND_TASK: BoundTaskAccess;
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub static TASK_BOARD_LOCK_WAIT: Arc<tokio::sync::Notify>;
    pub static BEFORE_PLANNER_BOOTSTRAP_PUBLISH: Arc<tokio::sync::Notify>;
}

impl TaskDirectoryBinding {
    pub(crate) async fn acknowledge_custody_reply<F, T>(
        &self,
        gcx: Arc<GlobalContext>,
        planner: &str,
        updater: F,
    ) -> Result<T, String>
    where
        F: FnOnce(&mut TaskBoard) -> Result<T, String>,
    {
        self.validate_identity()?;
        let mut binding = self.clone();
        let board = read_board_from_dir(&gcx, &binding.task_dir).await?;
        if !board.planner_binding_is_current(planner) {
            return Err("Reply planner is no longer in board custody".into());
        }
        binding.owner_epoch = board.owner_epoch;
        binding.owner = board.owner_chat_id;
        let access = BoundTaskAccess {
            binding,
            reconciliation: true,
        };
        BOUND_TASK
            .scope(
                access,
                update_board_atomic_with_reviewer(
                    gcx,
                    &self.task_id,
                    BoardWriter::BoundPlanner(
                        crate::file_activity::current_actor().unwrap_or_else(|| planner.into()),
                    ),
                    |board, _| {
                        if board.planner_binding_is_current(planner) {
                            Ok(())
                        } else {
                            Err("Reply planner custody changed".into())
                        }
                    },
                    |board, _| updater(board),
                ),
            )
            .await
            .map(|(_, value)| value)
    }

    pub(crate) async fn capture(
        gcx: Arc<GlobalContext>,
        source_root: &Path,
        task_id: &str,
    ) -> Result<Self, String> {
        let principal = match crate::file_activity::current_actor() {
            Some(actor) => TaskPrincipal::OwnerPlanner(
                PlannerProof::capture(gcx.clone(), task_id, &actor).await?,
            ),
            None => TaskPrincipal::Internal,
        };
        Self::capture_as(gcx, source_root, task_id, principal).await
    }

    async fn capture_as(
        gcx: Arc<GlobalContext>,
        source_root: &Path,
        task_id: &str,
        principal: TaskPrincipal,
    ) -> Result<Self, String> {
        validate_task_id(task_id)?;
        let source_root = crate::coordination::roots::resolve_source_workspace_root(
            gcx.clone(),
            Some(&source_root.to_string_lossy()),
        )
        .await?;
        let task_dir = find_task_dir(gcx.clone(), task_id).await?;
        let canonical = dunce::canonicalize(&task_dir).map_err(|e| e.to_string())?;
        let local = source_root.join(".refact/tasks").join(task_id);
        let global = gcx.config_dir.join("tasks").join(task_id);
        let accepted = [local, global]
            .into_iter()
            .find(|path| dunce::canonicalize(path).ok().as_ref() == Some(&canonical))
            .ok_or("Task directory does not belong to the accepted source project")?;
        for path in accepted.ancestors().take(3) {
            require_regular_directory(path).await?;
        }
        let actor = crate::file_activity::current_actor();
        if let TaskPrincipal::OwnerPlanner(proof) | TaskPrincipal::BoundPlanner(proof) = &principal
        {
            if proof.source_root != source_root {
                return Err("Task planner does not belong to the accepted source project".into());
            }
        }
        let identity = std::fs::metadata(&canonical).map_err(|e| e.to_string())?;
        let guard = board_lock::acquire_board(&canonical).await?;
        if guard.dir() != canonical || !same_directory_identity(&identity, &canonical)? {
            return Err("Accepted task directory changed before capture".into());
        }
        require_regular_task_file(&canonical.join("board.yaml")).await?;
        let board = read_board_from_dir(&gcx, &canonical).await?;
        if let TaskPrincipal::OwnerPlanner(proof) = &principal {
            if board.owner_chat_id.is_some() {
                board.require_owner(&proof.principal)?;
            }
        }
        if guard.dir() != canonical || !same_directory_identity(&identity, &canonical)? {
            return Err("Accepted task directory changed during capture".into());
        }
        let binding = Self {
            task_id: task_id.into(),
            task_identity: std::fs::metadata(&canonical).map_err(|e| e.to_string())?,
            source_identity: std::fs::metadata(&source_root).map_err(|e| e.to_string())?,
            task_dir: canonical,
            source_root,
            owner_epoch: board.owner_epoch,
            owner: board.owner_chat_id,
            actor,
            principal,
            attempt: None,
            claim: None,
        };
        drop(guard);
        binding.validate_identity()?;
        Ok(binding)
    }

    pub async fn scope<F: std::future::Future>(&self, future: F) -> F::Output {
        BOUND_TASK
            .scope(
                BoundTaskAccess {
                    binding: self.clone(),
                    reconciliation: false,
                },
                future,
            )
            .await
    }

    pub(crate) fn with_attempt(
        &self,
        attempt: &super::admission::Attempt,
        card_id: &str,
        agent_id: &str,
        variant: Option<&'static str>,
    ) -> Self {
        let mut binding = self.clone();
        binding.attempt = Some(attempt.clone());
        binding.claim = Some(AcceptedTaskClaim {
            card_id: card_id.into(),
            agent_id: agent_id.into(),
            variant,
        });
        binding
    }

    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn task_dir(&self) -> &Path {
        &self.task_dir
    }

    pub fn source_root(&self) -> &Path {
        &self.source_root
    }

    pub(crate) fn validate_task(&self, task_id: &str) -> Result<(), String> {
        if self.task_id != task_id {
            return Err("Accepted task identity does not match the transaction".into());
        }
        self.validate_identity()
    }

    fn validate_identity(&self) -> Result<(), String> {
        if dunce::canonicalize(&self.task_dir).ok().as_ref() != Some(&self.task_dir)
            || !same_directory_identity(&self.task_identity, &self.task_dir)?
            || !same_directory_identity(&self.source_identity, &self.source_root)?
        {
            return Err(
                "Accepted task directory changed; claim retained for reconciliation".into(),
            );
        }
        Ok(())
    }

    fn require_owner(&self, board: &TaskBoard) -> Result<(), String> {
        let bootstrap =
            self.owner.is_none() && self.actor.is_some() && board.owner_chat_id == self.actor;
        if (board.owner_chat_id != self.owner && !bootstrap)
            || (self.attempt.is_some()
                && Some(board.owner_epoch)
                    != if bootstrap {
                        self.owner_epoch.checked_add(1)
                    } else {
                        Some(self.owner_epoch)
                    })
        {
            return Err("Accepted task owner changed; claim retained for reconciliation".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct AcceptedTaskAttempt {
    binding: TaskDirectoryBinding,
    attempt: super::admission::Attempt,
    original: BoardCard,
    agent_id: String,
    variant: Option<&'static str>,
    pre_session: Arc<std::sync::Mutex<Option<(u64, BoardCard)>>>,
    pub(crate) restart_origin: Option<super::types::PreSessionFailure>,
}

impl AcceptedTaskAttempt {
    pub(crate) fn new(
        binding: &TaskDirectoryBinding,
        original: &BoardCard,
        agent_id: &str,
        attempt: super::admission::Attempt,
        variant: Option<&'static str>,
    ) -> Self {
        Self {
            binding: binding.clone(),
            attempt,
            original: original.clone(),
            agent_id: agent_id.into(),
            variant,
            pre_session: Default::default(),
            restart_origin: None,
        }
    }

    pub(crate) fn record_pre_session(&self, board: &TaskBoard) {
        let evidence = board
            .get_card(&self.original.id)
            .filter(|card| {
                card.column == "doing"
                    && card.agent_chat_id.as_deref() == Some(self.attempt.chat_id())
                    && card.assignee.as_deref() == Some(&self.agent_id)
            })
            .and_then(|card| Some((*board.card_attempt_generations.get(&card.id)?, card.clone())));
        *self.pre_session.lock().unwrap_or_else(|e| e.into_inner()) = evidence;
    }

    pub(crate) fn before_session_creation(&self, board: &TaskBoard) -> Result<(), String> {
        let mut evidence = self.pre_session.lock().unwrap_or_else(|e| e.into_inner());
        let (generation, expected) = evidence
            .as_ref()
            .ok_or("Missing pre-session setup identity")?;
        let card = board
            .get_card(&expected.id)
            .ok_or("Accepted setup card removed")?;
        if !self.attempt.is_current()
            || board.card_attempt_generations.get(&expected.id) != Some(generation)
            || card.column != "doing"
            || card.assignee != expected.assignee
            || card.agent_chat_id != expected.agent_chat_id
            || card.agent_worktree != expected.agent_worktree
            || card.agent_worktree_name != expected.agent_worktree_name
            || card.agent_branch != expected.agent_branch
            || card.paused_at.is_some()
            || card.paused_by.is_some()
            || board
                .card_claim(&card.id)
                .is_some_and(|claim| claim.claimant_chat_id != self.attempt.chat_id())
        {
            return Err("Pre-session setup binding changed before session creation".into());
        }
        evidence.take();
        Ok(())
    }

    pub(crate) async fn reconcile(
        &self,
        gcx: Arc<GlobalContext>,
        restore_original: bool,
        error: &str,
    ) -> Result<(), String> {
        let busy = planner_proof_busy(error);
        let pre_session = self
            .pre_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let restore_original = restore_original
            && (self.restart_origin.is_none()
                || pre_session.as_ref().is_some_and(|(_, expected)| {
                    expected.agent_worktree == self.original.agent_worktree
                        && expected.agent_worktree_name == self.original.agent_worktree_name
                        && expected.agent_branch == self.original.agent_branch
                }));
        let access = BoundTaskAccess {
            binding: self.binding.clone(),
            reconciliation: true,
        };
        BOUND_TASK.scope(access, async {
            let reason: String = error.chars().take(300).collect();
            update_board_atomic_with_reviewer(
                gcx, &self.binding.task_id, BoardWriter::Internal, |_, _| Ok(()), |board, _| {
                    if !self.attempt.owns_setup() {
                        return Err("Accepted task attempt changed; reconciliation required".into());
                    }
                    let generation = board.card_attempt_generations.get(&self.original.id).copied();
                    let restored_receipt = if let (true, Some(origin)) = (restore_original, &self.restart_origin) {
                        if board.pre_session_failures.get(&self.original.id) != Some(origin)
                            || board.owner_epoch != origin.owner_epoch || board.owner_chat_id.as_ref() != Some(&origin.planner_chat_id) {
                            return Err("Restart origin changed before rollback; inspect the retained setup".into());
                        }
                        let mut restored = origin.clone();
                        restored.generation = next_card_attempt_generation(board)?;
                        Some(restored)
                    } else { None };
                    let failure = if let Some((expected_generation, expected)) = pre_session.as_ref() {
                        let card = board.get_card(&self.original.id).ok_or("Accepted card removed")?;
                        if generation != Some(*expected_generation) || card.agent_worktree != expected.agent_worktree
                            || card.agent_worktree_name != expected.agent_worktree_name || card.agent_branch != expected.agent_branch
                            || card.paused_at.is_some() || card.paused_by.is_some() || board.card_claim(&card.id).is_some() {
                            return Err("Accepted setup changed; retained for owning planner inspection".into());
                        }
                        board.owner_chat_id.as_ref().filter(|owner| self.binding.actor.as_ref() == Some(*owner)).map(|owner| {
                            Ok::<_, String>(super::types::PreSessionFailure {
                                planner_chat_id: owner.clone(), owner_epoch: board.owner_epoch,
                                agent_id: self.agent_id.clone(), chat_id: self.attempt.chat_id().into(),
                                generation: next_card_attempt_generation(board)?, worktree_name: card.agent_worktree_name.clone(),
                                worktree_path: card.agent_worktree.clone(), branch: card.agent_branch.clone(),
                            })
                        }).transpose()?
                    } else { None };
                    let card = board.get_card_mut(&self.original.id)
                        .ok_or("Accepted task card was removed; reconciliation required")?;
                    if card.column != "doing" {
                        return Err("Accepted task claim is no longer current".into());
                    }
                    if busy && self.variant.is_some() {
                        let matches = if let Some(key) = self.variant {
                            card.ab_variants.as_ref().filter(|variants| variants.winner.is_none())
                                .and_then(|variants| variants.variant(key))
                                .is_some_and(|variant| variant.chat_id == self.attempt.chat_id()
                                    && variant.agent_id == self.agent_id && variant.finish.is_none())
                        } else {
                            card.agent_chat_id.as_deref() == Some(self.attempt.chat_id())
                                && card.assignee.as_deref() == Some(self.agent_id.as_str())
                        };
                        if !matches {
                            return Err("Accepted task claim was replaced".into());
                        }
                        card.attention = Some(super::types::CardAttention {
                            kind: "no_session".into(),
                            reason: "Planner busy during agent setup; inspect and restart from the owning planner".into(),
                            since: Utc::now().to_rfc3339(),
                            count: 1,
                        });
                        card.status_updates.push(super::types::StatusUpdate {
                            timestamp: Utc::now().to_rfc3339(),
                            message: "Planner busy during setup; claim and checkout retained. Inspect and restart_agent from the owning planner.".into(),
                        });
                        return Ok(());
                    }
                    if let Some(key) = self.variant {
                        let variant = card.ab_variants.as_mut()
                            .filter(|variants| variants.winner.is_none())
                            .and_then(|variants| variants.variant_mut(key))
                            .filter(|variant| variant.agent_id == self.agent_id
                                && variant.chat_id == self.attempt.chat_id() && variant.finish.is_none())
                            .ok_or("Accepted A/B claim was replaced")?;
                        variant.finish = Some(super::types::AbVariantFinish {
                            success: false, final_report: format!("A/B setup failed: {reason}"),
                            completed_at: Utc::now().to_rfc3339(), ..Default::default()
                        });
                    } else {
                        if card.assignee.as_deref() != Some(self.agent_id.as_str())
                            || card.agent_chat_id.as_deref() != Some(self.attempt.chat_id())
                        {
                            return Err("Accepted task claim was replaced".into());
                        }
                        if restore_original {
                            card.assignee = self.original.assignee.clone();
                            card.agent_chat_id = self.original.agent_chat_id.clone();
                            card.column = self.original.column.clone();
                            card.started_at = self.original.started_at.clone();
                            card.completed_at = self.original.completed_at.clone();
                            card.final_report = self.original.final_report.clone();
                            card.final_report_structured = self.original.final_report_structured.clone();
                            card.agent_worktree = self.original.agent_worktree.clone();
                            card.agent_worktree_name = self.original.agent_worktree_name.clone();
                            card.agent_branch = self.original.agent_branch.clone();
                            card.base_branch = self.original.base_branch.clone();
                            card.base_commit = self.original.base_commit.clone();
                        } else {
                            card.column = "failed".into();
                            card.completed_at = Some(Utc::now().to_rfc3339());
                            card.final_report = Some(format!("Agent setup failed: {reason}"));
                        }
                    }
                    let disposition = if let Some(receipt) = restored_receipt.as_ref().or(failure.as_ref().filter(|_| !restore_original)) {
                        if receipt.worktree_name.is_some() { "No worker session started; checkout retained. Inspect and restart from the owning planner (mode=resume)." }
                        else { "No worker session or linked checkout. Inspect and restart from the owning planner (mode=fresh)." }
                    } else if card.agent_worktree.is_some() { "Checkout retained for inspection." } else { "Inspect the card in its owning planner." };
                    card.status_updates.push(super::types::StatusUpdate {
                        timestamp: Utc::now().to_rfc3339(),
                        message: format!("Agent setup failed: {reason}. {disposition}"),
                    });
                    if let Some(failure) = restored_receipt.or(failure.filter(|_| !restore_original)) {
                        board.pre_session_failures.insert(self.original.id.clone(), failure);
                    }
                    Ok(())
                },
            ).await.map(|_| ())
        }).await
    }
}

pub struct PinnedTaskRead {
    dir: PathBuf,
    identity: std::fs::Metadata,
}

impl PinnedTaskRead {
    pub async fn capture(dir: PathBuf) -> Result<Self, String> {
        let identity = fs::symlink_metadata(&dir)
            .await
            .map_err(|error| error.to_string())?;
        if !identity.is_dir() || identity.file_type().is_symlink() {
            return Err("Task directory is not a regular directory".into());
        }
        let pin = Self {
            dir,
            identity,
        };
        pin.validate().await?;
        Ok(pin)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub async fn validate(&self) -> Result<(), String> {
        let canonical = fs::canonicalize(&self.dir)
            .await
            .map_err(|error| error.to_string())?;
        if dunce::simplified(&canonical) != self.dir
            || !same_directory_identity(&self.identity, &self.dir)?
        {
            return Err("Task directory changed during the read".into());
        }
        Ok(())
    }

    pub async fn load_meta(&self, task_id: &str) -> Result<TaskMeta, String> {
        let path = self.dir.join("meta.yaml");
        require_regular_task_file(&path).await?;
        let meta = load_task_meta_from_path(&path).await?;
        if meta.id != task_id {
            return Err("Task metadata identity changed".into());
        }
        self.validate().await?;
        Ok(meta)
    }

    pub async fn load_board(&self, gcx: &GlobalContext) -> Result<TaskBoard, String> {
        require_regular_task_file(&self.dir.join("board.yaml")).await?;
        let board = read_board_from_dir(gcx, &self.dir).await?;
        self.validate().await?;
        Ok(board)
    }
}

pub(crate) fn same_directory_identity(
    before: &std::fs::Metadata,
    path: &Path,
) -> Result<bool, String> {
    let after = std::fs::symlink_metadata(path)
        .map_err(|e| format!("Accepted directory unavailable; reconciliation required: {e}"))?;
    if !after.is_dir()
        || after.file_type().is_symlink()
        || before.created().ok() != after.created().ok()
    {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != after.dev() || before.ino() != after.ino() {
            return Ok(false);
        }
    }
    #[cfg(not(unix))]
    if before.created().is_err() || after.created().is_err() {
        return Err("Accepted directory identity is unavailable".into());
    }
    Ok(true)
}

async fn require_regular_directory(path: &Path) -> Result<(), String> {
    check_regular_directory(path)
        .await
        .map_err(|error| error.to_string())
}

async fn check_regular_directory(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path).await?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Unsafe accepted task directory alias",
        ));
    }
    Ok(())
}

pub async fn require_regular_task_file(path: &Path) -> Result<(), String> {
    check_regular_task_file(path)
        .await
        .map_err(|error| error.to_string())
}

async fn check_regular_task_file(path: &Path) -> std::io::Result<()> {
    let observed = fs::symlink_metadata(path).await;
    check_observed_task_file(path, observed).await
}

/// Judge the task file at `path` from `observed`, an lstat of it.
async fn check_observed_task_file(
    path: &Path,
    observed: std::io::Result<std::fs::Metadata>,
) -> std::io::Result<()> {
    let meta = settled_task_file_observation(path, observed).await?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Accepted task file is not a regular non-symlink file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Accepted task file kept being replaced while it was checked",
            ));
        }
        if meta.nlink() != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Accepted task file has an unsafe hardlink alias",
            ));
        }
    }
    #[cfg(windows)]
    if task_meta_windows_link_count(path)
        .await
        .map_err(std::io::Error::other)?
        != 1
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Accepted task file has an unsafe hardlink alias",
        ));
    }
    Ok(())
}

/// lstat resolves a name before it reads the inode, so it can report the file that a writer's
/// atomic rename has just replaced, with no links left. Such an observation says nothing about
/// the file now named `path`: look again (bounded) rather than mistake it for a hard-link alias.
#[cfg(unix)]
async fn settled_task_file_observation(
    path: &Path,
    mut observed: std::io::Result<std::fs::Metadata>,
) -> std::io::Result<std::fs::Metadata> {
    use std::os::unix::fs::MetadataExt;
    for pause_ms in [1, 4, 16] {
        if !observed.as_ref().is_ok_and(|meta| meta.nlink() == 0) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(pause_ms)).await;
        observed = fs::symlink_metadata(path).await;
    }
    observed
}

#[cfg(not(unix))]
async fn settled_task_file_observation(
    _path: &Path,
    observed: std::io::Result<std::fs::Metadata>,
) -> std::io::Result<std::fs::Metadata> {
    observed
}

async fn resolve_bound_task_dir(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    access: &BoundTaskAccess,
) -> Result<PathBuf, String> {
    access.binding.validate_task(task_id)?;
    for path in access.binding.task_dir.ancestors().take(3) {
        require_regular_directory(path).await?;
    }
    if !access.reconciliation {
        crate::coordination::roots::resolve_source_workspace_root(
            gcx,
            Some(&access.binding.source_root.to_string_lossy()),
        )
        .await
        .map_err(|e| format!("Accepted task source is no longer authorized: {e}"))?;
        if crate::file_activity::current_actor() != access.binding.actor {
            return Err("Accepted task principal changed".into());
        }
    }
    Ok(access.binding.task_dir.clone())
}

pub async fn get_tasks_dir(gcx: Arc<GlobalContext>) -> Result<PathBuf, String> {
    let project_dirs = get_project_dirs(gcx).await;
    let workspace_root = project_dirs.first().ok_or("No workspace folder found")?;
    Ok(workspace_root.join(".refact").join(TASKS_DIR))
}

pub async fn get_global_tasks_dir(gcx: Arc<GlobalContext>) -> PathBuf {
    let config_dir = gcx.config_dir.clone();
    config_dir.join(TASKS_DIR)
}

pub async fn get_all_tasks_dirs(gcx: Arc<GlobalContext>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = get_project_dirs(gcx.clone())
        .await
        .into_iter()
        .map(|p| p.join(".refact").join(TASKS_DIR))
        .filter(|p| p.exists())
        .collect();

    let global_dir = get_global_tasks_dir(gcx).await;
    if global_dir.exists() {
        dirs.push(global_dir);
    }

    dirs
}

pub async fn find_task_dir(gcx: Arc<GlobalContext>, task_id: &str) -> Result<PathBuf, String> {
    validate_task_id(task_id)?;
    if let Ok(access) = BOUND_TASK.try_with(Clone::clone) {
        return resolve_bound_task_dir(gcx, task_id, &access).await;
    }
    for tasks_dir in get_all_tasks_dirs(gcx).await {
        let candidate = tasks_dir.join(task_id);
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }
    Err(format!("Task not found: {}", task_id))
}

#[derive(Debug)]
pub enum TaskDirLookupError {
    InvalidId(String),
    NotFound(String),
    Other(String),
}

pub async fn find_task_dir_for_mutation(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<PathBuf, TaskDirLookupError> {
    validate_task_id(task_id).map_err(TaskDirLookupError::InvalidId)?;
    if let Ok(access) = BOUND_TASK.try_with(Clone::clone) {
        return resolve_bound_task_dir(gcx, task_id, &access)
            .await
            .map_err(TaskDirLookupError::Other);
    }
    let global_dir = get_global_tasks_dir(gcx.clone()).await;
    let project_dirs = get_project_dirs(gcx).await;
    let task_dirs = project_dirs
        .into_iter()
        .map(|root| root.join(".refact").join(TASKS_DIR))
        .chain(std::iter::once(global_dir));
    let mut failure = None;
    for dir in task_dirs {
        let candidate = dir.join(task_id);
        match fs::metadata(&candidate).await {
            Ok(metadata) if metadata.is_dir() => return Ok(candidate),
            Ok(_) => {
                failure.get_or_insert_with(|| {
                    format!("Expected task directory at {}", candidate.display())
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                failure.get_or_insert_with(|| {
                    format!(
                        "Failed to inspect task directory {}: {error}",
                        candidate.display()
                    )
                });
            }
        }
    }
    Err(match failure {
        Some(message) => TaskDirLookupError::Other(message),
        None => TaskDirLookupError::NotFound(format!("Task not found: {task_id}")),
    })
}

pub async fn ensure_tasks_dir(gcx: Arc<GlobalContext>) -> Result<PathBuf, String> {
    let dir = get_tasks_dir(gcx).await?;
    if !dir.exists() {
        fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
    }
    Ok(dir)
}

pub fn validate_task_id(task_id: &str) -> Result<(), String> {
    if task_id.is_empty() {
        return Err("Task ID cannot be empty".into());
    }
    if task_id.len() > 128 {
        return Err("Task ID too long".into());
    }
    if !task_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(
            "Task ID must contain only alphanumeric characters, hyphens, or underscores".into(),
        );
    }
    Ok(())
}

pub async fn list_tasks(gcx: Arc<GlobalContext>) -> Result<Vec<TaskMeta>, String> {
    let tasks_dirs = get_all_tasks_dirs(gcx.clone()).await;

    let mut tasks = vec![];
    let mut seen_ids = HashSet::new();

    for tasks_dir in tasks_dirs {
        if !tasks_dir.exists() {
            continue;
        }

        match super::index::list_tasks_from_index_or_rebuild(&tasks_dir).await {
            Ok(metas) => {
                for meta in metas {
                    if seen_ids.insert(meta.id.clone()) {
                        tasks.push(meta);
                    }
                }
            }
            Err(e) => warn!("Failed to list tasks from {:?}: {}", tasks_dir, e),
        }
    }

    tasks.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(tasks)
}

async fn load_task_meta_from_path(path: &PathBuf) -> Result<TaskMeta, String> {
    let content = fs::read_to_string(path).await.map_err(|e| e.to_string())?;
    serde_yaml::from_str(&content).map_err(|e| e.to_string())
}

pub async fn load_task_meta(gcx: Arc<GlobalContext>, task_id: &str) -> Result<TaskMeta, String> {
    if BOUND_TASK.try_with(|_| ()).is_ok() {
        let (task_dir, _guard) = locked_task_dir(gcx, task_id).await?;
        let meta_path = task_dir.join("meta.yaml");
        require_regular_task_file(&meta_path).await?;
        let meta = load_task_meta_from_path(&meta_path).await?;
        if meta.id != task_id {
            return Err("Accepted task metadata identity changed".into());
        }
        return Ok(meta);
    }
    let task_dir = find_task_dir(gcx, task_id).await?;
    load_task_meta_from_path(&task_dir.join("meta.yaml")).await
}

#[cfg(windows)]
async fn task_meta_windows_link_count(path: &Path) -> Result<u32, String> {
    use std::os::windows::io::AsRawHandle;

    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path)?;
        windows_file_link_count(file.as_raw_handle())
    })
    .await
    .map_err(|error| format!("Failed to query task metadata links: {error}"))?
    .map_err(|error| format!("Failed to query task metadata links: {error}"))
}

#[cfg(windows)]
fn windows_file_link_count(handle: std::os::windows::io::RawHandle) -> std::io::Result<u32> {
    #[repr(C)]
    #[derive(Default)]
    struct FileStandardInfo {
        allocation_size: i64,
        end_of_file: i64,
        number_of_links: u32,
        delete_pending: u8,
        directory: u8,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: std::os::windows::io::RawHandle,
            class: i32,
            info: *mut std::ffi::c_void,
            size: u32,
        ) -> i32;
    }

    const FILE_STANDARD_INFO_CLASS: i32 = 1;
    let mut info = FileStandardInfo::default();
    let result = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FILE_STANDARD_INFO_CLASS,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of::<FileStandardInfo>() as u32,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.number_of_links)
}

pub async fn save_task_meta(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    meta: &TaskMeta,
) -> Result<(), String> {
    let (task_dir, _guard) = locked_task_dir(gcx, task_id)
        .await
        .map_err(|error| format!("Failed to lock task metadata {task_id}: {error}"))?;
    let meta_path = task_dir.join("meta.yaml");
    let permissions = match fs::symlink_metadata(&meta_path).await {
        Ok(metadata) => {
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(format!(
                    "Task metadata is not a regular non-symlink file: {}",
                    meta_path.display()
                ));
            }
            #[cfg(unix)]
            let link_count = {
                use std::os::unix::fs::MetadataExt;
                metadata.nlink()
            };
            #[cfg(windows)]
            let link_count = u64::from(task_meta_windows_link_count(&meta_path).await.map_err(
                |error| {
                    format!(
                        "Failed to inspect task metadata {}: {error}",
                        meta_path.display()
                    )
                },
            )?);
            #[cfg(any(unix, windows))]
            if link_count != 1 {
                return Err(format!(
                    "Atomic publication of hardlinked task metadata is unsupported: {}",
                    meta_path.display()
                ));
            }
            #[cfg(not(any(unix, windows)))]
            return Err(format!(
                "Atomic publication of task metadata is unsupported on this platform: {}",
                meta_path.display()
            ));
            #[cfg(any(unix, windows))]
            {
                Some(metadata.permissions())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "Failed to inspect task metadata {}: {error}",
                meta_path.display()
            ));
        }
    };
    let content = serde_yaml::to_string(meta).map_err(|error| {
        format!(
            "Failed to serialize task metadata {}: {error}",
            meta_path.display()
        )
    })?;
    crate::file_activity::write_temp_then_rename(&meta_path, content.as_bytes(), permissions)
        .await
        .map_err(|error| {
            format!(
                "Failed to publish task metadata {}: {error}",
                meta_path.display()
            )
        })?;
    crate::file_activity::sync_dir(&task_dir)
        .await
        .map_err(|error| {
            format!(
                "Task metadata {} was published but directory sync failed: {error}",
                meta_path.display()
            )
        })?;
    if let Some(tasks_dir) = task_dir.parent() {
        super::index::upsert_task_index_entry(tasks_dir, meta)
            .await
            .map_err(|error| {
                format!(
                    "Task metadata {} was published but index update failed: {error}",
                    meta_path.display()
                )
            })?;
    }
    Ok(())
}

pub async fn load_board(gcx: Arc<GlobalContext>, task_id: &str) -> Result<TaskBoard, String> {
    if BOUND_TASK.try_with(|_| ()).is_ok() {
        let (dir, _guard, board) = validated_task_read(gcx.clone(), task_id).await?;
        verify_locked_location(gcx, task_id, &dir).await?;
        return board.ok_or_else(|| "Bound task board missing after validation".into());
    }
    let task_dir = find_task_dir(gcx.clone(), task_id).await?;
    read_board_from_dir(&gcx, &task_dir).await
}

pub async fn load_board_unlocked(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<TaskBoard, String> {
    let task_dir = find_task_dir(gcx.clone(), task_id).await?;
    read_board_from_dir(&gcx, &task_dir).await
}

pub async fn load_board_locked(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    guard: &BoardLockGuard,
) -> Result<TaskBoard, String> {
    validate_task_id(task_id)?;
    if !guard.guards(BOARD_LOCK_FILE) {
        return Err("Task validation requires its board lock".into());
    }
    let publication = gcx.task_card_states.begin_execution_publication(guard);
    let result: Result<_, String> = async {
        let board = validate_locked_task_dir(gcx.clone(), task_id, guard).await?;
        verify_locked_location(gcx.clone(), task_id, guard.dir()).await?;
        Ok(board)
    }
    .await;
    let board = match result {
        Ok(board) => board,
        Err(error) => {
            publication.reconcile_failed_operation(&gcx).await;
            return Err(error);
        }
    };
    let board = match board {
        Some(checked) => {
            match read_verified_board(&gcx, guard).await {
                Ok((observed, _))
                    if serde_yaml::to_value(&observed).ok()
                        == serde_yaml::to_value(&checked).ok() =>
                {
                    #[cfg(any(test, feature = "test-support"))]
                    board_test_gate(&BOARD_BEFORE_PUBLISH).await;
                    if !publication.publish(&observed) {
                        publication.cache.request_reconcile(guard.dir());
                    }
                }
                Ok(_) => publication.verification_failed(&gcx, board_replaced()),
                Err(error) => publication.verification_failed(&gcx, error),
            }
            return Ok(checked);
        }
        None => match read_verified_board(&gcx, guard).await {
            Ok((board, _)) => board,
            Err(error) => {
                publication.verification_failed(&gcx, error);
                return read_board_from_dir(&gcx, guard.dir()).await;
            }
        },
    };
    #[cfg(any(test, feature = "test-support"))]
    board_test_gate(&BOARD_BEFORE_PUBLISH).await;
    if !publication.publish(&board) {
        publication.cache.request_reconcile(guard.dir());
    }
    Ok(board)
}

async fn verify_locked_location(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    dir: &Path,
) -> Result<(), String> {
    let task_dir = find_task_dir(gcx, task_id).await?;
    if dunce::canonicalize(task_dir).map_err(|error| error.to_string())? != dir {
        return Err("Board read attempted under a different task lock domain".into());
    }
    Ok(())
}

async fn read_board_from_dir(gcx: &GlobalContext, task_dir: &Path) -> Result<TaskBoard, String> {
    read_board_with_provenance(gcx, task_dir)
        .await
        .map(|(board, _)| board)
}

/// Check durable worker reservations even when their trajectory vanished.
/// These are atomic board snapshots; do not acquire a board lock while the
/// caller is in the trajectory mutation scope.
pub(crate) async fn worker_chat_reserved(
    gcx: Arc<GlobalContext>,
    chat_id: &str,
) -> Result<bool, String> {
    for root in get_all_tasks_dirs(gcx.clone()).await {
        check_regular_directory(&root)
            .await
            .map_err(|e| e.to_string())?;
        let mut entries = fs::read_dir(&root).await.map_err(|e| e.to_string())?;
        while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
            let Some(task) = entry.file_name().into_string().ok() else {
                continue;
            };
            if validate_task_id(&task).is_err()
                || !entry.file_type().await.map_err(|e| e.to_string())?.is_dir()
            {
                continue;
            }
            let dir = entry.path();
            match check_regular_task_file(&dir.join("board.yaml")).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
            }
            let board = read_board_from_dir(&gcx, &dir).await?;
            if board.retired_workers.contains_key(chat_id)
                || board
                    .card_claims
                    .values()
                    .any(|claim| claim.claimant_chat_id == chat_id)
                || board
                    .pre_session_failures
                    .values()
                    .any(|failure| failure.chat_id == chat_id)
                || board.cards.iter().any(|card| {
                    card.agent_chat_id.as_deref() == Some(chat_id)
                        || card
                            .team_members
                            .iter()
                            .any(|member| member.agent_chat_id.as_deref() == Some(chat_id))
                        || card.ab_variants.as_ref().is_some_and(|variants| {
                            [&variants.a, &variants.b]
                                .iter()
                                .any(|variant| variant.chat_id == chat_id)
                        })
                })
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(crate) async fn execution_refresh_candidates(
    gcx: &GlobalContext,
    tasks_root: &Path,
) -> HashSet<String> {
    let mut tasks = gcx.task_card_states.projected_tasks(tasks_root);
    if check_regular_directory(tasks_root).await.is_err() {
        return tasks;
    }
    if let Ok(mut entries) = fs::read_dir(tasks_root).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Some(task_id) = entry.file_name().into_string().ok() else {
                continue;
            };
            if validate_task_id(&task_id).is_ok()
                && entry.file_type().await.is_ok_and(|kind| kind.is_dir())
                && fs::symlink_metadata(entry.path().join("board.yaml"))
                    .await
                    .is_ok_and(|metadata| metadata.is_file())
            {
                tasks.insert(task_id);
            }
        }
    }
    tasks
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub static REFRESH_BOARD_READ_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    pub static BOARD_INVALID_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static BOARD_BEFORE_PUBLISH: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    pub static BOARD_AFTER_WRITE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    pub static BOARD_AFTER_WRITE_VERIFIED: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static BOARD_WORKSPACE_NORMALIZE: Box<dyn Fn() + Send + Sync>;
    static BOARD_TRANSIENT_READ: bool;
    static BOARD_FINAL_IDENTITY: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
    static UNLOCKED_BOARD_READ_GATE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[cfg(test)]
pub(crate) async fn test_load_bound_board(gcx: Arc<GlobalContext>, root: &Path, id: &str) {
    let binding = TaskDirectoryBinding::capture_as(gcx.clone(), root, id, TaskPrincipal::Internal)
        .await
        .unwrap();
    let guard = board_lock::acquire_board(&binding.task_dir).await.unwrap();
    BOUND_TASK
        .scope(
            BoundTaskAccess {
                binding,
                reconciliation: true,
            },
            load_board_locked(gcx, id, &guard),
        )
        .await
        .unwrap();
}

#[derive(Debug)]
pub enum ExecutionRefreshError {
    Invalid(String),
    Retry(String),
}

#[cfg(any(test, feature = "test-support"))]
pub async fn refresh_execution_board_at(
    gcx: &GlobalContext,
    tasks_root: &Path,
    task_id: &str,
) -> Result<(), ExecutionRefreshError> {
    refresh_execution_board(gcx, tasks_root, task_id, None, None).await
}

pub async fn refresh_execution_board(
    gcx: &GlobalContext,
    tasks_root: &Path,
    task_id: &str,
    lock_limit: Option<std::time::Duration>,
    watcher: Option<&tokio_util::sync::CancellationToken>,
) -> Result<(), ExecutionRefreshError> {
    use ExecutionRefreshError::{Invalid, Retry};

    validate_task_id(task_id).map_err(Invalid)?;
    let task_dir = tasks_root.join(task_id);
    let cache = &gcx.task_card_states;
    let previous = cache.execution_at(&task_dir);
    let resolve_error = |error: std::io::Error, expected: Option<&Arc<TaskBoard>>| {
        if source_unavailable(&error) {
            match revoke_board(gcx, &task_dir, expected, &error) {
                Ok(()) => Invalid(error.to_string()),
                Err(()) => Retry(format!("Projection changed during source check: {error}")),
            }
        } else {
            Retry(error.to_string())
        }
    };
    let check_directories = || async {
        check_regular_directory(tasks_root).await?;
        check_regular_directory(&task_dir).await
    };
    let checked = check_directories().await;
    #[cfg(any(test, feature = "test-support"))]
    if checked.is_err() {
        board_test_gate(&BOARD_INVALID_GATE).await;
    }
    checked.map_err(|error| resolve_error(error, previous.as_ref()))?;
    let guard = match board_lock::acquire_with_limit(&task_dir, BOARD_LOCK_FILE, lock_limit).await {
        Ok(guard) => guard,
        Err(error) => {
            let current = cache.execution_at(&task_dir);
            let source = async {
                check_directories().await?;
                check_regular_task_file(&task_dir.join("board.yaml")).await
            }
            .await;
            source.map_err(|error| resolve_error(error, current.as_ref()))?;
            return Err(Retry(error));
        }
    };
    let publication = cache.begin_execution_publication(&guard);
    let previous = cache.execution_at(&task_dir);
    let result = async {
        if guard.dir() != task_dir {
            return Err(unsafe_board_source());
        }
        check_directories().await?;
        read_verified_board(gcx, &guard).await
    }
    .await;
    let (board, _) = result.map_err(|error| resolve_error(error, previous.as_ref()))?;
    let published = if let Some(closed) = watcher {
        let raw = gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone();
        #[cfg(any(test, feature = "test-support"))]
        let _ = BOARD_WORKSPACE_NORMALIZE.try_with(|gate| gate());
        let global = crate::files_correction::canonicalize_normalized_path(gcx.config_dir.clone());
        let allowed = tasks_root == global.join("tasks")
            || crate::files_correction::project_dirs_for_unscoped_paths(&gcx.cache_dir, &raw)
                .iter()
                .any(|root| root.join(".refact/tasks") == tasks_root);
        let current = gcx.documents_state.workspace_folders.lock().unwrap();
        if closed.is_cancelled() || gcx.shutdown.is_cancelled() {
            return Ok(());
        }
        if *current != raw {
            return Err(Retry(
                "Workspace changed during task board reconciliation".into(),
            ));
        }
        if !allowed {
            return Ok(());
        }
        publication.publish(&board)
    } else {
        publication.publish(&board)
    };
    if !published {
        return Err(Retry("Board authority was revoked during the read".into()));
    }
    if previous
        .as_ref()
        .map(|board| (board.rev, board.owner_epoch))
        != Some((board.rev, board.owner_epoch))
    {
        crate::chat::task_agent_monitor::signal(&gcx.task_monitor_changed);
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
async fn board_test_gate(
    gate: &'static tokio::task::LocalKey<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
) {
    if let Ok((entered, resume)) = gate.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
    }
}

fn source_unavailable(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidData
    )
}

fn revoke_board(
    gcx: &GlobalContext,
    dir: &Path,
    expected: Option<&Arc<TaskBoard>>,
    error: &std::io::Error,
) -> Result<(), ()> {
    if gcx
        .task_card_states
        .revoke_execution_if_current(dir, expected)?
    {
        crate::chat::task_agent_monitor::signal(&gcx.task_monitor_changed);
        tracing::info!(task = ?dir.file_name(), %error, "Task board authority revoked");
    }
    Ok(())
}

fn unsafe_board_source() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "Board source changed or escaped its task directory",
    )
}

async fn read_verified_board(
    gcx: &GlobalContext,
    guard: &BoardLockGuard,
) -> std::io::Result<(TaskBoard, BoardProvenance)> {
    let (path, content) = read_verified_board_content(guard).await?;
    read_board_content(gcx, path, &content)
}

async fn read_verified_board_content(guard: &BoardLockGuard) -> std::io::Result<(PathBuf, String)> {
    use tokio::io::AsyncReadExt;

    let path = guard.dir().join("board.yaml");
    #[cfg(any(test, feature = "test-support"))]
    if BOARD_TRANSIENT_READ.try_with(|fail| *fail).unwrap_or(false) {
        return Err(board_replaced());
    }
    if !fs::symlink_metadata(&path).await?.is_file() || dunce::canonicalize(&path)? != path {
        return Err(unsafe_board_source());
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Ok((entered, resume)) = REFRESH_BOARD_READ_GATE.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut file = options.open(&path).await?;
    let opened = file.metadata().await?;
    #[cfg(windows)]
    let opened_links = {
        use std::os::windows::io::AsRawHandle;
        windows_file_link_count(file.as_raw_handle())
            .ok()
            .map(u64::from)
    };
    if !opened.is_file() {
        return Err(unsafe_board_source());
    }
    let mut content = String::new();
    file.read_to_string(&mut content).await?;
    if !fs::symlink_metadata(&path).await?.is_file() {
        return Err(unsafe_board_source());
    }
    #[cfg(any(test, feature = "test-support"))]
    board_test_gate(&BOARD_FINAL_IDENTITY).await;
    let current = fs::symlink_metadata(&path).await?;
    if dunce::canonicalize(&path)? != path || !current.is_file() {
        return Err(unsafe_board_source());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        verify_board_identity(
            Ok(((opened.dev(), opened.ino()), opened.nlink())),
            Ok(((current.dev(), current.ino()), current.nlink())),
            None,
        )?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let mut current_file = fs::File::open(&path).await?;
        let current_links = windows_file_link_count(current_file.as_raw_handle()).ok();
        let independent_links = opened_links
            .into_iter()
            .chain(current_links.map(u64::from))
            .filter(|&links| links != 1)
            .max();
        let verified = verify_board_identity(
            windows_board_identity(file.as_raw_handle()).map(|(id, links)| (id, u64::from(links))),
            windows_board_identity(current_file.as_raw_handle())
                .map(|(id, links)| (id, u64::from(links))),
            independent_links,
        )?;
        if !verified {
            warn_board_identity_unavailable();
            let mut current_content = String::new();
            current_file.read_to_string(&mut current_content).await?;
            if current_content != content {
                return Err(board_replaced());
            }
        }
        if !fs::symlink_metadata(&path).await?.is_file() || dunce::canonicalize(&path)? != path {
            return Err(unsafe_board_source());
        }
    }
    if !same_board_file(&opened, &current) {
        return Err(board_replaced());
    }
    Ok((path, content))
}

fn verify_board_identity<T: Eq>(
    opened: std::io::Result<(T, u64)>,
    current: std::io::Result<(T, u64)>,
    independent_links: Option<u64>,
) -> std::io::Result<bool> {
    let links = [
        independent_links,
        opened.as_ref().ok().map(|(_, links)| *links),
        current.as_ref().ok().map(|(_, links)| *links),
    ];
    if links.into_iter().flatten().any(|links| links > 1) {
        return Err(unsafe_board_source());
    }
    // A handle to the previous file can report no links after an atomic replacement.
    if links.contains(&Some(0)) {
        return Err(board_replaced());
    }
    match (opened, current) {
        (Ok((opened, _)), Ok((current, _))) if opened != current => Err(board_replaced()),
        (Ok(_), Ok(_)) => Ok(true),
        _ => Ok(false),
    }
}

#[cfg(windows)]
fn warn_board_identity_unavailable() {
    static LAST_WARNING: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let now = std::time::Instant::now();
    let mut last = LAST_WARNING
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if last.is_none_or(|last| now.duration_since(last) >= std::time::Duration::from_secs(60)) {
        *last = Some(now);
        tracing::warn!("Board file identity unavailable; verifying source bytes instead");
    }
}

fn board_replaced() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "Board source changed during read",
    )
}

#[cfg(windows)]
fn windows_board_identity(
    handle: std::os::windows::io::RawHandle,
) -> std::io::Result<((u32, u32, u32), u32)> {
    #[repr(C)]
    #[derive(Default)]
    struct FileInformation {
        attributes: u32,
        created: [u32; 2],
        accessed: [u32; 2],
        written: [u32; 2],
        volume_serial: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            handle: std::os::windows::io::RawHandle,
            info: *mut FileInformation,
        ) -> i32;
    }
    let mut info = FileInformation::default();
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        let error = std::io::Error::last_os_error();
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
    }
    Ok((
        (info.volume_serial, info.index_high, info.index_low),
        info.links,
    ))
}

fn same_board_file(opened: &std::fs::Metadata, current: &std::fs::Metadata) -> bool {
    current.is_file()
        && opened.len() == current.len()
        && opened.created().ok() == current.created().ok()
        && opened.modified().ok() == current.modified().ok()
}

async fn read_board_with_provenance(
    gcx: &GlobalContext,
    task_dir: &Path,
) -> Result<(TaskBoard, BoardProvenance), String> {
    let board_path = task_dir.join("board.yaml");
    if !board_path.exists() {
        return Ok((TaskBoard::default(), BoardProvenance::default()));
    }
    let content = fs::read_to_string(&board_path)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(any(test, feature = "test-support"))]
    if let Ok((entered, resume)) = UNLOCKED_BOARD_READ_GATE.try_with(Clone::clone) {
        entered.notify_one();
        resume.notified().await;
    }
    let key = dunce::canonicalize(&board_path).map_err(|error| error.to_string())?;
    read_board_content(gcx, key, &content).map_err(|error| error.to_string())
}

fn read_board_content(
    gcx: &GlobalContext,
    key: PathBuf,
    content: &str,
) -> std::io::Result<(TaskBoard, BoardProvenance)> {
    let digest = crate::file_activity::digest_of(content);
    if let Some((_, board, provenance)) = gcx
        .task_card_states
        .parsed
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&key)
        .filter(|(cached, _, _)| cached == &digest)
    {
        return Ok((board.clone(), provenance.clone()));
    }
    #[cfg(any(test, feature = "test-support"))]
    gcx.task_card_states
        .parses
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = gcx;
    let invalid = |error| std::io::Error::new(std::io::ErrorKind::InvalidData, error);
    let value: serde_yaml::Value = serde_yaml::from_str(content).map_err(invalid)?;
    let board: TaskBoard = serde_yaml::from_value(value.clone()).map_err(invalid)?;
    let provenance: BoardProvenance = value
        .get("work_provenance")
        .and_then(|value| serde_yaml::from_value(value.clone()).ok())
        .unwrap_or_default();
    let mut parsed = gcx
        .task_card_states
        .parsed
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if parsed.len() >= 16 {
        parsed.clear();
    }
    parsed.insert(key, (digest, board.clone(), provenance.clone()));
    Ok((board, provenance))
}

async fn write_board_locked(
    gcx: &GlobalContext,
    guard: &BoardLockGuard,
    task_dir: &Path,
    board: &TaskBoard,
    provenance: &BoardProvenance,
) -> Result<(), String> {
    if !guard.guards(BOARD_LOCK_FILE) {
        return Err("Board write attempted without the board lock".to_string());
    }
    if guard.dir() != task_dir {
        return Err(format!(
            "Board write attempted under a lock for a different task dir: {} vs {}",
            guard.dir().display(),
            task_dir.display()
        ));
    }
    let inventory_root = gcx.work_boards.inventory_root_for_write(task_dir).await;
    let board_path = task_dir.join("board.yaml");
    let mut value = serde_yaml::to_value(board).map_err(|e| e.to_string())?;
    value
        .as_mapping_mut()
        .ok_or("board must be a mapping")?
        .insert(
            serde_yaml::Value::String("work_provenance".into()),
            serde_yaml::to_value(provenance).map_err(|e| e.to_string())?,
        );
    let content = serde_yaml::to_string(&value).map_err(|e| e.to_string())?;
    let entry = gcx.task_card_states.task(task_dir);
    let mut cached = entry.lock().await;
    let publication = gcx.task_card_states.begin_execution_publication(guard);
    if let Err(error) = crate::file_activity::write_file_durably(
        &board_path,
        content.as_bytes(),
        crate::file_activity::ReplaceMode::Replace,
    )
    .await
    {
        publication.reconcile_failed_operation(gcx).await;
        return Err(error);
    }
    #[cfg(any(test, feature = "test-support"))]
    board_test_gate(&BOARD_AFTER_WRITE).await;
    let inventory_receipt = inventory_root
        .as_deref()
        .and_then(|root| gcx.work_boards.write_receipt(root, task_dir));
    let verified = async {
        let stamp = board_stamp(&board_path).await?;
        let stamp = stamp.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        let (path, actual) = read_verified_board_content(guard).await?;
        if actual != content {
            read_board_content(gcx, path, &actual)?;
            return Err(board_replaced());
        }
        Ok(stamp)
    }
    .await;
    match verified {
        Ok(stamp) => {
            #[cfg(any(test, feature = "test-support"))]
            board_test_gate(&BOARD_AFTER_WRITE_VERIFIED).await;
            cached.replace(Some(stamp), board);
            if !publication.publish(board) {
                publication.cache.request_reconcile(task_dir);
            }
            if let Some(root) = &inventory_root {
                gcx.work_boards.publish_verified_write_at(
                    root,
                    task_dir,
                    board,
                    provenance,
                    inventory_receipt,
                );
            }
        }
        Err(error) => {
            cached.replace(None, board);
            if let Some(root) = inventory_root {
                gcx.work_boards.invalidate_task(&root, task_dir);
            }
            publication.verification_failed(gcx, error);
        }
    }
    Ok(())
}

pub async fn stale_bootstrap_board(
    gcx: &GlobalContext,
    guard: &BoardLockGuard,
) -> Result<(TaskBoard, String), String> {
    let (path, bytes) = read_verified_board_content(guard)
        .await
        .map_err(|e| e.to_string())?;
    let (board, provenance) = read_board_content(gcx, path, &bytes).map_err(|e| e.to_string())?;
    let raw: serde_yaml::Value = serde_yaml::from_str(&bytes).map_err(|e| e.to_string())?;
    let mut canonical = serde_yaml::to_value(&board).map_err(|e| e.to_string())?;
    canonical["work_provenance"] = serde_yaml::to_value(&provenance).map_err(|e| e.to_string())?;
    if raw != canonical {
        return Err("Board contains missing or unsupported fields".into());
    }
    let initial = TaskBoard::default();
    let mut original = board.clone();
    original.rev = 0;
    original.owner_chat_id = None;
    original.owner_epoch = 0;
    original.owner_custody.clear();
    let owner = board.owner_chat_id.as_deref();
    if board.rev != 1
        || board.owner_epoch != 1
        || owner.is_none()
        || !matches!(board.owner_custody.as_slice(), [c] if c.epoch == 1 && c.from.is_none() && Some(c.to.as_str()) == owner)
        || serde_json::to_value(&original).map_err(|e| e.to_string())?
            != serde_json::to_value(&initial).map_err(|e| e.to_string())?
        || !provenance.authority_valid_for(&initial, &crate::file_activity::settings())
    {
        return Err("Board is not an empty stale bootstrap board".into());
    }
    use sha2::{Digest, Sha256};
    Ok((board, hex::encode(Sha256::digest(bytes.as_bytes()))))
}

pub async fn repair_stale_bootstrap_board(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    guard: &BoardLockGuard,
    digest: &str,
) -> Result<TaskBoard, String> {
    validate_locked_task_dir(gcx.clone(), task_id, guard).await?;
    let (mut board, current) = stale_bootstrap_board(&gcx, guard).await?;
    if current != digest {
        return Err("Board changed since preview".into());
    }
    board.rev += 1;
    let provenance = board_rows::write_provenance(&board, None);
    write_board_locked(&gcx, guard, guard.dir(), &board, &provenance).await?;
    let (persisted, verified) = read_verified_board(&gcx, guard)
        .await
        .map_err(|e| e.to_string())?;
    if !verified.authority_valid_for(&persisted, &crate::file_activity::settings())
        || serde_json::to_value(&persisted).map_err(|e| e.to_string())?
            != serde_json::to_value(&board).map_err(|e| e.to_string())?
    {
        return Err("Repaired board could not be verified".into());
    }
    Ok(board)
}

pub async fn commit_recovered_owner(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    guard: BoardLockGuard,
    board: &TaskBoard,
    target: &str,
) -> Result<TaskBoard, String> {
    validate_locked_task_dir(gcx.clone(), task_id, &guard).await?;
    let (current, provenance) = read_board_with_provenance(&gcx, guard.dir()).await?;
    if current.owner_chat_id != board.owner_chat_id || current.owner_epoch != board.owner_epoch {
        return Err("Task planner owner changed during recovery".into());
    }
    let mut recovered = current.clone();
    recovered.remove_reviewer(target);
    recovered
        .try_transfer_owner(target, 0)
        .map_err(|e| e.to_string())?;
    recovered.rev = recovered
        .rev
        .checked_add(1)
        .ok_or("Board revision exhausted")?;
    validate_board(&recovered, &board_coordination_at(guard.dir()).await?)?;
    let provenance = board_rows::write_provenance(&recovered, Some((&current, &provenance)));
    write_board_locked(&gcx, &guard, guard.dir(), &recovered, &provenance).await?;
    drop(guard);
    emit_task_event(
        gcx,
        TaskEvent::BoardChanged {
            task_id: task_id.to_string(),
            rev: recovered.rev,
            board: recovered.clone(),
        },
    )
    .await;
    Ok(recovered)
}

pub async fn locked_task_dir(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<(PathBuf, BoardLockGuard), String> {
    let (dir, guard, _) = validated_task_read(gcx, task_id).await?;
    Ok((dir, guard))
}

async fn validated_task_read(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<(PathBuf, BoardLockGuard, Option<TaskBoard>), String> {
    let gate = BOUND_TASK
        .try_with(|access| {
            if access.reconciliation || access.binding.attempt.is_none() {
                return None;
            }
            match &access.binding.principal {
                TaskPrincipal::OwnerPlanner(PlannerProof {
                    origin:
                        PlannerOrigin::Live {
                            session, ..
                        },
                    ..
                }) => Some(session.clone()),
                _ => None,
            }
        })
        .ok()
        .flatten();
    if let Some(session) = gate {
        // Wait for the accepted planner without holding the board lock. The lock
        // acquisition below still revalidates that exact planner under the board lock.
        drop(
            tokio::time::timeout(
                std::time::Duration::from_secs(crate::file_activity::settings().lock_timeout_secs),
                session.lock(),
            )
            .await
            .map_err(|_| String::from(PlannerProofError::Busy))?,
        );
    }
    retry_planner_busy(|| locked_task_dir_once(gcx.clone(), task_id))
        .await
        .map_err(String::from)
}

async fn locked_task_dir_once(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<(PathBuf, BoardLockGuard, Option<TaskBoard>), PlannerProofError> {
    let task_dir = find_task_dir(gcx.clone(), task_id).await?;
    let canonical_before = dunce::canonicalize(&task_dir).map_err(|e| e.to_string())?;
    let identity = std::fs::metadata(&canonical_before).map_err(|e| e.to_string())?;
    #[cfg(not(any(test, feature = "test-support")))]
    let guard = board_lock::acquire_board(&canonical_before).await?;
    #[cfg(any(test, feature = "test-support"))]
    let guard = {
        use std::future::Future;
        let mut acquire = std::pin::pin!(board_lock::acquire_board(&canonical_before));
        let mut notified = false;
        std::future::poll_fn(|cx| {
            let result = acquire.as_mut().poll(cx);
            if result.is_pending() && !notified {
                notified = true;
                let _ = TASK_BOARD_LOCK_WAIT.try_with(|waiting| waiting.notify_one());
            }
            result
        })
        .await?
    };
    let canonical = guard.dir().to_path_buf();
    if canonical != canonical_before || !same_directory_identity(&identity, &canonical)? {
        return Err(
            "Task directory changed while awaiting its lock; reconciliation required".into(),
        );
    }
    let checked = validate_locked_task_dir(gcx, task_id, &guard).await?;
    Ok((canonical, guard, checked))
}

async fn validate_locked_task_dir(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    guard: &BoardLockGuard,
) -> Result<Option<TaskBoard>, PlannerProofError> {
    if !guard.guards(BOARD_LOCK_FILE) {
        return Err("Task validation requires its board lock".into());
    }
    let canonical = guard.dir();
    if let Ok(access) = BOUND_TASK.try_with(Clone::clone) {
        let checked = resolve_bound_task_dir(gcx.clone(), task_id, &access).await?;
        if checked != canonical {
            return Err("Accepted task lock domain changed".into());
        }
        require_regular_task_file(&canonical.join("board.yaml")).await?;
        require_regular_task_file(&canonical.join("meta.yaml")).await?;
        if load_task_meta_from_path(&canonical.join("meta.yaml"))
            .await?
            .id
            != task_id
        {
            return Err("Accepted task metadata identity changed".into());
        }
        let board = read_board_from_dir(&gcx, canonical).await?;
        access.binding.require_owner(&board)?;
        if !access.reconciliation {
            if access
                .binding
                .attempt
                .as_ref()
                .is_some_and(|attempt| !attempt.owns_setup())
            {
                return Err("Accepted task admission attempt changed".into());
            }
            if let TaskPrincipal::OwnerPlanner(proof) | TaskPrincipal::BoundPlanner(proof) =
                &access.binding.principal
            {
                let policy = crate::coordination::privacy_guard::policy_key(&gcx, &proof.model)
                    .map_err(|error| error.to_string())?;
                let model = proof.validate(&gcx, task_id, canonical).await?;
                let destination = crate::privacy::records::provider_destination(&model.id);
                let board_path = canonical.join("board.yaml");
                let meta_path = canonical.join("meta.yaml");
                crate::privacy::filename_filter::check_paths(
                    &gcx,
                    &destination,
                    [board_path.as_path(), meta_path.as_path()],
                )
                .map_err(|error| error.to_string())?;
                if crate::coordination::privacy_guard::policy_key(&gcx, &model)
                    .map_err(|error| error.to_string())?
                    != policy
                {
                    return Err("Accepted task privacy policy changed".into());
                }
            }
        }
        return Ok(Some(board));
    }
    Ok(None)
}

pub(crate) async fn validate_task_trajectory_publication(
    gcx: Arc<GlobalContext>,
    guard: &BoardLockGuard,
    task_meta: &crate::chat::types::TaskMeta,
    chat_id: &str,
    file_path: &Path,
) -> Result<(), String> {
    let access = BOUND_TASK
        .try_with(Clone::clone)
        .map_err(|_| "Accepted task publication binding is unavailable")?;
    let task_dir = guard.dir();
    access.binding.validate_task(&task_meta.task_id)?;
    if access.reconciliation
        || !guard.guards(BOARD_LOCK_FILE)
        || task_dir != access.binding.task_dir
        || !file_path.starts_with(task_dir)
    {
        return Err("Accepted task trajectory escaped its publication binding".into());
    }
    if let Some(attempt) = &access.binding.attempt {
        let claim = access
            .binding
            .claim
            .as_ref()
            .ok_or("Accepted task publication claim is unavailable")?;
        if !attempt.owns_setup()
            || attempt.chat_id() != chat_id
            || task_meta.role != "agents"
            || task_meta.card_id.as_deref() != Some(claim.card_id.as_str())
            || task_meta.agent_id.as_deref() != Some(claim.agent_id.as_str())
        {
            return Err("Accepted task snapshot does not match its admission claim".into());
        }
        let board = read_board_from_dir(&gcx, task_dir).await?;
        let card = board
            .get_card(&claim.card_id)
            .filter(|card| card.column == "doing")
            .ok_or("Accepted task publication claim is no longer current")?;
        if let Some(key) = claim.variant {
            card.ab_variants
                .as_ref()
                .filter(|variants| variants.winner.is_none())
                .and_then(|variants| variants.variant(key))
                .filter(|variant| {
                    variant.agent_id == claim.agent_id
                        && variant.chat_id == chat_id
                        && variant.finish.is_none()
                })
                .ok_or("Accepted A/B publication claim was replaced")?;
        } else if card.ab_variants.is_some()
            || card.assignee.as_deref() != Some(claim.agent_id.as_str())
            || card.agent_chat_id.as_deref() != Some(chat_id)
        {
            return Err("Accepted task publication claim was replaced".into());
        }
    } else if task_meta.role == "agents" {
        return Err("Accepted task publication admission attempt is unavailable".into());
    }
    validate_locked_task_dir(gcx, &task_meta.task_id, guard).await?;
    access.binding.validate_identity()?;
    if access
        .binding
        .attempt
        .as_ref()
        .is_some_and(|attempt| !attempt.owns_setup())
    {
        return Err("Accepted task admission attempt changed".into());
    }
    Ok(())
}

fn record_board_withdrawals(
    gcx: &GlobalContext,
    task_id: &str,
    existing: &TaskBoard,
    board: &mut TaskBoard,
) -> Vec<(BoardCard, Vec<String>)> {
    let mut withdrawals = Vec::new();
    for previous in &existing.cards {
        let ended = match board.get_card(&previous.id) {
            None => previous.column == "doing",
            Some(next) => {
                (previous.column == "doing" && next.column != "doing")
                    || (previous.column != "doing" && next.column == "doing")
                    || (previous.column == "doing"
                        && previous.agent_chat_id.as_ref().is_some_and(|old| {
                            next.agent_chat_id.as_ref().is_some_and(|new| old != new)
                        }))
            }
        };
        if ended {
            let replied =
                crate::tools::tool_agent_planner_qna::canonical_reply_ids(board, &previous.id);
            let mut removed = previous.clone();
            let card = board.get_card_mut(&previous.id).unwrap_or(&mut removed);
            let ids = crate::tools::tool_agent_planner_qna::record_withdrawn_questions(
                gcx, task_id, card, &replied,
            );
            withdrawals.push((card.clone(), ids));
        }
    }
    withdrawals
}

async fn commit_board(
    gcx: &Arc<GlobalContext>,
    guard: BoardLockGuard,
    task_dir: &Path,
    task_id: &str,
    existing: &TaskBoard,
    board: &TaskBoard,
    provenance: &BoardProvenance,
    withdrawals: Vec<(BoardCard, Vec<String>)>,
) -> Result<(), String> {
    write_board_locked(gcx, &guard, task_dir, board, provenance).await?;
    for (card, ids) in withdrawals {
        crate::tools::tool_agent_planner_qna::settle_withdrawn_questions(gcx, task_id, &card, &ids);
    }
    drop(guard);
    let changed = existing
        .cards
        .iter()
        .filter(|card| {
            card.column == "doing"
                && board.get_card(&card.id).is_none_or(|next| {
                    next.column != "doing" || next.agent_chat_id != card.agent_chat_id
                })
        })
        .map(|card| card.id.as_str())
        .collect::<HashSet<_>>();
    if changed.is_empty() {
        return Ok(());
    }
    let mut stopped = HashSet::new();
    for card in existing
        .cards
        .iter()
        .filter(|card| changed.contains(card.id.as_str()))
    {
        if let Some(chat_id) = card.agent_chat_id.as_deref() {
            if board.get_card(&card.id).is_none_or(|next| {
                next.column != "doing"
                    || next
                        .agent_chat_id
                        .as_deref()
                        .is_some_and(|id| id != chat_id)
            }) && stopped.insert(chat_id.to_string())
            {
                crate::chat::notifications::stop_task_chat_processes(
                    gcx, chat_id, task_id, &card.id,
                )
                .await;
            }
        }
    }
    for process in gcx
        .exec_registry
        .list(Default::default())
        .await
        .into_iter()
        .filter(|process| !process.status.is_terminal())
    {
        let Some(chat_id) = process
            .meta
            .owner
            .chat_id
            .filter(|id| !stopped.contains(id))
        else {
            continue;
        };
        let session = gcx.chat_sessions.read().await.get(&chat_id).cloned();
        let Some(session) = session else {
            continue;
        };
        let meta = match session.try_lock() {
            Ok(session) => session.thread.task_meta.clone(),
            Err(_) => continue,
        };
        let Some(meta) = meta.filter(|meta| meta.task_id == task_id && meta.role == "agents")
        else {
            continue;
        };
        let Some(card_id) = meta.card_id.filter(|id| changed.contains(id.as_str())) else {
            continue;
        };
        if board.get_card(&card_id).is_none_or(|card| {
            card.column != "doing"
                || card
                    .agent_chat_id
                    .as_deref()
                    .is_some_and(|id| id != chat_id)
        }) && stopped.insert(chat_id.clone())
        {
            crate::chat::notifications::stop_task_chat_processes(gcx, &chat_id, task_id, &card_id)
                .await;
        }
    }
    Ok(())
}

async fn board_coordination(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<refact_work_core::CoordinationSettings, String> {
    let task_dir = find_task_dir(gcx, task_id).await?;
    board_coordination_at(&task_dir).await
}

async fn board_coordination_at(
    task_dir: &Path,
) -> Result<refact_work_core::CoordinationSettings, String> {
    let project_root = task_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .ok_or_else(|| format!("Task directory {} has no project root", task_dir.display()))?;
    crate::runtime_settings::coordination_for_project(project_root).await
}

fn require_reply_metadata_unchanged(existing: &TaskBoard, board: &TaskBoard) -> Result<(), String> {
    if existing.planner_replies != board.planner_replies
        || existing.card_attempt_generations != board.card_attempt_generations
        || existing.pre_session_failures != board.pre_session_failures
        || existing.retired_workers != board.retired_workers
    {
        return Err("Planner reply metadata is coordinator-owned".into());
    }
    Ok(())
}

fn demote_untrusted_reply_statuses(existing: &TaskBoard, board: &mut TaskBoard) {
    for card in &mut board.cards {
        for (index, update) in card.status_updates.iter_mut().enumerate() {
            let unchanged = existing
                .get_card(&card.id)
                .and_then(|card| card.status_updates.get(index))
                .is_some_and(|old| {
                    old.timestamp == update.timestamp && old.message == update.message
                });
            if !unchanged
                && (update.message.starts_with("[REPLY:")
                    || update.message.starts_with("[REPLY-DELIVERY:"))
            {
                update.message.insert_str(0, "[UNTRUSTED STATUS] ");
            }
        }
    }
}

// Only coordinator-owned atomic board transitions may derive retirement
// records from a previously committed binding. The bounded index drops the
// oldest proof; evicted histories fail closed rather than self-authenticating.
fn record_retired_workers(existing: &TaskBoard, board: &mut TaskBoard) -> Result<(), String> {
    const MAX_RETIRED_WORKERS: usize = 4096;
    for old in &existing.cards {
        let (Some(chat_id), Some(agent_id)) = (&old.agent_chat_id, &old.assignee) else {
            continue;
        };
        if let Some(current) = board
            .get_card(&old.id)
            .filter(|current| current.agent_chat_id.as_ref() == Some(chat_id))
        {
            if current.assignee.as_ref() != Some(agent_id) {
                return Err(
                    "A worker chat cannot be reused with a different agent identity".into(),
                );
            }
            continue;
        }
        let identity = super::types::RetiredWorker {
            card_id: old.id.clone(),
            agent_id: agent_id.clone(),
            retired_at_revision: existing.rev,
        };
        match board.retired_workers.entry(chat_id.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(identity);
            }
            std::collections::btree_map::Entry::Occupied(entry)
                if entry.get().card_id == identity.card_id
                    && entry.get().agent_id == identity.agent_id => {}
            std::collections::btree_map::Entry::Occupied(_) => {
                return Err(
                    "Retired worker identity conflicts with its committed board binding".into(),
                )
            }
        }
    }
    for card in &board.cards {
        if let Some(chat) = &card.agent_chat_id {
            if board.retired_workers.get(chat).is_some_and(|prior| {
                prior.card_id != card.id
                    || card.assignee.as_deref() != Some(prior.agent_id.as_str())
            }) {
                return Err("A retired worker chat cannot be reused with a different card or agent identity".into());
            }
        }
    }
    if board.retired_workers.len() > MAX_RETIRED_WORKERS {
        let mut oldest: Vec<_> = board
            .retired_workers
            .iter()
            .map(|(chat, record)| (record.retired_at_revision, chat.clone()))
            .collect();
        oldest.sort_unstable();
        for (_, chat) in oldest
            .into_iter()
            .take(board.retired_workers.len() - MAX_RETIRED_WORKERS)
        {
            board.retired_workers.remove(&chat);
        }
    }
    Ok(())
}

fn advance_card_attempt_generations(
    existing: &TaskBoard,
    board: &mut TaskBoard,
) -> Result<(), String> {
    let next = next_card_attempt_generation(existing)?;
    board.card_attempt_generations = board
        .cards
        .iter()
        .map(|card| {
            let unchanged = existing.get_card(&card.id).is_some_and(|old| {
                old.assignee == card.assignee
                    && old.agent_chat_id == card.agent_chat_id
                    && old.started_at == card.started_at
                    && old.column == card.column
            });
            let generation = if unchanged {
                existing
                    .card_attempt_generations
                    .get(&card.id)
                    .copied()
                    .unwrap_or(0)
            } else {
                next
            };
            (card.id.clone(), generation)
        })
        .collect();
    board
        .pre_session_failures
        .retain(|id, _| board.card_attempt_generations.contains_key(id));
    Ok(())
}

fn next_card_attempt_generation(existing: &TaskBoard) -> Result<u64, String> {
    existing
        .card_attempt_generations
        .values()
        .copied()
        .chain(
            existing
                .planner_replies
                .values()
                .flat_map(|rows| rows.values())
                .map(|reply| reply.attempt.generation),
        )
        .max()
        .unwrap_or(existing.rev)
        .max(existing.rev)
        .checked_add(1)
        .ok_or_else(|| "Task board generation exhausted".into())
}

pub async fn bound_planner_binding(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    principal: &str,
) -> Result<TaskDirectoryBinding, String> {
    let proof = PlannerProof::capture(gcx.clone(), task_id, principal).await?;
    TaskDirectoryBinding::capture_as(
        gcx,
        &proof.source_root.clone(),
        task_id,
        TaskPrincipal::BoundPlanner(proof),
    )
    .await
}

pub(crate) async fn accept_planner_reply<T>(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    accept: impl FnOnce(&TaskBoard) -> Result<T, String>,
) -> Result<T, String> {
    let (_, guard) = locked_task_dir(gcx.clone(), task_id).await?;
    let board = load_board_locked(gcx, task_id, &guard).await?;
    let result = accept(&board);
    drop(guard);
    result
}

pub(super) async fn link_ownerless_planner(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    opener: &str,
    validate_opener: impl FnOnce() -> Result<(), String>,
    planner_dir: &Path,
    entry: &crate::chat::trajectory_index::TrajectoryIndexEntry,
) -> Result<(), String> {
    let (dir, guard) = locked_task_dir(gcx.clone(), task_id).await?;
    let (existing, provenance) = read_board_with_provenance(&gcx, &dir).await?;
    if existing.owner_chat_id.is_some() {
        return Ok(());
    }
    let planner = entry.id.as_str();
    if existing
        .reviewer_chat_ids
        .iter()
        .any(|id| id == opener || id == planner)
    {
        return Err("Planner reviewer assignment changed; retry".into());
    }
    if dir.join("trajectories/planner") != planner_dir
        || dunce::canonicalize(planner_dir).ok().as_deref() != Some(planner_dir)
        || entry.file_name != format!("{planner}.json")
        || !crate::chat::trajectory_index::trajectory_index_entry_is_fresh(planner_dir, entry).await
    {
        return Err("Saved planner changed before custody repair; retry".into());
    }
    require_regular_task_file(&planner_dir.join(&entry.file_name)).await?;
    let mut board = existing.clone();
    board
        .try_transfer_owner(planner, 0)
        .map_err(|e| e.to_string())?;
    board.rev = board.rev.checked_add(1).ok_or("Board revision exhausted")?;
    validate_board(&board, &board_coordination_at(&dir).await?)?;
    validate_opener()?;
    let provenance = board_rows::write_provenance(&board, Some((&existing, &provenance)));
    write_board_locked(&gcx, &guard, &dir, &board, &provenance).await?;
    drop(guard);
    emit_task_event(
        gcx,
        TaskEvent::BoardChanged {
            task_id: task_id.into(),
            rev: board.rev,
            board,
        },
    )
    .await;
    Ok(())
}

fn validate_board(
    board: &TaskBoard,
    settings: &refact_work_core::CoordinationSettings,
) -> Result<(), String> {
    if crate::coordination::bounds::serialized_size(
        &(
            &board.planner_replies,
            &board.card_attempt_generations,
            &board.pre_session_failures,
        ),
        settings.max_work_history_bytes,
    )
    .is_none()
        || board
            .planner_replies
            .values()
            .map(|rows| rows.len())
            .sum::<usize>()
            > settings.max_work_history_rows
    {
        return Err("Planner reply metadata exceeds the configured limit".into());
    }
    board.validate_for_write(
        settings.board_max_reviewers,
        settings.board_claim_key_max_len,
    )
}

fn rule_error(violation: BoardRuleViolation) -> String {
    WorkError::new(violation.code(), violation.message(), violation.retryable()).to_string()
}

/// Create `board.yaml` for a task that must not have one yet.
///
/// This is the only writer allowed to run without a revision check, and it
/// still refuses to clobber an existing board.
pub async fn create_board(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    board: &TaskBoard,
) -> Result<(), BoardSaveError> {
    let (task_dir, guard) = locked_task_dir(gcx.clone(), task_id).await?;
    let settings = board_coordination_at(&task_dir).await?;
    validate_board(board, &settings)?;
    let existing = read_board_from_dir(&gcx, &task_dir).await?;
    if task_dir.join("board.yaml").exists() {
        return Err(BoardSaveError::Conflict(BoardConflict {
            expected: 0,
            actual: existing.rev,
        }));
    }
    require_reply_metadata_unchanged(&existing, board)?;
    let mut board = board.clone();
    demote_untrusted_reply_statuses(&existing, &mut board);
    advance_card_attempt_generations(&existing, &mut board)?;
    validate_board(&board, &settings)?;
    let withdrawals = record_board_withdrawals(&gcx, task_id, &existing, &mut board);
    let provenance = board_rows::write_provenance(&board, None);
    commit_board(
        &gcx,
        guard,
        &task_dir,
        task_id,
        &existing,
        &board,
        &provenance,
        withdrawals,
    )
    .await?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub async fn save_board(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    board: &TaskBoard,
) -> Result<(), String> {
    validate_board(board, &board_coordination(gcx.clone(), task_id).await?)?;
    let (task_dir, guard) = locked_task_dir(gcx.clone(), task_id)
        .await
        .map_err(|e| e.to_string())?;
    write_board_locked(&gcx, &guard, &task_dir, board, &BoardProvenance::default()).await
}

/// Replace `board.yaml` only when the on-disk revision still matches
/// `expected_rev`, under the cross-process board lock.
pub async fn save_board_checked(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    expected_rev: u64,
    board: &TaskBoard,
) -> Result<(), BoardSaveError> {
    let (task_dir, guard) = locked_task_dir(gcx.clone(), task_id).await?;
    let settings = board_coordination_at(&task_dir).await?;
    validate_board(board, &settings)?;
    let (existing, previous) = read_board_with_provenance(&gcx, &task_dir).await?;
    if existing.rev != expected_rev {
        return Err(BoardSaveError::Conflict(BoardConflict {
            expected: expected_rev,
            actual: existing.rev,
        }));
    }
    require_reply_metadata_unchanged(&existing, board)?;
    let mut board = board.clone();
    demote_untrusted_reply_statuses(&existing, &mut board);
    record_retired_workers(&existing, &mut board)?;
    advance_card_attempt_generations(&existing, &mut board)?;
    validate_board(&board, &settings)?;
    let withdrawals = record_board_withdrawals(&gcx, task_id, &existing, &mut board);
    let provenance = board_rows::write_provenance(&board, Some((&existing, &previous)));
    commit_board(
        &gcx,
        guard,
        &task_dir,
        task_id,
        &existing,
        &board,
        &provenance,
        withdrawals,
    )
    .await?;
    Ok(())
}

pub async fn update_board_atomic<F, T>(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    updater: F,
) -> Result<(TaskBoard, T), String>
where
    F: FnOnce(&mut TaskBoard) -> Result<T, String>,
{
    update_board_atomic_validating_planner(gcx, task_id, None, updater).await
}

pub(crate) async fn update_board_atomic_validating_planner<F, T>(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    target: Option<&str>,
    updater: F,
) -> Result<(TaskBoard, T), String>
where
    F: FnOnce(&mut TaskBoard) -> Result<T, String>,
{
    let planner_actor = match crate::file_activity::current_actor() {
        Some(actor)
            if crate::chat::trajectories::chat_id_is_planner_for_task(
                gcx.clone(),
                &actor,
                task_id,
            )
            .await =>
        {
            Some(actor)
        }
        _ => None,
    };
    update_board_atomic_inner(
        gcx,
        task_id,
        planner_actor.map_or(BoardWriter::Internal, BoardWriter::Planner),
        target,
        |_, _| Ok(()),
        |board, _| updater(board),
    )
    .await
}

pub(crate) async fn update_board_atomic_with_owner_guard<F, G, T>(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    expected_owner: &str,
    owner_guard: G,
    updater: F,
) -> Result<(TaskBoard, T), String>
where
    F: FnOnce(&mut TaskBoard) -> Result<T, String>,
    G: FnOnce(&TaskBoard) -> Result<(), String>,
{
    update_board_atomic_as_bound_planner(gcx, task_id, expected_owner, |board, _| {
        if board.owner_chat_id.is_some() {
            board.require_owner(expected_owner)?;
        }
        owner_guard(board)?;
        updater(board)
    })
    .await
}

pub async fn update_board_atomic_as_reviewer<F, T>(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    reviewer_chat_id: &str,
    updater: F,
) -> Result<(TaskBoard, T), String>
where
    F: FnOnce(&mut TaskBoard) -> Result<T, String>,
{
    if !crate::chat::trajectories::chat_id_is_planner_for_task(
        gcx.clone(),
        reviewer_chat_id,
        task_id,
    )
    .await
    {
        return Err("task review requires an authenticated planner chat".to_string());
    }
    update_board_atomic_with_reviewer(
        gcx,
        task_id,
        BoardWriter::Reviewer(reviewer_chat_id.to_string()),
        |_, _| Ok(()),
        |board, _| updater(board),
    )
    .await
}

pub async fn update_board_atomic_as_bound_planner<F, T>(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    principal: &str,
    updater: F,
) -> Result<(TaskBoard, T), String>
where
    F: FnOnce(&mut TaskBoard, bool) -> Result<T, String>,
{
    let binding = bound_planner_binding(gcx.clone(), task_id, principal).await?;
    update_board_atomic_with_planner_binding(gcx, &binding, principal, None, updater).await
}

pub async fn update_board_atomic_with_planner_binding<F, T>(
    gcx: Arc<GlobalContext>,
    binding: &TaskDirectoryBinding,
    principal: &str,
    target: Option<&str>,
    updater: F,
) -> Result<(TaskBoard, T), String>
where
    F: FnOnce(&mut TaskBoard, bool) -> Result<T, String>,
{
    if !matches!(&binding.principal, TaskPrincipal::BoundPlanner(proof) if proof.principal == principal)
    {
        return Err("Task planner binding does not match the caller".into());
    }
    binding
        .scope(update_board_atomic_inner(
            gcx,
            binding.task_id(),
            BoardWriter::BoundPlanner(principal.into()),
            target,
            |_, _| Ok(()),
            updater,
        ))
        .await
}

pub async fn attest_card_review(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
    reviewer_chat_id: &str,
) -> Result<(TaskBoard, BoardReviewAttestation), String> {
    let allow_self_review = board_allows_self_review(gcx.clone(), task_id).await?;
    let card_id = card_id.to_string();
    let reviewer_chat_id = reviewer_chat_id.to_string();
    let reviewer_for_auth = reviewer_chat_id.clone();
    let reviewer_for_update = reviewer_chat_id.clone();
    update_board_atomic_as_reviewer(gcx, task_id, &reviewer_for_auth, move |board| {
        if board.owner_chat_id.as_deref() == Some(reviewer_for_update.as_str()) {
            return Err("task board owner cannot attest a review".to_string());
        }
        let card = board
            .get_card(&card_id)
            .ok_or_else(|| format!("Card {} not found", card_id))?;
        if card.column != "done" {
            return Err("only a done card can be attested".to_string());
        }
        let report = card
            .verifier_report
            .clone()
            .ok_or_else(|| "no verifier report to attest; wait for the verifier".to_string())?;
        if !report.passed {
            return Err("cannot attest a failing verifier report".to_string());
        }
        if !allow_self_review
            && board
                .card_claims
                .get(&card_id)
                .is_some_and(|claim| claim.claimant_chat_id == reviewer_for_update)
        {
            return Err("task review policy refuses self-review by the card claimant".to_string());
        }
        let reviewed_at = Utc::now().to_rfc3339();
        board.attest_review(
            &card_id,
            &reviewer_for_update,
            &report,
            reviewed_at,
            allow_self_review,
        )?;
        board
            .review_attestations
            .get(&card_id)
            .cloned()
            .ok_or_else(|| "review attestation was not stored".to_string())
    })
    .await
}

enum BoardWriter {
    Internal,
    Planner(String),
    Reviewer(String),
    BoundPlanner(String),
}

async fn update_board_atomic_with_reviewer<F, G, T>(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    writer: BoardWriter,
    pre_authorize: G,
    updater: F,
) -> Result<(TaskBoard, T), String>
where
    F: FnOnce(&mut TaskBoard, bool) -> Result<T, String>,
    G: FnOnce(&TaskBoard, &refact_work_core::CoordinationSettings) -> Result<(), String>,
{
    update_board_atomic_inner(gcx, task_id, writer, None, pre_authorize, updater).await
}

async fn update_board_atomic_inner<F, G, T>(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    writer: BoardWriter,
    planner_target: Option<&str>,
    pre_authorize: G,
    updater: F,
) -> Result<(TaskBoard, T), String>
where
    F: FnOnce(&mut TaskBoard, bool) -> Result<T, String>,
    G: FnOnce(&TaskBoard, &refact_work_core::CoordinationSettings) -> Result<(), String>,
{
    let reconciling = BOUND_TASK
        .try_with(|access| access.reconciliation)
        .unwrap_or(false);
    let (task_dir, guard) = locked_task_dir(gcx.clone(), task_id).await?;
    let settings = board_coordination_at(&task_dir).await?;

    let (existing, previous) = read_board_with_provenance(&gcx, &task_dir).await?;
    pre_authorize(&existing, &settings)?;
    let mut board = existing.clone();
    let failed_before: HashSet<String> = board
        .cards
        .iter()
        .filter(|card| card.column == "failed" || card.column == "regressed")
        .map(|card| card.id.clone())
        .collect();
    match &writer {
        BoardWriter::Internal => {}
        BoardWriter::Planner(actor) => board.authorize_owner(actor)?,
        BoardWriter::Reviewer(actor) => {
            board.authorize_reviewer(actor, settings.board_allow_self_review)?
        }
        BoardWriter::BoundPlanner(principal) => {
            if crate::file_activity::current_actor().is_some_and(|actor| actor != *principal) {
                return Err("Task principal changed".into());
            }
        }
    }
    let result = updater(&mut board, settings.board_allow_self_review)?;
    if let Some(chat) = planner_target {
        if super::custody::saved_task_planner_state(&task_dir, task_id, chat, false).await?
            != super::custody::PlannerOwnerState::Available
        {
            return Err("Transfer destination is not a saved planner chat for this task".into());
        }
    }
    let reopened = existing
        .cards
        .iter()
        .filter(|old| {
            old.column == "failed"
                && board
                    .get_card(&old.id)
                    .is_some_and(|new| new.column == "planned")
        })
        .map(|card| card.id.clone())
        .collect::<Vec<_>>();
    for card_id in reopened {
        board.card_claims.remove(&card_id);
        if let Some(card) = board.get_card_mut(&card_id) {
            card.assignee = None;
            card.agent_chat_id = None;
            card.started_at = None;
            card.completed_at = None;
            card.ab_variants = None;
            card.team_members.clear();
        }
    }
    if board.card_attempt_generations != existing.card_attempt_generations
        || board.retired_workers != existing.retired_workers
        || (!reconciling && board.pre_session_failures != existing.pre_session_failures)
        || (!matches!(&writer, BoardWriter::BoundPlanner(_))
            && board.planner_replies != existing.planner_replies)
    {
        return Err("Planner reply metadata is coordinator-owned".into());
    }
    if !matches!(&writer, BoardWriter::BoundPlanner(_)) {
        demote_untrusted_reply_statuses(&existing, &mut board);
    }
    record_retired_workers(&existing, &mut board)?;
    advance_card_attempt_generations(&existing, &mut board)?;
    for card in &mut board.cards {
        if card.column != "doing"
            || existing.get_card(&card.id).is_some_and(|old| {
                card.agent_chat_id.is_some() && card.agent_chat_id != old.agent_chat_id
            })
        {
            card.paused_at = None;
            card.paused_by = None;
        }
        if card.column != "doing" {
            card.attention = None;
        }
    }
    validate_board(&board, &settings)?;
    let new_failed = board
        .cards
        .iter()
        .filter(|card| {
            (card.column == "failed" || card.column == "regressed")
                && !failed_before.contains(&card.id)
        })
        .map(|card| {
            let reason_short = card
                .final_report
                .as_deref()
                .filter(|report| !report.trim().is_empty())
                .or_else(|| {
                    card.status_updates
                        .last()
                        .map(|update| update.message.as_str())
                })
                .unwrap_or(&card.title)
                .chars()
                .take(80)
                .collect::<String>();
            UserAction::TaskFailed {
                task_id: task_id.to_string(),
                reason_short,
                ts: Utc::now(),
            }
        })
        .collect::<Vec<_>>();
    board.rev += 1;
    let withdrawals = record_board_withdrawals(&gcx, task_id, &existing, &mut board);
    let provenance = board_rows::write_provenance(&board, Some((&existing, &previous)));
    commit_board(
        &gcx,
        guard,
        &task_dir,
        task_id,
        &existing,
        &board,
        &provenance,
        withdrawals,
    )
    .await?;
    if !new_failed.is_empty() {
        let user_activity = gcx.user_activity.clone();
        if let Ok(mut ring) = user_activity.try_lock() {
            for action in new_failed {
                ring.push(action);
            }
        };
    }
    emit_task_event(
        gcx,
        TaskEvent::BoardChanged {
            task_id: task_id.to_string(),
            rev: board.rev,
            board: board.clone(),
        },
    )
    .await;
    Ok((board, result))
}

/// Compare-and-set claim inside the guarded board transaction: the card must be
/// unclaimed, or already held by the same requester under the same idempotency
/// key. Every other requester loses with a structured `already_claimed` error
/// and the board is not rewritten.
pub async fn claim_card(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
    claimant_chat_id: &str,
    idempotency_key: &str,
) -> Result<(TaskBoard, ClaimOutcome), String> {
    let card_id = card_id.to_string();
    let claimant_chat_id = claimant_chat_id.to_string();
    let idempotency_key = idempotency_key.to_string();
    let claimed_at = Utc::now().to_rfc3339();
    update_board_atomic(gcx, task_id, move |board| {
        board
            .claim_card(&card_id, &claimant_chat_id, &idempotency_key, claimed_at)
            .map_err(rule_error)
    })
    .await
}

pub async fn release_card_claim(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
    claimant_chat_id: &str,
) -> Result<TaskBoard, String> {
    let card_id = card_id.to_string();
    let claimant_chat_id = claimant_chat_id.to_string();
    let (board, ()) = update_board_atomic(gcx, task_id, move |board| {
        board
            .release_claim(&card_id, &claimant_chat_id)
            .map_err(rule_error)
    })
    .await?;
    Ok(board)
}

/// Explicit, separately named dependency override. It is recorded on the board
/// with the acting principal and reason; there is no silent bypass.
pub async fn override_card_dependencies(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    card_id: &str,
    overridden_by: &str,
    reason: &str,
) -> Result<(TaskBoard, Vec<String>), String> {
    if reason.trim().is_empty() {
        return Err(WorkError::invalid("dependency override requires a reason").to_string());
    }
    let card_id = card_id.to_string();
    let overridden_by = overridden_by.to_string();
    let reason = reason.to_string();
    let overridden_at = Utc::now().to_rfc3339();
    update_board_atomic(gcx, task_id, move |board| {
        board.require_owner(&overridden_by)?;
        board
            .record_dependency_override(&card_id, &overridden_by, &reason, overridden_at)
            .map_err(rule_error)
    })
    .await
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscoveredCard {
    pub task_id: String,
    pub card_id: String,
    pub title: Option<String>,
    pub column: Option<String>,
    pub agent_chat_id: Option<String>,
    pub freshness: crate::coordination::types::Freshness,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscoveredBoardAuthority {
    pub task_id: String,
    pub rev: u64,
    pub owner_chat_id: Option<String>,
    pub reviewer_chat_ids: Vec<String>,
    pub review_policy: BoardReviewPolicy,
    pub claims: std::collections::BTreeMap<String, CardClaim>,
    pub dependency_overrides: std::collections::BTreeMap<String, DependencyOverride>,
}

/// Claim and role state for a single board. Metadata only; it grants nothing.
pub async fn discover_board_authority(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<DiscoveredBoardAuthority, String> {
    let board = load_board(gcx, task_id).await?;
    Ok(DiscoveredBoardAuthority {
        task_id: task_id.to_string(),
        rev: board.rev,
        owner_chat_id: board.owner_chat_id,
        reviewer_chat_ids: board.reviewer_chat_ids,
        review_policy: board.review_policy,
        claims: board.card_claims,
        dependency_overrides: board.dependency_overrides,
    })
}

#[derive(Debug, serde::Serialize)]
pub struct DiscoveredClaim {
    pub claimant_chat_id: String,
    pub claimed_at: String,
}

#[derive(Debug, serde::Serialize)]
pub struct DiscoveredOverride {
    pub overridden_by: String,
    pub overridden_at: String,
    pub unsatisfied: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct ModelBoardAuthority {
    pub task_id: String,
    pub rev: u64,
    pub owner_chat_id: Option<String>,
    pub reviewer_chat_ids: Vec<String>,
    pub review_policy: BoardReviewPolicy,
    pub claims: std::collections::BTreeMap<String, DiscoveredClaim>,
    pub dependency_overrides: std::collections::BTreeMap<String, DiscoveredOverride>,
}

pub async fn discover_model_cards(
    gcx: &Arc<GlobalContext>,
    caller: &crate::coordination::scope::WorkCaller,
) -> Result<(Vec<DiscoveredCard>, bool), WorkError> {
    let model = caller
        .model
        .as_ref()
        .ok_or_else(WorkError::policy_unavailable)?;
    let before = crate::coordination::privacy_guard::policy_key(gcx, model)?;
    let (rows, degraded) = gcx.work_boards.rows(&caller.source_root).await;
    let destination = crate::privacy::records::provider_destination(&model.id);
    let mut cards = Vec::new();
    for row in rows {
        let task_id = row
            .metadata
            .task_id
            .as_deref()
            .ok_or_else(WorkError::not_visible)?;
        validate_task_id(task_id).map_err(|_| WorkError::not_visible())?;
        let path = caller
            .source_root
            .join(".refact/tasks")
            .join(task_id)
            .join("board.yaml");
        match crate::privacy::filename_filter::check_paths(gcx, &destination, [path.as_path()]) {
            Ok(()) => {}
            Err(
                crate::privacy::filename_filter::PathCheckError::Denied(_)
                | crate::privacy::filename_filter::PathCheckError::Refused(_),
            ) => continue,
            Err(crate::privacy::filename_filter::PathCheckError::Unavailable(_)) => {
                return Err(WorkError::policy_unavailable());
            }
        }
        if let (Some(task_id), Some(card_id)) = (row.metadata.task_id, row.metadata.card_id) {
            cards.push(DiscoveredCard {
                task_id,
                card_id,
                title: row.title,
                column: row.metadata.runtime_status,
                agent_chat_id: row.chat_id,
                freshness: row.metadata.freshness,
            });
        }
    }
    cards.sort_by(|a, b| {
        a.task_id
            .cmp(&b.task_id)
            .then_with(|| a.card_id.cmp(&b.card_id))
    });
    cards.dedup_by(|a, b| a.task_id == b.task_id && a.card_id == b.card_id);
    if crate::coordination::privacy_guard::policy_key(gcx, model)? != before {
        return Err(WorkError::policy_unavailable());
    }
    Ok((cards, degraded))
}

pub async fn discover_model_authority(
    gcx: &Arc<GlobalContext>,
    caller: &crate::coordination::scope::WorkCaller,
    task_id: &str,
) -> Result<ModelBoardAuthority, WorkError> {
    validate_task_id(task_id).map_err(|_| WorkError::not_visible())?;
    let model = caller
        .model
        .as_ref()
        .ok_or_else(WorkError::policy_unavailable)?;
    let before = crate::coordination::privacy_guard::policy_key(gcx, model)?;
    let path = caller
        .source_root
        .join(".refact/tasks")
        .join(task_id)
        .join("board.yaml");
    for directory in [path.parent(), path.parent().and_then(Path::parent)]
        .into_iter()
        .flatten()
    {
        let metadata = fs::symlink_metadata(directory)
            .await
            .map_err(|_| WorkError::not_visible())?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(WorkError::not_visible());
        }
    }
    let destination = crate::privacy::records::provider_destination(&model.id);
    crate::privacy::filename_filter::check_paths(gcx, &destination, [path.as_path()])
        .map_err(|_| WorkError::not_visible())?;
    let body = crate::coordination::board_bootstrap::read_bounded(
        &path,
        &caller.source_root,
        crate::file_activity::settings().max_work_history_bytes,
    )
    .await
    .map_err(|_| WorkError::not_visible())?;
    let value: serde_yaml::Value =
        serde_yaml::from_str(&body).map_err(|_| WorkError::not_visible())?;
    let board: TaskBoard =
        serde_yaml::from_value(value.clone()).map_err(|_| WorkError::not_visible())?;
    let provenance: BoardProvenance = value
        .get("work_provenance")
        .and_then(|value| serde_yaml::from_value(value.clone()).ok())
        .ok_or_else(WorkError::not_visible)?;
    let settings = crate::file_activity::settings();
    if !provenance.authority_valid_for(&board, &settings)
        || board_rows::rows_from_board(&caller.source_root, task_id, &board, &provenance, &settings)
            .is_none()
    {
        return Err(WorkError::not_visible());
    }
    if crate::coordination::privacy_guard::policy_key(gcx, model)? != before {
        return Err(WorkError::policy_unavailable());
    }
    Ok(ModelBoardAuthority {
        task_id: task_id.to_string(),
        rev: board.rev,
        owner_chat_id: board.owner_chat_id,
        reviewer_chat_ids: board.reviewer_chat_ids,
        review_policy: board.review_policy,
        claims: board
            .card_claims
            .into_iter()
            .map(|(id, claim)| {
                (
                    id,
                    DiscoveredClaim {
                        claimant_chat_id: claim.claimant_chat_id,
                        claimed_at: claim.claimed_at,
                    },
                )
            })
            .collect(),
        dependency_overrides: board
            .dependency_overrides
            .into_iter()
            .map(|(id, value)| {
                (
                    id,
                    DiscoveredOverride {
                        overridden_by: value.overridden_by,
                        overridden_at: value.overridden_at,
                        unsatisfied: value.unsatisfied,
                    },
                )
            })
            .collect(),
    })
}

pub async fn board_allows_self_review(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<bool, String> {
    Ok(board_coordination(gcx, task_id)
        .await?
        .board_allow_self_review)
}

pub fn violation_error(violation: BoardRuleViolation) -> String {
    rule_error(violation)
}

pub async fn load_planner_instructions(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<String, String> {
    let task_dir = find_task_dir(gcx, task_id).await?;
    let path = task_dir.join("planner_instructions.md");
    if !path.exists() {
        return Ok(String::new());
    }
    fs::read_to_string(&path).await.map_err(|e| e.to_string())
}

pub async fn save_planner_instructions(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    content: &str,
) -> Result<(), String> {
    let task_dir = find_task_dir(gcx, task_id).await?;
    let path = task_dir.join("planner_instructions.md");
    fs::write(&path, content).await.map_err(|e| e.to_string())
}

fn detect_git_branch_and_commit(workspace_root: &Path) -> (Option<String>, Option<String>) {
    let repo = match Repository::open(workspace_root) {
        Ok(r) => r,
        Err(_) => return (None, None),
    };

    let branch = match repo.head() {
        Ok(head) => head.shorthand().map(|s| s.to_string()),
        Err(_) => None,
    };

    let commit = match repo.head() {
        Ok(head) => match head.peel_to_commit() {
            Ok(c) => Some(c.id().to_string()),
            Err(_) => None,
        },
        Err(_) => None,
    };

    (branch, commit)
}

pub async fn create_task(gcx: Arc<GlobalContext>, name: &str) -> Result<TaskMeta, String> {
    create_task_with_owner(gcx, name, None).await
}

pub async fn create_task_with_owner(
    gcx: Arc<GlobalContext>,
    name: &str,
    created_by: Option<TaskOwnerId>,
) -> Result<TaskMeta, String> {
    let tasks_dir = ensure_tasks_dir(gcx.clone()).await?;
    let task_id = Uuid::new_v4().to_string();
    let task_dir = tasks_dir.join(&task_id);

    fs::create_dir_all(&task_dir)
        .await
        .map_err(|e| e.to_string())?;
    fs::create_dir_all(task_dir.join("trajectories").join("planner"))
        .await
        .map_err(|e| e.to_string())?;
    fs::create_dir_all(task_dir.join("trajectories").join("agents"))
        .await
        .map_err(|e| e.to_string())?;

    let project_dirs = crate::files_correction::get_project_dirs(gcx.clone()).await;
    let (base_branch, base_commit) = project_dirs
        .first()
        .map(|p| detect_git_branch_and_commit(p))
        .unwrap_or((None, None));

    let now = Utc::now().to_rfc3339();
    let has_user_provided_name = !name.trim().is_empty() && name.to_lowercase() != "new task";
    let meta = TaskMeta {
        schema_version: 1,
        id: task_id.clone(),
        name: if has_user_provided_name {
            name.to_string()
        } else {
            "New Task".to_string()
        },
        status: TaskStatus::Planning,
        created_at: now.clone(),
        updated_at: now,
        cards_total: 0,
        cards_done: 0,
        cards_failed: 0,
        agents_active: 0,
        base_branch,
        base_commit,
        default_agent_model: None,
        is_name_generated: has_user_provided_name,
        last_agents_summary_at: None,
        planner_session_state: None,
        created_by,
    };

    save_task_meta(gcx.clone(), &task_id, &meta).await?;
    create_board(gcx.clone(), &task_id, &TaskBoard::default())
        .await
        .map_err(|e| e.message())?;
    save_planner_instructions(gcx.clone(), &task_id, "").await?;
    let canonical_dir = dunce::canonicalize(&task_dir).unwrap_or(task_dir);
    crate::event_bus_core::task_access::task_created(
        &gcx,
        dunce::simplified(&canonical_dir),
        &task_id,
    );

    emit_task_event(
        gcx.clone(),
        TaskEvent::TaskCreated {
            task_id: task_id.clone(),
            meta: meta.clone(),
        },
    )
    .await;
    {
        let ev = refact_buddy_core::types::make_runtime_event(
            "task_created",
            &format!("Task created: {}", meta.name),
            "task",
            &format!("task_{}", task_id),
            "completed",
            None,
        );
        crate::app_state::AppState::from_gcx(gcx)
            .await
            .buddy_event_sink
            .enqueue_event_unattributed(ev)
            .await;
    }

    Ok(meta)
}

pub async fn delete_task(gcx: Arc<GlobalContext>, task_id: &str) -> Result<(), String> {
    let task_dir = find_task_dir(gcx.clone(), task_id).await?;
    let guard = board_lock::acquire_board(&task_dir).await?;
    let tasks_dir = task_dir.parent().map(Path::to_path_buf);
    let chats = crate::chat::trajectories::task_chat_ids(&task_dir).await;
    fs::remove_dir_all(&task_dir)
        .await
        .map_err(|e| e.to_string())?;
    gcx.task_card_states
        .tasks
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(guard.dir());
    gcx.task_card_states.invalidate_execution(guard.dir());
    gcx.work_boards.publish(guard.dir(), None);
    crate::event_bus_core::task_access::task_removed(&gcx, task_id);
    drop(guard);
    let project = crate::coordination::board_index::project_root(&task_dir);
    for chat in &chats {
        crate::chat::trajectories::clean_up_deleted_chat(&gcx, project, chat).await;
    }
    if let Some(tasks_dir) = tasks_dir {
        if let Err(e) = super::index::remove_task_index_entry(&tasks_dir, task_id).await {
            warn!(
                "Failed to remove task {} from index {:?}: {}",
                task_id, tasks_dir, e
            );
        }
    }
    emit_task_event(
        gcx,
        TaskEvent::TaskDeleted {
            task_id: task_id.to_string(),
        },
    )
    .await;
    Ok(())
}

pub async fn update_task_name(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    name: &str,
) -> Result<TaskMeta, String> {
    let mut meta = load_task_meta(gcx.clone(), task_id).await?;
    meta.name = name.to_string();
    meta.is_name_generated = true;
    meta.updated_at = Utc::now().to_rfc3339();
    save_task_meta(gcx.clone(), task_id, &meta).await?;
    emit_task_updated(gcx, task_id.to_string(), meta.clone()).await;
    Ok(meta)
}

pub async fn update_task_stats(gcx: Arc<GlobalContext>, task_id: &str) -> Result<TaskMeta, String> {
    let mut meta = load_task_meta(gcx.clone(), task_id).await?;
    let board = load_board(gcx.clone(), task_id).await?;

    meta.cards_total = board.cards.len();
    meta.cards_done = board.cards.iter().filter(|c| c.column == "done").count();
    meta.cards_failed = board
        .cards
        .iter()
        .filter(|c| c.column == "failed" || c.column == "regressed")
        .count();
    meta.agents_active = active_agent_count(&board.cards);
    meta.updated_at = Utc::now().to_rfc3339();

    save_task_meta(gcx.clone(), task_id, &meta).await?;
    emit_task_updated(gcx, task_id.to_string(), meta.clone()).await;
    Ok(meta)
}

pub(crate) fn active_agent_count(cards: &[BoardCard]) -> usize {
    cards
        .iter()
        .filter(|card| card.column == "doing")
        .map(|card| {
            if let Some(variants) = card.ab_variants.as_ref() {
                if variants.winner.is_none() {
                    return [variants.a.finish.as_ref(), variants.b.finish.as_ref()]
                        .into_iter()
                        .filter(|finish| finish.is_none())
                        .count();
                }
            }
            usize::from(card.agent_chat_id.is_some())
        })
        .sum()
}

pub fn get_task_trajectory_dir(task_dir: &Path, role: &str, agent_id: Option<&str>) -> PathBuf {
    let base = task_dir.join("trajectories").join(role);
    match agent_id {
        Some(id) => base.join(id),
        None => base,
    }
}

#[derive(Debug)]
pub enum TaskChatCreateError {
    Board(String),
    Trajectory(String),
}

pub async fn create_task_chat(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    mode: &str,
) -> Result<(String, crate::chat::types::TaskMeta), TaskChatCreateError> {
    use crate::chat::trajectories::{
        save_initial_task_chat, NON_OWNING_PLANNER_CREATION, PLANNER_BOOTSTRAP_CREATION,
    };
    use TaskChatCreateError::{Board, Trajectory};

    let planner = mode == "task_planner";
    let chat_id = if planner {
        next_planner_chat_id(gcx.clone(), task_id)
            .await
            .map_err(Trajectory)?
    } else {
        Uuid::new_v4().to_string()
    };
    let (dir, guard) = locked_task_dir(gcx.clone(), task_id).await.map_err(Board)?;
    let (existing, provenance) = read_board_with_provenance(&gcx, &dir)
        .await
        .map_err(Board)?;
    let bootstrap = planner
        && existing.owner_chat_id.is_none()
        && existing.owner_epoch == 0
        && existing.owner_custody.is_empty()
        && !super::custody::has_saved_planner_history(&dir.join("trajectories/planner"), task_id)
            .await
            .map_err(Board)?;
    let meta = crate::chat::types::TaskMeta {
        task_id: task_id.into(),
        role: if planner { "planner" } else { "linked" }.into(),
        planner_chat_id: if planner {
            Some(chat_id.clone())
        } else {
            super::custody::current_planner_chat_id(&existing)
        },
        ..Default::default()
    };
    let bootstrap = if bootstrap {
        let mut board = existing.clone();
        board
            .try_transfer_owner(&chat_id, 0)
            .map_err(|e| Board(e.to_string()))?;
        board.rev = board
            .rev
            .checked_add(1)
            .ok_or_else(|| Board("Board revision exhausted".into()))?;
        validate_board(&board, &board_coordination_at(&dir).await.map_err(Board)?)
            .map_err(Board)?;
        let provenance = board_rows::write_provenance(&board, Some((&existing, &provenance)));
        Some((board, provenance))
    } else {
        None
    };
    let creation = if bootstrap.is_some() {
        Some(PLANNER_BOOTSTRAP_CREATION)
    } else {
        planner.then_some(NON_OWNING_PLANNER_CREATION)
    };
    save_initial_task_chat(gcx.clone(), &chat_id, mode, meta.clone(), creation)
        .await
        .map_err(Trajectory)?;
    if planner && bootstrap.is_none() {
        super::custody::record_recovery_target(&dir, &chat_id)
            .await
            .map_err(Trajectory)?;
    }
    if let Some((board, provenance)) = bootstrap {
        #[cfg(any(test, feature = "test-support"))]
        if let Ok(saved) = BEFORE_PLANNER_BOOTSTRAP_PUBLISH.try_with(Clone::clone) {
            saved.notify_one();
            std::future::pending::<()>().await;
        }
        let task_id = task_id.to_owned();
        tokio::spawn(async move {
            write_board_locked(&gcx, &guard, &dir, &board, &provenance).await?;
            emit_task_event(
                gcx,
                TaskEvent::BoardChanged {
                    task_id,
                    rev: board.rev,
                    board,
                },
            )
            .await;
            drop(guard);
            Ok::<_, String>(())
        })
        .await
        .map_err(|error| Board(error.to_string()))?
        .map_err(Board)?;
    } else {
        drop(guard);
    }
    Ok((chat_id, meta))
}

fn should_list_task_trajectory(role: &str, link_type: Option<&str>) -> bool {
    role != "planner"
        || matches!(
            link_type,
            Some("handoff" | "mode_transition" | "branch") | None
        )
}

async fn read_planner_id_counter(task_dir: &Path) -> u32 {
    let path = task_dir.join(PLANNER_ID_COUNTER_FILE);
    match fs::read_to_string(&path).await {
        Ok(content) => content.trim().parse::<u32>().unwrap_or(0),
        Err(_) => 0,
    }
}

async fn write_planner_id_counter(task_dir: &Path, value: u32) -> Result<(), String> {
    let path = task_dir.join(PLANNER_ID_COUNTER_FILE);
    crate::file_activity::write_file_durably(
        &path,
        value.to_string().as_bytes(),
        crate::file_activity::ReplaceMode::Replace,
    )
    .await
    .map(|_| ())
}

/// Reserve the next planner chat id in the standard `planner-{task_id}-{n}` format.
///
/// The returned number is durably reserved before the lock is released, so two
/// callers never receive the same id even when neither has created its chat yet.
pub async fn next_planner_chat_id(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<String, String> {
    let task_dir = find_task_dir(gcx.clone(), task_id).await?;
    let guard = board_lock::acquire_planner_ids(&task_dir).await?;
    let task_dir = guard.dir().to_path_buf();

    let existing = list_task_trajectories_for(
        gcx,
        task_id,
        "planner",
        None,
        crate::chat::trajectory_index::TrajectoryIndexListingCaller::TaskPlannerIdAllocation,
    )
    .await?;
    let prefix = format!("planner-{}-", task_id);
    let max_listed = existing
        .iter()
        .filter_map(|t| {
            t.id.strip_prefix(&prefix)
                .and_then(|s| s.parse::<u32>().ok())
        })
        .max()
        .unwrap_or(0);
    let reserved = max_listed
        .max(read_planner_id_counter(&task_dir).await)
        .checked_add(1)
        .ok_or("Task planner ID counter exhausted")?;
    write_planner_id_counter(&task_dir, reserved).await?;
    drop(guard);

    Ok(format!("planner-{}-{}", task_id, reserved))
}

pub async fn list_task_trajectories(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    role: &str,
    agent_id: Option<&str>,
) -> Result<Vec<TrajectoryInfo>, String> {
    list_task_trajectories_for(
        gcx,
        task_id,
        role,
        agent_id,
        crate::chat::trajectory_index::TrajectoryIndexListingCaller::TaskTrajectoryApi,
    )
    .await
}

pub async fn list_task_trajectories_for(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    role: &str,
    agent_id: Option<&str>,
    caller: crate::chat::trajectory_index::TrajectoryIndexListingCaller,
) -> Result<Vec<TrajectoryInfo>, String> {
    let task_dir = find_task_dir(gcx.clone(), task_id).await?;
    list_task_trajectories_from_dir(gcx, &task_dir, role, agent_id, caller, false).await
}

pub async fn list_task_trajectories_from_dir(
    gcx: Arc<GlobalContext>,
    task_dir: &Path,
    role: &str,
    agent_id: Option<&str>,
    caller: crate::chat::trajectory_index::TrajectoryIndexListingCaller,
    pinned: bool,
) -> Result<Vec<TrajectoryInfo>, String> {
    use crate::chat::trajectories::{could_be_legacy_planner_copy, is_legacy_planner_copy};
    use crate::chat::trajectory_index::TrajectoryIndexListingCaller::TaskTrajectoryApi;

    let mut trajectory_dirs = vec![role];
    let planner_api_listing =
        role == "planner" && agent_id.is_none() && caller == TaskTrajectoryApi;
    if planner_api_listing {
        trajectory_dirs.push("linked");
    }

    let coordinator = AppState::from_gcx(gcx.clone())
        .await
        .chat
        .trajectory_index_coordinator;
    let mut entries = Vec::new();
    for stored_role in trajectory_dirs {
        let traj_dir = get_task_trajectory_dir(task_dir, stored_role, agent_id);
        if !traj_dir.exists() {
            continue;
        }
        if pinned {
            let real = fs::canonicalize(&traj_dir)
                .await
                .map_err(|error| error.to_string())?;
            if dunce::simplified(&real) != traj_dir {
                return Err("Task trajectory directory is not at its trusted path".into());
            }
        }
        entries.extend(
            crate::chat::trajectory_index::list_trajectory_entries_with_rollout_shared_for(
                &coordinator,
                &traj_dir,
                None,
                caller,
            )
            .await?
            .iter()
            .cloned()
            .map(|entry| (stored_role, entry)),
        );
    }
    let legacy_board = if planner_api_listing
        && entries.iter().any(|(role, entry)| {
            *role == "planner"
                && could_be_legacy_planner_copy(&entry.mode, entry.link_type.as_deref())
        }) {
        if pinned {
            require_regular_task_file(&task_dir.join("board.yaml")).await?;
        }
        read_board_from_dir(&gcx, task_dir).await.ok()
    } else {
        None
    };
    let mut trajectories: Vec<TrajectoryInfo> = entries
        .iter()
        .filter(|(stored_role, entry)| {
            should_list_task_trajectory(stored_role, entry.link_type.as_deref())
        })
        .map(|(stored_role, entry)| TrajectoryInfo {
            id: entry.id.clone(),
            task_role: match *stored_role {
                "linked" => Some("linked".into()),
                "planner" => {
                    let linked =
                        could_be_legacy_planner_copy(&entry.mode, entry.link_type.as_deref())
                            && legacy_board
                                .as_ref()
                                .is_some_and(|board| is_legacy_planner_copy(board, &entry.id));
                    Some(if linked { "linked" } else { "planner" }.into())
                }
                _ => None,
            },
            title: entry.title.clone(),
            created_at: entry.created_at.clone(),
            updated_at: entry.updated_at.clone(),
            session_state: None,
            mode: Some(entry.mode.clone()),
            parent_id: entry.parent_id.clone(),
            waiting_for_card_ids: entry.waiting_for_card_ids.clone(),
        })
        .collect();

    trajectories.sort_by(|a, b| a.created_at.cmp(&b.created_at));

    let sessions = gcx.chat_sessions.read().await;
    for traj in &mut trajectories {
        if let Some(session_arc) = sessions.get(&traj.id) {
            let session = session_arc.lock().await;
            if pinned
                && !session.thread.task_meta.as_ref().is_some_and(|meta| {
                    task_dir.file_name().and_then(|name| name.to_str())
                        == Some(meta.task_id.as_str())
                })
            {
                continue;
            }
            traj.session_state = Some(session.runtime.state.to_string());
            if !session.waiting_for_card_ids.is_empty() {
                traj.waiting_for_card_ids = session.waiting_for_card_ids.clone();
            }
        }
    }

    Ok(trajectories)
}

pub fn infer_task_id_from_chat_id(chat_id: &str) -> Option<String> {
    if let Some(id) = chat_id.strip_prefix("orch-") {
        return Some(id.to_string());
    }
    if let Some(id) = chat_id.strip_prefix("plan-") {
        return Some(id.to_string());
    }
    if let Some(rest) = chat_id.strip_prefix("planner-") {
        if let Some((task_id, suffix)) = rest.rsplit_once('-') {
            if !task_id.is_empty()
                && !suffix.is_empty()
                && suffix.chars().all(|c| c.is_ascii_digit())
            {
                return Some(task_id.to_string());
            }
        }
        return Some(rest.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn retired_worker_index_is_bounded_and_never_accepts_conflicting_history() {
        let legacy = TaskBoard::default();
        let encoded = serde_yaml::to_string(&legacy).unwrap();
        assert!(!encoded.contains("retired_workers:"));
        let mut before: TaskBoard = serde_yaml::from_str(&encoded).unwrap();
        for index in 0..4096 {
            before.retired_workers.insert(
                format!("retired-{index:04}"),
                super::super::types::RetiredWorker {
                    card_id: "T-old".into(),
                    agent_id: format!("agent-{index}"),
                    retired_at_revision: index + 1,
                },
            );
        }
        before.rev = 4097;
        let mut card = crate::tasks::test_fixtures::test_card();
        card.agent_chat_id = Some("latest".into());
        card.assignee = Some("latest-agent".into());
        before.cards.push(card);
        let mut after = before.clone();
        after.cards[0].agent_chat_id = None;
        record_retired_workers(&before, &mut after).unwrap();
        assert_eq!(after.retired_workers.len(), 4096);
        assert!(!after.retired_workers.contains_key("retired-0000"));
        assert!(after.retired_workers.contains_key("retired-0001"));
        assert_eq!(after.retired_workers["latest"].agent_id, "latest-agent");
        let mut conflicting = before.clone();
        conflicting.retired_workers.insert(
            "latest".into(),
            super::super::types::RetiredWorker {
                card_id: before.cards[0].id.clone(),
                agent_id: "wrong-agent".into(),
                retired_at_revision: 1,
            },
        );
        let mut proposed = conflicting.clone();
        proposed.cards[0].agent_chat_id = None;
        assert!(record_retired_workers(&conflicting, &mut proposed).is_err());
        let mut reused = before.clone();
        reused.cards[0].assignee = Some("replacement-agent".into());
        assert!(record_retired_workers(&before, &mut reused).is_err());
    }

    #[tokio::test]
    async fn reply_ack_binding_follows_custody_without_granting_old_owner_writes() {
        let temp = tempfile::tempdir().unwrap();
        let task = "reply-ack-custody";
        let gcx = task_with_cards(temp.path(), task, vec![]).await;
        update_board_atomic(gcx.clone(), task, |board| {
            board.transfer_owner("old", 1);
            Ok(())
        })
        .await
        .unwrap();
        let binding = TaskDirectoryBinding::capture(gcx.clone(), temp.path(), task)
            .await
            .unwrap();
        update_board_atomic(gcx.clone(), task, |board| {
            board.transfer_owner("new", 2);
            Ok(())
        })
        .await
        .unwrap();
        binding
            .acknowledge_custody_reply(gcx.clone(), "old", |board| {
                board.planner_replies.entry("card".into()).or_default();
                Ok(())
            })
            .await
            .unwrap();
        let board = load_board(gcx.clone(), task).await.unwrap();
        assert!(board.planner_replies.contains_key("card"));
        assert!(board.require_owner("old").is_err());
        assert!(binding
            .acknowledge_custody_reply(gcx, "foreign", |_| Ok(()))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn exhausted_busy_setup_preserves_failed_identity_without_asserting_a_session() {
        let temp = tempfile::tempdir().unwrap();
        let task = "busy-setup-attention";
        let gcx = task_with_cards(
            temp.path(),
            task,
            vec![claimable_card("T-1", vec![], "planned")],
        )
        .await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let chat = format!("busy-{}", Uuid::new_v4());
        super::super::admission::reserve(&app, &chat, "project", "planner", 0)
            .await
            .unwrap();
        let binding = TaskDirectoryBinding::capture(gcx.clone(), temp.path(), task)
            .await
            .unwrap();
        let original = load_board(gcx.clone(), task).await.unwrap().cards[0].clone();
        let receipt = AcceptedTaskAttempt::new(
            &binding,
            &original,
            "agent",
            super::super::admission::current_attempt(&chat).unwrap(),
            None,
        );
        update_board_atomic(gcx.clone(), task, |board| {
            let card = &mut board.cards[0];
            card.column = "doing".into();
            card.assignee = Some("agent".into());
            card.agent_chat_id = Some(chat.clone());
            Ok(())
        })
        .await
        .unwrap();
        receipt
            .reconcile(gcx.clone(), false, &String::from(PlannerProofError::Busy))
            .await
            .unwrap();
        super::super::admission::end(&chat).await;
        let board = load_board(gcx, task).await.unwrap();
        assert_eq!(board.cards[0].column, "failed");
        assert_eq!(board.cards[0].agent_chat_id.as_deref(), Some(chat.as_str()));
        assert!(board.cards[0].completed_at.is_some());
        assert!(board.cards[0]
            .final_report
            .as_deref()
            .unwrap()
            .contains("planner_busy"));
        assert!(
            board.pre_session_failures.is_empty(),
            "missing origin evidence is not a restart receipt"
        );
    }

    #[tokio::test]
    async fn live_planner_lock_contention_is_typed_retryable() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let session = Arc::new(tokio::sync::Mutex::new(
            crate::chat::types::ChatSession::new("busy-planner".into()),
        ));
        gcx.chat_sessions
            .write()
            .await
            .insert("busy-planner".into(), session.clone());
        let _held = session.lock().await;
        let error = match PlannerProof::capture_once(gcx, "task", "busy-planner").await {
            Err(error) => error,
            Ok(_) => panic!("locked live identity must not fall back to persisted proof"),
        };
        assert!(matches!(&error, PlannerProofError::Busy));
        let encoded = String::from(error);
        assert!(planner_proof_busy(&encoded));
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(value["retryable"], true);
    }

    #[tokio::test]
    async fn reopening_failed_card_releases_spawn_identity() {
        let temp = tempfile::tempdir().unwrap();
        let task_id = "reopen-failed";
        let mut card = claimable_card("T-1", vec![], "failed");
        card.assignee = Some("old-agent".into());
        card.agent_chat_id = Some("old-chat".into());
        let gcx = task_with_cards(temp.path(), task_id, vec![card]).await;
        update_board_atomic(gcx.clone(), task_id, |board| {
            board.card_claims.insert(
                "T-1".into(),
                CardClaim {
                    claimant_chat_id: "old-chat".into(),
                    idempotency_key: "old-key".into(),
                    claimed_at: "old".into(),
                    owner_epoch: None,
                    claim_revision: None,
                },
            );
            Ok(())
        })
        .await
        .unwrap();
        let (board, ()) = update_board_atomic(gcx.clone(), task_id, |board| {
            board.get_card_mut("T-1").unwrap().column = "planned".into();
            Ok(())
        })
        .await
        .unwrap();
        assert!(board.card_claim("T-1").is_none());
        assert_eq!(board.get_card("T-1").unwrap().agent_chat_id, None);
        claim_card(gcx, task_id, "T-1", "new-chat", "new-key")
            .await
            .unwrap();
    }

    #[test]
    fn board_reconcile_identity_api_failure_does_not_mask_real_mismatch() {
        let unavailable =
            || std::io::Error::new(std::io::ErrorKind::Unsupported, "identity unavailable");
        assert_eq!(
            verify_board_identity(Ok((1, 1)), Ok((2, 1)), None)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(
            verify_board_identity(Err(unavailable()), Ok((1, 2)), None)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(!verify_board_identity(Err(unavailable()), Ok((1, 1)), None).unwrap());
        assert!(verify_board_identity(Ok((1, 1)), Ok((1, 1)), None).unwrap());
        assert_eq!(
            verify_board_identity(Ok((1, 0)), Ok((2, 1)), None)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(
            verify_board_identity(Err(unavailable()), Ok((1, 1)), Some(2))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(
            verify_board_identity(Ok((1, 0)), Err(unavailable()), Some(2))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn board_reconcile_publishers_report_source_loss_without_watcher() {
        let mut outcomes = Vec::new();
        for action in [
            "writer",
            "writer-directory",
            "reader",
            "reader-directory",
            "transient",
        ] {
            let root = tempfile::tempdir().unwrap();
            let id = "publisher-observation";
            let gcx = task_with_board(root.path(), id).await;
            let dir = find_task_dir(gcx.clone(), id).await.unwrap();
            if action.starts_with("writer") {
                let entered = Arc::new(tokio::sync::Notify::new());
                let resume = Arc::new(tokio::sync::Notify::new());
                let write = tokio::spawn(BOARD_AFTER_WRITE.scope(
                    (entered.clone(), resume.clone()),
                    update_board_atomic(gcx.clone(), id, |_| Ok(())),
                ));
                entered.notified().await;
                if action == "writer-directory" {
                    fs::remove_dir_all(&dir).await.unwrap();
                    fs::write(&dir, "not a directory").await.unwrap();
                } else {
                    fs::remove_file(dir.join("board.yaml")).await.unwrap();
                }
                resume.notify_one();
                write.await.unwrap().unwrap();
            } else {
                let held = board_lock::acquire_board(&dir).await.unwrap();
                if action == "reader-directory" {
                    fs::remove_dir_all(&dir).await.unwrap();
                } else if action == "reader" {
                    fs::remove_file(dir.join("board.yaml")).await.unwrap();
                }
                let result = BOARD_TRANSIENT_READ
                    .scope(
                        action == "transient",
                        load_board_locked(gcx.clone(), id, &held),
                    )
                    .await;
                assert_eq!(result.is_err(), action == "reader-directory");
            }
            outcomes.push((
                action,
                gcx.task_card_states.execution_at(&dir).is_some(),
                gcx.task_card_states
                    .reconcile_requested
                    .lock()
                    .unwrap()
                    .contains(&dir),
            ));
        }
        assert_eq!(
            outcomes,
            vec![
                ("writer", false, true),
                ("writer-directory", false, true),
                ("reader", false, true),
                ("reader-directory", false, true),
                ("transient", true, true)
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn board_reconcile_normalization_does_not_hold_workspace_mutex() {
        let root = tempfile::tempdir().unwrap();
        let id = "normalization-lock";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate_entered = entered.clone();
        let (resume, gate_resume) = std::sync::mpsc::channel();
        let gate_resume = std::sync::Mutex::new(gate_resume);
        let watcher = tokio::spawn(BOARD_WORKSPACE_NORMALIZE.scope(
            Box::new(move || {
                gate_entered.notify_one();
                gate_resume.lock().unwrap().recv().unwrap();
            }),
            {
                let gcx = gcx.clone();
                async move {
                    refresh_execution_board(
                        &gcx,
                        dir.parent().unwrap(),
                        id,
                        None,
                        Some(&tokio_util::sync::CancellationToken::new()),
                    )
                    .await
                }
            },
        ));
        entered.notified().await;
        let available = gcx.documents_state.workspace_folders.try_lock().is_ok();
        resume.send(()).unwrap();
        watcher.await.unwrap().unwrap();
        assert!(available, "workspace mutex held during normalization");
    }

    #[tokio::test]
    async fn board_reconcile_cas_miss_preserves_newer_but_requests_recheck() {
        let root = tempfile::tempdir().unwrap();
        let id = "revocation-cas";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let moved = dir.with_file_name("parked-board");
        fs::rename(&dir, &moved).await.unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let refresh = tokio::spawn(
            BOARD_INVALID_GATE.scope((entered.clone(), resume.clone()), {
                let gcx = gcx.clone();
                let dir = dir.clone();
                async move { refresh_execution_board_at(&gcx, dir.parent().unwrap(), id).await }
            }),
        );
        entered.notified().await;
        fs::rename(&moved, &dir).await.unwrap();
        let (newer, ()) = update_board_atomic(gcx.clone(), id, |_| Ok(()))
            .await
            .unwrap();
        fs::remove_dir_all(&dir).await.unwrap();
        resume.notify_one();
        let outcome = refresh.await.unwrap();
        assert_eq!(
            gcx.task_card_states.execution_at(&dir).unwrap().rev,
            newer.rev
        );
        assert!(
            matches!(outcome, Err(ExecutionRefreshError::Retry(_))),
            "{outcome:?}"
        );
        assert!(refresh_execution_board_at(&gcx, dir.parent().unwrap(), id)
            .await
            .is_err());
        assert!(gcx.task_card_states.execution_at(&dir).is_none());
    }

    #[tokio::test]
    async fn board_reconcile_valid_stamp_cannot_restore_revoked_permit() {
        let root = tempfile::tempdir().unwrap();
        let id = "revoked-writer-stamp";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let write = tokio::spawn(BOARD_AFTER_WRITE.scope(
            (entered.clone(), resume.clone()),
            update_board_atomic(gcx.clone(), id, |_| Ok(())),
        ));
        entered.notified().await;
        assert!(board_stamp(&dir.join("board.yaml"))
            .await
            .unwrap()
            .is_some());
        let previous = gcx.task_card_states.execution_at(&dir).unwrap();
        assert_eq!(
            gcx.task_card_states
                .revoke_execution_if_current(&dir, Some(&previous)),
            Ok(true)
        );
        resume.notify_one();
        let (written, ()) = write.await.unwrap().unwrap();
        assert_eq!(
            load_board_unlocked(gcx.clone(), id).await.unwrap().rev,
            written.rev
        );
        assert!(gcx.task_card_states.execution_at(&dir).is_none());
    }

    #[tokio::test]
    async fn board_reconcile_revocation_fences_read_and_write_publishers() {
        let mut retained = Vec::new();
        for writing in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let id = "publisher-source-loss";
            let gcx = task_with_board(root.path(), id).await;
            let dir = find_task_dir(gcx.clone(), id).await.unwrap();
            let _settings = board_lock::set_board_lock_settings_override(
                &dir,
                board_lock::BoardLockSettings {
                    wait_timeout_ms: 100,
                    poll_interval_ms: 5,
                },
            );
            let entered = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let worker = tokio::spawn({
                let gcx = gcx.clone();
                let dir = dir.clone();
                let gate = (entered.clone(), resume.clone());
                async move {
                    if writing {
                        BOARD_AFTER_WRITE
                            .scope(gate, update_board_atomic(gcx, id, |_| Ok(())))
                            .await
                            .map(|_| ())
                    } else {
                        let guard = board_lock::acquire_board(&dir).await.unwrap();
                        BOARD_BEFORE_PUBLISH
                            .scope(gate, load_board_locked(gcx, id, &guard))
                            .await
                            .map(|_| ())
                    }
                }
            });
            entered.notified().await;
            fs::remove_file(dir.join("board.yaml")).await.unwrap();
            assert!(matches!(
                refresh_execution_board_at(&gcx, dir.parent().unwrap(), id).await,
                Err(ExecutionRefreshError::Invalid(_))
            ));
            assert!(gcx.task_card_states.execution_at(&dir).is_none());
            resume.notify_one();
            let _ = worker.await.unwrap();
            if gcx.task_card_states.execution_at(&dir).is_some() {
                retained.push(writing);
            }
        }
        assert!(
            retained.is_empty(),
            "resurrected authority (writing): {retained:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn board_reconcile_rejects_a_late_hardlink() {
        let root = tempfile::tempdir().unwrap();
        let id = "late-hardlink";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let refresh = tokio::spawn(BOARD_FINAL_IDENTITY.scope(
            (entered.clone(), resume.clone()),
            {
                let gcx = gcx.clone();
                let dir = dir.clone();
                async move { refresh_execution_board_at(&gcx, dir.parent().unwrap(), id).await }
            },
        ));
        entered.notified().await;
        fs::hard_link(dir.join("board.yaml"), root.path().join("alias.yaml"))
            .await
            .unwrap();
        resume.notify_one();
        assert!(matches!(
            refresh.await.unwrap(),
            Err(ExecutionRefreshError::Invalid(_))
        ));
        assert!(gcx.task_card_states.execution_at(&dir).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_task_file_observed_mid_replacement_is_judged_by_its_replacement() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("planner.json");
        std::fs::write(&path, b"saved").unwrap();
        // An lstat racing a writer's atomic rename reports the replaced inode, now unlinked.
        let replaced = std::fs::File::open(&path).unwrap();
        let staged = root.path().join(".planner.json.tmp");
        std::fs::write(&staged, b"saved again").unwrap();
        std::fs::rename(&staged, &path).unwrap();
        let stale = replaced.metadata().unwrap();
        assert_eq!(stale.nlink(), 0);
        check_observed_task_file(&path, Ok(stale.clone()))
            .await
            .unwrap();

        // Deleted rather than replaced: the file is reported missing, not as an alias.
        std::fs::remove_file(&path).unwrap();
        let error = check_observed_task_file(&path, Ok(stale))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);

        // A real second link is still refused.
        std::fs::write(&path, b"saved").unwrap();
        std::fs::hard_link(&path, root.path().join("alias.json")).unwrap();
        let error = require_regular_task_file(&path).await.unwrap_err();
        assert!(error.contains("unsafe hardlink alias"), "{error}");
    }

    #[tokio::test]
    async fn board_reconcile_rollback_publishes_restore_and_next_write() {
        let root = tempfile::tempdir().unwrap();
        let id = "rollback-board";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let original = load_board(gcx.clone(), id).await.unwrap();
        for _ in 0..3 {
            update_board_atomic(gcx.clone(), id, |_| Ok(()))
                .await
                .unwrap();
        }
        fs::write(
            dir.join("board.yaml"),
            serde_yaml::to_string(&original).unwrap(),
        )
        .await
        .unwrap();
        refresh_execution_board_at(&gcx, dir.parent().unwrap(), id)
            .await
            .unwrap();
        let restored = gcx.task_card_states.execution_at(&dir).unwrap().rev;
        let (next, ()) = update_board_atomic(gcx.clone(), id, |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(
            restored, original.rev,
            "locked refresh must publish the restored revision"
        );
        assert_eq!(
            gcx.task_card_states.execution_at(&dir).unwrap().rev,
            next.rev
        );
    }

    #[tokio::test]
    async fn board_reconcile_malformed_cannot_be_defeated_by_unlocked_read() {
        let root = tempfile::tempdir().unwrap();
        let id = "malformed-race";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let reader_ready = Arc::new(tokio::sync::Notify::new());
        let reader_resume = Arc::new(tokio::sync::Notify::new());
        let reader = tokio::spawn(UNLOCKED_BOARD_READ_GATE.scope(
            (reader_ready.clone(), reader_resume.clone()),
            load_board_unlocked(gcx.clone(), id),
        ));
        reader_ready.notified().await;
        fs::write(dir.join("board.yaml"), "cards: [invalid")
            .await
            .unwrap();
        let refresh_ready = Arc::new(tokio::sync::Notify::new());
        let refresh_resume = Arc::new(tokio::sync::Notify::new());
        let refresh = tokio::spawn(REFRESH_BOARD_READ_GATE.scope(
            (refresh_ready.clone(), refresh_resume.clone()),
            {
                let gcx = gcx.clone();
                let dir = dir.clone();
                async move { refresh_execution_board_at(&gcx, dir.parent().unwrap(), id).await }
            },
        ));
        refresh_ready.notified().await;
        reader_resume.notify_one();
        reader.await.unwrap().unwrap();
        refresh_resume.notify_one();
        assert!(refresh.await.unwrap().is_err());
        assert!(
            gcx.task_card_states.execution_at(&dir).is_none(),
            "stale bytes cannot keep authority"
        );
    }

    #[tokio::test]
    async fn board_reconcile_revokes_when_directory_disappears_in_acquire() {
        let root = tempfile::tempdir().unwrap();
        let id = "deleted-during-acquire";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let held = board_lock::acquire_board(&dir).await.unwrap();
        let contended = Arc::new(tokio::sync::Notify::new());
        let refresh = tokio::spawn(board_lock::BOARD_LOCK_CONTENDED.scope(contended.clone(), {
            let gcx = gcx.clone();
            let dir = dir.clone();
            async move { refresh_execution_board_at(&gcx, dir.parent().unwrap(), id).await }
        }));
        contended.notified().await;
        fs::remove_dir_all(&dir).await.unwrap();
        drop(held);
        assert!(refresh.await.unwrap().is_err());
        assert!(
            gcx.task_card_states.execution_at(&dir).is_none(),
            "deleted task retains authority"
        );
    }

    #[tokio::test]
    async fn board_reconcile_revokes_missing_file_after_lock_timeout() {
        let root = tempfile::tempdir().unwrap();
        let id = "file-deleted-during-acquire";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let held = board_lock::acquire_board(&dir).await.unwrap();
        let _settings = board_lock::set_board_lock_settings_override(
            &dir,
            board_lock::BoardLockSettings {
                wait_timeout_ms: 100,
                poll_interval_ms: 5,
            },
        );
        fs::remove_file(dir.join("board.yaml")).await.unwrap();
        let contended = Arc::new(tokio::sync::Notify::new());
        let refresh = tokio::spawn(board_lock::BOARD_LOCK_CONTENDED.scope(contended.clone(), {
            let gcx = gcx.clone();
            let dir = dir.clone();
            async move { refresh_execution_board_at(&gcx, dir.parent().unwrap(), id).await }
        }));
        contended.notified().await;
        let result = refresh.await.unwrap();
        assert!(
            matches!(result, Err(ExecutionRefreshError::Invalid(_))),
            "{result:?}"
        );
        assert!(gcx.task_card_states.execution_at(&dir).is_none());
        drop(held);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn board_reconcile_does_not_publish_bytes_from_swapped_path() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let id = "board-alias-swap";
        let gcx = task_with_board(root.path(), id).await;
        let dir = find_task_dir(gcx.clone(), id).await.unwrap();
        let path = dir.join("board.yaml");
        let outside = root.path().join("outside.yaml");
        let mut board = load_board(gcx.clone(), id).await.unwrap();
        board.rev += 1;
        board.owner_chat_id = Some("outside".into());
        fs::write(&outside, serde_yaml::to_string(&board).unwrap())
            .await
            .unwrap();
        let ready = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let refresh = tokio::spawn(REFRESH_BOARD_READ_GATE.scope(
            (ready.clone(), resume.clone()),
            {
                let gcx = gcx.clone();
                let dir = dir.clone();
                async move { refresh_execution_board_at(&gcx, dir.parent().unwrap(), id).await }
            },
        ));
        ready.notified().await;
        fs::remove_file(&path).await.unwrap();
        symlink(outside, path).unwrap();
        resume.notify_one();
        refresh.await.unwrap().ok();
        assert!(
            !gcx.task_card_states
                .execution_at(&dir)
                .is_some_and(|board| { board.owner_chat_id.as_deref() == Some("outside") }),
            "foreign bytes became execution authority"
        );
    }

    #[tokio::test]
    async fn parsed_board_cache_rechecks_external_content() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_board(temp.path(), "cache-board").await;
        let dir = find_task_dir(gcx.clone(), "cache-board").await.unwrap();
        let original = load_board(gcx.clone(), "cache-board").await.unwrap();
        let before = gcx.task_card_states.parse_count();
        assert_eq!(
            load_board(gcx.clone(), "cache-board").await.unwrap().rev,
            original.rev
        );
        assert_eq!(gcx.task_card_states.parse_count(), before);
        let mut replacement = original;
        replacement.transfer_owner("external", 1);
        fs::write(
            dir.join("board.yaml"),
            serde_yaml::to_string(&replacement).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            load_board(gcx.clone(), "cache-board")
                .await
                .unwrap()
                .owner_chat_id
                .as_deref(),
            Some("external")
        );
        assert_eq!(gcx.task_card_states.parse_count(), before + 1);
    }

    #[test]
    fn subprocess_board_claim() {
        let Ok(root) = std::env::var("REFACT_TEST_BOARD_RACE_ROOT") else {
            return;
        };
        let id = std::env::var("REFACT_TEST_BOARD_RACE_ID").unwrap();
        let root = PathBuf::from(root);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let gcx = crate::global_context::tests::make_test_gcx().await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            std::fs::write(root.join(format!("ready-{id}")), "ready").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !root.join("go").exists() {
                assert!(std::time::Instant::now() < deadline);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let result = update_board_atomic(gcx, "task-race", |board| {
                let card = board.cards.first_mut().ok_or("card missing")?;
                if card.agent_chat_id.is_some() {
                    return Err("already claimed".into());
                }
                card.agent_chat_id = Some(id.clone());
                card.column = "doing".into();
                Ok(())
            })
            .await;
            std::fs::write(
                root.join(format!("result-{id}")),
                if result.is_ok() { "won" } else { "claimed" },
            )
            .unwrap();
        });
    }

    #[test]
    fn cooperating_processes_cannot_both_claim_one_board_card() {
        let root = tempfile::tempdir().unwrap();
        let task = root.path().join(".refact/tasks/task-race");
        std::fs::create_dir_all(&task).unwrap();
        let board: TaskBoard = serde_json::from_value(serde_json::json!({"cards":[{
            "id":"card","title":"Claim","column":"planned","created_at":"2026-01-01T00:00:00Z"
        }]}))
        .unwrap();
        std::fs::write(
            task.join("board.yaml"),
            serde_yaml::to_string(&board).unwrap(),
        )
        .unwrap();
        let spawn = |id: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tasks::storage::tests::subprocess_board_claim",
                    "--nocapture",
                ])
                .env("REFACT_TEST_BOARD_RACE_ROOT", root.path())
                .env("REFACT_TEST_BOARD_RACE_ID", id)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut a = spawn("a");
        let mut b = spawn("b");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !root.path().join("ready-a").exists() || !root.path().join("ready-b").exists() {
            if std::time::Instant::now() >= deadline {
                let _ = a.kill();
                let _ = b.kill();
                let _ = a.wait();
                let _ = b.wait();
                panic!("board subprocesses did not reach barrier");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::write(root.path().join("go"), "go").unwrap();
        assert!(a.wait().unwrap().success());
        assert!(b.wait().unwrap().success());
        let a = std::fs::read_to_string(root.path().join("result-a")).unwrap();
        let b = std::fs::read_to_string(root.path().join("result-b")).unwrap();
        assert_ne!(a, b);
        let board: TaskBoard =
            serde_yaml::from_str(&std::fs::read_to_string(task.join("board.yaml")).unwrap())
                .unwrap();
        assert_eq!(board.rev, 1);
        assert!(board.cards[0].agent_chat_id.is_some());
    }
    use super::*;
    use crate::tasks::types::{BoardCard, TaskBoard, TaskMeta, TaskStatus};

    fn test_meta(task_id: &str, name: &str, updated_at: &str) -> TaskMeta {
        TaskMeta {
            schema_version: 1,
            id: task_id.to_string(),
            name: name.to_string(),
            status: TaskStatus::Planning,
            created_at: updated_at.to_string(),
            updated_at: updated_at.to_string(),
            cards_total: 0,
            cards_done: 0,
            cards_failed: 0,
            agents_active: 0,
            base_branch: None,
            base_commit: None,
            default_agent_model: None,
            is_name_generated: false,
            last_agents_summary_at: None,
            planner_session_state: None,
            created_by: None,
        }
    }

    async fn setup_workspace(root: &std::path::Path) -> Arc<GlobalContext> {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_path_buf()];
        gcx
    }

    async fn save_meta_at_barrier(
        gcx: Arc<GlobalContext>,
        task_dir: &Path,
        meta: &TaskMeta,
        fail: bool,
        observe: impl std::future::Future<Output = ()>,
    ) -> Result<(), String> {
        let staged = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let barrier = crate::file_activity::DurableRenameBarrier {
            target: board_lock::canonical_dir(task_dir)
                .await
                .unwrap()
                .join("meta.yaml"),
            staged: staged.clone(),
            release: release.clone(),
            fail,
        };
        let save = crate::file_activity::BEFORE_DURABLE_RENAME
            .scope(barrier, save_task_meta(gcx, &meta.id, meta));
        let mut reader = Box::pin(async {
            staged.notified().await;
            let staged_files = std::fs::read_dir(task_dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "durable-tmp"))
                .collect::<Vec<_>>();
            assert_eq!(staged_files.len(), 1);
            assert_eq!(
                fs::read_to_string(&staged_files[0]).await.unwrap(),
                serde_yaml::to_string(meta).unwrap()
            );
            observe.await;
            release.notify_one();
        });
        assert!(futures::poll!(reader.as_mut()).is_pending());
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(save, reader).0
        })
        .await
        .expect("metadata save and reader must reach the publication barrier")
    }

    #[tokio::test]
    async fn task_meta_publication_keeps_complete_documents_and_preserves_old_on_failure() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_workspace(temp.path()).await;
        let task_id = "task-meta-publication";
        let task_dir = temp.path().join(".refact/tasks").join(task_id);
        fs::create_dir_all(&task_dir).await.unwrap();
        let meta_path = task_dir.join("meta.yaml");
        let index_path = task_dir.parent().unwrap().join("index.json");
        let mut old = test_meta(task_id, "Original", "2026-01-01T00:00:00Z");
        old.status = TaskStatus::Active;
        old.cards_total = 7;
        old.cards_done = 2;
        old.cards_failed = 1;
        old.agents_active = 3;
        old.base_branch = Some("main".into());
        old.base_commit = Some("base-commit".into());
        old.default_agent_model = Some("provider/model".into());
        old.is_name_generated = true;
        old.last_agents_summary_at = Some("2026-01-01T00:00:00Z".into());
        old.planner_session_state = Some("idle".into());
        let old_content = serde_yaml::to_string(&old).unwrap();

        save_meta_at_barrier(gcx.clone(), &task_dir, &old, false, async {
            assert_eq!(
                fs::read(&meta_path).await.unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
            assert!(!index_path.exists());
        })
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&meta_path).await.unwrap(), old_content);
        let old_index = fs::read(&index_path).await.unwrap();
        let index = super::super::index::read_task_index(task_dir.parent().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(
            serde_yaml::to_string(&index.entries[0].meta).unwrap(),
            old_content
        );
        let mut new = old.clone();
        new.name = "Replacement".into();
        new.updated_at = "2026-01-02T00:00:00Z".into();
        let new_content = serde_yaml::to_string(&new).unwrap();
        assert_ne!(new_content, old_content);

        let error = save_meta_at_barrier(gcx.clone(), &task_dir, &new, true, async {
            let loaded = load_task_meta(gcx.clone(), task_id).await.unwrap();
            assert_eq!(serde_yaml::to_string(&loaded).unwrap(), old_content);
            assert_eq!(fs::read(&index_path).await.unwrap(), old_index);
        })
        .await
        .unwrap_err();
        assert!(
            error.contains("injected failure before durable rename"),
            "{error}"
        );
        assert!(error.contains("Failed to publish task metadata"), "{error}");
        assert_eq!(fs::read_to_string(&meta_path).await.unwrap(), old_content);
        assert_eq!(fs::read(&index_path).await.unwrap(), old_index);

        save_meta_at_barrier(gcx.clone(), &task_dir, &new, false, async {
            let loaded = load_task_meta(gcx.clone(), task_id).await.unwrap();
            assert_eq!(serde_yaml::to_string(&loaded).unwrap(), old_content);
            assert_eq!(fs::read(&index_path).await.unwrap(), old_index);
        })
        .await
        .unwrap();
        let loaded = load_task_meta(gcx, task_id).await.unwrap();
        assert_eq!(serde_yaml::to_string(&loaded).unwrap(), new_content);
        let index = super::super::index::read_task_index(task_dir.parent().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(index.entries.len(), 1);
        assert_eq!(
            serde_yaml::to_string(&index.entries[0].meta).unwrap(),
            new_content
        );
        assert!(std::fs::read_dir(&task_dir).unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|ext| ext != "durable-tmp")
        }));
    }

    async fn task_with_board(root: &std::path::Path, task_id: &str) -> Arc<GlobalContext> {
        let gcx = setup_workspace(root).await;
        let task_dir = root.join(".refact/tasks").join(task_id);
        tokio::fs::create_dir_all(&task_dir).await.unwrap();
        save_task_meta(
            gcx.clone(),
            task_id,
            &test_meta(task_id, "Task", "2026-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
        create_board(gcx.clone(), task_id, &TaskBoard::default())
            .await
            .unwrap();
        gcx
    }

    #[tokio::test]
    async fn planner_bootstrap_preserves_discoverable_board_authority() {
        let temp = tempfile::tempdir().unwrap();
        let task_id = "bootstrap-authority";
        let gcx = task_with_board(temp.path(), task_id).await;
        let (owner, _) = create_task_chat(gcx.clone(), task_id, "task_planner")
            .await
            .unwrap();
        let dir = find_task_dir(gcx.clone(), task_id).await.unwrap();
        let (board, provenance) = read_board_with_provenance(&gcx, &dir).await.unwrap();
        assert_eq!(board.owner_chat_id.as_deref(), Some(owner.as_str()));
        assert_eq!(board.rev, 1);
        assert!(provenance.authority_valid_for(&board, &crate::file_activity::settings()));
    }

    struct BoardLockSettingsGuard(crate::runtime_settings::TrajectoryRuntimeSettings);

    impl BoardLockSettingsGuard {
        fn generous_timeout() -> Self {
            let previous = crate::runtime_settings::current();
            let mut settings = previous.clone();
            settings.coordination.lock_timeout_secs = 120;
            crate::runtime_settings::install_startup(settings);
            Self(previous)
        }
    }

    impl Drop for BoardLockSettingsGuard {
        fn drop(&mut self) {
            crate::runtime_settings::install_startup(self.0.clone());
        }
    }

    #[tokio::test]
    async fn create_board_refuses_to_clobber_existing_board() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_board(temp.path(), "task-create-once").await;

        let again = create_board(gcx.clone(), "task-create-once", &TaskBoard::default()).await;

        assert!(matches!(again, Err(BoardSaveError::Conflict(_))));
    }

    #[tokio::test]
    async fn save_board_checked_rejects_stale_revision() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_board(temp.path(), "task-checked").await;

        let (board, _) = update_board_atomic(gcx.clone(), "task-checked", |board| {
            board.cards.clear();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(board.rev, 1);

        let stale = save_board_checked(gcx.clone(), "task-checked", 0, &board).await;
        assert_eq!(
            stale.unwrap_err().conflict(),
            Some(BoardConflict {
                expected: 0,
                actual: 1
            })
        );

        let mut fresh = board.clone();
        fresh.rev = 2;
        save_board_checked(gcx.clone(), "task-checked", 1, &fresh)
            .await
            .unwrap();
        assert_eq!(load_board(gcx, "task-checked").await.unwrap().rev, 2);
    }

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn concurrent_updates_do_not_lose_cards() {
        let _lock_settings = BoardLockSettingsGuard::generous_timeout();
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_board(temp.path(), "task-concurrent-cards").await;

        let mut handles = vec![];
        for i in 0..8 {
            let gcx = gcx.clone();
            handles.push(tokio::spawn(async move {
                update_board_atomic(gcx, "task-concurrent-cards", move |board| {
                    board.cards.push(BoardCard {
                        id: format!("card-{i}"),
                        title: format!("card-{i}"),
                        column: "todo".to_string(),
                        priority: "P1".to_string(),
                        depends_on: vec![],
                        instructions: String::new(),
                        assignee: None,
                        agent_chat_id: None,
                        status_updates: vec![],
                        comments: vec![],
                        final_report: None,
                        final_report_structured: None,
                        verifier_report: None,
                        created_at: "2026-01-01T00:00:00Z".to_string(),
                        started_at: None,
                        last_heartbeat_at: None,
                        paused_at: None,
                        paused_by: None,
                        completed_at: None,
                        agent_branch: None,
                        agent_worktree: None,
                        agent_worktree_name: None,
                        base_branch: None,
                        base_commit: None,
                        ab_variants: None,
                        team_members: vec![],
                        target_files: vec![],
                        scope_guard_mode: Default::default(),
                        attention: None,
                        deliverable: None,
                        verification: Vec::new(),
                    });
                    Ok(())
                })
                .await
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }

        let board = load_board(gcx, "task-concurrent-cards").await.unwrap();
        assert_eq!(board.cards.len(), 8);
        assert_eq!(board.rev, 8);
    }

    #[tokio::test]
    async fn board_write_rejects_lock_for_another_task_dir() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_board(temp.path(), "task-guard-a").await;
        let other_dir = temp.path().join(".refact/tasks").join("task-guard-b");
        tokio::fs::create_dir_all(&other_dir).await.unwrap();

        let task_dir = find_task_dir(gcx.clone(), "task-guard-a").await.unwrap();
        let foreign_guard = board_lock::acquire_board(&other_dir).await.unwrap();

        let error = write_board_locked(
            &gcx,
            &foreign_guard,
            &task_dir,
            &TaskBoard::default(),
            &BoardProvenance::default(),
        )
        .await
        .unwrap_err();

        assert!(error.contains("different task dir"), "{error}");
    }

    #[tokio::test]
    async fn board_write_rejects_planner_id_lock() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_board(temp.path(), "task-guard-kind").await;
        let task_dir = find_task_dir(gcx.clone(), "task-guard-kind").await.unwrap();
        let planner_guard = board_lock::acquire_planner_ids(&task_dir).await.unwrap();

        let error = write_board_locked(
            &gcx,
            &planner_guard,
            planner_guard.dir(),
            &TaskBoard::default(),
            &BoardProvenance::default(),
        )
        .await
        .unwrap_err();

        assert!(error.contains("without the board lock"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn k9_verified_source_loss_marks_an_aliased_inventory_task() {
        let temp =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let root = temp.path();
        let dir = root.join("settings/tasks/task-a");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(root.join("settings"), root.join(".refact")).unwrap();
        let gcx = setup_workspace(root).await;
        let path = dir.join("board.yaml");
        let board: TaskBoard = serde_yaml::from_str(concat!(
            "rev: 1\ncards:\n- id: card-a\n  title: Committed\n  column: todo\n",
            "  created_at: '2026-01-01T00:00:00Z'\n",
        ))
        .unwrap();
        std::fs::write(&path, serde_yaml::to_string(&board).unwrap()).unwrap();
        assert_eq!(gcx.work_boards.rows(root).await.0.len(), 1);
        let before = gcx.work_boards.revision(root);
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let guard = board_lock::acquire_board(&dir).await.unwrap();
        let provenance = BoardProvenance::default();
        let write = BOARD_AFTER_WRITE.scope(
            (entered.clone(), resume.clone()),
            write_board_locked(&gcx, &guard, &dir, &board, &provenance),
        );
        let remove = async {
            entered.notified().await;
            std::fs::remove_file(&path).unwrap();
            resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(write, remove)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_ne!(gcx.work_boards.revision(root), before);
        assert!(gcx.work_boards.rows(root).await.0.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn planner_ids_are_unique_across_a_canonical_and_an_aliased_task_dir() {
        let temp = tempfile::tempdir().unwrap();
        let canonical_root = temp.path().join("canonical");
        let alias_root = temp.path().join("alias");
        tokio::fs::create_dir_all(alias_root.join(".refact"))
            .await
            .unwrap();
        let task_id = "task-alias-ids";
        let canonical_gcx = task_with_board(&canonical_root, task_id).await;
        std::os::unix::fs::symlink(
            canonical_root.join(".refact").join("tasks"),
            alias_root.join(".refact").join("tasks"),
        )
        .unwrap();
        let alias_gcx = setup_workspace(&alias_root).await;

        let canonical_dir = find_task_dir(canonical_gcx.clone(), task_id).await.unwrap();
        let aliased_dir = find_task_dir(alias_gcx.clone(), task_id).await.unwrap();
        assert_ne!(canonical_dir, aliased_dir);
        assert_eq!(
            board_lock::canonical_dir(&aliased_dir).await.unwrap(),
            canonical_dir
        );

        let mut handles = vec![];
        for index in 0..8 {
            let gcx = match index % 2 {
                0 => canonical_gcx.clone(),
                _ => alias_gcx.clone(),
            };
            handles.push(tokio::spawn(async move {
                next_planner_chat_id(gcx, task_id).await
            }));
        }
        let mut ids = vec![];
        for handle in handles {
            ids.push(handle.await.unwrap().unwrap());
        }

        let unique: HashSet<String> = ids.iter().cloned().collect();
        assert_eq!(unique.len(), 8, "duplicate planner ids: {ids:?}");
        let prefix = format!("planner-{task_id}-");
        let mut reserved = ids
            .iter()
            .map(|id| id.strip_prefix(&prefix).unwrap().parse::<u32>().unwrap())
            .collect::<Vec<_>>();
        reserved.sort();
        assert_eq!(reserved, (1..=8).collect::<Vec<u32>>(), "{ids:?}");
    }

    async fn task_with_cards(
        root: &std::path::Path,
        task_id: &str,
        cards: Vec<BoardCard>,
    ) -> Arc<GlobalContext> {
        let gcx = task_with_board(root, task_id).await;
        update_board_atomic(gcx.clone(), task_id, move |board| {
            board.cards = cards;
            Ok(())
        })
        .await
        .unwrap();
        gcx
    }

    fn claimable_card(id: &str, depends_on: Vec<&str>, column: &str) -> BoardCard {
        BoardCard {
            id: id.to_string(),
            title: id.to_string(),
            column: column.to_string(),
            priority: "P1".to_string(),
            depends_on: depends_on.into_iter().map(String::from).collect(),
            instructions: String::new(),
            assignee: None,
            agent_chat_id: None,
            status_updates: vec![],
            comments: vec![],
            final_report: None,
            final_report_structured: None,
            verifier_report: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            started_at: None,
            last_heartbeat_at: None,
            paused_at: None,
            paused_by: None,
            completed_at: None,
            agent_branch: None,
            agent_worktree: None,
            agent_worktree_name: None,
            base_branch: None,
            base_commit: None,
            ab_variants: None,
            team_members: vec![],
            target_files: vec![],
            scope_guard_mode: Default::default(),
            attention: None,
            deliverable: None,
            verification: Vec::new(),
        }
    }

    #[tokio::test]
    async fn concurrent_claims_leave_exactly_one_winner_and_one_board_revision() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_cards(
            temp.path(),
            "task-claim-race",
            vec![claimable_card("T-1", vec![], "planned")],
        )
        .await;
        let base_rev = load_board(gcx.clone(), "task-claim-race")
            .await
            .unwrap()
            .rev;

        let mut handles = vec![];
        for index in 0..8 {
            let gcx = gcx.clone();
            handles.push(tokio::spawn(async move {
                claim_card(
                    gcx,
                    "task-claim-race",
                    "T-1",
                    &format!("agent-{index}"),
                    &format!("key-{index}"),
                )
                .await
            }));
        }
        let mut winners = vec![];
        let mut losers = vec![];
        for handle in handles {
            match handle.await.unwrap() {
                Ok((_, outcome)) => winners.push(outcome),
                Err(error) => losers.push(error),
            }
        }

        assert_eq!(winners, vec![ClaimOutcome::Claimed]);
        assert_eq!(losers.len(), 7);
        for error in &losers {
            let decoded: serde_json::Value = serde_json::from_str(error).unwrap();
            assert_eq!(decoded["code"], "already_claimed");
            assert_eq!(decoded["retryable"], false);
        }
        let board = load_board(gcx, "task-claim-race").await.unwrap();
        assert_eq!(board.rev, base_rev + 1);
        assert_eq!(board.card_claims.len(), 1);
    }

    #[tokio::test]
    async fn claiming_a_blocked_card_reports_its_unsatisfied_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_cards(
            temp.path(),
            "task-claim-blocked",
            vec![
                claimable_card("T-1", vec![], "planned"),
                claimable_card("T-2", vec!["T-1"], "planned"),
            ],
        )
        .await;

        let error = claim_card(gcx.clone(), "task-claim-blocked", "T-2", "agent-a", "key")
            .await
            .unwrap_err();

        let decoded: serde_json::Value = serde_json::from_str(&error).unwrap();
        assert_eq!(decoded["code"], "dependency_unsatisfied");
        assert_eq!(decoded["retryable"], true);
        assert!(decoded["message"].as_str().unwrap().contains("T-1"));
        assert!(load_board(gcx, "task-claim-blocked")
            .await
            .unwrap()
            .card_claims
            .is_empty());
    }

    #[tokio::test]
    async fn bound_task_transaction_keeps_original_after_workspace_reorder_and_refuses_relocation()
    {
        let original_root = tempfile::tempdir().unwrap();
        let foreign_root = tempfile::tempdir().unwrap();
        let task_id = "duplicate-task";
        let gcx = task_with_cards(
            original_root.path(),
            task_id,
            vec![claimable_card("T-1", vec![], "planned")],
        )
        .await;
        let foreign_gcx = task_with_cards(
            foreign_root.path(),
            task_id,
            vec![claimable_card("T-1", vec![], "planned")],
        )
        .await;
        update_board_atomic(foreign_gcx, task_id, |board| {
            board.cards[0].title = "foreign sentinel, never mutate".into();
            board.cards[0].instructions = "nonempty foreign task".into();
            Ok(())
        })
        .await
        .unwrap();
        let original_dir = original_root.path().join(".refact/tasks").join(task_id);
        let foreign_dir = foreign_root.path().join(".refact/tasks").join(task_id);
        let sentinel = fs::read(foreign_dir.join("board.yaml")).await.unwrap();
        assert!(!sentinel.is_empty());
        let binding = TaskDirectoryBinding::capture(gcx.clone(), original_root.path(), task_id)
            .await
            .unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![foreign_root.path().into(), original_root.path().into()];
        binding
            .scope(async {
                assert_eq!(
                    load_board(gcx.clone(), task_id).await.unwrap().cards[0].title,
                    "T-1"
                );
                update_board_atomic(gcx.clone(), task_id, |board| {
                    board.cards[0].title = "accepted original mutation".into();
                    Ok(())
                })
                .await
                .unwrap();
            })
            .await;
        assert_eq!(
            fs::read(foreign_dir.join("board.yaml")).await.unwrap(),
            sentinel
        );
        let app = AppState::from_gcx(gcx.clone()).await;
        let chat_id = format!("binding-{}", Uuid::new_v4());
        super::super::admission::reserve(&app, &chat_id, "original", "planner", 0)
            .await
            .unwrap();
        let original_card = binding
            .scope(load_board(gcx.clone(), task_id))
            .await
            .unwrap()
            .cards[0]
            .clone();
        let receipt = AcceptedTaskAttempt::new(
            &binding,
            &original_card,
            "accepted-agent",
            super::super::admission::current_attempt(&chat_id).unwrap(),
            None,
        );
        binding
            .scope(update_board_atomic(gcx.clone(), task_id, |board| {
                let card = &mut board.cards[0];
                card.column = "doing".into();
                card.assignee = Some("accepted-agent".into());
                card.agent_chat_id = Some(chat_id.clone());
                Ok(())
            }))
            .await
            .unwrap();
        let original = fs::read(original_dir.join("board.yaml")).await.unwrap();
        assert!(String::from_utf8(original.clone())
            .unwrap()
            .contains("accepted original mutation"));
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![foreign_root.path().into()];
        let error = binding
            .scope(update_board_atomic(gcx.clone(), task_id, |_| Ok(())))
            .await
            .unwrap_err();
        assert!(error.contains("no longer authorized"), "{error}");
        let retained_dir = original_root.path().join("retained-task");
        fs::rename(&original_dir, &retained_dir).await.unwrap();
        fs::create_dir(&original_dir).await.unwrap();
        fs::copy(
            foreign_dir.join("board.yaml"),
            original_dir.join("board.yaml"),
        )
        .await
        .unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![original_root.path().into(), foreign_root.path().into()];
        assert!(binding
            .scope(load_board(gcx.clone(), task_id))
            .await
            .is_err());
        assert!(receipt
            .reconcile(gcx, true, "original relocated")
            .await
            .is_err());
        assert_eq!(
            fs::read(original_dir.join("board.yaml")).await.unwrap(),
            sentinel
        );
        super::super::admission::end(&chat_id).await;
        assert_eq!(
            fs::read(retained_dir.join("board.yaml")).await.unwrap(),
            original
        );
        assert_eq!(
            fs::read(foreign_dir.join("board.yaml")).await.unwrap(),
            sentinel
        );
    }

    #[tokio::test]
    async fn dependency_override_is_owner_gated_and_recorded_on_the_board() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = task_with_cards(
            temp.path(),
            "task-override",
            vec![
                claimable_card("T-1", vec![], "planned"),
                claimable_card("T-2", vec!["T-1"], "planned"),
            ],
        )
        .await;
        update_board_atomic(gcx.clone(), "task-override", |board| {
            board.owner_chat_id = Some("planner-chat".to_string());
            Ok(())
        })
        .await
        .unwrap();

        assert!(override_card_dependencies(
            gcx.clone(),
            "task-override",
            "T-2",
            "other-chat",
            "why"
        )
        .await
        .is_err());
        assert!(override_card_dependencies(
            gcx.clone(),
            "task-override",
            "T-2",
            "planner-chat",
            "   "
        )
        .await
        .is_err());

        let (board, unsatisfied) = override_card_dependencies(
            gcx.clone(),
            "task-override",
            "T-2",
            "planner-chat",
            "dependency landed out of band",
        )
        .await
        .unwrap();

        assert_eq!(unsatisfied, vec!["T-1".to_string()]);
        let recorded = &board.dependency_overrides["T-2"];
        assert_eq!(recorded.overridden_by, "planner-chat");
        assert_eq!(recorded.reason, "dependency landed out of band");
        claim_card(gcx, "task-override", "T-2", "agent-a", "key")
            .await
            .unwrap();
    }

    const DIGIT_OWNER: &str = "01234567890123456789012345678901";

    fn task_meta_path(root: &Path, task_id: &str) -> PathBuf {
        root.join(".refact/tasks").join(task_id).join("meta.yaml")
    }

    #[tokio::test]
    async fn task_owner_persists_across_updates_reload_and_index_rebuild() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_workspace(temp.path()).await;
        let owner = TaskOwnerId::parse(DIGIT_OWNER).unwrap();

        let created = create_task_with_owner(gcx.clone(), "Owned task", Some(owner.clone()))
            .await
            .unwrap();
        assert_eq!(created.created_by, Some(owner.clone()));
        let meta_path = task_meta_path(temp.path(), &created.id);
        let on_disk: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&meta_path).await.unwrap()).unwrap();
        assert_eq!(
            on_disk["created_by"],
            serde_yaml::Value::String(DIGIT_OWNER.into())
        );

        let renamed = update_task_name(gcx.clone(), &created.id, "Renamed")
            .await
            .unwrap();
        assert_eq!(renamed.created_by, Some(owner.clone()));
        let counted = update_task_stats(gcx.clone(), &created.id).await.unwrap();
        assert_eq!(counted.created_by, Some(owner.clone()));

        let reloaded = load_task_meta(gcx.clone(), &created.id).await.unwrap();
        assert_eq!(reloaded.name, "Renamed");
        assert_eq!(reloaded.created_by, Some(owner.clone()));
        let pin = PinnedTaskRead::capture(find_task_dir(gcx.clone(), &created.id).await.unwrap())
            .await
            .unwrap();
        assert_eq!(
            pin.load_meta(&created.id).await.unwrap().created_by,
            Some(owner.clone())
        );
        let listed = list_tasks(gcx.clone()).await.unwrap();
        let listed = listed.iter().find(|meta| meta.id == created.id).unwrap();
        assert_eq!(listed.created_by, Some(owner.clone()));
        let rebuilt = super::super::index::rebuild_task_index_from_disk(
            meta_path.parent().unwrap().parent().unwrap(),
        )
        .await
        .unwrap();
        let rebuilt = rebuilt.iter().find(|meta| meta.id == created.id).unwrap();
        assert_eq!(rebuilt.created_by, Some(owner));
    }

    #[tokio::test]
    async fn deleting_a_task_drops_the_archive_flags_of_its_chats() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_workspace(temp.path()).await;
        let task = create_task(gcx.clone(), "Done").await.unwrap();
        let dir = find_task_dir(gcx.clone(), &task.id).await.unwrap();
        for chat in ["planner/planner-1.json", "agents/agent-1/worker-1.json"] {
            let file = dir.join("trajectories").join(chat);
            fs::create_dir_all(file.parent().unwrap()).await.unwrap();
            fs::write(file, "{}").await.unwrap();
        }
        let registry = temp.path().join(".refact/chat-archive.json");
        let flags = r#"{"archived":["kept","planner-1","worker-1"]}"#;
        fs::write(&registry, flags).await.unwrap();

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            delete_task(gcx, &task.id),
        )
        .await
        .expect("the deletion ends")
        .unwrap();

        let left: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&registry).await.unwrap()).unwrap();
        assert_eq!(left, serde_json::json!({"archived":["kept"]}));
    }

    #[tokio::test]
    async fn unstamped_and_legacy_task_meta_stay_unstamped_across_updates() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_workspace(temp.path()).await;

        let created = create_task(gcx.clone(), "Unowned task").await.unwrap();
        assert_eq!(created.created_by, None);
        let meta_path = task_meta_path(temp.path(), &created.id);
        assert!(!fs::read_to_string(&meta_path)
            .await
            .unwrap()
            .contains("created_by"));

        let legacy = format!(
            "schema_version: 1\nid: {}\nname: Legacy task\nstatus: active\n\
             created_at: 2026-01-01T00:00:00Z\nupdated_at: 2026-01-01T00:00:00Z\n\
             cards_total: 0\ncards_done: 0\ncards_failed: 0\nagents_active: 0\n\
             is_name_generated: true\n",
            created.id
        );
        fs::write(&meta_path, &legacy).await.unwrap();
        let loaded = load_task_meta(gcx.clone(), &created.id).await.unwrap();
        assert_eq!(loaded.name, "Legacy task");
        assert_eq!(loaded.status, TaskStatus::Active);
        assert_eq!(loaded.created_by, None);

        let renamed = update_task_name(gcx.clone(), &created.id, "Renamed legacy")
            .await
            .unwrap();
        assert_eq!(renamed.created_by, None);
        let saved = fs::read_to_string(&meta_path).await.unwrap();
        assert!(!saved.contains("created_by"), "{saved}");
        let reloaded = load_task_meta(gcx.clone(), &created.id).await.unwrap();
        assert_eq!(reloaded.name, "Renamed legacy");
        assert_eq!(reloaded.created_by, None);
    }

    #[tokio::test]
    async fn malformed_task_owner_fails_to_load() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = setup_workspace(temp.path()).await;
        let created = create_task(gcx.clone(), "Tampered task").await.unwrap();
        let meta_path = task_meta_path(temp.path(), &created.id);
        let valid = fs::read_to_string(&meta_path).await.unwrap();
        for owner in [
            "''",
            "ABCDEF0123456789ABCDEF0123456789",
            "0123456789abcdef",
            "[owner]",
        ] {
            fs::write(&meta_path, format!("{valid}created_by: {owner}\n"))
                .await
                .unwrap();
            assert!(
                load_task_meta(gcx.clone(), &created.id).await.is_err(),
                "accepted owner {owner}"
            );
        }
    }
}
