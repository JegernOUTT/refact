use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::app_state::AppState;
use crate::privacy::classification_cache::privacy_key;

use super::types::{ChatSession, TaskMeta, WorktreeMeta};

pub(super) const LOOKUP_LIFETIME: Duration = Duration::from_secs(3);
const RESULT_LIFETIME: Duration = Duration::from_secs(120);

#[cfg(test)]
tokio::task_local! {
    pub(super) static VALIDATION_HOOK: Arc<dyn Fn() + Send + Sync>;
}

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
    policy_generation: u64,
    policy_commit: u64,
    dispatch_model: String,
    dispatch_capabilities: Option<(bool, serde_json::Value)>,
    enrichment_generation: u64,
    workspace_generation: u64,
}

/// The model the turn dispatches with: its pinned settings, then the command's override.
fn dispatch_model(session: &ChatSession) -> String {
    super::effective_generation_model(
        &session.effective_thread().model,
        session.active_command.model_override.as_deref(),
    )
    .to_owned()
}

/// The committed capability signature of a model: publications that leave it unchanged, such as
/// another model's refresh, keep a result current.
fn model_capabilities(app: &AppState, model: &str) -> Option<(bool, serde_json::Value)> {
    let published = app.gcx.published_chat_caps.load_full()?;
    let record = crate::caps::resolve_chat_model(published.caps.clone(), model).ok()?;
    Some((
        record.base.enabled,
        super::draft_settings::capabilities(&record),
    ))
}

/// Where the turn's request goes: the destination of the model it dispatches with.
pub(super) fn dispatch_destination(
    app: &AppState,
    session: &ChatSession,
) -> refact_privacy::DestinationId {
    destination(app, &dispatch_model(session))
}

/// The privacy destination of a model, resolved through the committed caps.
fn destination(app: &AppState, model: &str) -> refact_privacy::DestinationId {
    let resolved = app
        .gcx
        .published_chat_caps
        .load_full()
        .and_then(|published| crate::caps::resolve_chat_model(published.caps.clone(), model).ok())
        .map_or_else(|| model.to_string(), |record| record.base.id.clone());
    crate::privacy::records::provider_destination(&resolved).id
}

impl InstantEnrichmentTicket {
    pub(super) fn capture(app: &AppState, session: &ChatSession) -> Option<Self> {
        // X2 interim: slice F's committed snapshot replaces this lock-free commit read.
        let policy_commit = app.gcx.privacy_commit.current()?;
        if session.closed || session.abort_flag.load(Ordering::SeqCst) {
            return None;
        }
        let dispatch_model = dispatch_model(session);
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
            policy_generation: app
                .gcx
                .tool_catalog_generations
                .privacy
                .load(Ordering::Acquire),
            policy_commit,
            dispatch_capabilities: model_capabilities(app, &dispatch_model),
            dispatch_model,
            enrichment_generation: app.gcx.enrichment_generation.load(Ordering::Acquire),
            workspace_generation: app.gcx.client_state.published_workspace_generation(),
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

    /// Whether a result may still enter the turn's request: the turn still owns it, and the
    /// request dispatches with the model, settings and destination the ticket captured.
    pub(crate) fn is_current(&self, app: &AppState, session: &ChatSession) -> bool {
        let dispatch = dispatch_model(session);
        self.dispatch_model == dispatch
            // Results are cleared for the thread model's destination; another one drops them.
            && destination(app, &dispatch) == destination(app, &self.model)
            && self.auto_knowledge == session.turn_auto_enrichment_enabled()
            && self.dispatch_capabilities == model_capabilities(app, &dispatch)
            && self.owns_turn(app, session)
    }

    /// Whether a UI-only summary still belongs to its turn. The turn's dispatch settings are
    /// the ones the ticket captured, so an ended pin does not drop it; a policy denial, a stop
    /// or restore, a new prompt, a goal wake that no longer holds, another scope or expiry does.
    pub(crate) fn owns_turn(&self, app: &AppState, session: &ChatSession) -> bool {
        #[cfg(test)]
        let _ = VALIDATION_HOOK.try_with(|hook| hook());
        !app.runtime.shutdown_flag.load(Ordering::Relaxed)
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
            && self.source_root == crate::coordination::scope::session_source_root(session)
            && self.policy_generation == app.gcx.tool_catalog_generations.privacy.load(Ordering::Acquire)
            // X2 interim: slice F's committed snapshot replaces this lock-free commit read.
            && app.gcx.privacy_commit.current() == Some(self.policy_commit)
            && self.enrichment_generation == app.gcx.enrichment_generation.load(Ordering::Acquire)
            && self.workspace_generation == app.gcx.client_state.published_workspace_generation()
            // Last, so nothing is accepted once its deadline passed during validation.
            && Instant::now() < self.expires
    }
}

/// The prompt the history ends in: its last prompt-turn message, work capsules aside.
pub(super) fn current_prompt_id(session: &ChatSession) -> Option<&str> {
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
    _permit: Arc<OwnedSemaphorePermit>,
}

impl<T> Lookup<T> {
    /// Whether the lookup has finished, so a boundary finds its result ready.
    #[cfg(test)]
    pub(super) fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(|task| task.is_finished())
    }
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

/// `lookups` is the engine's lookup budget (`gcx.enrichment_cache.lookups`).
pub(super) fn spawn_lookup<T: Send + 'static>(
    lookups: &Arc<Semaphore>,
    expires: Instant,
    compute: impl Future<Output = Option<T>> + Send + 'static,
) -> Option<Lookup<T>> {
    let permit = Arc::new(lookups.clone().try_acquire_owned().ok()?);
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
            let output = {
                let mut lookup = lookup;
                lookup
                    .task
                    .as_mut()
                    .expect("lookup owns its task")
                    .await
                    .ok()
                    .flatten()
            };
            // The finished lookup's permit is released here, before delivery waits.
            if let Some(result) = output.and_then(summarize) {
                let Some(session) = session.upgrade() else {
                    return;
                };
                let appended = session
                    .lock()
                    .await
                    .accept_instant_enrichment(&app, &ticket, expires, result);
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

    #[tokio::test]
    async fn committed_privacy_enrichment_does_not_wait_for_policy_io() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *gcx.privacy_settings.write().unwrap() =
            Arc::new(crate::privacy::PrivacySettings::default());
        let _held = gcx.privacy_policy_io.lock().await;
        let enriched = tokio::time::timeout(
            Duration::from_millis(100),
            with_fresh_privacy(&app, async { Some("enriched") }),
        )
        .await
        .expect("enrichment must not wait for privacy policy I/O");
        assert_eq!(enriched, Some("enriched"));
    }

    /// A fresh budget the size of one engine's, owned by the calling test.
    fn engine_lookup_budget() -> Arc<Semaphore> {
        crate::knowledge::enrichment::EnrichmentCache::default().lookups
    }

    #[tokio::test(start_paused = true)]
    async fn ready_and_pending_lookups_never_wait_at_the_boundary() {
        let lookups = engine_lookup_budget();
        let start = Instant::now();
        let expires = start + LOOKUP_LIFETIME;
        let (started, started_rx) = oneshot::channel();
        let quick = spawn_lookup(&lookups, expires, async move {
            started.send(()).unwrap();
            Some(7)
        });
        let (finish_first, first) = oneshot::channel::<()>();
        let slow = spawn_lookup(
            &lookups,
            expires,
            async move { first.await.ok().map(|()| 11) },
        );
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
        let lookups = engine_lookup_budget();
        let start = Instant::now();
        let (_finish, wait) = oneshot::channel::<()>();
        let lookup = spawn_lookup(
            &lookups,
            start + LOOKUP_LIFETIME,
            async move { wait.await.ok() },
        );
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
        let lookup = spawn_lookup(&app.gcx.enrichment_cache.lookups, expires, async {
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
        let open = Instant::now() + LOOKUP_LIFETIME;
        assert!(!live.accept_instant_enrichment(
            &app,
            &ticket,
            open,
            InstantEnrichmentResult::Knowledge
        ));
        let open_window = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.draft_message = Some(ChatMessage::new("assistant".into(), "streaming".into()));
        assert!(!live.accept_instant_enrichment(
            &app,
            &open_window,
            open,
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
            open,
            InstantEnrichmentResult::ProjectWork
        ));
        let stale_by_privacy = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        app.gcx.tool_catalog_generations.advance_privacy();
        assert!(!live.accept_instant_enrichment(
            &app,
            &stale_by_privacy,
            open,
            InstantEnrichmentResult::ProjectWork
        ));
        let stale_by_stop = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.abort_stream();
        live.abort_flag.store(false, Ordering::SeqCst);
        assert!(!live.accept_instant_enrichment(
            &app,
            &stale_by_stop,
            open,
            InstantEnrichmentResult::ProjectWork
        ));
        let stale_by_restore = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        let replacement = live.messages.clone();
        live.replace_messages(replacement);
        assert!(!live.accept_instant_enrichment(
            &app,
            &stale_by_restore,
            open,
            InstantEnrichmentResult::ProjectWork
        ));
        assert_eq!(live.messages.len(), count);
        assert!(live.command_queue.is_empty());
        assert!(live.delivery_wake_sources.is_empty());
    }

    /// Holds the policy write lock and the workspace-roots mutex for a moment; capture and
    /// validation read neither, so a call made meanwhile must not wait for them.
    fn hold_committed_locks(app: &AppState) -> std::thread::JoinHandle<()> {
        let policy = app.gcx.privacy_policy_load.clone();
        let roots = app.gcx.documents_state.workspace_folders.clone();
        let (held, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _policy = policy.write().unwrap();
            let _roots = roots.lock().unwrap();
            held.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });
        held_rx.recv().unwrap();
        holder
    }

    async fn republish(app: &AppState, edit: impl FnOnce(&mut crate::caps::CodeAssistantCaps)) {
        let mut caps = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
        edit(&mut caps);
        let before = app
            .gcx
            .tool_catalog_generations
            .capabilities
            .load(Ordering::Acquire);
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
        assert_ne!(
            app.gcx
                .tool_catalog_generations
                .capabilities
                .load(Ordering::Acquire),
            before
        );
    }

    async fn enrichment_session(app: &AppState) -> ChatSession {
        let mut live = ChatSession::new("instant-enrichment-scope-test".into());
        live.thread.mode = "agent".into();
        live.thread.model = crate::chat::install_test_send_caps(app).await;
        live.add_message(ChatMessage::new("user".into(), "prompt".into()));
        live
    }

    #[tokio::test]
    async fn lock_contention_does_not_drop_the_ticket() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let live = enrichment_session(&app).await;
        let holder = hold_committed_locks(&app);
        let ticket = InstantEnrichmentTicket::capture(&app, &live);
        holder.join().unwrap();
        let ticket = ticket.expect("contended committed locks must not drop the ticket");
        let holder = hold_committed_locks(&app);
        let current = ticket.is_current(&app, &live);
        holder.join().unwrap();
        assert!(
            current,
            "contended committed locks must not stale the ticket"
        );
    }

    #[tokio::test]
    async fn unrelated_caps_publication_keeps_the_ticket() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let live = enrichment_session(&app).await;
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        republish(&app, |caps| {
            let unrelated = crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "test/unrelated".into(),
                    ..Default::default()
                },
                ..Default::default()
            };
            caps.chat_models
                .insert("test/unrelated".into(), Arc::new(unrelated));
        })
        .await;
        assert!(
            ticket.is_current(&app, &live),
            "an unrelated publication staled the ticket"
        );

        let model = live.thread.model.clone();
        republish(&app, |caps| {
            let mut record = (*caps.chat_models[&model]).clone();
            record.base.endpoint = "http://127.0.0.1:2/v1/chat/completions".into();
            caps.chat_models.insert(model.clone(), Arc::new(record));
        })
        .await;
        assert!(
            !ticket.is_current(&app, &live),
            "the turn's model changed its capabilities"
        );
    }

    #[tokio::test]
    async fn real_scope_policy_and_cancellation_changes_drop_the_ticket() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut live = enrichment_session(&app).await;

        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        let roots = app
            .gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone();
        let mut other = roots.clone();
        other.push(PathBuf::from("/instant-enrichment-other-root"));
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = other;
        app.gcx.client_state_refresh.workspace_changed(&app.gcx);
        assert!(!ticket.is_current(&app, &live), "workspace roots changed");
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = roots;
        app.gcx.client_state_refresh.workspace_changed(&app.gcx);
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        assert!(ticket.is_current(&app, &live));

        live.work_project_root = Some(PathBuf::from("/instant-enrichment-other-project"));
        assert!(
            !ticket.is_current(&app, &live),
            "the session source root changed"
        );
        live.work_project_root = None;
        assert!(ticket.is_current(&app, &live));

        commit_global_policy(&app, "blocked: [unclosed\n").await;
        assert!(
            !ticket.is_current(&app, &live),
            "a committed policy failure denies"
        );
        assert!(InstantEnrichmentTicket::capture(&app, &live).is_none());
        commit_global_policy(&app, "blocked: []\n").await;
        assert!(
            !ticket.is_current(&app, &live),
            "a denial committed between capture and use still holds"
        );
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        assert!(ticket.is_current(&app, &live));

        live.abort_flag.store(true, Ordering::SeqCst);
        assert!(!ticket.is_current(&app, &live), "the turn was cancelled");
    }

    #[tokio::test]
    async fn committed_workspace_and_policy_changes_drop_the_ticket() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let live = enrichment_session(&app).await;
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        // A folder added the way the workspace does it: the roots change and are published.
        let added = PathBuf::from("/instant-enrichment-added-root");
        app.gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .push(added);
        app.gcx.client_state_refresh.workspace_changed(&app.gcx);
        assert!(
            !ticket.is_current(&app, &live),
            "the workspace folders changed"
        );
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        app.gcx.tool_catalog_generations.advance_privacy();
        assert!(
            !ticket.is_current(&app, &live),
            "the privacy policy changed"
        );
    }

    async fn commit_global_policy(app: &AppState, yaml: &str) {
        tokio::fs::write(app.gcx.config_dir.join("privacy.yaml"), yaml)
            .await
            .unwrap();
        crate::privacy::reload_privacy(app.gcx.clone()).await.unwrap();
    }

    /// A thread contending for the committed policy's lock for `hold`: a writer holding it, or a
    /// reader holding it with a writer queued behind.
    fn contend_policy_lock(
        app: &AppState,
        queued: bool,
        hold: Duration,
    ) -> std::thread::JoinHandle<()> {
        let policy = app.gcx.privacy_policy_load.clone();
        let (held, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            if queued {
                let reader = policy.read().unwrap();
                std::thread::scope(|scope| {
                    scope.spawn(|| drop(policy.write().unwrap()));
                    // Where readers may overtake a queued writer, stop waiting for it to queue.
                    let queued_by = std::time::Instant::now() + Duration::from_secs(5);
                    while policy.try_read().is_ok() && std::time::Instant::now() < queued_by {
                        std::thread::yield_now();
                    }
                    held.send(()).unwrap();
                    std::thread::sleep(hold);
                    drop(reader);
                });
            } else {
                let _writer = policy.write().unwrap();
                held.send(()).unwrap();
                std::thread::sleep(hold);
            }
        });
        held_rx.recv().unwrap();
        holder
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_policy_error_drops_the_ticket_while_writers_contend() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let live = enrichment_session(&app).await;
        commit_global_policy(&app, "blocked: [first.txt]\n").await;
        let ticket = InstantEnrichmentTicket::capture(&app, &live)
            .expect("a loaded policy admits the ticket");
        commit_global_policy(&app, "blocked: [unclosed\n").await;
        assert!(
            app.gcx.privacy_policy_load.read().unwrap().error.is_some(),
            "the denial is committed"
        );
        let hold = Duration::from_millis(600);
        for queued in [false, true] {
            let holder = contend_policy_lock(&app, queued, hold);
            let started = std::time::Instant::now();
            let current = ticket.is_current(&app, &live);
            let recaptured = InstantEnrichmentTicket::capture(&app, &live).is_some();
            let elapsed = started.elapsed();
            tokio::task::spawn_blocking(move || holder.join().unwrap())
                .await
                .unwrap();
            let writer = if queued { "queued on" } else { "held" };
            assert!(
                !current,
                "a committed denial passed while a writer {writer} the lock"
            );
            assert!(
                !recaptured,
                "a ticket was captured over a committed denial while a writer {writer} the lock"
            );
            assert!(
                elapsed < hold / 2,
                "validation waited {elapsed:?} for the policy lock"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn policy_replacement_drops_the_ticket_before_its_generation_advances() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        commit_global_policy(&app, "blocked: [first.txt]\n").await;
        let live = Arc::new(std::sync::Mutex::new(enrichment_session(&app).await));
        let ticket = InstantEnrichmentTicket::capture(&app, &live.lock().unwrap())
            .expect("a loaded policy admits the ticket");
        let seen = Arc::new(std::sync::Mutex::new(None));
        let hook: Arc<dyn Fn() + Send + Sync> = {
            let (app, live, seen, ticket) =
                (app.clone(), live.clone(), seen.clone(), ticket.clone());
            Arc::new(move || {
                let current = ticket.is_current(&app, &live.lock().unwrap());
                *seen.lock().unwrap() = Some(current);
            })
        };
        tokio::fs::write(
            app.gcx.config_dir.join("privacy.yaml"),
            "blocked: [second.txt]\n",
        )
        .await
        .unwrap();
        crate::privacy::POLICY_COMMITTED
            .scope(hook, crate::privacy::reload_privacy(app.gcx.clone()))
            .await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            Some(false),
            "the replaced policy kept the ticket until its generation advanced"
        );
        assert!(!ticket.is_current(&app, &live.lock().unwrap()));
    }

    #[tokio::test]
    async fn dispatch_model_capability_change_drops_the_ticket() {
        for pinned in [false, true] {
            let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
            let mut live = enrichment_session(&app).await;
            let sibling = "test/sibling-dispatch";
            republish(&app, |caps| {
                let mut record = (*caps.chat_models[&live.thread.model]).clone();
                record.base.id = sibling.into();
                caps.chat_models.insert(sibling.into(), Arc::new(record));
            })
            .await;
            if pinned {
                let mut thread = live.thread.clone();
                thread.model = sibling.into();
                live.settings.get_mut().unwrap().turn_settings = Some(Arc::new(
                    crate::chat::handlers::instant_settings::PinnedOrdinary::capture(&thread),
                ));
            } else {
                live.active_command.model_override = Some(sibling.into());
            }
            let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
            republish(&app, |caps| {
                let mut record = (*caps.chat_models[sibling]).clone();
                record.base.endpoint = "http://127.0.0.1:3/v1/chat/completions".into();
                caps.chat_models.insert(sibling.into(), Arc::new(record));
            })
            .await;
            assert!(
                !ticket.is_current(&app, &live),
                "the dispatched model changed its capabilities (pinned: {pinned})"
            );
        }

        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut live = enrichment_session(&app).await;
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.active_command.model_override = Some(format!("{}-other", live.thread.model));
        assert!(
            !ticket.is_current(&app, &live),
            "the turn now dispatches with another model"
        );
    }

    #[tokio::test]
    async fn late_result_whose_lookup_deadline_passes_during_validation_is_refused() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut live = enrichment_session(&app).await;
        live.add_message(ChatMessage::new("assistant".into(), "answered".into()));
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        let lifetime = Duration::from_millis(100);
        let deadline = Instant::now() + lifetime;
        let slow: Arc<dyn Fn() + Send + Sync> = Arc::new(move || std::thread::sleep(2 * lifetime));
        let accepted = VALIDATION_HOOK
            .scope(slow, async {
                live.accept_instant_enrichment(
                    &app,
                    &ticket,
                    deadline,
                    InstantEnrichmentResult::Knowledge,
                )
            })
            .await;
        assert!(!accepted, "a result past its lookup deadline was accepted");
        assert!(live.instant_enrichment_results.is_empty());
        assert_ne!(
            live.messages.last().unwrap().content.content_text_only(),
            InstantEnrichmentResult::Knowledge.ui_summary()
        );
        let deadline = Instant::now() + LOOKUP_LIFETIME;
        assert!(live.accept_instant_enrichment(
            &app,
            &ticket,
            deadline,
            InstantEnrichmentResult::Knowledge
        ));
    }

    #[tokio::test]
    async fn finished_lookup_returns_its_permit_while_late_delivery_waits() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let lookups = app.gcx.enrichment_cache.lookups.clone();
        let mut live = enrichment_session(&app).await;
        let ticket = InstantEnrichmentTicket::capture(&app, &live).unwrap();
        live.add_message(ChatMessage::new("assistant".into(), "answered".into()));
        let session = Arc::new(Mutex::new(live));
        let expires = Instant::now() + LOOKUP_LIFETIME;
        let (finish, found) = oneshot::channel();
        let lookup = spawn_lookup(&lookups, expires, async move { found.await.ok() }).unwrap();
        let free = lookups.available_permits();
        let busy = session.lock().await;
        let delivered = deliver_late(app.clone(), &session, ticket, lookup, expires, |_| {
            Some(InstantEnrichmentResult::Knowledge)
        });
        finish.send("found").unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while lookups.available_permits() <= free {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a finished lookup kept its permit while delivery waited for the session");
        assert!(
            !delivered.is_finished(),
            "delivery is still waiting for the session"
        );
        drop(busy);
        delivered.await.unwrap();
        let live = session.lock().await;
        assert_eq!(
            live.messages.last().unwrap().content.content_text_only(),
            InstantEnrichmentResult::Knowledge.ui_summary()
        );
    }
}
