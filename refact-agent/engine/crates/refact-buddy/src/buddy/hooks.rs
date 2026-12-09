//! Buddy's side of the core seam (`crate::wiring::buddy`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use refact_buddy_core::drafts::{DraftTarget, DraftValidationError};
use refact_buddy_core::operator_types::ProjectIdentity;
use refact_buddy_core::types::{BuddyDraft, DraftKind};
use refact_chat_api::{GoalBudget, GoalCriterion};
use refact_runtime_api::BuddyEventSink;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::types::ThreadParams;
use crate::coordination::scope::WorkCaller;
use crate::event_bus_core::keyed::Projection;
use crate::global_context::{GlobalContext, SharedGlobalContext};
use crate::host::worker_projection::SupervisionRef;
use crate::wiring::buddy::{
    AcceptedUserMessage, BuddyHooks, ChatActivityCompletion, OrganizationQuery, SessionFacts,
    SourceCapture, WorkflowReportScope, WorkflowRun,
};

use super::slot::BuddySlotExt;

/// What `install()` registers with core.
pub(crate) struct Hooks;

#[async_trait]
impl BuddyHooks for Hooks {
    fn event_sink(&self, gcx: SharedGlobalContext) -> Arc<dyn BuddyEventSink> {
        Arc::new(super::event_sink::AppBuddyEventSink::new(gcx))
    }

    async fn background_task(&self, app: AppState) {
        super::actor::buddy_background_task(app).await
    }

    async fn trajectory_memos_task(&self, gcx: SharedGlobalContext) {
        crate::trajectory_memos::trajectory_memos_background_task(gcx).await
    }

    fn start_event_bus(&self, gcx: &Arc<GlobalContext>) {
        crate::event_bus::buddy::start(gcx)
    }

    async fn service_project_root(&self, gcx: &GlobalContext) -> Option<PathBuf> {
        let service = gcx.buddy.service().lock().await;
        service.as_ref().map(|service| service.project_root.clone())
    }

    async fn draft(&self, gcx: &GlobalContext, id: &str) -> Option<Option<BuddyDraft>> {
        let service = gcx.buddy.service().lock().await;
        let service = service.as_ref()?;
        Some(service.draft_store.get(id).cloned())
    }

    async fn consume_draft(
        &self,
        gcx: &GlobalContext,
        id: &str,
        kind: DraftKind,
        target: DraftTarget<'_>,
    ) -> Option<Result<BuddyDraft, DraftValidationError>> {
        let mut service = gcx.buddy.service().lock().await;
        let service = service.as_mut()?;
        Some(service.consume_validated_draft(id, kind, target))
    }

    async fn chat_reaction(&self, app: AppState, accepted: AcceptedUserMessage) {
        super::chat_reactions::maybe_enqueue_chat_reaction(app, accepted).await
    }

    async fn chat_activity_reaction(&self, app: AppState, activity: ChatActivityCompletion) {
        super::chat_reactions::maybe_enqueue_chat_activity_reaction(app, activity).await
    }

    async fn companion_context(
        &self,
        gcx: SharedGlobalContext,
        chat_id: &str,
        thread: &ThreadParams,
        history: Vec<ChatMessage>,
        model_id: &str,
        delivery_reconciliation: bool,
    ) -> Result<Vec<ChatMessage>, String> {
        super::companion::prepare_context(
            gcx,
            chat_id,
            thread,
            history,
            model_id,
            delivery_reconciliation,
        )
        .await
    }

    async fn begin_workflow(
        &self,
        app: AppState,
        workflow_id: &str,
        icon: &str,
        xp: u64,
        scope: Option<WorkflowReportScope>,
    ) -> Result<Box<dyn WorkflowRun>, String> {
        super::workflows::begin_workflow(app, workflow_id, icon, xp, scope).await
    }

    async fn capture_source(
        &self,
        cache_dir: PathBuf,
        facts: &SessionFacts,
    ) -> Result<Option<SourceCapture>, String> {
        let capture = super::supervision_proof::capture_before_stream(cache_dir, facts).await?;
        Ok(capture.map(|capture| Box::new(capture) as SourceCapture))
    }

    async fn bind_source(
        &self,
        capture: SourceCapture,
        verifier_reply: &str,
    ) -> Result<(), String> {
        let capture = capture
            .downcast::<super::supervision_proof::PendingCapture>()
            .map_err(|_| "the source capture was not taken by Buddy".to_string())?;
        super::supervision_proof::bind_after_stream(*capture, verifier_reply).await
    }

    fn discard_pending_proof(&self, chat_id: &str, verifier_reply: &str) {
        super::supervision_proof::discard_pending(chat_id, verifier_reply)
    }

    fn finalize_met_proof(
        &self,
        chat_id: &str,
        goal_version: u32,
        goal_content: &str,
        goal_criteria: &[GoalCriterion],
        verifier_reply: &str,
        attempt_at_ms: u64,
    ) -> bool {
        super::supervision_proof::finalize_met(
            chat_id,
            goal_version,
            goal_content,
            goal_criteria,
            verifier_reply,
            attempt_at_ms,
        )
    }

    fn retained_supervision_budget(
        &self,
        root: &Path,
        identity: &ProjectIdentity,
        chat_id: &str,
    ) -> Result<Option<GoalBudget>, String> {
        super::operator_store::OperatorStore::retained_supervision_budget(root, identity, chat_id)
            .map_err(|error| error.to_string())
    }

    async fn supervision_daemon_projection(
        &self,
        app: &AppState,
    ) -> Result<Vec<SupervisionRef>, String> {
        super::supervision::daemon_projection(app).await
    }

    async fn organization_projection(
        &self,
        app: &AppState,
        caller: &WorkCaller,
        query: OrganizationQuery,
    ) -> Projection {
        use crate::organization::service as organization;
        let projection = match query {
            OrganizationQuery::Taxonomy {
                kind,
                limit,
                cursor,
            } => organization::taxonomy(app, caller, kind, limit, cursor.as_deref())
                .await
                .map(|page| Projection::of(&page)),
            OrganizationQuery::Items => organization::project_items(app, caller)
                .await
                .map(|page| Projection::of(&page)),
        };
        projection.unwrap_or_else(organization_status)
    }
}

/// The projection of an organization service error (moved from `event_bus::work_topics`).
fn organization_status(error: crate::organization::types::Error) -> Projection {
    match error.code {
        "scope_denied" => Projection::Revoked,
        _ => Projection::Unavailable,
    }
}
