//! Live activity state of the open chats: their bindings (project root, task, worktree,
//! incarnation), goal deadlines, model selections and the change signals the event bus, the
//! task bus and goal monitoring follow. The `/chats/activity` HTTP feed that projects it lives in
//! refact-server (`http::routers::v1::chat_activity`) and keeps its worker here.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use refact_core::recovery::RecoveryState;
use serde::Serialize;
use tokio::sync::{watch, Notify};
use tokio_util::sync::CancellationToken;

use crate::chat::trajectories::is_internal_trace_link_type;
use crate::chat::types::{ChatSession, SessionState};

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

#[derive(Clone, PartialEq, Eq)]
pub struct ChatBinding {
    pub root: Option<PathBuf>,
    pub closed: bool,
    pub task: bool,
    pub worktree: Option<refact_core::worktree_meta::WorktreeMeta>,
    pub incarnation: uuid::Uuid,
}

/// One open chat as the activity projection sees it.
#[derive(Clone, PartialEq)]
pub struct LiveChat {
    pub root: Option<PathBuf>,
    pub closed: bool,
    pub task: bool,
    pub worktree: Option<refact_core::worktree_meta::WorktreeMeta>,
    pub incarnation: uuid::Uuid,
    pub visible: bool,
    pub title: String,
    pub model: String,
    pub state: SessionState,
    pub recovery: Option<RecoveryState>,
    pub last_activity: Instant,
    pub updated_at_ms: i64,
}

impl LiveChat {
    pub fn binding(&self) -> ChatBinding {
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
pub struct GoalDeadline {
    pub incarnation: uuid::Uuid,
    pub at: Instant,
    pub saved_version: u64,
}

/// Live activity state of every open chat; the HTTP activity feed (refact-server) projects it.
pub struct ActivitySessions {
    /// The open chats, by id.
    pub live: Mutex<BTreeMap<String, LiveChat>>,
    /// Bumped whenever a live row changes.
    pub revisions: watch::Sender<()>,
    goals: Mutex<BTreeMap<String, GoalDeadline>>,
    goal_revisions: watch::Sender<()>,
    model_selections: Mutex<Vec<String>>,
    pub model_selected: Notify,
    topology: watch::Sender<()>,
    native_fingerprints: Mutex<BTreeMap<String, u64>>,
    native_revisions: watch::Sender<()>,
    /// Bumped when the workspace's projects change.
    pub projects: watch::Sender<()>,
    /// The activity feed's worker for the current project root, if one runs.
    pub worker: Mutex<Option<ActivityWorker>>,
    /// Cancelled at shutdown; no new feed starts afterwards.
    pub closed: CancellationToken,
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
    pub fn publish(&self, session: &ChatSession) {
        self.publish_native(session);
        if session.goal.is_some() {
            self.publish_goal_deadline_at(
                session,
                chrono::Utc::now().timestamp_millis().max(0) as u64,
                Instant::now(),
            );
        } else if self
            .goals
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&session.chat_id)
            .is_some()
        {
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
        if !next.closed
            && !next.model.is_empty()
            && previous
                .is_none_or(|row| row.incarnation != next.incarnation || row.model != next.model)
        {
            let mut selected = self
                .model_selections
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            selected.retain(|id| id != &next.model);
            if selected.len() == 32 {
                selected.remove(0);
            }
            selected.push(next.model.clone());
            self.model_selected.notify_one();
        }
        if previous != Some(&next) {
            live.insert(session.chat_id.clone(), next);
            self.revisions.send_replace(());
        }
    }

    pub fn take_model_selections(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .model_selections
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
        )
    }

    pub fn publish_goal_deadline_at(&self, session: &ChatSession, wall: u64, now: Instant) {
        let mut goals = self.goals.lock().unwrap_or_else(|err| err.into_inner());
        let previous = goals.get(&session.chat_id).copied();
        let next = crate::chat::goal_monitor::goal_monitor_deadline(session, wall, now).map(|at| {
            GoalDeadline {
                incarnation: session.delivery_save_id,
                at,
                saved_version: session.trajectory_committed_version,
            }
        });
        let equivalent = previous.zip(next).is_some_and(|(previous, next)| {
            previous.incarnation == next.incarnation
                && previous.saved_version == next.saved_version
                && previous
                    .at
                    .max(next.at)
                    .duration_since(previous.at.min(next.at))
                    < Duration::from_millis(2)
        });
        if previous != next && !equivalent {
            if let Some(next) = next {
                goals.insert(session.chat_id.clone(), next);
            } else {
                goals.remove(&session.chat_id);
            }
            self.goal_revisions.send_replace(());
        }
    }

    pub fn goal_deadlines(&self) -> BTreeMap<String, GoalDeadline> {
        self.goals
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn subscribe_goal_deadlines(&self) -> watch::Receiver<()> {
        self.goal_revisions.subscribe()
    }

    pub fn retain(&self, keep: impl Fn(&str) -> bool) {
        {
            let mut goals = self.goals.lock().unwrap_or_else(|err| err.into_inner());
            let count = goals.len();
            goals.retain(|id, _| keep(id));
            if goals.len() != count {
                self.goal_revisions.send_replace(());
            }
        }
        {
            let mut native = self
                .native_fingerprints
                .lock()
                .unwrap_or_else(|err| err.into_inner());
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

    pub fn bindings(&self) -> BTreeMap<String, ChatBinding> {
        self.live
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .map(|(id, row)| (id.clone(), row.binding()))
            .collect()
    }

    pub fn binding(&self, id: &str) -> Option<ChatBinding> {
        self.live
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(id)
            .map(LiveChat::binding)
    }

    pub fn subscribe_topology(&self) -> watch::Receiver<()> {
        self.topology.subscribe()
    }

    pub fn subscribe_native(&self) -> watch::Receiver<()> {
        self.native_revisions.subscribe()
    }

    pub fn native_inputs_changed(&self) {
        self.native_revisions.send_replace(());
    }

    fn publish_native(&self, session: &ChatSession) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let approval_source = (!session.runtime.pause_reasons.is_empty())
            .then(|| crate::chat::native_decisions::source_version(session, ""));
        let questions: Vec<_> = session
            .pending_questions
            .iter()
            .map(|question| {
                (
                    &question.tool_call_id,
                    question.asked_at_ms,
                    &question.status,
                    &question.resolution_id,
                )
            })
            .collect();
        let goal = session.goal.as_ref().map(|goal| serde_json::json!({
            "version": goal.version, "content": goal.content, "active": goal.active,
            "status": goal.status, "turns": goal.progress.turns_used, "tokens": goal.progress.tokens_used,
            "max_turns": goal.budget.max_turns, "max_tokens": goal.budget.max_tokens,
            "verdict": goal.attempts.last().map(|attempt| (&attempt.verdict, &attempt.gaps)),
        }));
        let agents: BTreeMap<_, _> = session
            .background_agents
            .iter()
            .map(|(id, agent)| {
                (
                    id,
                    (&agent.title, &agent.status, &agent.model, &agent.progress),
                )
            })
            .collect();
        serde_json::json!([
            crate::coordination::scope::session_source_root(session),
            session.closed,
            session.thread.title,
            session.thread.model,
            session.runtime.state,
            session.runtime.error,
            session.runtime.paused,
            session.runtime.pause_reasons,
            session.runtime.accepted_tool_ids,
            session.runtime.paused_message_index,
            approval_source,
            session
                .pending_browser_message
                .as_ref()
                .map(|browser| &browser.pending_message_id),
            questions,
            goal,
            session.goal_verification_blocked_until_ms,
            agents,
            session.trajectory_dirty,
            session.trajectory_committed_version,
            session.trajectory_save_error.is_some(),
            session.provider_usage_stale,
            session.abort_flag.load(std::sync::atomic::Ordering::SeqCst),
        ])
        .to_string()
        .hash(&mut hasher);
        let next = hasher.finish();
        let mut native = self
            .native_fingerprints
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if native.get(&session.chat_id) != Some(&next) {
            native.insert(session.chat_id.clone(), next);
            self.native_inputs_changed();
        }
    }

    pub fn subscribe_projects(&self) -> watch::Receiver<()> {
        self.projects.subscribe()
    }

    pub fn project_changed(&self) {
        self.projects.send_replace(());
    }

    pub fn close(&self) {
        self.closed.cancel();
        self.worker
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
    }
}

/// The latest activity feed snapshot, or why it is unavailable.
pub type Snapshot = Result<Arc<ChatActivityResponse>, String>;

/// The running activity feed worker of one project root; dropping it stops the worker.
pub struct ActivityWorker {
    pub root: PathBuf,
    pub latest: watch::Receiver<Option<Snapshot>>,
    pub task: tokio::task::JoinHandle<()>,
}

impl Drop for ActivityWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}
