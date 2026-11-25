use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::{Mutex, Semaphore, SemaphorePermit};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::app_state::AppState;
use crate::privacy::classification_cache::privacy_key;

use super::types::{ChatSession, TaskMeta, WorktreeMeta};

pub(super) const FOREGROUND_BUDGET: Duration = Duration::from_millis(40);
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
            operation_id: uuid::Uuid::new_v4(),
            session_id: session.delivery_save_id,
            expires: Instant::now() + RESULT_LIFETIME,
            prompt_id: current_prompt_id(session).map(str::to_owned),
            model: session.thread.model.clone(),
            mode: session.thread.mode.clone(),
            worktree: session.thread.worktree.clone(),
            task: session.thread.task_meta.clone(),
            lineage: [session.thread.parent_id.clone(), session.thread.root_chat_id.clone(), session.thread.link_type.clone()],
            auto_knowledge: session.turn_auto_enrichment_enabled(),
            source_root: crate::coordination::scope::session_source_root(session),
            policy: policy.policy.clone(),
            policy_generation: app.gcx.tool_catalog_generations.privacy.load(Ordering::Acquire),
            capabilities_generation: app.gcx.tool_catalog_generations.capabilities.load(Ordering::Acquire),
            enrichment_generation: app.gcx.enrichment_generation.load(Ordering::Acquire),
            workspace_roots: app.gcx.documents_state.workspace_folders.try_lock().ok()?.clone(),
        })
    }

    pub(crate) fn operation_id(&self) -> uuid::Uuid {
        self.operation_id
    }

    pub(crate) fn prompt_id(&self) -> Option<&str> {
        self.prompt_id.as_deref()
    }

    pub(crate) fn is_current(&self, app: &AppState, session: &ChatSession) -> bool {
        let Ok(policy) = app.gcx.privacy_policy_load.try_read() else { return false };
        let Ok(workspaces) = app.gcx.documents_state.workspace_folders.try_lock() else { return false };
        Instant::now() < self.expires
            && !app.runtime.shutdown_flag.load(Ordering::Relaxed)
            && !session.closed
            && !session.abort_flag.load(Ordering::SeqCst)
            && self.session_id == session.delivery_save_id
            && self.epoch == session.instant_enrichment_epoch()
            && self.prompt_id.as_deref() == current_prompt_id(session)
            && self.model == session.thread.model
            && self.mode == session.thread.mode
            && self.worktree == session.thread.worktree
            && self.task == session.thread.task_meta
            && self.lineage.each_ref().map(Option::as_deref) == [
                session.thread.parent_id.as_deref(),
                session.thread.root_chat_id.as_deref(),
                session.thread.link_type.as_deref(),
            ]
            && self.auto_knowledge == session.turn_auto_enrichment_enabled()
            && self.source_root == crate::coordination::scope::session_source_root(session)
            && policy.error.is_none()
            && Arc::ptr_eq(&self.policy, &policy.policy)
            && self.policy_generation == app.gcx.tool_catalog_generations.privacy.load(Ordering::Acquire)
            && self.capabilities_generation == app.gcx.tool_catalog_generations.capabilities.load(Ordering::Acquire)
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
                && !message.extra.contains_key(crate::coordination::capsule::CAPSULE_MARKER_KEY)
        })
        .map(|message| message.message_id.as_str())
}

struct Completed<T> {
    at: Instant,
    output: Option<T>,
}

pub(super) struct Lookup<T> {
    task: Option<JoinHandle<Completed<T>>>,
    buffered: Option<T>,
    _permit: Arc<SemaphorePermit<'static>>,
}

impl<T> Drop for Lookup<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

pub(super) enum AtCutoff<T> {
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
            let at = Instant::now();
            Completed { at, output: if at < expires { output } else { None } }
        })),
        buffered: None,
        _permit: permit,
    })
}

pub(super) async fn cutoff<T: Send + 'static>(
    lookup: Option<Lookup<T>>,
    deadline: Instant,
) -> AtCutoff<T> {
    let Some(mut lookup) = lookup else { return AtCutoff::Finished(None) };
    let completed = tokio::select! {
        biased;
        value = lookup.task.as_mut().expect("lookup owns its task") => Some(value),
        _ = tokio::time::sleep_until(deadline) => None,
    };
    let Some(completed) = completed else {
        return AtCutoff::Pending(lookup);
    };
    lookup.task = None;
    match completed.ok() {
        Some(Completed { at, output }) if at < deadline => AtCutoff::Finished(output),
        Some(Completed { output: Some(output), .. }) => {
            lookup.buffered = Some(output);
            AtCutoff::Pending(lookup)
        }
        _ => AtCutoff::Finished(None),
    }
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
            let output = match lookup.task.as_mut() {
                Some(task) => task.await.ok().and_then(|completed| completed.output),
                None => lookup.buffered.take(),
            };
            if let Some(result) = output.and_then(summarize) {
                let Some(session) = session.upgrade() else { return };
                let appended = {
                    let mut session = session.lock().await;
                    Instant::now() < expires && session.accept_instant_enrichment(&app, &ticket, result)
                };
                if appended {
                    super::trajectories::maybe_save_trajectory_background(
                        app, session,
                    );
                }
            }
        }).await;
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
    async fn quick_and_blocked_lookups_share_one_cutoff() {
        let start = Instant::now();
        let deadline = start + FOREGROUND_BUDGET;
        let expires = start + LOOKUP_LIFETIME;
        let quick = spawn_lookup(expires, async { Some(7) });
        let (finish_first, first) = oneshot::channel::<()>();
        let slow = spawn_lookup(expires, async move { first.await.ok().map(|()| 11) });
        let (finish_second, second) = oneshot::channel::<()>();
        let also_slow = spawn_lookup(expires, async move { second.await.ok().map(|()| 17) });
        let (quick, slow, also_slow) = tokio::join!(
            cutoff(quick, deadline), cutoff(slow, deadline), cutoff(also_slow, deadline),
        );
        assert!(matches!(quick, AtCutoff::Finished(Some(7))));
        assert!(matches!(slow, AtCutoff::Pending(_)));
        assert!(matches!(also_slow, AtCutoff::Pending(_)));
        assert!(Instant::now() >= deadline);
        assert!(Instant::now() < deadline + FOREGROUND_BUDGET);
        finish_first.send(()).unwrap();
        finish_second.send(()).unwrap();
        let AtCutoff::Pending(mut slow) = slow else { unreachable!() };
        let AtCutoff::Pending(mut also_slow) = also_slow else { unreachable!() };
        assert_eq!(slow.task.take().unwrap().await.unwrap().output, Some(11));
        assert_eq!(also_slow.task.take().unwrap().await.unwrap().output, Some(17));
    }

    #[tokio::test(start_paused = true)]
    async fn detached_lookup_cannot_publish_after_its_lifetime() {
        let start = Instant::now();
        let (_finish, wait) = oneshot::channel::<()>();
        let lookup = spawn_lookup(start + LOOKUP_LIFETIME, async move { wait.await.ok() });
        let AtCutoff::Pending(mut lookup) = cutoff(lookup, start + FOREGROUND_BUDGET).await else {
            panic!("the lookup was intentionally blocked past the foreground budget");
        };
        advance(LOOKUP_LIFETIME).await;
        assert_eq!(lookup.task.take().unwrap().await.unwrap().output, None);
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
        live.add_message(ChatMessage::new("assistant".into(), "already answered".into()));
        let state = live.runtime.state.clone();
        let session = Arc::new(Mutex::new(live));
        let expires = Instant::now() + LOOKUP_LIFETIME;
        let lookup = spawn_lookup(expires, async { Some("private text never reaches the session") }).unwrap();
        let delivered = deliver_late(app.clone(), &session, ticket.clone(), lookup, expires,
            |_| Some(InstantEnrichmentResult::Knowledge));
        delivered.await.unwrap();
        let mut live = session.lock().await;
        assert_eq!(live.messages.len(), 4);
        assert_eq!(live.messages[2].content.content_text_only(), "already answered");
        let summary = &live.messages[3];
        assert!(refact_chat_api::diagnostics::is_never_model_visible(summary));
        assert!(!serde_json::to_string(summary).unwrap().contains("private text"));
        assert_eq!(summary.content.content_text_only(), InstantEnrichmentResult::Knowledge.ui_summary());
        assert!(live.command_queue.is_empty());
        assert!(live.delivery_wake_sources.is_empty());
        assert_eq!(live.turn_depth, 0);
        assert_eq!(live.runtime.state, state);

        let count = live.messages.len();
        assert!(!live.accept_instant_enrichment(&app, &ticket, InstantEnrichmentResult::Knowledge));
        let open_window = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.draft_message = Some(ChatMessage::new("assistant".into(), "streaming".into()));
        assert!(!live.accept_instant_enrichment(&app, &open_window, InstantEnrichmentResult::ProjectWork));
        assert_eq!(live.messages.len(), count);
        live.draft_message = None;
        assert!(live.drain_instant_enrichment(&app));
        assert_eq!(live.messages.len(), count + 1);

        let count = live.messages.len();
        let stale_by_model = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.thread.model.push_str("/other");
        assert!(!live.accept_instant_enrichment(&app, &stale_by_model, InstantEnrichmentResult::ProjectWork));
        let stale_by_privacy = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        app.gcx.tool_catalog_generations.advance_privacy();
        assert!(!live.accept_instant_enrichment(&app, &stale_by_privacy, InstantEnrichmentResult::ProjectWork));
        let stale_by_stop = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.abort_stream();
        live.abort_flag.store(false, Ordering::SeqCst);
        assert!(!live.accept_instant_enrichment(&app, &stale_by_stop, InstantEnrichmentResult::ProjectWork));
        let stale_by_restore = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        let replacement = live.messages.clone();
        live.replace_messages(replacement);
        assert!(!live.accept_instant_enrichment(&app, &stale_by_restore, InstantEnrichmentResult::ProjectWork));
        assert_eq!(live.messages.len(), count);
        assert!(live.command_queue.is_empty());
        assert!(live.delivery_wake_sources.is_empty());
    }
}
