//! What this crate provides to core: the hooks core calls through `refact_lsp::wiring::features`
//! and the routes it adds to the v1 router through `refact_lsp::wiring::http`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::routing::{get, post};
use axum::Router;
use refact_runtime_api::event_bus::{ErrorCode, Topic, TopicKey};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;
use tokio::task::JoinHandle;

use crate::agents::spawn_request::SpawnRequest;
use crate::agents::types::BackgroundAgent;
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ChatToolCall};
use crate::chat::types::ChatSession;
use crate::global_context::GlobalContext;
use crate::tool_jobs::JobReceipt;
use crate::worktrees::types::WorktreeMeta;

pub(crate) struct Features;

#[async_trait::async_trait]
impl refact_lsp::wiring::features::FeatureHooks for Features {
    async fn prepare_review_readiness(
        &self,
        app: &AppState,
        chat_id: &str,
        turn_nonce: &str,
    ) -> Result<Option<JobReceipt>, String> {
        crate::review::readiness::prepare_readiness(app, chat_id, turn_nonce).await
    }

    async fn wait_for_review_readiness(
        &self,
        app: &AppState,
        chat_id: &str,
        receipt: &JobReceipt,
        turn_nonce: &str,
    ) -> Result<(), String> {
        crate::review::readiness::wait_for_readiness(app, chat_id, receipt, turn_nonce).await
    }

    async fn shutdown_review_readiness(&self, gcx: Arc<GlobalContext>) -> Result<(), String> {
        crate::review::readiness::registry(&gcx).shutdown().await
    }

    async fn verify_review_child_binding(
        &self,
        app: &AppState,
        chat_id: &str,
    ) -> Result<(), String> {
        crate::review::runs::verify_child_binding(app, chat_id).await
    }

    async fn review_has_candidate(&self, root: PathBuf, chat_id: &str) -> Result<bool, String> {
        Ok(
            crate::review::service::get_for_chat(root, chat_id.to_owned())
                .await
                .map_err(|error| error.to_string())?
                .is_some_and(|review| review.current_candidate_id.is_some()),
        )
    }

    async fn review_context_for_chat(
        &self,
        app: &AppState,
        chat_id: &str,
    ) -> Result<Option<ChatMessage>, String> {
        crate::review::chat_bridge::context_for_chat(app, chat_id).await
    }

    async fn is_pinned_review_launch(
        &self,
        app: &AppState,
        root: &Path,
        owner: &str,
        worktree: Option<&WorktreeMeta>,
    ) -> Result<bool, String> {
        crate::review::runs::is_pinned_launch(app, root, owner, worktree).await
    }

    async fn record_accepted_review_launch(
        &self,
        app: &AppState,
        req: &SpawnRequest,
        record: &BackgroundAgent,
    ) -> Result<(), String> {
        crate::review::runs::record_accepted_launch(app, req, record).await
    }

    fn app_binding_workspace_changed(&self, chat_id: &str) {
        crate::event_bus::apps_topics::binding_workspace_changed(chat_id);
    }

    async fn shutdown_apps(&self, gcx: Arc<GlobalContext>) {
        crate::apps::runtimes(&gcx).shutdown().await;
        crate::scheduler::automation_runtime::settle_owner_starts(&gcx).await;
    }

    fn accept_automation_approval(
        &self,
        session: &mut ChatSession,
        id: &str,
    ) -> Result<(), String> {
        crate::scheduler::automation_approval::accept_automation_approval(session, id)
    }

    async fn inspect_automation_approval(
        &self,
        ccx: &Arc<AMutex<AtCommandsContext>>,
        call: &ChatToolCall,
        args: &HashMap<String, Value>,
    ) -> Result<bool, String> {
        crate::scheduler::automation_approval::inspect_automation_approval(ccx, call, args).await
    }

    async fn is_shell_schedule(
        &self,
        ccx: &Arc<AMutex<AtCommandsContext>>,
        args: &serde_json::Map<String, Value>,
    ) -> Result<bool, String> {
        crate::tools::tool_schedule::is_shell_schedule(ccx, args).await
    }

    async fn set_schedule_enabled(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        id: &str,
        enabled: bool,
    ) -> Result<Value, String> {
        crate::tools::tool_cron_update::set_schedule_enabled(ccx, id, enabled).await
    }

    async fn spawn_scheduler(&self, gcx: Arc<GlobalContext>) -> Vec<JoinHandle<()>> {
        crate::scheduler::runner::spawn_from_active_project(gcx).await
    }

    fn spawn_session_scheduler(&self, gcx: Arc<GlobalContext>) -> JoinHandle<()> {
        crate::scheduler::runner::spawn(crate::scheduler::runner::session_cron_store(), gcx)
    }

    fn validate_topic(&self, key: &TopicKey) -> Result<(), ErrorCode> {
        match key.topic {
            Topic::AppsCatalog | Topic::AppsViews => crate::event_bus::apps_topics::validate(key),
            Topic::ReviewStatus | Topic::ReviewDeliveries => {
                crate::event_bus::review_topics::validate(key)
            }
            Topic::SchedulerAutomation | Topic::SchedulerCron => {
                crate::event_bus::scheduler_topics::validate(key)
            }
            _ => Err(ErrorCode::UnsupportedTopic),
        }
    }

    fn start_topics(&self, gcx: &Arc<GlobalContext>) {
        crate::event_bus::apps_topics::start(gcx);
        crate::event_bus::review_topics::start(gcx);
        crate::event_bus::scheduler_topics::start(gcx);
    }
}

/// The v1 routes of review, apps and the scheduler (moved out of `make_v1_router`).
pub(crate) fn routes(router: Router<AppState>, _app: &AppState) -> Router<AppState> {
    use crate::http::routers::v1::{apps, automation_credentials, hooks, scheduler};
    router
        .merge(crate::review::http::router())
        .merge(scheduler::routes())
        .nest("/scheduler/credentials", automation_credentials::router())
        .route("/hooks/fire", post(hooks::handle_v1_hooks_fire))
        .route("/apps/:app_id/document", get(apps::document))
        .route("/apps/:app_id/published", get(apps::published))
        .route(
            "/apps/commands",
            post(apps::commands).layer(axum::extract::DefaultBodyLimit::disable()),
        )
}
