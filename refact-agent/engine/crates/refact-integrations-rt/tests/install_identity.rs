//! A second integrations runtime of a different type must not replace or silently join the installed
//! one. The runtime lives in a process-wide `OnceLock`, so this check has a process of its own.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::request::Parts;
use headless_chrome::Tab;
use refact_browser::BrowserRuntime;
use refact_buddy_core::operator_types::ActionSpec;
use refact_lsp::app_state::AppState;
use refact_buddy_core::resources::integrations::McpDraft;
use refact_buddy_core::resources::{RecoveryMaterialStore, ResourceError};
use refact_lsp::call_validation::{ChatMessage, ChatMeta};
use refact_lsp::chat::types::BrowserSnapshot;
use refact_lsp::custom_error::YamlError;
use refact_lsp::ext::operator_service::ResourceRights;
use refact_lsp::ext::slash_commands::SlashCommand;
use refact_lsp::global_context::GlobalContext;
use refact_lsp::scratchpads::scratchpad_utils::HasRagResults;
use refact_lsp::wiring::integrations::config::IntegrationResult;
use refact_lsp::wiring::integrations::mcp_skills::{ListedSkill, RemoteSkill};
use refact_lsp::wiring::integrations::{
    install, runtime, IntegrationsRuntime, LoadedIntegrations, McpSessionOwner, McpSessionSnapshot,
};
use refact_lsp::worktrees::scope::ExecutionScope;
use refact_lsp::yaml_configs::mode_scope::ModeScope;
use refact_runtime_api::event_bus::{ErrorCode, TopicKey};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;
use tokio::task::JoinHandle;

struct Other;

#[async_trait::async_trait]
impl IntegrationsRuntime for Other {
    async fn load_integrations(
        &self,
        _gcx: Arc<GlobalContext>,
        _include_paths: &[String],
    ) -> (LoadedIntegrations, Vec<YamlError>) {
        unreachable!("never called")
    }

    async fn shutdown_browsers(&self, _app: &AppState) -> Result<(), String> {
        unreachable!("never called")
    }

    async fn stop_sessions(&self, _gcx: Arc<GlobalContext>) {
        unreachable!("never called")
    }

    fn spawn_session_reaper(&self, _gcx: Arc<GlobalContext>) -> JoinHandle<()> {
        unreachable!("never called")
    }

    async fn spawn_browser_monitors(&self, _gcx: Arc<GlobalContext>) -> Vec<JoinHandle<()>> {
        unreachable!("never called")
    }

    async fn sweep_registered_browser_profiles(&self, _app: &AppState) -> usize {
        unreachable!("never called")
    }

    async fn drain_operator_cleanup(&self, _gcx: &Arc<GlobalContext>) {
        unreachable!("never called")
    }

    fn start_mcp_events(&self, _gcx: &Arc<GlobalContext>) {
        unreachable!("never called")
    }

    async fn refresh_integrations_catalog(
        &self,
        _gcx: &Arc<GlobalContext>,
    ) -> (IntegrationResult, bool) {
        unreachable!("never called")
    }

    async fn project_mcp_configs(&self, _gcx: &GlobalContext) -> Value {
        unreachable!("never called")
    }

    async fn admit_browser_topic(&self, _app: &AppState, _key: &TopicKey) -> Result<(), ErrorCode> {
        unreachable!("never called")
    }

    fn start_browser_topics(&self, _app: &AppState) {
        unreachable!("never called")
    }

    fn browser_caller_trusted(&self, _app: &AppState, _parts: &Parts) -> bool {
        unreachable!("never called")
    }

    async fn browser_snapshot_for_chat(
        &self,
        _app: AppState,
        _chat_id: &str,
    ) -> Option<BrowserSnapshot> {
        unreachable!("never called")
    }

    async fn find_browser_runtime(
        &self,
        _app: AppState,
        _chat_id: &str,
    ) -> Option<(String, Arc<AMutex<BrowserRuntime>>)> {
        unreachable!("never called")
    }

    fn capture_viewport_screenshot_png(&self, _tab: &Tab) -> Result<(String, String), String> {
        unreachable!("never called")
    }

    async fn expand_setup_prompt(&self, _gcx: Arc<GlobalContext>, _template: String) -> String {
        unreachable!("never called")
    }

    async fn mix_config_messages(
        &self,
        _gcx: Arc<GlobalContext>,
        _chat_meta: &ChatMeta,
        _sp_text: String,
        _scope: &ModeScope,
        _messages: &mut Vec<ChatMessage>,
        _stream_back_to_user: &mut HasRagResults,
    ) {
        unreachable!("never called")
    }

    async fn integrations_all(
        &self,
        _gcx: Arc<GlobalContext>,
        _include_non_existent_records: bool,
    ) -> IntegrationResult {
        unreachable!("never called")
    }

    fn set_browser_history_enabled(&self, _enabled: bool) {
        unreachable!("never called")
    }

    async fn mcp_prompts_as_slash_commands(&self, _gcx: Arc<GlobalContext>) -> Vec<SlashCommand> {
        unreachable!("never called")
    }

    async fn execute_mcp_prompt(
        &self,
        _gcx: Arc<GlobalContext>,
        _cmd_name: &str,
        _args_str: &str,
        _request_timeout: u64,
    ) -> Result<String, String> {
        unreachable!("never called")
    }

    async fn list_mcp_skills(
        &self,
        _app: &AppState,
        _model: &str,
        _projects: &[PathBuf],
    ) -> Vec<ListedSkill> {
        unreachable!("never called")
    }

    async fn load_mcp_skill(
        &self,
        _app: &AppState,
        _model: &str,
        _scope: Option<&ExecutionScope>,
        _id: &str,
    ) -> Result<(RemoteSkill, String), String> {
        unreachable!("never called")
    }

    async fn verify_mcp_skill(
        &self,
        _app: &AppState,
        _model: &str,
        _scope: Option<&ExecutionScope>,
        _projects: &[PathBuf],
        _id: &str,
        _remote: &RemoteSkill,
    ) -> Result<(), String> {
        unreachable!("never called")
    }

    async fn mcp_skill_supporting_text(
        &self,
        _app: &AppState,
        _model: &str,
        _scope: Option<&ExecutionScope>,
        _id: &str,
        _remote: &RemoteSkill,
        _uri: &str,
    ) -> Result<String, String> {
        unreachable!("never called")
    }

    async fn install_mcp_marketplace_server(
        &self,
        _gcx: Arc<GlobalContext>,
        _body: hyper::body::Bytes,
    ) -> Result<Value, String> {
        unreachable!("never called")
    }

    async fn mcp_session_snapshots(&self, _app: &AppState) -> Vec<McpSessionSnapshot> {
        unreachable!("never called")
    }

    async fn count_mcp_sessions(&self, _app: &AppState) -> u32 {
        unreachable!("never called")
    }

    async fn unavailable_mcp_sessions(
        &self,
        _gcx: &GlobalContext,
    ) -> (HashSet<String>, Vec<(String, String)>) {
        unreachable!("never called")
    }

    fn prepare_mcp_probe(
        &self,
        _spec: &ActionSpec,
        _draft: &McpDraft,
    ) -> Result<(String, Value), ResourceError> {
        unreachable!("never called")
    }

    async fn probe_mcp(
        &self,
        _gcx: Arc<GlobalContext>,
        _rights: &dyn ResourceRights,
        _spec: &ActionSpec,
        _draft: &McpDraft,
    ) -> Result<Vec<String>, ResourceError> {
        unreachable!("never called")
    }

    fn prepare_mcp_config(
        &self,
        _before: Option<&[u8]>,
        _draft: &McpDraft,
    ) -> Result<Vec<u8>, ResourceError> {
        unreachable!("never called")
    }

    fn mcp_session_owner(
        &self,
        _gcx: Arc<GlobalContext>,
        _materials: Arc<dyn RecoveryMaterialStore>,
    ) -> Box<dyn McpSessionOwner> {
        unreachable!("never called")
    }

    async fn send_notification(
        &self,
        _gcx: Arc<GlobalContext>,
        _integration_id: &str,
        _target: Option<&str>,
        _text: &str,
    ) -> Result<(), String> {
        unreachable!("never called")
    }

    async fn litellm_provider_saved(&self, _gcx: Arc<GlobalContext>, _instance: &str) {
        unreachable!("never called")
    }

    async fn litellm_provider_deleted(&self, _gcx: Arc<GlobalContext>, _instance: &str) {
        unreachable!("never called")
    }

    async fn litellm_reconcile_all(&self, _gcx: Arc<GlobalContext>) {
        unreachable!("never called")
    }
}

static OTHER: Other = Other;

#[test]
fn installing_a_runtime_of_another_type_panics_and_keeps_the_first() {
    refact_integrations_rt::install();
    refact_integrations_rt::install();
    let installed = runtime().map(|runtime| runtime as *const dyn IntegrationsRuntime as *const ());
    let refused = std::panic::catch_unwind(|| install(&OTHER));
    let message = refused.expect_err("a second runtime type must be refused");
    let message = message
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| message.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("a different integrations runtime is already installed"),
        "{message}"
    );
    assert_eq!(
        runtime().map(|runtime| runtime as *const dyn IntegrationsRuntime as *const ()),
        installed
    );
    assert_eq!(
        refact_lsp::wiring::integrations::require_installed(),
        Ok(())
    );
}
