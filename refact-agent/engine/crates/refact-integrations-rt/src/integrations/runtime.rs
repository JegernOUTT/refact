//! The integrations runtime that core reaches through `crate::wiring::integrations`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::request::Parts;
use headless_chrome::Tab;
use refact_browser::BrowserRuntime;
use refact_buddy_core::operator_types::ActionSpec;
use refact_buddy_core::resources::integrations::McpDraft;
use refact_buddy_core::resources::{
    RecoveryDescriptor, RecoveryMaterialStore, ResourceApplyReceipt, ResourceApplyState,
    ResourceError,
};
use refact_lsp::refact_exec::ExecLentEnv;
use refact_runtime_api::event_bus::{ErrorCode, TopicKey};
use refact_runtime_api::ChatMcpRef;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;
use tokio::task::JoinHandle;

use crate::app_state::AppState;
use crate::call_validation::{ChatMessage, ChatMeta};
use crate::chat::types::BrowserSnapshot;
use crate::custom_error::YamlError;
use crate::ext::operator_service::ResourceRights;
use crate::ext::slash_commands::SlashCommand;
use crate::global_context::GlobalContext;
use crate::scratchpads::scratchpad_utils::HasRagResults;
use crate::tools::tools_description::Tool;
use crate::wiring::integrations::config::IntegrationResult;
use crate::wiring::integrations::mcp_skills::{ListedSkill, RemoteSkill};
use crate::wiring::integrations::{IntegrationsRuntime, LoadedIntegrations, McpSessionSnapshot};
use crate::worktrees::scope::ExecutionScope;
use crate::yaml_configs::mode_scope::ModeScope;

use super::mcp::session_mcp::SessionMCP;

/// The runtime's state for one engine, kept in core's global context.
#[derive(Default)]
pub(crate) struct EngineState {
    pub(crate) mcp_events: super::mcp::event_state::McpEventState,
    pub(crate) chat_leases: Arc<super::mcp::chat_leases::ChatLeases>,
}

/// Reaches the runtime's per-engine state from core's global context.
pub(crate) trait EngineStateExt {
    fn mcp_events(&self) -> &super::mcp::event_state::McpEventState;
    fn chat_leases(&self) -> &Arc<super::mcp::chat_leases::ChatLeases>;
}

impl EngineStateExt for GlobalContext {
    fn mcp_events(&self) -> &super::mcp::event_state::McpEventState {
        &self
            .integrations_state
            .get_or_init::<EngineState>()
            .mcp_events
    }

    fn chat_leases(&self) -> &Arc<super::mcp::chat_leases::ChatLeases> {
        &self
            .integrations_state
            .get_or_init::<EngineState>()
            .chat_leases
    }
}

struct Runtime;

#[async_trait]
impl IntegrationsRuntime for Runtime {
    async fn load_integrations(
        &self,
        gcx: Arc<GlobalContext>,
        include_paths: &[String],
    ) -> (LoadedIntegrations, Vec<YamlError>) {
        super::running_integrations::load_integrations(gcx, include_paths).await
    }

    async fn shutdown_browsers(&self, app: &AppState) -> Result<(), String> {
        let (_, named_cleanup) = tokio::join!(
            super::browser_runtime::project_browser::shutdown_project_runtimes(app),
            super::browser_runtime::named_sessions::shutdown_named_sessions(app),
        );
        named_cleanup
    }

    async fn stop_sessions(&self, gcx: Arc<GlobalContext>) {
        let lent = gcx.chat_leases().clone();
        tokio::join!(super::sessions::stop_sessions(gcx), lent.shut_down());
    }

    fn spawn_session_reaper(&self, gcx: Arc<GlobalContext>) -> JoinHandle<()> {
        tokio::spawn(super::sessions::remove_expired_sessions_background_task(
            gcx,
        ))
    }

    async fn spawn_browser_monitors(&self, gcx: Arc<GlobalContext>) -> Vec<JoinHandle<()>> {
        vec![
            tokio::spawn(super::browser_runtime::browser_monitor_background_task(
                AppState::from_gcx(gcx.clone()).await,
            )),
            tokio::spawn(super::browser_runtime::browser_visibility_background_task(
                AppState::from_gcx(gcx.clone()).await,
            )),
        ]
    }

    async fn sweep_registered_browser_profiles(&self, app: &AppState) -> usize {
        super::browser_runtime::sweep_registered_browser_profiles(app).await
    }

    async fn drain_operator_cleanup(&self, gcx: &Arc<GlobalContext>) {
        super::operator_probe::drain_cleanup(gcx).await;
    }

    fn start_mcp_events(&self, gcx: &Arc<GlobalContext>) {
        super::mcp::event_state::start(gcx);
    }

    async fn refresh_integrations_catalog(
        &self,
        gcx: &Arc<GlobalContext>,
    ) -> (IntegrationResult, bool) {
        use super::mcp::event_state;
        let mcp_revision = event_state::configured_oauth_revision(gcx);
        let result = super::setting_up_integrations::integrations_all(gcx.clone(), true).await;
        let settled = event_state::refresh_configured_oauth(
            gcx,
            mcp_revision,
            result
                .integrations
                .iter()
                .filter(|row| row.integr_config_exists && row.integr_name.starts_with("mcp_"))
                .map(|row| (row.integr_config_path.as_str(), &row.config_unparsed))
                .collect(),
        )
        .await;
        if settled {
            event_state::refresh_admitted_sessions(gcx).await;
        }
        (result, settled)
    }

    fn chat_mcp_ref(&self, gcx: &GlobalContext, chat_id: &str) -> Option<ChatMcpRef> {
        gcx.chat_leases().chat_ref(chat_id)
    }

    fn chat_mcp_tools(
        &self,
        gcx: &GlobalContext,
        chat: &ChatMcpRef,
        taken: &HashSet<String>,
    ) -> Vec<Box<dyn Tool + Send>> {
        gcx.chat_leases().tools(chat, taken)
    }

    fn chat_skill_roots(&self, gcx: &GlobalContext, chat_id: &str) -> Vec<PathBuf> {
        gcx.chat_leases().skill_roots(chat_id)
    }

    fn chat_command_env(&self, gcx: &GlobalContext, chat_id: &str) -> ExecLentEnv {
        gcx.chat_leases().command_env(chat_id)
    }

    fn revoke_chat_mcp(&self, gcx: &GlobalContext, chat_id: &str) {
        gcx.chat_leases().end_chat(chat_id);
    }

    async fn project_mcp_configs(&self, gcx: &GlobalContext) -> Value {
        serde_json::to_value(
            crate::http::routers::v1::mcp_config_sharing::project_mcp_configs(gcx).await,
        )
        .expect("project MCP configs are plain data")
    }

    async fn admit_browser_topic(&self, app: &AppState, key: &TopicKey) -> Result<(), ErrorCode> {
        crate::event_bus::browser_topics::admit(app, key).await
    }

    fn start_browser_topics(&self, app: &AppState) {
        crate::event_bus::browser_topics::start(app);
    }

    fn browser_caller_trusted(&self, app: &AppState, parts: &Parts) -> bool {
        crate::http::routers::v1::v1_browser_project::shell::guard::check_request(app, parts)
            .is_ok()
    }

    async fn browser_snapshot_for_chat(
        &self,
        app: AppState,
        chat_id: &str,
    ) -> Option<BrowserSnapshot> {
        super::browser_runtime::browser_snapshot_for_chat(app, chat_id).await
    }

    async fn find_browser_runtime(
        &self,
        app: AppState,
        chat_id: &str,
    ) -> Option<(String, Arc<AMutex<BrowserRuntime>>)> {
        super::browser_runtime::find_runtime_by_chat_id(app, chat_id).await
    }

    async fn chat_browser_runtimes(
        &self,
        app: AppState,
        chat_id: &str,
    ) -> Vec<(String, Arc<AMutex<BrowserRuntime>>)> {
        use super::browser_runtime::{peek_runtime_for_chat, project_browser, runtime_owner_record};
        let mut runtimes = Vec::new();
        if let Ok(Some(scope)) =
            project_browser::project_scope_for_context(&app, None, chat_id, chat_id).await
        {
            runtimes.extend(project_browser::find_project_runtime(&app, &scope).await);
        }
        if let Some((runtime_id, runtime)) = peek_runtime_for_chat(&app, chat_id).await {
            let attached = runtime_owner_record(&runtime_id).is_some_and(|owner| {
                owner.is_current_generation()
                    && owner.attached_chat_id().as_deref() == Some(chat_id)
            });
            if attached && !runtimes.iter().any(|(id, _)| *id == runtime_id) {
                runtimes.push((runtime_id, runtime));
            }
        }
        runtimes
    }

    async fn named_browser_runtime(
        &self,
        app: AppState,
        chat_id: &str,
        name: &str,
        expected_session_id: &str,
    ) -> Result<(String, Arc<AMutex<BrowserRuntime>>), String> {
        super::browser_runtime::named_sessions::observable_named_runtime(
            &app.gcx,
            chat_id,
            name,
            expected_session_id,
        )
    }

    fn capture_viewport_screenshot_png(&self, tab: &Tab) -> Result<(String, String), String> {
        super::browser_controller::capture_viewport_screenshot_png(tab)
    }

    async fn expand_setup_prompt(&self, gcx: Arc<GlobalContext>, template: String) -> String {
        super::setup_chat::expand_setup_prompt(gcx, template).await
    }

    async fn mix_config_messages(
        &self,
        gcx: Arc<GlobalContext>,
        chat_meta: &ChatMeta,
        sp_text: String,
        scope: &ModeScope,
        messages: &mut Vec<ChatMessage>,
        stream_back_to_user: &mut HasRagResults,
    ) {
        super::config_chat::mix_config_messages(
            gcx,
            chat_meta,
            sp_text,
            scope,
            messages,
            stream_back_to_user,
        )
        .await;
    }

    async fn integrations_all(
        &self,
        gcx: Arc<GlobalContext>,
        include_non_existent_records: bool,
    ) -> IntegrationResult {
        super::setting_up_integrations::integrations_all(gcx, include_non_existent_records).await
    }

    fn set_browser_history_enabled(&self, enabled: bool) {
        super::browser_shell::history::set_enabled(enabled);
    }

    async fn mcp_prompts_as_slash_commands(&self, gcx: Arc<GlobalContext>) -> Vec<SlashCommand> {
        super::mcp::mcp_prompts::mcp_prompts_as_slash_commands(gcx).await
    }

    async fn execute_mcp_prompt(
        &self,
        gcx: Arc<GlobalContext>,
        cmd_name: &str,
        args_str: &str,
        request_timeout: u64,
    ) -> Result<String, String> {
        super::mcp::mcp_prompts::execute_mcp_prompt(gcx, cmd_name, args_str, request_timeout).await
    }

    async fn list_mcp_skills(
        &self,
        app: &AppState,
        model: &str,
        projects: &[PathBuf],
    ) -> Vec<ListedSkill> {
        super::mcp::mcp_skills::list(app, model, projects)
            .await
            .into_iter()
            .map(|skill| {
                let server_name = skill.server_name().to_owned();
                let user_invocable = skill.user_invocable();
                ListedSkill::new(skill.id, skill.description, server_name, user_invocable)
            })
            .collect()
    }

    async fn load_mcp_skill(
        &self,
        app: &AppState,
        model: &str,
        scope: Option<&ExecutionScope>,
        id: &str,
    ) -> Result<(RemoteSkill, String), String> {
        super::mcp::mcp_skills::load(app, model, scope, id).await
    }

    async fn verify_mcp_skill(
        &self,
        app: &AppState,
        model: &str,
        scope: Option<&ExecutionScope>,
        projects: &[PathBuf],
        id: &str,
        remote: &RemoteSkill,
    ) -> Result<(), String> {
        super::mcp::mcp_skills::verify(app, model, scope, projects, id, remote).await
    }

    async fn mcp_skill_supporting_text(
        &self,
        app: &AppState,
        model: &str,
        scope: Option<&ExecutionScope>,
        id: &str,
        remote: &RemoteSkill,
        uri: &str,
    ) -> Result<String, String> {
        super::mcp::mcp_skills::supporting_text(app, model, scope, id, remote, uri).await
    }

    async fn install_mcp_marketplace_server(
        &self,
        gcx: Arc<GlobalContext>,
        body: hyper::body::Bytes,
    ) -> Result<Value, String> {
        crate::http::routers::v1::mcp_marketplace::install_mcp_marketplace_server(gcx, body)
            .await
            .map(|json| json.0)
            .map_err(|e| e.to_string())
    }

    async fn mcp_session_snapshots(&self, app: &AppState) -> Vec<McpSessionSnapshot> {
        let session_entries = {
            let integration_sessions = app.integrations.integration_sessions.clone();
            let integration_sessions = integration_sessions.lock().await;
            integration_sessions
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        };
        let mut snaps = vec![];
        for (key, session_arc) in session_entries {
            let (auth_status, metrics_arc, config_path) = {
                let mut session_locked = session_arc.lock().await;
                let mcp = match session_locked.as_any_mut().downcast_mut::<SessionMCP>() {
                    Some(s) => s,
                    None => continue,
                };
                (
                    mcp.auth_status.clone(),
                    mcp.metrics.clone(),
                    mcp.config_path.clone(),
                )
            };
            let failed_calls = metrics_arc.lock().await.metrics.failed_calls;
            let tokens =
                match super::mcp::mcp_auth::load_private_tokens(&app.gcx.config_dir, &config_path)
                    .await
                {
                    Ok(tokens) => tokens,
                    Err(error) => {
                        tracing::warn!(%error, "Could not inspect MCP OAuth credentials");
                        continue;
                    }
                };
            let expires_at_ms = tokens
                .as_ref()
                .filter(|tokens| tokens.expires_at > 0)
                .map(|tokens| tokens.expires_at);
            let has_refresh_token = tokens
                .as_ref()
                .map(|tokens| !tokens.refresh_token.is_empty())
                .unwrap_or(false);
            snaps.push(McpSessionSnapshot {
                id: key,
                auth_status,
                failed_calls,
                expires_at_ms,
                has_refresh_token,
            });
        }
        snaps
    }

    async fn count_mcp_sessions(&self, app: &AppState) -> u32 {
        let integration_sessions = app.integrations.integration_sessions.clone();
        let sessions = integration_sessions
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut total = 0u32;
        for session_arc in sessions {
            let mut session_locked = session_arc.lock().await;
            if session_locked
                .as_any_mut()
                .downcast_mut::<SessionMCP>()
                .is_some()
            {
                total = total.saturating_add(1);
            }
        }
        total
    }

    async fn unavailable_mcp_sessions(
        &self,
        gcx: &GlobalContext,
    ) -> (HashSet<String>, Vec<(String, String)>) {
        let sessions: Vec<_> = gcx
            .integration_sessions
            .lock()
            .await
            .values()
            .cloned()
            .collect();
        let mut prefixes = std::collections::HashSet::new();
        let mut snapshots: Vec<(String, String)> = Vec::new();
        for session in sessions {
            let mut locked = session.lock().await;
            let Some(session) = locked.as_any_mut().downcast_mut::<SessionMCP>() else {
                continue;
            };
            prefixes.insert(super::mcp::integr_mcp_common::tool_name_server_prefix(
                &session.config_path,
            ));
            if session.launched_cfg.get("operator_tools").is_some() {
                continue;
            }
            use super::mcp::session_mcp::MCPConnectionStatus;
            let state = match &session.connection_status {
                MCPConnectionStatus::Connected if !session.mcp_tools.is_empty() => continue,
                MCPConnectionStatus::Connected => "connected, catalog empty".into(),
                MCPConnectionStatus::Connecting => "connecting".into(),
                MCPConnectionStatus::Reconnecting {
                    attempt,
                } => {
                    let next =
                        super::mcp::integr_mcp_common::mcp_next_retry_in_secs(&session.config_path)
                            .unwrap_or(0);
                    format!("reconnecting (attempt {attempt}, next try in {next}s)")
                }
                MCPConnectionStatus::Failed {
                    ..
                } => "failed: connection or catalog unavailable".into(),
                MCPConnectionStatus::NeedsAuth => "needs authentication".into(),
                MCPConnectionStatus::Disconnected => "disconnected".into(),
            };
            snapshots.push((session.config_path.clone(), state));
        }
        (prefixes, snapshots)
    }

    fn prepare_mcp_probe(
        &self,
        spec: &ActionSpec,
        draft: &McpDraft,
    ) -> Result<(String, Value), ResourceError> {
        let prepared = super::operator_probe::prepare(spec, draft)?;
        Ok((prepared.post, prepared.requirement))
    }

    async fn probe_mcp(
        &self,
        gcx: Arc<GlobalContext>,
        rights: &dyn ResourceRights,
        spec: &ActionSpec,
        draft: &McpDraft,
    ) -> Result<Vec<String>, ResourceError> {
        super::operator_probe::probe_mcp(gcx, rights, spec, draft).await
    }

    fn prepare_mcp_config(
        &self,
        before: Option<&[u8]>,
        draft: &McpDraft,
    ) -> Result<Vec<u8>, ResourceError> {
        super::operator_service::prepare_mcp(before, draft)
    }

    fn mcp_session_owner(
        &self,
        gcx: Arc<GlobalContext>,
        materials: Arc<dyn RecoveryMaterialStore>,
    ) -> Box<dyn crate::wiring::integrations::McpSessionOwner> {
        Box::new(super::operator_service::McpSessionOwner::new(
            gcx, materials,
        ))
    }

    async fn send_notification(
        &self,
        gcx: Arc<GlobalContext>,
        integration_id: &str,
        target: Option<&str>,
        text: &str,
    ) -> Result<(), String> {
        let notifier = super::notifier::configured_notifier_backend(gcx, integration_id).await?;
        notifier.send(target, text).await
    }

    async fn litellm_provider_saved(&self, gcx: Arc<GlobalContext>, instance: &str) {
        crate::providers::litellm_mcp::on_provider_saved(gcx, instance).await;
    }

    async fn litellm_provider_deleted(&self, gcx: Arc<GlobalContext>, instance: &str) {
        crate::providers::litellm_mcp::on_provider_deleted(gcx, instance).await;
    }

    async fn litellm_reconcile_all(&self, gcx: Arc<GlobalContext>) {
        crate::providers::litellm_mcp::reconcile_all(gcx).await;
    }
}

#[async_trait]
impl crate::wiring::integrations::McpSessionOwner for super::operator_service::McpSessionOwner {
    async fn reload(
        &self,
        rights: &dyn ResourceRights,
        spec: &ActionSpec,
        draft: &McpDraft,
    ) -> Result<ResourceApplyReceipt, ResourceError> {
        super::operator_service::McpSessionOwner::reload(self, rights, spec, draft).await
    }

    async fn verify(&self, spec: &ActionSpec, post: &str) -> Result<bool, ResourceError> {
        super::operator_service::McpSessionOwner::verify(self, spec, post).await
    }

    async fn recover(
        &self,
        spec: &ActionSpec,
        descriptor: &RecoveryDescriptor,
    ) -> Result<ResourceApplyState, ResourceError> {
        super::operator_service::McpSessionOwner::recover(self, spec, descriptor).await
    }
}

/// Installs the integrations runtime into core. Call it before starting the engine; calling it
/// again does nothing.
pub fn install() {
    crate::wiring::integrations::install(&Runtime);
}
