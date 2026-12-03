use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::app_state::AppState;
use crate::privacy::classification_cache::privacy_key;

use super::types::{ChatSession, TaskMeta, WorktreeMeta};

pub(super) const LOOKUP_LIFETIME: Duration = Duration::from_secs(3);
const RESULT_LIFETIME: Duration = Duration::from_secs(120);
static LOOKUPS: Semaphore = Semaphore::const_new(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstantEnrichmentResult {
    Knowledge,
    ProjectWork,
}

impl InstantEnrichmentResult {
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Knowledge => "knowledge",
            Self::ProjectWork => "project_work",
        }
    }

    pub(crate) fn ui_summary(self) -> &'static str {
        match self {
            Self::Knowledge => "Related knowledge was found after the preparation deadline and was not sent to the model.",
            Self::ProjectWork => "Project work context was found after the preparation deadline and was not sent to the model.",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct InstantEnrichmentTicket {
    epoch: u64,
    goal_wake: Option<super::queue::GoalWakePin>,
    operation_id: uuid::Uuid,
    session_id: uuid::Uuid,
    expires: Instant,
    prompt_id: Option<String>,
    model: String,
    mode: String,
    worktree: Option<WorktreeMeta>,
    task: Option<TaskMeta>,
    lineage: [Option<String>; 3],
    auto_knowledge: Option<bool>,
    source_root: Option<PathBuf>,
    policy: Arc<refact_privacy::PrivacyPolicy>,
    policy_generation: u64,
    capabilities_generation: u64,
    enrichment_generation: u64,
    workspace_roots: Vec<PathBuf>,
}

impl InstantEnrichmentTicket {
    pub(super) fn capture(app: &AppState, session: &ChatSession) -> Option<Self> {
        let policy = app.gcx.privacy_policy_load.try_read().ok()?;
        if session.closed || session.abort_flag.load(Ordering::SeqCst) || policy.error.is_some() {
            return None;
        }
        Some(Self {
            epoch: session.instant_enrichment_epoch(),
            goal_wake: None,
            operation_id: uuid::Uuid::new_v4(),
            session_id: session.delivery_save_id,
            expires: Instant::now() + RESULT_LIFETIME,
            prompt_id: current_prompt_id(session).map(str::to_owned),
            model: session.thread.model.clone(),
            mode: session.thread.mode.clone(),
            worktree: session.thread.worktree.clone(),
            task: session.thread.task_meta.clone(),
            lineage: [
                session.thread.parent_id.clone(),
                session.thread.root_chat_id.clone(),
                session.thread.link_type.clone(),
            ],
            auto_knowledge: session.turn_auto_enrichment_enabled(),
            source_root: crate::coordination::scope::session_source_root(session),
            policy: policy.policy.clone(),
            policy_generation: app
                .gcx
                .tool_catalog_generations
                .privacy
                .load(Ordering::Acquire),
            capabilities_generation: app
                .gcx
                .tool_catalog_generations
                .capabilities
                .load(Ordering::Acquire),
            enrichment_generation: app.gcx.enrichment_generation.load(Ordering::Acquire),
            workspace_roots: app
                .gcx
                .documents_state
                .workspace_folders
                .try_lock()
                .ok()?
                .clone(),
        })
    }

    pub(super) fn with_goal_wake(mut self, goal_wake: Option<super::queue::GoalWakePin>) -> Self {
        self.goal_wake = goal_wake;
        self
    }

    pub(crate) fn operation_id(&self) -> uuid::Uuid {
        self.operation_id
    }

    pub(crate) fn prompt_id(&self) -> Option<&str> {
        self.prompt_id.as_deref()
    }

    pub(crate) fn is_current(&self, app: &AppState, session: &ChatSession) -> bool {
        let Ok(policy) = app.gcx.privacy_policy_load.try_read() else {
            return false;
        };
        let Ok(workspaces) = app.gcx.documents_state.workspace_folders.try_lock() else {
            return false;
        };
        Instant::now() < self.expires
            && !app.runtime.shutdown_flag.load(Ordering::Relaxed)
            && !session.closed
            && !session.abort_flag.load(Ordering::SeqCst)
            && self.session_id == session.delivery_save_id
            && self.epoch == session.instant_enrichment_epoch()
            && self
                .goal_wake
                .as_ref()
                .is_none_or(|pin| pin.is_current(session))
            && self.prompt_id.as_deref() == current_prompt_id(session)
            && self.model == session.thread.model
            && self.mode == session.thread.mode
            && self.worktree == session.thread.worktree
            && self.task == session.thread.task_meta
            && self.lineage.each_ref().map(Option::as_deref)
                == [
                    session.thread.parent_id.as_deref(),
                    session.thread.root_chat_id.as_deref(),
                    session.thread.link_type.as_deref(),
                ]
            && self.auto_knowledge == session.turn_auto_enrichment_enabled()
            && self.source_root == crate::coordination::scope::session_source_root(session)
            && policy.error.is_none()
            && Arc::ptr_eq(&self.policy, &policy.policy)
            && self.policy_generation
                == app
                    .gcx
                    .tool_catalog_generations
                    .privacy
                    .load(Ordering::Acquire)
            && self.capabilities_generation
                == app
                    .gcx
                    .tool_catalog_generations
                    .capabilities
                    .load(Ordering::Acquire)
            && self.enrichment_generation == app.gcx.enrichment_generation.load(Ordering::Acquire)
            && self.workspace_roots == *workspaces
    }
}

fn current_prompt_id(session: &ChatSession) -> Option<&str> {
    session
        .messages
        .iter()
        .rev()
        .find(|message| {
            super::generation::is_prompt_turn_message(message)
                && !message
                    .extra
                    .contains_key(crate::coordination::capsule::CAPSULE_MARKER_KEY)
        })
        .map(|message| message.message_id.as_str())
}

pub(super) struct Lookup<T> {
    task: Option<JoinHandle<Option<T>>>,
    _permit: Arc<SemaphorePermit<'static>>,
}

impl<T> Drop for Lookup<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

pub(super) enum AtBoundary<T> {
    Finished(Option<T>),
    Pending(Lookup<T>),
}

pub(super) fn spawn_lookup<T: Send + 'static>(
    expires: Instant,
    compute: impl Future<Output = Option<T>> + Send + 'static,
) -> Option<Lookup<T>> {
    let permit = Arc::new(LOOKUPS.try_acquire().ok()?);
    let task_permit = permit.clone();
    Some(Lookup {
        task: Some(tokio::spawn(async move {
            let _permit = task_permit;
            let output = tokio::time::timeout_at(expires, compute).await.ok().flatten();
            output.filter(|_| Instant::now() < expires)
        })),
        _permit: permit,
    })
}

pub(super) fn at_boundary<T>(lookup: Option<Lookup<T>>, can_append: bool) -> AtBoundary<T> {
    let Some(mut lookup) = lookup else { return AtBoundary::Finished(None) };
    if !can_append {
        return AtBoundary::Pending(lookup);
    }
    // A depleted Tokio budget must not disguise an already-completed job as pending.
    let task = lookup.task.as_mut().expect("lookup owns its task");
    let completed = tokio::task::unconstrained(task).now_or_never();
    let Some(completed) = completed else {
        return AtBoundary::Pending(lookup);
    };
    lookup.task = None;
    AtBoundary::Finished(completed.ok().flatten())
}

pub(super) fn deliver_late<T: Send + 'static>(
    app: AppState,
    session: &Arc<Mutex<ChatSession>>,
    ticket: InstantEnrichmentTicket,
    lookup: Lookup<T>,
    expires: Instant,
    summarize: impl FnOnce(T) -> Option<InstantEnrichmentResult> + Send + 'static,
) -> JoinHandle<()> {
    let session = Arc::downgrade(session);
    tokio::spawn(async move {
        let _ = tokio::time::timeout_at(expires, async move {
            let mut lookup = lookup;
            let output = lookup.task.as_mut().expect("lookup owns its task").await.ok().flatten();
            if let Some(result) = output.and_then(summarize) {
                let Some(session) = session.upgrade() else {
                    return;
                };
                let appended = {
                    let mut session = session.lock().await;
                    Instant::now() < expires
                        && session.accept_instant_enrichment(&app, &ticket, result)
                };
                if appended {
                    super::trajectories::maybe_save_trajectory_background(app, session);
                }
            }
        })
        .await;
    })
}

pub(super) async fn with_fresh_privacy<T>(
    app: &AppState,
    compute: impl Future<Output = Option<T>>,
) -> Option<T> {
    crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
    let before = privacy_key(&app.gcx).ok()?;
    let output = compute.await?;
    crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
    (privacy_key(&app.gcx).ok()? == before).then_some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::ChatMessage;
    use tokio::sync::oneshot;
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn ready_and_pending_lookups_never_wait_at_the_boundary() {
        let start = Instant::now();
        let expires = start + LOOKUP_LIFETIME;
        let (started, started_rx) = oneshot::channel();
        let quick = spawn_lookup(expires, async move {
            started.send(()).unwrap();
            Some(7)
        });
        let (finish_first, first) = oneshot::channel::<()>();
        let slow = spawn_lookup(expires, async move { first.await.ok().map(|()| 11) });
        started_rx.await.unwrap(); // The current-thread worker finishes in that poll.
        assert!(matches!(at_boundary(quick, true), AtBoundary::Finished(Some(7))));
        let AtBoundary::Pending(mut slow) = at_boundary(slow, true) else {
            panic!("the cutoff must not wait for a blocked lookup");
        };
        assert_eq!(Instant::now(), start);
        finish_first.send(()).unwrap();
        assert_eq!(slow.task.take().unwrap().await.unwrap(), Some(11));
    }

    #[tokio::test(start_paused = true)]
    async fn detached_lookup_cannot_publish_after_its_lifetime() {
        let start = Instant::now();
        let (_finish, wait) = oneshot::channel::<()>();
        let lookup = spawn_lookup(start + LOOKUP_LIFETIME, async move { wait.await.ok() });
        let AtBoundary::Pending(mut lookup) = at_boundary(lookup, true) else {
            panic!("the lookup is intentionally blocked at the boundary");
        };
        advance(LOOKUP_LIFETIME).await;
        assert_eq!(lookup.task.take().unwrap().await.unwrap(), None);
    }

    #[tokio::test]
    async fn late_result_is_ui_only_and_stale_results_never_append_or_wake() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx).await;
        let mut live = ChatSession::new("instant-enrichment-passive-test".into());
        live.thread.mode = "agent".into();
        live.add_message(ChatMessage::new("user".into(), "first prompt".into()));
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        let mut early_work = ChatMessage::new("event".into(), "already included work".into());
        early_work.extra.insert(
            crate::coordination::capsule::CAPSULE_MARKER_KEY.into(),
            serde_json::json!({}),
        );
        live.add_message(early_work);
        live.add_message(ChatMessage::new(
            "assistant".into(),
            "already answered".into(),
        ));
        let state = live.runtime.state.clone();
        let session = Arc::new(Mutex::new(live));
        let expires = Instant::now() + LOOKUP_LIFETIME;
        let lookup = spawn_lookup(expires, async {
            Some("private text never reaches the session")
        })
        .unwrap();
        let delivered = deliver_late(
            app.clone(),
            &session,
            ticket.clone(),
            lookup,
            expires,
            |_| Some(InstantEnrichmentResult::Knowledge),
        );
        delivered.await.unwrap();
        let mut live = session.lock().await;
        assert_eq!(live.messages.len(), 4);
        assert_eq!(
            live.messages[2].content.content_text_only(),
            "already answered"
        );
        let summary = &live.messages[3];
        assert!(refact_chat_api::diagnostics::is_never_model_visible(
            summary
        ));
        assert!(!serde_json::to_string(summary)
            .unwrap()
            .contains("private text"));
        assert_eq!(
            summary.content.content_text_only(),
            InstantEnrichmentResult::Knowledge.ui_summary()
        );
        assert!(live.command_queue.is_empty());
        assert!(live.delivery_wake_sources.is_empty());
        assert_eq!(live.turn_depth, 0);
        assert_eq!(live.runtime.state, state);

        let count = live.messages.len();
        assert!(!live.accept_instant_enrichment(&app, &ticket, InstantEnrichmentResult::Knowledge));
        let open_window = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.draft_message = Some(ChatMessage::new("assistant".into(), "streaming".into()));
        assert!(!live.accept_instant_enrichment(
            &app,
            &open_window,
            InstantEnrichmentResult::ProjectWork
        ));
        assert_eq!(live.messages.len(), count);
        live.draft_message = None;
        assert!(live.drain_instant_enrichment(&app));
        assert_eq!(live.messages.len(), count + 1);

        let count = live.messages.len();
        let stale_by_model = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.thread.model.push_str("/other");
        assert!(!live.accept_instant_enrichment(
            &app,
            &stale_by_model,
            InstantEnrichmentResult::ProjectWork
        ));
        let stale_by_privacy = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        app.gcx.tool_catalog_generations.advance_privacy();
        assert!(!live.accept_instant_enrichment(
            &app,
            &stale_by_privacy,
            InstantEnrichmentResult::ProjectWork
        ));
        let stale_by_stop = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.abort_stream();
        live.abort_flag.store(false, Ordering::SeqCst);
        assert!(!live.accept_instant_enrichment(
            &app,
            &stale_by_stop,
            InstantEnrichmentResult::ProjectWork
        ));
        let stale_by_restore = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        let replacement = live.messages.clone();
        live.replace_messages(replacement);
        assert!(!live.accept_instant_enrichment(
            &app,
            &stale_by_restore,
            InstantEnrichmentResult::ProjectWork
        ));
        assert_eq!(live.messages.len(), count);
        assert!(live.command_queue.is_empty());
        assert!(live.delivery_wake_sources.is_empty());
    }
}
