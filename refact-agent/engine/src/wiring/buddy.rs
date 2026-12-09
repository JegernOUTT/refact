//! The Buddy seam.
//!
//! Buddy (the companion service with its jobs, supervision, organization and trajectory memos,
//! their tools, HTTP routes and event-bus topics) lives in `refact-buddy`, a crate above this one.
//! Core reaches it only through what `refact_buddy::install()` sets up: the [`BuddyHooks`]
//! installed here, the [`BuddyEventSink`] port they build for every `AppState`, the routes added
//! through [`super::http`], and the [`BuddySlot`] every `GlobalContext` keeps for Buddy's own
//! state (its service, the event sink's chat attribution and its event-bus topic tasks).
//!
//! Outside the slot, `GlobalContext` and `AppState::buddy` keep three Buddy fields that core itself
//! reads. Their types live in `refact-buddy-core`, below core; nothing core keeps is typed by
//! `refact-buddy`:
//! - `buddy_events_tx`, a broadcast of `refact_buddy_core::events::BuddyEvent<DiagnosticContext>`
//!   that the sidebar's SSE stream and the daemon link subscribe to;
//! - `user_activity`, the `refact_buddy_core::user_activity::UserActivityRing` that core's file,
//!   task and activity-sink code record into;
//! - `operator_signal_projection`, the `refact_buddy_core::operator_events::OperatorSignalProjection`
//!   that deduplicates operator signals, with or without a Buddy service.
//!
//! Every binary installs Buddy before the engine starts and `run_engine` refuses to start
//! without it. Only test contexts run without it (core's own unit tests, engines whose fixtures
//! switched test mode on): there the engine behaves as if no Buddy service were running,
//! notifications go nowhere and lookups find no service, while anywhere else those answers panic
//! with [`BUDDY_NOT_INSTALLED`] (see [`super::uninstalled_fallback`]); the calls that cannot work
//! without Buddy fail with [`BUDDY_NOT_INSTALLED`].

use std::any::{Any, TypeId};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use refact_buddy_core::diagnostics::DiagnosticContext;
use refact_buddy_core::drafts::{DraftTarget, DraftValidationError};
use refact_buddy_core::operator_events::{OperatorSignal, OperatorSignalProjection};
use refact_buddy_core::operator_types::{EvidenceRef, ProjectIdentity};
use refact_buddy_core::organization::TaxonomyKind;
use refact_buddy_core::snapshot::BuddySnapshot;
use refact_buddy_core::types::{
    BuddyDraft, BuddyMutation, BuddyRuntimeEvent, BuddySuggestion, DraftKind,
};
use refact_buddy_core::workflows::WorkflowTerminal;
use refact_chat_api::{GoalBudget, GoalCriterion};
use refact_runtime_api::BuddyEventSink;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::chat::types::ThreadParams;
use crate::coordination::scope::WorkCaller;
use crate::event_bus_core::keyed::Projection;
use crate::global_context::{GlobalContext, SharedGlobalContext};
use crate::host::worker_projection::SupervisionRef;

/// What fails when an engine needs Buddy and runs without it.
pub const BUDDY_NOT_INSTALLED: &str = "Buddy is not installed in this engine; call \
    refact_buddy::install() before starting the engine";

/// Buddy's state in one `GlobalContext`. `refact-buddy` keeps its service, its event sink's chat
/// attribution and its event-bus topic tasks here; core never looks inside.
#[derive(Default)]
pub struct BuddySlot(OnceLock<Box<dyn Any + Send + Sync>>);

impl BuddySlot {
    /// The state of type `T`, made by `init` on first use. A slot holds one type for its whole
    /// life; asking it for another type is a wiring bug and panics.
    pub fn get_or_init<T: Any + Send + Sync>(&self, init: impl FnOnce() -> T) -> &T {
        self.0
            .get_or_init(|| Box::new(init()))
            .downcast_ref::<T>()
            .unwrap_or_else(|| {
                panic!(
                    "the Buddy slot holds another type than {}",
                    std::any::type_name::<T>()
                )
            })
    }
}

/// A user message a chat accepted, for Buddy's chat reactions (moved from
/// `buddy::chat_reactions`).
pub struct AcceptedUserMessage {
    pub chat_id: String,
    pub thread: ThreadParams,
    pub content: ChatContent,
}

/// A chat whose generation finished, for Buddy's chat reactions (moved from
/// `buddy::chat_reactions`).
pub struct ChatActivityCompletion {
    pub chat_id: String,
    pub thread: ThreadParams,
}

/// Snapshot of the session fields the goal verifier's source proof needs, taken under the session
/// lock by the caller and released before any awaiting (moved from `buddy::supervision_proof`).
pub struct SessionFacts {
    pub chat_id: String,
    pub goal_version: u32,
    pub goal_content: String,
    pub goal_criteria: Vec<GoalCriterion>,
}

/// An opaque source capture Buddy takes before a verifier stream and binds after it.
pub type SourceCapture = Box<dyn Any + Send>;

/// The report a Buddy-wrapped workflow publishes for its result (moved from `buddy::workflows`).
#[derive(Clone, Debug)]
pub struct WorkflowReport {
    pub title: String,
    pub body: String,
    pub terminal: WorkflowTerminal,
    pub evidence: Vec<EvidenceRef>,
}

/// What a reported workflow observed (moved from `buddy::workflows`).
#[derive(Clone, Debug)]
pub struct WorkflowReportScope {
    pub observed_scope: String,
    pub input_fingerprint: String,
}

/// How a Buddy-wrapped workflow ended.
pub struct WorkflowEnd {
    /// The workflow's error, if it failed.
    pub error: Option<String>,
    /// The summary of its output, or its error.
    pub summary: String,
    /// The report its caller built for the result, if any.
    pub report: Option<WorkflowReport>,
}

/// One workflow run Buddy has begun to record.
#[async_trait]
pub trait WorkflowRun: Send {
    /// Whether the run publishes a report of its result: Buddy records an outcome for it and the
    /// workflow is not housekeeping. [`finish_workflow`] calls the caller's report callback only
    /// then, as `buddy_wrap_workflow_report` did before Buddy moved out of core.
    fn publishes_report(&self) -> bool;

    /// Records how the run ended. An error replaces the workflow's result: the outcome could not
    /// be persisted although the workflow may have done its work.
    async fn finish(self: Box<Self>, end: WorkflowEnd) -> Result<(), String>;
}

/// What a `workspace_organization` topic key asks the organization service for.
pub enum OrganizationQuery {
    Taxonomy {
        kind: TaxonomyKind,
        limit: usize,
        cursor: Option<String>,
    },
    Items,
}

/// What Buddy provides to core.
#[async_trait]
pub trait BuddyHooks: Send + Sync + 'static {
    /// Buddy's event sink for an `AppState` of `gcx`.
    fn event_sink(&self, gcx: SharedGlobalContext) -> Arc<dyn BuddyEventSink>;

    /// Buddy's background task of a running engine.
    async fn background_task(&self, app: AppState);

    /// The trajectory-memos background task.
    async fn trajectory_memos_task(&self, gcx: SharedGlobalContext);

    /// Starts the producers of Buddy's event-bus topics.
    fn start_event_bus(&self, gcx: &Arc<GlobalContext>);

    /// The project root of the running Buddy service, if one runs.
    async fn service_project_root(&self, gcx: &GlobalContext) -> Option<PathBuf>;

    /// The draft `id` of the running Buddy service: `None` when no service runs, `Some(None)` when
    /// it has no such draft.
    async fn draft(&self, gcx: &GlobalContext, id: &str) -> Option<Option<BuddyDraft>>;

    /// Validates the draft `id` for `kind` and `target` and removes it from the running service;
    /// `None` when no service runs.
    async fn consume_draft(
        &self,
        gcx: &GlobalContext,
        id: &str,
        kind: DraftKind,
        target: DraftTarget<'_>,
    ) -> Option<Result<BuddyDraft, DraftValidationError>>;

    /// Lets Buddy react to a user message a chat accepted.
    async fn chat_reaction(&self, app: AppState, accepted: AcceptedUserMessage);

    /// Lets Buddy react to a chat whose generation finished.
    async fn chat_activity_reaction(&self, app: AppState, activity: ChatActivityCompletion);

    /// The context a companion chat sends to its model instead of `history`.
    async fn companion_context(
        &self,
        gcx: SharedGlobalContext,
        chat_id: &str,
        thread: &ThreadParams,
        history: Vec<ChatMessage>,
        model_id: &str,
        delivery_reconciliation: bool,
    ) -> Result<Vec<ChatMessage>, String>;

    /// Begins recording workflow `workflow_id`; fails when its start cannot be recorded, and then
    /// the workflow must not run.
    async fn begin_workflow(
        &self,
        app: AppState,
        workflow_id: &str,
        icon: &str,
        xp: u64,
        scope: Option<WorkflowReportScope>,
    ) -> Result<Box<dyn WorkflowRun>, String>;

    /// Observes a supervised worker's isolated source right before its goal verifier streams;
    /// `None` when the chat has no live engineering scope.
    async fn capture_source(
        &self,
        cache_dir: PathBuf,
        facts: &SessionFacts,
    ) -> Result<Option<SourceCapture>, String>;

    /// Binds a capture to the verifier reply once the stream ended.
    async fn bind_source(&self, capture: SourceCapture, verifier_reply: &str)
        -> Result<(), String>;

    /// Drops the pending source proof bound to this verifier reply.
    fn discard_pending_proof(&self, chat_id: &str, verifier_reply: &str);

    /// Authorizes the pending source proof of a goal the verifier finalized as met; returns
    /// whether a proof was authorized.
    fn finalize_met_proof(
        &self,
        chat_id: &str,
        goal_version: u32,
        goal_content: &str,
        goal_criteria: &[GoalCriterion],
        verifier_reply: &str,
        attempt_at_ms: u64,
    ) -> bool;

    /// The goal budget a supervision mandate retained for `chat_id` in the project at `root`.
    fn retained_supervision_budget(
        &self,
        root: &Path,
        identity: &ProjectIdentity,
        chat_id: &str,
    ) -> Result<Option<GoalBudget>, String>;

    /// The supervision references a worker reports to its daemon.
    async fn supervision_daemon_projection(
        &self,
        app: &AppState,
    ) -> Result<Vec<SupervisionRef>, String>;

    /// The organization service's answer for a `workspace_organization` topic key.
    async fn organization_projection(
        &self,
        app: &AppState,
        caller: &WorkCaller,
        query: OrganizationQuery,
    ) -> Projection;
}

/// The installed hooks and the type that implements them.
static HOOKS: OnceLock<(TypeId, &'static dyn BuddyHooks)> = OnceLock::new();

/// Installs Buddy. Installing hooks of the same type again does nothing; hooks of a different
/// type are a wiring bug and panic.
pub fn install<H: BuddyHooks>(hooks: &'static H) {
    let hooks: &'static dyn BuddyHooks = hooks;
    let (installed, _) = *HOOKS.get_or_init(|| (TypeId::of::<H>(), hooks));
    assert!(
        installed == TypeId::of::<H>(),
        "a different Buddy is already installed; refusing {}",
        std::any::type_name::<H>()
    );
}

/// The installed Buddy hooks, if any.
pub fn hooks() -> Option<&'static dyn BuddyHooks> {
    HOOKS.get().map(|(_, hooks)| *hooks)
}

/// Fails unless Buddy is installed.
pub fn require_installed() -> Result<(), String> {
    match hooks() {
        Some(_) => Ok(()),
        None => Err(
            "refusing to start: Buddy is not installed; call refact_buddy::install() before \
            starting the engine"
                .into(),
        ),
    }
}

/// Buddy's event sink for an `AppState` of `gcx`; without Buddy, a sink for an engine in which no
/// Buddy service runs.
pub fn event_sink(gcx: SharedGlobalContext) -> Arc<dyn BuddyEventSink> {
    match hooks() {
        Some(hooks) => hooks.event_sink(gcx),
        None => Arc::new(NoBuddy {
            operator_signal_projection: gcx.operator_signal_projection.clone(),
            gcx,
        }),
    }
}

/// Runs Buddy's background task; returns at once without Buddy.
pub async fn background_task(app: AppState) {
    match hooks() {
        Some(hooks) => hooks.background_task(app).await,
        None => super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED),
    }
}

/// Runs the trajectory-memos background task; returns at once without Buddy.
pub async fn trajectory_memos_task(gcx: SharedGlobalContext) {
    match hooks() {
        Some(hooks) => hooks.trajectory_memos_task(gcx).await,
        None => super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED),
    }
}

/// Starts Buddy's event-bus topics, if Buddy is installed.
pub fn start_event_bus(gcx: &Arc<GlobalContext>) {
    match hooks() {
        Some(hooks) => hooks.start_event_bus(gcx),
        None => super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED),
    }
}

/// The project root of the running Buddy service; `None` when none runs.
pub async fn service_project_root(gcx: &GlobalContext) -> Option<PathBuf> {
    match hooks() {
        Some(hooks) => hooks.service_project_root(gcx).await,
        None => {
            super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED);
            None
        }
    }
}

/// See [`BuddyHooks::draft`]; `None` without Buddy, as no service runs.
pub async fn draft(gcx: &GlobalContext, id: &str) -> Option<Option<BuddyDraft>> {
    match hooks() {
        Some(hooks) => hooks.draft(gcx, id).await,
        None => {
            super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED);
            None
        }
    }
}

/// The draft `id` of the running Buddy service validated for `kind` and `target`, like
/// `DraftStore::get_validated`; `None` when no service runs.
pub async fn validated_draft(
    gcx: &GlobalContext,
    id: &str,
    kind: DraftKind,
    target: DraftTarget<'_>,
) -> Option<Result<BuddyDraft, DraftValidationError>> {
    let draft = draft(gcx, id).await?;
    Some(
        draft
            .ok_or(DraftValidationError::NotFound)
            .and_then(|draft| {
                refact_buddy_core::drafts::validate_draft(&draft, kind, target)?;
                Ok(draft)
            }),
    )
}

/// See [`BuddyHooks::consume_draft`]; `None` without Buddy, as no service runs.
pub async fn consume_draft(
    gcx: &GlobalContext,
    id: &str,
    kind: DraftKind,
    target: DraftTarget<'_>,
) -> Option<Result<BuddyDraft, DraftValidationError>> {
    match hooks() {
        Some(hooks) => hooks.consume_draft(gcx, id, kind, target).await,
        None => {
            super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED);
            None
        }
    }
}

/// Lets Buddy react to an accepted user message, if Buddy is installed.
pub async fn chat_reaction(app: AppState, accepted: AcceptedUserMessage) {
    match hooks() {
        Some(hooks) => hooks.chat_reaction(app, accepted).await,
        None => super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED),
    }
}

/// Lets Buddy react to a finished generation, if Buddy is installed.
pub async fn chat_activity_reaction(app: AppState, activity: ChatActivityCompletion) {
    match hooks() {
        Some(hooks) => hooks.chat_activity_reaction(app, activity).await,
        None => super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED),
    }
}

/// See [`BuddyHooks::companion_context`]; fails with [`BUDDY_NOT_INSTALLED`] without Buddy.
pub async fn companion_context(
    gcx: SharedGlobalContext,
    chat_id: &str,
    thread: &ThreadParams,
    history: Vec<ChatMessage>,
    model_id: &str,
    delivery_reconciliation: bool,
) -> Result<Vec<ChatMessage>, String> {
    let hooks = hooks().ok_or(BUDDY_NOT_INSTALLED)?;
    hooks
        .companion_context(
            gcx,
            chat_id,
            thread,
            history,
            model_id,
            delivery_reconciliation,
        )
        .await
}

/// Runs `workflow_fn` as a Buddy workflow: Buddy records its start, its outcome and the activity
/// it shows (moved from `buddy::workflows::buddy_wrap_workflow`). Without Buddy the workflow just
/// runs.
pub async fn wrap_workflow<T, F, Fut>(
    app: AppState,
    workflow_id: &str,
    icon: &str,
    xp: u64,
    summary_fn: impl Fn(&T) -> String,
    workflow_fn: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    wrap(
        app,
        workflow_id,
        icon,
        xp,
        summary_fn,
        None,
        |_| None,
        workflow_fn,
    )
    .await
}

/// [`wrap_workflow`] for a workflow that publishes `report_fn`'s report of its result (moved from
/// `buddy::workflows::buddy_wrap_workflow_report`).
pub async fn wrap_workflow_report<T, F, Fut>(
    app: AppState,
    workflow_id: &str,
    icon: &str,
    xp: u64,
    summary_fn: impl Fn(&T) -> String,
    scope: WorkflowReportScope,
    report_fn: impl FnOnce(&Result<T, String>) -> WorkflowReport,
    workflow_fn: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    wrap(
        app,
        workflow_id,
        icon,
        xp,
        summary_fn,
        Some(scope),
        |result| Some(report_fn(result)),
        workflow_fn,
    )
    .await
}

async fn wrap<T, F, Fut>(
    app: AppState,
    workflow_id: &str,
    icon: &str,
    xp: u64,
    summary_fn: impl Fn(&T) -> String,
    scope: Option<WorkflowReportScope>,
    report_fn: impl FnOnce(&Result<T, String>) -> Option<WorkflowReport>,
    workflow_fn: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let Some(hooks) = hooks() else {
        super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED);
        if !refact_buddy_core::workflows::validate_workflow_id(workflow_id) {
            return Err(format!("invalid workflow_id: {workflow_id}"));
        }
        return workflow_fn().await;
    };
    let run = hooks
        .begin_workflow(app, workflow_id, icon, xp, scope)
        .await?;
    finish_workflow(run, summary_fn, report_fn, workflow_fn).await
}

/// Runs `workflow_fn` inside a run Buddy has begun and reports how it ended.
pub async fn finish_workflow<T, F, Fut>(
    run: Box<dyn WorkflowRun>,
    summary_fn: impl Fn(&T) -> String,
    report_fn: impl FnOnce(&Result<T, String>) -> Option<WorkflowReport>,
    workflow_fn: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let result = workflow_fn().await;
    let summary = match &result {
        Ok(output) => summary_fn(output),
        Err(error) => error.clone(),
    };
    // A run without a recorded outcome, or a housekeeping one, publishes no report, so its report
    // callback never runs.
    let report = if run.publishes_report() {
        report_fn(&result)
    } else {
        None
    };
    run.finish(WorkflowEnd {
        error: result.as_ref().err().cloned(),
        summary,
        report,
    })
    .await?;
    result
}

/// See [`BuddyHooks::capture_source`]; without Buddy no engineering scope exists.
pub async fn capture_source(
    cache_dir: PathBuf,
    facts: &SessionFacts,
) -> Result<Option<SourceCapture>, String> {
    match hooks() {
        Some(hooks) => hooks.capture_source(cache_dir, facts).await,
        None => {
            super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED);
            Ok(None)
        }
    }
}

/// See [`BuddyHooks::bind_source`].
pub async fn bind_source(capture: SourceCapture, verifier_reply: &str) -> Result<(), String> {
    let hooks = hooks().ok_or(BUDDY_NOT_INSTALLED)?;
    hooks.bind_source(capture, verifier_reply).await
}

/// See [`BuddyHooks::discard_pending_proof`].
pub fn discard_pending_proof(chat_id: &str, verifier_reply: &str) {
    match hooks() {
        Some(hooks) => hooks.discard_pending_proof(chat_id, verifier_reply),
        None => super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED),
    }
}

/// See [`BuddyHooks::finalize_met_proof`]; without Buddy no proof is pending.
pub fn finalize_met_proof(
    chat_id: &str,
    goal_version: u32,
    goal_content: &str,
    goal_criteria: &[GoalCriterion],
    verifier_reply: &str,
    attempt_at_ms: u64,
) -> bool {
    match hooks() {
        Some(hooks) => hooks.finalize_met_proof(
            chat_id,
            goal_version,
            goal_content,
            goal_criteria,
            verifier_reply,
            attempt_at_ms,
        ),
        None => {
            super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED);
            false
        }
    }
}

/// See [`BuddyHooks::retained_supervision_budget`]; fails with [`BUDDY_NOT_INSTALLED`] without
/// Buddy.
pub fn retained_supervision_budget(
    root: &Path,
    identity: &ProjectIdentity,
    chat_id: &str,
) -> Result<Option<GoalBudget>, String> {
    let hooks = hooks().ok_or(BUDDY_NOT_INSTALLED)?;
    hooks.retained_supervision_budget(root, identity, chat_id)
}

/// See [`BuddyHooks::supervision_daemon_projection`]; fails with [`BUDDY_NOT_INSTALLED`] without
/// Buddy.
pub async fn supervision_daemon_projection(app: &AppState) -> Result<Vec<SupervisionRef>, String> {
    let hooks = hooks().ok_or(BUDDY_NOT_INSTALLED)?;
    hooks.supervision_daemon_projection(app).await
}

/// See [`BuddyHooks::organization_projection`]; unavailable without Buddy.
pub async fn organization_projection(
    app: &AppState,
    caller: &WorkCaller,
    query: OrganizationQuery,
) -> Projection {
    match hooks() {
        Some(hooks) => hooks.organization_projection(app, caller, query).await,
        None => {
            super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED);
            Projection::Unavailable
        }
    }
}

/// The event sink of an engine without Buddy: no Buddy service runs, so events go nowhere and
/// there is nothing to snapshot. Every answer is guarded by [`super::uninstalled_fallback`]: only
/// test contexts may run without Buddy.
struct NoBuddy {
    gcx: SharedGlobalContext,
    operator_signal_projection: Arc<AMutex<OperatorSignalProjection>>,
}

fn no_buddy() {
    super::uninstalled_fallback("buddy", BUDDY_NOT_INSTALLED);
}

#[async_trait]
impl BuddyEventSink for NoBuddy {
    async fn enqueue_event(&self, _event: BuddyRuntimeEvent) {
        no_buddy();
    }

    async fn enqueue_event_unattributed(&self, _event: BuddyRuntimeEvent) {
        no_buddy();
    }

    /// The projection still records the signal; no service is there to correlate it.
    async fn enqueue_operator_signal(&self, signal: OperatorSignal) -> Result<(), String> {
        no_buddy();
        let accepted = self
            .operator_signal_projection
            .lock()
            .await
            .accept(signal)?;
        if !accepted {
            return Ok(());
        }
        Err("buddy service is unavailable for operator signal correlation".to_string())
    }

    async fn complete_event(&self, _dedupe_key: &str, _status: &str) {
        no_buddy();
    }

    async fn snapshot(&self) -> Option<BuddySnapshot> {
        no_buddy();
        None
    }

    fn snapshot_nowait(&self) -> Option<BuddySnapshot> {
        no_buddy();
        None
    }

    async fn apply_chat_completion(&self, _event: BuddyRuntimeEvent, _xp: u64, _mood: String) {
        no_buddy();
    }

    async fn apply_mutation(&self, _mutation: BuddyMutation) {
        no_buddy();
    }

    async fn add_diagnostic(&self, _diagnostic: DiagnosticContext) {
        no_buddy();
    }

    async fn report_error(
        &self,
        _error_type: &str,
        _error_msg: &str,
        _source: Option<&str>,
        _chat_id: Option<&str>,
    ) {
        no_buddy();
    }

    async fn mark_chat_error(&self, _event: BuddyRuntimeEvent) {
        no_buddy();
    }

    async fn maybe_add_suggestion(&self, _suggestion: BuddySuggestion) {
        no_buddy();
    }

    /// No Buddy builds a pulse; the workspace's committed pulse becomes "none".
    async fn build_pulse_message(&self) -> Option<ChatMessage> {
        no_buddy();
        let key = self.gcx.preamble_cache.pulse_key(&self.gcx);
        self.gcx.preamble_cache.commit_pulse(key, None);
        None
    }

    async fn render_runtime_event_fast(
        &self,
        _workflow_id: &str,
        _workflow_summary: &str,
        _status: &str,
    ) -> Option<(String, Option<String>)> {
        no_buddy();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Core's tests never install Buddy: it lives in a crate above this one.

    #[test]
    fn startup_check_names_the_missing_install() {
        let error = require_installed().unwrap_err();
        assert!(error.contains("refact_buddy::install()"), "{error}");
        assert!(hooks().is_none());
        assert!(crate::wiring::require_installed()
            .unwrap_err()
            .contains("refact_buddy::install()"));
    }

    #[test]
    fn a_slot_keeps_the_first_state_and_refuses_another_type() {
        let slot = BuddySlot::default();
        assert_eq!(*slot.get_or_init(|| 7u32), 7);
        assert_eq!(*slot.get_or_init(|| 8u32), 7);
        let other = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            slot.get_or_init(|| "text");
        }));
        assert!(other.is_err());
    }

    #[tokio::test]
    async fn without_buddy_no_service_runs_and_workflows_just_run() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        assert_eq!(service_project_root(&gcx).await, None);
        assert!(app.buddy_event_sink.snapshot().await.is_none());
        assert!(draft(&gcx, "draft").await.is_none());
        assert!(
            validated_draft(&gcx, "draft", DraftKind::Skill, DraftTarget::Any)
                .await
                .is_none()
        );
        assert!(
            consume_draft(&gcx, "draft", DraftKind::Skill, DraftTarget::Any)
                .await
                .is_none()
        );
        assert_eq!(
            companion_context(
                gcx.clone(),
                "chat",
                &ThreadParams::default(),
                vec![],
                "m",
                false
            )
            .await
            .unwrap_err(),
            BUDDY_NOT_INSTALLED
        );
        let ran = wrap_workflow(
            app.clone(),
            "commit_message",
            "x",
            0,
            |v: &u32| v.to_string(),
            || async { Ok::<u32, String>(5) },
        )
        .await;
        assert_eq!(ran, Ok(5));
        let refused = wrap_workflow(
            app,
            "bad id",
            "x",
            0,
            |v: &u32| v.to_string(),
            || async { Ok::<u32, String>(5) },
        )
        .await;
        assert_eq!(refused, Err("invalid workflow_id: bad id".to_string()));
    }

    /// A run that records the end it was given.
    struct RecordingRun {
        publishes_report: bool,
        ended: Arc<std::sync::Mutex<Option<(String, Option<String>)>>>,
    }

    #[async_trait]
    impl WorkflowRun for RecordingRun {
        fn publishes_report(&self) -> bool {
            self.publishes_report
        }

        async fn finish(self: Box<Self>, end: WorkflowEnd) -> Result<(), String> {
            *self.ended.lock().unwrap() =
                Some((end.summary, end.report.map(|report| report.title)));
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_report_callback_runs_only_for_a_run_that_publishes_a_report() {
        for publishes_report in [false, true] {
            let ended = Arc::new(std::sync::Mutex::new(None));
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let result = finish_workflow(
                Box::new(RecordingRun {
                    publishes_report,
                    ended: ended.clone(),
                }),
                |v: &u32| v.to_string(),
                |result: &Result<u32, String>| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some(WorkflowReport {
                        title: format!("report of {result:?}"),
                        body: String::new(),
                        terminal: WorkflowTerminal::Completed,
                        evidence: vec![],
                    })
                },
                || async { Ok::<u32, String>(5) },
            )
            .await;
            assert_eq!(result, Ok(5));
            assert_eq!(calls.into_inner(), usize::from(publishes_report));
            let (summary, report) = ended.lock().unwrap().take().unwrap();
            assert_eq!(summary, "5");
            assert_eq!(
                report,
                publishes_report.then(|| "report of Ok(5)".to_string())
            );
        }
    }
}
