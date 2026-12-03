use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use refact_core::recovery::RecoveryState;
use serde::Serialize;
use tokio::sync::{watch, Notify};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use crate::chat::trajectories::is_internal_trace_link_type;
use crate::chat::trajectory_index::{TrajectoryIndexEntry, TrajectoryIndexSource};
use crate::chat::types::{ChatSession, SessionState};
use crate::global_context::GlobalContext;
use crate::scheduler::{session_cron_store, Job, Trigger};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChatActivity {
    pub id: String,
    pub title: String,
    pub updated_at_ms: i64,
    pub session_state: Option<String>,
    pub recovery_state: Option<RecoveryState>,
    pub schedule_count: usize,
    pub paused_schedule_count: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChatActivityResponse {
    pub chats: Vec<ChatActivity>,
}

fn attention(state: RecoveryState) -> bool {
    matches!(
        state,
        RecoveryState::Waiting
            | RecoveryState::Attempting
            | RecoveryState::NeedsAction
            | RecoveryState::Exhausted
    )
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ChatBinding {
    pub root: Option<PathBuf>,
    pub closed: bool,
    pub task: bool,
    pub worktree: Option<refact_core::worktree_meta::WorktreeMeta>,
    pub incarnation: uuid::Uuid,
}

#[derive(Clone, PartialEq)]
struct LiveChat {
    root: Option<PathBuf>,
    closed: bool,
    task: bool,
    worktree: Option<refact_core::worktree_meta::WorktreeMeta>,
    incarnation: uuid::Uuid,
    visible: bool,
    title: String,
    model: String,
    state: SessionState,
    recovery: Option<RecoveryState>,
    last_activity: Instant,
    updated_at_ms: i64,
}

impl LiveChat {
    fn binding(&self) -> ChatBinding {
        ChatBinding {
            root: self.root.clone(),
            closed: self.closed,
            task: self.task,
            worktree: self.worktree.clone(),
            incarnation: self.incarnation,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct GoalDeadline {
    pub(crate) incarnation: uuid::Uuid,
    pub(crate) at: Instant,
    pub(crate) saved_version: u64,
}

pub(crate) struct ActivitySessions {
    live: Mutex<BTreeMap<String, LiveChat>>,
    revisions: watch::Sender<()>,
    goals: Mutex<BTreeMap<String, GoalDeadline>>,
    goal_revisions: watch::Sender<()>,
    model_selections: Mutex<Vec<String>>,
    pub(crate) model_selected: Notify,
    topology: watch::Sender<()>,
    native_fingerprints: Mutex<BTreeMap<String, u64>>,
    native_revisions: watch::Sender<()>,
    projects: watch::Sender<()>,
    worker: Mutex<Option<ActivityWorker>>,
    closed: CancellationToken,
}

impl Default for ActivitySessions {
    fn default() -> Self {
        Self {
            live: Mutex::default(),
            revisions: watch::channel(()).0,
            goals: Mutex::default(),
            goal_revisions: watch::channel(()).0,
            model_selections: Mutex::default(),
            model_selected: Notify::new(),
            topology: watch::channel(()).0,
            native_fingerprints: Mutex::default(),
            native_revisions: watch::channel(()).0,
            projects: watch::channel(()).0,
            worker: Mutex::default(),
            closed: CancellationToken::new(),
        }
    }
}

impl ActivitySessions {
    pub(crate) fn publish(&self, session: &ChatSession) {
        self.publish_native(session);
        if session.goal.is_some() {
            self.publish_goal_deadline_at(session, chrono::Utc::now().timestamp_millis().max(0) as u64, Instant::now());
        } else if self.goals.lock().unwrap_or_else(|err| err.into_inner()).remove(&session.chat_id).is_some() {
            self.goal_revisions.send_replace(());
        }
        let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
        let previous = live.get(&session.chat_id);
        let updated_at_ms = previous
            .filter(|row| row.last_activity == session.last_activity)
            .map_or_else(
                || {
                    chrono::Utc::now().timestamp_millis().saturating_sub(
                        session
                            .last_activity
                            .elapsed()
                            .as_millis()
                            .min(i64::MAX as u128) as i64,
                    )
                },
                |row| row.updated_at_ms,
            );
        let next = LiveChat {
            root: session.work_project_root.clone(),
            closed: session.closed,
            task: session.thread.task_meta.is_some(),
            worktree: session.thread.worktree.clone(),
            incarnation: session.delivery_save_id,
            visible: !session.closed
                && session.thread.mode != "buddy"
                && session.thread.buddy_meta.is_none()
                && !is_internal_trace_link_type(session.thread.link_type.as_deref()),
            title: session.thread.title.clone(),
            model: session.thread.model.clone(),
            state: session.runtime.state,
            recovery: session.runtime.recovery.as_ref().map(|r| r.state),
            last_activity: session.last_activity,
            updated_at_ms,
        };
        if previous.is_none_or(|row| row.binding() != next.binding()) {
            self.topology.send_replace(());
        }
        if !next.closed && !next.model.is_empty()
            && previous.is_none_or(|row| row.incarnation != next.incarnation || row.model != next.model)
        {
            let mut selected = self.model_selections.lock().unwrap_or_else(|err| err.into_inner());
            selected.retain(|id| id != &next.model);
            if selected.len() == 32 { selected.remove(0); }
            selected.push(next.model.clone());
            self.model_selected.notify_one();
        }
        if previous != Some(&next) {
            live.insert(session.chat_id.clone(), next);
            self.revisions.send_replace(());
        }
    }

    pub(crate) fn take_model_selections(&self) -> Vec<String> {
        std::mem::take(&mut *self.model_selections.lock().unwrap_or_else(|err| err.into_inner()))
    }

    pub(crate) fn publish_goal_deadline_at(&self, session: &ChatSession, wall: u64, now: Instant) {
        let mut goals = self.goals.lock().unwrap_or_else(|err| err.into_inner());
        let previous = goals.get(&session.chat_id).copied();
        let next = crate::chat::goal_monitor::goal_monitor_deadline(session, wall, now)
            .map(|at| GoalDeadline {
                incarnation: session.delivery_save_id,
                at,
                saved_version: session.trajectory_committed_version,
            });
        let equivalent = previous.zip(next).is_some_and(|(previous, next)| {
            previous.incarnation == next.incarnation
                && previous.saved_version == next.saved_version
                && previous.at.max(next.at).duration_since(previous.at.min(next.at))
                    < Duration::from_millis(2)
        });
        if previous != next && !equivalent {
            if let Some(next) = next { goals.insert(session.chat_id.clone(), next); }
            else { goals.remove(&session.chat_id); }
            self.goal_revisions.send_replace(());
        }
    }

    pub(crate) fn goal_deadlines(&self) -> BTreeMap<String, GoalDeadline> {
        self.goals.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    pub(crate) fn subscribe_goal_deadlines(&self) -> watch::Receiver<()> {
        self.goal_revisions.subscribe()
    }

    pub(crate) fn retain(&self, keep: impl Fn(&str) -> bool) {
        {
            let mut goals = self.goals.lock().unwrap_or_else(|err| err.into_inner());
            let count = goals.len();
            goals.retain(|id, _| keep(id));
            if goals.len() != count { self.goal_revisions.send_replace(()); }
        }
        {
            let mut native = self.native_fingerprints.lock().unwrap_or_else(|err| err.into_inner());
            let count = native.len();
            native.retain(|id, _| keep(id));
            if native.len() != count {
                self.native_inputs_changed();
            }
        }
        let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
        let count = live.len();
        live.retain(|id, _| keep(id));
        if live.len() != count {
            self.topology.send_replace(());
            self.revisions.send_replace(());
        }
    }

    pub(crate) fn bindings(&self) -> BTreeMap<String, ChatBinding> {
        self.live.lock().unwrap_or_else(|err| err.into_inner())
            .iter().map(|(id, row)| (id.clone(), row.binding())).collect()
    }

    pub(crate) fn binding(&self, id: &str) -> Option<ChatBinding> {
        self.live.lock().unwrap_or_else(|err| err.into_inner()).get(id).map(LiveChat::binding)
    }

    pub(crate) fn subscribe_topology(&self) -> watch::Receiver<()> {
        self.topology.subscribe()
    }

    pub(crate) fn subscribe_native(&self) -> watch::Receiver<()> {
        self.native_revisions.subscribe()
    }

    pub(crate) fn native_inputs_changed(&self) {
        self.native_revisions.send_replace(());
    }

    fn publish_native(&self, session: &ChatSession) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let approval_source = (!session.runtime.pause_reasons.is_empty())
            .then(|| super::buddy_native_approvals::source_version(session, ""));
        let questions: Vec<_> = session.pending_questions.iter().map(|question| (
            &question.tool_call_id, question.asked_at_ms, &question.status, &question.resolution_id,
        )).collect();
        let goal = session.goal.as_ref().map(|goal| serde_json::json!({
            "version": goal.version, "content": goal.content, "active": goal.active,
            "status": goal.status, "turns": goal.progress.turns_used, "tokens": goal.progress.tokens_used,
            "max_turns": goal.budget.max_turns, "max_tokens": goal.budget.max_tokens,
            "verdict": goal.attempts.last().map(|attempt| (&attempt.verdict, &attempt.gaps)),
        }));
        let agents: BTreeMap<_, _> = session.background_agents.iter().map(|(id, agent)| (
            id, (&agent.title, &agent.status, &agent.model, &agent.progress),
        )).collect();
        serde_json::json!([
            crate::coordination::scope::session_source_root(session), session.closed,
            session.thread.title, session.thread.model, session.runtime.state, session.runtime.error,
            session.runtime.paused, session.runtime.pause_reasons, session.runtime.accepted_tool_ids,
            session.runtime.paused_message_index, approval_source,
            session.pending_browser_message.as_ref().map(|browser| &browser.pending_message_id),
            questions, goal, session.goal_verification_blocked_until_ms, agents,
            session.trajectory_dirty, session.trajectory_committed_version,
            session.trajectory_save_error.is_some(), session.provider_usage_stale,
            session.abort_flag.load(std::sync::atomic::Ordering::SeqCst),
        ]).to_string().hash(&mut hasher);
        let next = hasher.finish();
        let mut native = self.native_fingerprints.lock().unwrap_or_else(|err| err.into_inner());
        if native.get(&session.chat_id) != Some(&next) {
            native.insert(session.chat_id.clone(), next);
            self.native_inputs_changed();
        }
    }

    pub(crate) fn subscribe_projects(&self) -> watch::Receiver<()> {
        self.projects.subscribe()
    }

    pub(crate) fn project_changed(&self) {
        self.projects.send_replace(());
    }

    pub(crate) fn close(&self) {
        self.closed.cancel();
        self.worker
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
    }
}

#[derive(Clone)]
struct Schedule {
    id: String,
    chat_id: String,
    paused: bool,
}

impl Schedule {
    fn new(job: Job) -> Option<Self> {
        if !matches!(
            &job.trigger,
            Trigger::Cron { .. } | Trigger::Interval { .. } | Trigger::Once { .. }
        ) {
            return None;
        }
        let chat_id = job.chat_id()?.to_owned();
        Some(Self {
            id: job.id,
            chat_id,
            paused: !job.enabled || job.paused_at_ms.is_some(),
        })
    }
}

fn schedule_counts<'a>(
    jobs: impl IntoIterator<Item = &'a Schedule>,
) -> BTreeMap<&'a str, (usize, usize)> {
    let mut seen = HashSet::new();
    let mut counts = BTreeMap::<_, (usize, usize)>::new();
    for job in jobs {
        if seen.insert(job.id.as_str()) {
            let (count, paused) = counts.entry(job.chat_id.as_str()).or_default();
            *count += 1;
            *paused += job.paused as usize;
        }
    }
    counts
}

async fn real_directory(path: &Path) -> Result<bool, String> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("Cannot inspect chat activity directory: {error}")),
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("Chat activity storage must be a real directory".into());
    }
    Ok(true)
}

async fn child_directories(path: &Path) -> Result<Vec<std::path::PathBuf>, String> {
    if !real_directory(path).await? {
        return Ok(Vec::new());
    }
    let mut reader = tokio::fs::read_dir(path)
        .await
        .map_err(|error| format!("Cannot read chat activity directory: {error}"))?;
    let mut directories = Vec::new();
    while let Some(entry) = reader
        .next_entry()
        .await
        .map_err(|error| format!("Cannot list chat activity directory: {error}"))?
    {
        if entry
            .file_type()
            .await
            .map_err(|error| format!("Cannot inspect chat activity entry: {error}"))?
            .is_dir()
        {
            directories.push(entry.path());
        }
    }
    directories.sort();
    Ok(directories)
}

const MAX_DIRTY_DIRECTORIES: usize = 128;
const MAX_SNAPSHOT_ROWS: usize = 4096;
const MAX_SNAPSHOT_TEXT_BYTES: usize = 1024 * 1024;
const MAX_COLD_ROWS: usize = 65_536;
const DISK_COALESCE: Duration = Duration::from_millis(100);

#[derive(Default, PartialEq)]
struct ActivityDirectories {
    indexed: Vec<PathBuf>,
    watched: BTreeSet<PathBuf>,
}

async fn activity_directories(root: &Path) -> Result<ActivityDirectories, String> {
    let mut dirs = ActivityDirectories::default();
    dirs.watched.insert(root.to_path_buf());
    let storage = root.join(".refact");
    if !real_directory(&storage).await? {
        return Ok(dirs);
    }
    dirs.watched.insert(storage.clone());
    let chats = storage.join("trajectories");
    if real_directory(&chats).await? {
        dirs.watched.insert(chats.clone());
        dirs.watched.extend(child_directories(&chats).await?);
        dirs.indexed.push(chats);
    }
    let tasks = storage.join("tasks");
    if real_directory(&tasks).await? {
        dirs.watched.insert(tasks.clone());
    }
    for task in child_directories(&tasks).await? {
        dirs.watched.insert(task.clone());
        let trajectories = task.join("trajectories");
        if real_directory(&trajectories).await? {
            dirs.watched.insert(trajectories.clone());
        }
        let mut pending: Vec<_> = child_directories(&trajectories)
            .await?
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        matches!(name, "planner" | "linked" | "agents" | "subchats")
                    })
            })
            .collect();
        while let Some(directory) = pending.pop() {
            dirs.watched.insert(directory.clone());
            pending.extend(child_directories(&directory).await?);
            dirs.indexed.push(directory);
        }
    }
    Ok(dirs)
}

#[derive(Default)]
struct DiskChanges {
    topology: bool,
    schedules: bool,
    directories: BTreeSet<PathBuf>,
}

impl DiskChanges {
    fn rebuild(&mut self) {
        self.topology = true;
        self.directories.clear();
    }
}

#[derive(Default)]
struct DiskSignals {
    changes: Mutex<DiskChanges>,
    notified: Notify,
}

#[derive(Clone, Copy, PartialEq)]
enum SourceChange {
    Topology,
    Schedule,
    Trajectory,
}

fn path_change(root: &Path, journal: &Path, path: &Path, kind: EventKind) -> Option<SourceChange> {
    let content = matches!(
        kind,
        EventKind::Any | EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    );
    if !content {
        return None;
    }
    let topology = !matches!(
        kind,
        EventKind::Modify(
            notify::event::ModifyKind::Data(_) | notify::event::ModifyKind::Metadata(_)
        )
    );
    let directory_event = matches!(
        kind,
        EventKind::Create(notify::event::CreateKind::Folder)
            | EventKind::Remove(notify::event::RemoveKind::Folder)
    );
    if path == journal
        || (path.parent() == journal.parent()
            && path.file_name().is_some_and(|name| {
                name == "runtime.sqlite-journal" || name == "runtime.sqlite-wal"
            }))
    {
        return Some(SourceChange::Schedule);
    }
    if topology && journal.starts_with(path) {
        return Some(SourceChange::Topology);
    }
    let relative = path.strip_prefix(root).ok()?;
    let mut parts = relative.iter();
    if parts.next()? != ".refact" {
        return None;
    }
    match parts.next().and_then(|part| part.to_str()) {
        None => topology.then_some(SourceChange::Topology),
        Some("scheduled_tasks.json") if parts.next().is_none() => Some(SourceChange::Schedule),
        Some("trajectories") => {
            let first = parts.next();
            let second = parts.next();
            if parts.next().is_some() {
                return None;
            }
            match second.or(first).and_then(|part| part.to_str()) {
                Some(name) if is_trajectory_file(name) && !directory_event => {
                    Some(SourceChange::Trajectory)
                }
                Some(name) if name.starts_with('.') || (name.contains('.') && !directory_event) => {
                    None
                }
                _ => topology.then_some(SourceChange::Topology),
            }
        }
        Some("tasks") => {
            if parts.next().is_some() {
                match parts.next().and_then(|part| part.to_str()) {
                    None => {}
                    Some("trajectories") => {
                        if let Some(category) = parts.next() {
                            if !matches!(
                                category.to_str(),
                                Some("planner" | "linked" | "agents" | "subchats")
                            ) {
                                return None;
                            }
                        }
                    }
                    _ => return None,
                }
            }
            match path.file_name().and_then(|part| part.to_str()) {
                Some(name)
                    if is_trajectory_file(name)
                        && !directory_event
                        && relative.iter().count() >= 6 =>
                {
                    Some(SourceChange::Trajectory)
                }
                Some(name) if name.starts_with('.') || (name.contains('.') && !directory_event) => {
                    None
                }
                _ => topology.then_some(SourceChange::Topology),
            }
        }
        _ => None,
    }
}

fn is_trajectory_file(name: &str) -> bool {
    !name.starts_with('.') && name != "index.json" && name.ends_with(".json")
}

async fn watch_disk(
    root: &Path,
    journal: &Path,
    directories: &ActivityDirectories,
    signals: Arc<DiskSignals>,
) -> Result<RecommendedWatcher, String> {
    let parent = journal.parent().ok_or("No schedule directory")?;
    let mut job_directories = Vec::new();
    for ancestor in parent.ancestors().take(4) {
        if real_directory(ancestor).await? {
            job_directories.push(ancestor);
        }
    }
    if job_directories.is_empty() {
        for ancestor in parent.ancestors().skip(4) {
            if real_directory(ancestor).await? {
                job_directories.push(ancestor);
                break;
            }
        }
    }
    let project_root = root.to_path_buf();
    let journal = journal.to_path_buf();
    let watched = directories.watched.clone();
    let mut watcher = RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            let mut changes = signals
                .changes
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            match event {
                Ok(event) if !event.need_rescan() => {
                    for path in &event.paths {
                        let changed = if watched.contains(path)
                            && matches!(
                                event.kind,
                                EventKind::Create(_)
                                    | EventKind::Remove(_)
                                    | EventKind::Modify(notify::event::ModifyKind::Name(_))
                            ) {
                            Some(SourceChange::Topology)
                        } else {
                            path_change(&project_root, &journal, path, event.kind)
                        };
                        match changed {
                            Some(SourceChange::Topology) => changes.rebuild(),
                            Some(SourceChange::Schedule) => changes.schedules = true,
                            Some(SourceChange::Trajectory) if !changes.topology => {
                                if let Some(parent) = path.parent() {
                                    changes.directories.insert(parent.to_path_buf());
                                }
                                if changes.directories.len() > MAX_DIRTY_DIRECTORIES {
                                    changes.rebuild();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => changes.rebuild(),
            }
            if changes.topology || changes.schedules || !changes.directories.is_empty() {
                signals.notified.notify_one();
            }
        },
        notify::Config::default(),
    )
    .map_err(|err| format!("Could not watch chat activity: {err}"))?;
    for directory in directories
        .watched
        .iter()
        .map(PathBuf::as_path)
        .chain(job_directories)
    {
        watcher
            .watch(directory, RecursiveMode::NonRecursive)
            .map_err(|err| format!("Could not watch chat activity storage: {err}"))?;
    }
    Ok(watcher)
}

#[derive(Clone)]
struct ColdChat {
    chat: ChatActivity,
    invalid: bool,
}

impl ColdChat {
    fn new(entry: &TrajectoryIndexEntry) -> Option<Self> {
        if entry.mode == "buddy"
            || matches!(entry.source, TrajectoryIndexSource::Buddy)
            || is_internal_trace_link_type(entry.link_type.as_deref())
        {
            return None;
        }
        Some(Self {
            invalid: entry.recovery_projection_version == 0 || entry.recovery_projection_error,
            chat: ChatActivity {
                id: entry.id.clone(),
                title: entry.title.clone(),
                updated_at_ms: chrono::DateTime::parse_from_rfc3339(&entry.updated_at)
                    .map(|timestamp| timestamp.timestamp_millis())
                    .unwrap_or(0),
                session_state: None,
                recovery_state: entry.recovery_state,
                schedule_count: 0,
                paused_schedule_count: 0,
            },
        })
    }
}

#[derive(Default)]
struct DiskActivity {
    directories: ActivityDirectories,
    cold: BTreeMap<PathBuf, Vec<ColdChat>>,
    jobs: Vec<Schedule>,
    rows: BTreeMap<String, ColdChat>,
    attention: BTreeSet<String>,
    watcher: Option<RecommendedWatcher>,
    ready: bool,
}

impl DiskActivity {
    async fn refresh(
        &mut self,
        gcx: &GlobalContext,
        root: &Path,
        journal: &Path,
        signals: Arc<DiskSignals>,
        changes: DiskChanges,
    ) -> Result<(), String> {
        let rebuild = !self.ready || changes.topology;
        self.ready = false;
        if rebuild {
            let mut directories = match activity_directories(root).await {
                Ok(directories) => directories,
                Err(error) => {
                    let mut base = ActivityDirectories::default();
                    base.watched.insert(root.to_path_buf());
                    let storage = root.join(".refact");
                    if real_directory(&storage).await.unwrap_or(false) {
                        base.watched.insert(storage);
                    }
                    self.watcher = Some(watch_disk(root, journal, &base, signals).await?);
                    return Err(error);
                }
            };
            let watcher = watch_disk(root, journal, &directories, signals.clone()).await?;
            self.watcher = Some(watcher);
            let current = activity_directories(root).await?;
            if current != directories {
                let watcher = watch_disk(root, journal, &current, signals.clone()).await?;
                self.watcher = Some(watcher);
                directories = current;
                if activity_directories(root).await? != directories {
                    signals
                        .changes
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .rebuild();
                    signals.notified.notify_one();
                }
            }
            let indexed: HashSet<_> = directories.indexed.iter().collect();
            self.cold.retain(|path, _| indexed.contains(path));
            self.directories = directories;
        }
        let storage = root.join(".refact");
        let index = &gcx.trajectory_index_coordinator;
        for directory in &self.directories.indexed {
            let dirty = changes.directories.iter().any(|changed| {
                directory == changed || changed.parent() == Some(directory.as_path())
            });
            if !rebuild && !dirty {
                continue;
            }
            for ancestor in directory
                .ancestors()
                .take_while(|path| path.starts_with(&storage))
            {
                if !real_directory(ancestor).await? {
                    return Err("Chat activity storage changed during refresh".into());
                }
            }
            index.reconcile(directory, None).await?;
            let entries = index.list_entries_shared(directory, None).await?;
            self.cold.insert(
                directory.clone(),
                entries.iter().filter_map(ColdChat::new).collect(),
            );
            if self.cold.values().map(Vec::len).sum::<usize>() > MAX_COLD_ROWS {
                self.cold.clear();
                return Err("Chat activity has too many saved rows".into());
            }
        }
        if rebuild || changes.schedules {
            let root = root.to_path_buf();
            self.jobs = tokio::task::spawn_blocking(move || {
                crate::scheduler::store::read_durable_jobs(&root)
            })
            .await
            .map_err(|err| format!("Schedule read task failed: {err}"))??
            .into_iter()
            .filter_map(Schedule::new)
            .collect();
        }
        if rebuild || !changes.directories.is_empty() {
            self.rows.clear();
            self.attention.clear();
            for cold in self
                .directories
                .indexed
                .iter()
                .filter_map(|dir| self.cold.get(dir))
                .flatten()
            {
                if self.rows.contains_key(&cold.chat.id) {
                    continue;
                }
                if cold.invalid || cold.chat.recovery_state.is_some_and(attention) {
                    self.attention.insert(cold.chat.id.clone());
                }
                self.rows.insert(cold.chat.id.clone(), cold.clone());
            }
        }
        self.ready = true;
        Ok(())
    }

    fn snapshot(
        &self,
        sessions: &ActivitySessions,
        root: &Path,
        session_jobs: &[Schedule],
    ) -> Result<ChatActivityResponse, String> {
        let live = sessions
            .live
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        let counts = schedule_counts(session_jobs.iter().chain(&self.jobs));
        let mut chats = BTreeMap::new();
        for id in self
            .attention
            .iter()
            .map(String::as_str)
            .chain(counts.keys().copied())
        {
            if live.contains_key(id) || chats.contains_key(id) {
                continue;
            }
            let Some(cold) = self.rows.get(id) else {
                continue;
            };
            if cold.invalid {
                return Err(
                    "Chat activity is unavailable because saved recovery metadata is invalid"
                        .into(),
                );
            }
            chats.insert(id.to_owned(), cold.chat.clone());
        }
        for (id, row) in &live {
            let in_project = row.root.as_deref().map_or_else(
                || self.rows.contains_key(id),
                |path| {
                    crate::files_correction::canonicalize_normalized_path(path.to_path_buf())
                        == root
                },
            );
            if !row.visible || !in_project {
                continue;
            }
            if !matches!(
                row.state,
                SessionState::Generating | SessionState::ExecutingTools
            ) && !row.recovery.is_some_and(attention)
                && !counts.contains_key(id.as_str())
            {
                continue;
            }
            chats.insert(
                id.clone(),
                ChatActivity {
                    id: id.clone(),
                    title: row.title.clone(),
                    updated_at_ms: row.updated_at_ms,
                    session_state: Some(row.state.to_string()),
                    recovery_state: row.recovery,
                    schedule_count: 0,
                    paused_schedule_count: 0,
                },
            );
        }
        let mut chats: Vec<_> = chats.into_values().collect();
        for chat in &mut chats {
            if let Some(&(count, paused)) = counts.get(chat.id.as_str()) {
                chat.schedule_count = count;
                chat.paused_schedule_count = paused;
            }
        }
        if chats.len() > MAX_SNAPSHOT_ROWS
            || chats
                .iter()
                .map(|chat| chat.id.len() + chat.title.len())
                .sum::<usize>()
                > MAX_SNAPSHOT_TEXT_BYTES
        {
            return Err("Chat activity snapshot exceeds its limit".into());
        }
        chats.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(ChatActivityResponse {
            chats,
        })
    }
}

pub(crate) type Snapshot = Result<Arc<ChatActivityResponse>, String>;

struct ActivityWorker {
    root: PathBuf,
    latest: watch::Receiver<Option<Snapshot>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ActivityWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) async fn active_root(gcx: Arc<GlobalContext>) -> Option<PathBuf> {
    crate::files_correction::get_active_project_path(gcx)
        .await
        .map(crate::files_correction::canonicalize_normalized_path)
}

pub(crate) fn subscribe(app: &AppState, root: &Path) -> watch::Receiver<Option<Snapshot>> {
    let sessions = &app.chat.sessions.1.activity;
    let mut worker = sessions
        .worker
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if sessions.closed.is_cancelled() {
        return watch::channel(None).1;
    }
    if let Some(existing) = worker
        .as_ref()
        .filter(|w| w.root == root && !w.task.is_finished())
    {
        return existing.latest.clone();
    }
    let (tx, latest) = watch::channel(None);
    let task = tokio::spawn(run_worker(
        Arc::downgrade(&app.gcx),
        root.to_path_buf(),
        tx,
        sessions.revisions.subscribe(),
        sessions.projects.subscribe(),
        app.chat.workspace_changed_tx.subscribe(),
    ));
    *worker = Some(ActivityWorker {
        root: root.to_path_buf(),
        latest: latest.clone(),
        task,
    });
    latest
}

async fn run_worker(
    gcx: Weak<GlobalContext>,
    root: PathBuf,
    latest: watch::Sender<Option<Snapshot>>,
    mut live: watch::Receiver<()>,
    mut projects: watch::Receiver<()>,
    mut workspace: tokio::sync::broadcast::Receiver<()>,
) {
    let journal = match refact_scheduler_core::automation::journal_path(&root) {
        Ok(path) => path,
        Err(error) => {
            latest.send_replace(Some(Err(error)));
            return;
        }
    };
    let signals = Arc::new(DiskSignals::default());
    let mut disk = DiskActivity::default();
    let mut dirty = Some(DiskChanges::default());
    let store = session_cron_store();
    let schedule_change = store.change_notify();
    let mut session_jobs = Vec::new();
    let mut read_session_jobs = true;
    let mut disk_error = None;
    let mut scheduled = Box::pin(schedule_change.clone().notified_owned());
    scheduled.as_mut().enable();
    loop {
        live.borrow_and_update();
        let Some(context) = gcx.upgrade() else {
            return;
        };
        if context
            .shutdown_flag
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        if let Some(changes) = dirty.take() {
            disk_error = disk
                .refresh(&context, &root, &journal, signals.clone(), changes)
                .await
                .err();
        }
        if read_session_jobs {
            session_jobs = store
                .list()
                .await
                .into_iter()
                .filter_map(Schedule::new)
                .collect();
        }
        let next = match &disk_error {
            Some(error) => Err(error.clone()),
            None => disk
                .snapshot(&context.chat_sessions.1.activity, &root, &session_jobs)
                .map(Arc::new),
        };
        drop(context);
        latest.send_if_modified(|previous| {
            if previous.as_ref() == Some(&next) {
                return false;
            }
            *previous = Some(next);
            true
        });
        read_session_jobs = false;
        tokio::select! {
            biased;
            result = projects.changed() => {
                let Some(context) = gcx.upgrade() else { return; };
                if result.is_err() || active_root(context).await.as_deref() != Some(root.as_path()) { return; }
            },
            result = workspace.recv() => {
                let Some(context) = gcx.upgrade() else { return; };
                if matches!(result, Err(tokio::sync::broadcast::error::RecvError::Closed))
                    || active_root(context).await.as_deref() != Some(root.as_path()) { return; }
            },
            _ = signals.notified.notified() => {
                tokio::time::sleep(DISK_COALESCE).await;
                dirty = Some(std::mem::take(&mut *signals.changes.lock().unwrap_or_else(|err| err.into_inner())));
                let Some(context) = gcx.upgrade() else { return; };
                if active_root(context).await.as_deref() != Some(root.as_path()) { return; }
            },
            _ = &mut scheduled => {
                scheduled.set(schedule_change.clone().notified_owned());
                scheduled.as_mut().enable();
                read_session_jobs = true;
            },
            result = live.changed() => if result.is_err() { return; },
        }
    }
}

async fn first_snapshot(rx: &mut watch::Receiver<Option<Snapshot>>) -> Snapshot {
    loop {
        if let Some(value) = rx.borrow_and_update().clone() {
            return value;
        }
        if rx.changed().await.is_err() {
            return Err("Chat activity project changed".into());
        }
    }
}

pub(crate) async fn activity(app: AppState) -> Result<ChatActivityResponse, String> {
    let Some(root) = active_root(app.gcx.clone()).await else {
        return Ok(ChatActivityResponse {
            chats: Vec::new(),
        });
    };
    real_directory(&root.join(".refact")).await?;
    let mut receiver = subscribe(&app, &root);
    let snapshot = first_snapshot(&mut receiver).await?;
    if active_root(app.gcx.clone()).await.as_ref() != Some(&root) {
        return Err("Chat activity project changed".into());
    }
    Ok((*snapshot).clone())
}

#[cfg(test)]
#[path = "chat_activity_tests.rs"]
mod tests;
