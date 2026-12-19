//! In-process registry of live thread runs, their participants and forks.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};

use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::collaboration::types::{Actor, Approval, Agent, Reply, Run};
use crate::chat::types::ThreadParams;

/// Abort signal shared by every participant of one run.
#[derive(Clone, Debug, Default)]
pub(super) struct RunControl {
    pub abort: Arc<AtomicBool>,
    pub token: CancellationToken,
}

impl RunControl {
    pub fn aborted(&self) -> bool {
        self.abort.load(Ordering::SeqCst) || self.token.is_cancelled()
    }

    pub fn abort(&self) {
        self.abort.store(true, Ordering::SeqCst);
        self.token.cancel();
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum ApprovalChange {
    #[default]
    Keep,
    Set(Approval),
    /// Clear the stored approval only while it is still this one.
    ClearIf(String),
    Clear,
}

/// One change the runner commits to its run record.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct RunChange {
    pub status: Option<String>,
    /// Set `running` only while the run is `waiting` with no approval pending
    /// after this change (resume after an approval).
    pub resume: bool,
    pub detail: Option<Option<String>>,
    pub turns: Option<u32>,
    pub models: Option<Vec<String>>,
    pub mode: Option<String>,
    pub turn_cap: Option<u32>,
    pub approval: ApprovalChange,
    pub reply: Option<Reply>,
}

impl RunChange {
    pub fn apply(&self, run: &mut Run) {
        if let Some(status) = &self.status {
            run.status = status.clone();
        }
        if let Some(detail) = &self.detail {
            run.detail = detail.clone();
        }
        if let Some(turns) = self.turns {
            // A late commit never moves the published-turn count back.
            run.turns = run.turns.max(turns);
        }
        if let Some(models) = &self.models {
            run.models = models.clone();
        }
        if let Some(mode) = &self.mode {
            run.mode = mode.clone();
        }
        if let Some(cap) = self.turn_cap {
            run.turn_cap = cap;
        }
        match &self.approval {
            ApprovalChange::Keep => {}
            ApprovalChange::Set(approval) => run.approval = Some(approval.clone()),
            ApprovalChange::ClearIf(id) => {
                if run.approval.as_ref().is_some_and(|a| &a.id == id) {
                    run.approval = None;
                }
            }
            ApprovalChange::Clear => run.approval = None,
        }
        // A stale cleanup never resumes past another participant's pending approval.
        if self.resume
            && run.approval.is_none()
            && run.status == crate::chat::collaboration::types::RUN_WAITING
        {
            run.status = crate::chat::collaboration::types::RUN_RUNNING.to_string();
        }
    }
}

/// Error text of `update_run` once a run is terminal.
pub(super) const TERMINAL_CONFLICT: &str = "conflict: run is terminal";

pub(super) fn is_terminal_conflict(error: &str) -> bool {
    error.contains(TERMINAL_CONFLICT)
}

/// One contribution request.
#[derive(Clone, Debug)]
pub(super) struct TurnRequest {
    pub participant: usize,
    pub fork_chat_id: String,
    pub messages: Vec<ChatMessage>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum TurnOutcome {
    Answer(String),
    /// Stopped by cancel or shutdown: never published.
    Aborted,
    /// The participant ended without a final answer (step limit).
    NoAnswer(String),
    ContextLimit(String),
    Failed(String),
}

/// What a run needs from the outside world. Production commits to the
/// collaboration store and runs real subchats; tests script both.
pub(super) trait Backend: Send + Sync + 'static {
    fn contribute(&self, request: TurnRequest) -> BoxFuture<'static, TurnOutcome>;
    fn commit(&self, change: RunChange) -> BoxFuture<'static, Result<(), String>>;
    /// Whether the requester may still receive a publication in this chat.
    fn requester_allowed(&self) -> BoxFuture<'static, Result<bool, String>>;
    /// The stored status of the run (`None` when the run record is gone).
    fn status(&self) -> BoxFuture<'static, Result<Option<String>, String>>;
}

#[derive(Debug)]
pub(super) enum Decision {
    Approved,
    Denied,
}

#[derive(Debug)]
pub(super) struct PendingApproval {
    pub id: String,
    pub tx: Option<tokio::sync::oneshot::Sender<Decision>>,
}

#[derive(Debug, Default)]
pub(super) struct Slot {
    pub actor: Actor,
    pub status: String,
    pub activity: Option<String>,
    pub files: Vec<String>,
    pub fork_chat_id: Option<String>,
    pub inbox: VecDeque<ChatMessage>,
}

pub(super) struct Entry {
    pub app_key: usize,
    pub chat_id: String,
    pub run_id: String,
    pub requester_id: String,
    pub control: RunControl,
    pub backend: Arc<dyn Backend>,
    pub main_thread: Option<Arc<ThreadParams>>,
    pub slots: Vec<Slot>,
    pub approval_gate: Arc<tokio::sync::Mutex<()>>,
    pub pending: Option<PendingApproval>,
    pub handle: Option<tokio::task::JoinHandle<()>>,
    /// Approval cleanups started by dropped requests; the run awaits them.
    pub cleanups: Vec<tokio::task::JoinHandle<()>>,
    /// Held only for its RAII release: dropped with the entry, after the outcome is recorded.
    pub _lease: Option<super::lease::Lease>,
    /// Set by `shutdown_all`: the run records itself as interrupted.
    pub shutdown: bool,
    /// Non-fatal problems reported in the run's terminal detail.
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub(super) struct Registry {
    pub runs: HashMap<String, Entry>,
    /// Fork chat id -> (run id, participant).
    pub forks: HashMap<String, (String, usize)>,
    /// Fork chat id -> the subchat configuration of that live turn.
    pub fork_configs: HashMap<String, crate::subchat::SubchatConfig>,
    /// Short tracked tasks that are not runs: named-agent dispatches and
    /// delayed recovery checks, keyed by app.
    pub tasks: Vec<(usize, tokio::task::JoinHandle<()>)>,
}

static REGISTRY: LazyLock<StdMutex<Registry>> = LazyLock::new(Default::default);

pub(super) fn with<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard = REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

pub(super) fn app_key(app: &AppState) -> usize {
    Arc::as_ptr(&app.gcx) as *const () as usize
}

impl Registry {
    pub fn entry(&mut self, app_key: usize, run_id: &str) -> Option<&mut Entry> {
        self.runs
            .get_mut(run_id)
            .filter(|entry| entry.app_key == app_key)
    }

    pub fn fork(&mut self, app_key: usize, fork_chat_id: &str) -> Option<(&mut Entry, usize)> {
        if !super::is_fork(fork_chat_id) {
            return None;
        }
        let (run_id, participant) = self.forks.get(fork_chat_id)?.clone();
        let entry = self
            .runs
            .get_mut(&run_id)
            .filter(|entry| entry.app_key == app_key)?;
        (participant < entry.slots.len()).then_some((entry, participant))
    }

    /// A participant by actor id (`collab:<run>:p<i>`) or by its current fork chat id.
    pub fn participant(&mut self, app_key: usize, id: &str) -> Option<(&mut Entry, usize)> {
        if self.forks.contains_key(id) {
            return self.fork(app_key, id);
        }
        let run_id = id
            .strip_prefix(super::protocol::PARTICIPANT_PREFIX)?
            .rsplit_once(":p")?
            .0
            .to_string();
        let entry = self
            .runs
            .get_mut(&run_id)
            .filter(|entry| entry.app_key == app_key)?;
        let index = entry.slots.iter().position(|slot| slot.actor.id == id)?;
        Some((entry, index))
    }

    pub fn unregister_fork(&mut self, fork_chat_id: &str) {
        self.forks.remove(fork_chat_id);
        self.fork_configs.remove(fork_chat_id);
    }

    pub fn remove(&mut self, run_id: &str) -> Option<Entry> {
        let forks: Vec<String> = self
            .forks
            .iter()
            .filter(|(_, (run, _))| run == run_id)
            .map(|(fork, _)| fork.clone())
            .collect();
        for fork in forks {
            self.unregister_fork(&fork);
        }
        self.runs.remove(run_id)
    }
}

pub(super) fn agents_of(entry: &Entry) -> Vec<Agent> {
    entry
        .slots
        .iter()
        .filter(|slot| matches!(slot.status.as_str(), "running" | "waiting" | "idle"))
        .map(|slot| Agent {
            id: slot.actor.id.clone(),
            name: slot.actor.name.clone(),
            kind: crate::chat::collaboration::types::ACTOR_AGENT.to_string(),
            status: slot.status.clone(),
            summary: Some(match &slot.activity {
                Some(activity) => format!("thread fork · {activity}"),
                None => "thread fork".to_string(),
            }),
            files: (!slot.files.is_empty()).then(|| slot.files.clone()),
        })
        .collect()
}
