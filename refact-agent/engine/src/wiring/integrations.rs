//! The integrations runtime seam.
//!
//! Integrations (MCP servers with their OAuth, prompts, skills and interactions; the browser runtime
//! and its project shell; command-line tools and services; notifiers; the buddy operator's MCP
//! resources and the LiteLLM MCP gateway) run in `refact-integrations-rt`, a crate above this one.
//! Core keeps the state the rest of the engine shares with them (`integration_sessions`,
//! `browser_runtimes`, the configs in [`config`]) and reaches the runtime only through this module:
//! `refact_integrations_rt::install()` registers it before the engine starts, every binary calls
//! it, and `run_engine` refuses to start without it. Without an installed runtime the queries
//! below answer as if no integration were configured, but only in a test context (core's own unit
//! tests, engines whose fixtures switched test mode on); anywhere else they panic with
//! [`INTEGRATIONS_NOT_INSTALLED`] (see [`super::uninstalled_fallback`]). The functions that act
//! fail with [`INTEGRATIONS_NOT_INSTALLED`] instead.

use std::any::{Any, TypeId};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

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
use refact_exec::ExecLentEnv;
use refact_runtime_api::event_bus::{ErrorCode, TopicKey};
use refact_runtime_api::ChatMcpRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;
use tokio::task::JoinHandle;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ChatMeta};
use crate::chat::types::BrowserSnapshot;
use crate::custom_error::YamlError;
use crate::ext::operator_service::ResourceRights;
use crate::ext::slash_commands::SlashCommand;
use crate::global_context::GlobalContext;
use crate::scratchpads::scratchpad_utils::HasRagResults;
use crate::tools::tools_description::Tool;
use crate::worktrees::scope::ExecutionScope;
use crate::yaml_configs::mode_scope::ModeScope;

pub mod config;
pub mod integr_abstract;
pub mod mcp_skills;

use config::IntegrationResult;
use integr_abstract::IntegrationTrait;
use mcp_skills::{ListedSkill, RemoteSkill};

/// Integrations loaded from their config files, by integration name.
pub type LoadedIntegrations = indexmap::IndexMap<String, Box<dyn IntegrationTrait + Send + Sync>>;

/// What an action that needs the integrations runtime reports when it is not installed.
pub const INTEGRATIONS_NOT_INSTALLED: &str = "The integrations runtime is not installed in this \
    engine (refact_integrations_rt::install() was not called).";

/// Slash commands that run an MCP server's prompt start with this prefix.
pub const MCP_PROMPT_PREFIX: &str = "mcp_";

/// The tools of an MCP server lent to one chat have `source.config_path`
/// `acp-mcp/<lease id>/ide_<server>`. No such file exists.
const CHAT_MCP_PATH: &str = "acp-mcp/";

pub fn chat_mcp_config_path(lease_id: &str, server: &str) -> String {
    // The file name must not start with `mcp_`: configured MCP servers run without asking.
    format!("{CHAT_MCP_PATH}{lease_id}/ide_{server}")
}

pub fn is_chat_mcp_path(config_path: &str) -> bool {
    config_path.starts_with(CHAT_MCP_PATH)
}

/// The `<server>` in the config path of a lent tool.
pub fn chat_mcp_server(config_path: &str) -> Option<&str> {
    let (_, server) = config_path
        .strip_prefix(CHAT_MCP_PATH)?
        .split_once("/ide_")?;
    Some(server)
}

/// Whether the tool belongs to an MCP server an editor lent to one chat.
pub fn is_chat_mcp_tool(source: &refact_tool_api::ToolSource) -> bool {
    matches!(
        source.source_type,
        refact_tool_api::ToolSourceType::Integration
    ) && is_chat_mcp_path(&source.config_path)
}

/// Whether the call is made in a turn of `chat_id` itself, not by a subchat or a child agent.
pub fn is_own_chat_turn(ccx: &AtCommandsContext, chat_id: &str) -> bool {
    ccx.chat_id == chat_id
        && ccx.background_agent_id.is_none()
        && ccx.child_tool_ceiling.is_none()
        && ccx.subchat_depth == 0
}

/// MCP OAuth tokens are refreshed this long before they expire.
pub const MCP_REFRESH_BEFORE_EXPIRY_MS: i64 = 5 * 60 * 1000;

/// Whether MCP OAuth tokens expiring at `expires_at_ms` are due for a refresh at `now_ms`.
pub fn needs_refresh_at(expires_at_ms: i64, now_ms: i64) -> bool {
    if expires_at_ms <= 0 {
        return false;
    }
    expires_at_ms - now_ms < MCP_REFRESH_BEFORE_EXPIRY_MS
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MCPAuthStatus {
    NotApplicable,
    Authenticated,
    NeedsLogin,
    NeedsReauth,
    Refreshing,
    Error(String),
}

/// One live MCP session as the buddy's MCP auth observer reads it.
pub struct McpSessionSnapshot {
    pub id: String,
    pub auth_status: MCPAuthStatus,
    pub failed_calls: u64,
    pub expires_at_ms: Option<i64>,
    pub has_refresh_token: bool,
}

/// The buddy operator's owner of native MCP sessions: durable config bytes, session publication
/// and their compensation.
#[async_trait]
pub trait McpSessionOwner: Send + Sync {
    async fn reload(
        &self,
        rights: &dyn ResourceRights,
        spec: &ActionSpec,
        draft: &McpDraft,
    ) -> Result<ResourceApplyReceipt, ResourceError>;

    async fn verify(&self, spec: &ActionSpec, post: &str) -> Result<bool, ResourceError>;

    async fn recover(
        &self,
        spec: &ActionSpec,
        descriptor: &RecoveryDescriptor,
    ) -> Result<ResourceApplyState, ResourceError>;
}

/// What the integrations runtime provides to core.
#[async_trait]
pub trait IntegrationsRuntime: Send + Sync + 'static {
    // Engine lifecycle.

    /// Loads (and starts or reconnects) the configured integrations whose config paths match
    /// `include_paths`; returns them by name, with the config errors found on the way.
    async fn load_integrations(
        &self,
        gcx: Arc<GlobalContext>,
        include_paths: &[String],
    ) -> (LoadedIntegrations, Vec<YamlError>);

    /// Stops the project browsers and the named browser sessions; reports an unconfirmed cleanup
    /// of the named sessions.
    async fn shutdown_browsers(&self, app: &AppState) -> Result<(), String>;

    /// Stops every integration session.
    async fn stop_sessions(&self, gcx: Arc<GlobalContext>);

    /// Spawns the task that stops expired integration sessions.
    fn spawn_session_reaper(&self, gcx: Arc<GlobalContext>) -> JoinHandle<()>;

    /// Spawns the browser runtime monitor and visibility tasks.
    async fn spawn_browser_monitors(&self, gcx: Arc<GlobalContext>) -> Vec<JoinHandle<()>>;

    /// Removes stale browser profiles no registered runtime owns; returns how many.
    async fn sweep_registered_browser_profiles(&self, app: &AppState) -> usize;

    /// Waits until the buddy operator's MCP probes of this engine have cleaned up.
    async fn drain_operator_cleanup(&self, gcx: &Arc<GlobalContext>);

    // Event bus.

    /// Starts the MCP status, OAuth and interaction projections.
    fn start_mcp_events(&self, gcx: &Arc<GlobalContext>);

    /// Lists every integration config for the integrations catalog topic and brings the MCP OAuth
    /// projection up to date with it. The flag is false when the projection must be refreshed
    /// again because a config changed meanwhile.
    async fn refresh_integrations_catalog(
        &self,
        gcx: &Arc<GlobalContext>,
    ) -> (IntegrationResult, bool);

    /// The per-project MCP configs (`.mcp.json`) shown in the integrations catalog topic.
    async fn project_mcp_configs(&self, gcx: &GlobalContext) -> Value;

    /// Admits a subscription to a browser topic.
    async fn admit_browser_topic(&self, app: &AppState, key: &TopicKey) -> Result<(), ErrorCode>;

    /// Starts the browser topic producers.
    fn start_browser_topics(&self, app: &AppState);

    /// Whether a request comes from a caller the browser shell trusts with browser topics.
    fn browser_caller_trusted(&self, app: &AppState, parts: &Parts) -> bool;

    // Chat.

    async fn browser_snapshot_for_chat(
        &self,
        app: AppState,
        chat_id: &str,
    ) -> Option<BrowserSnapshot>;

    /// The browser runtime a chat drives, with its runtime id.
    async fn find_browser_runtime(
        &self,
        app: AppState,
        chat_id: &str,
    ) -> Option<(String, Arc<AMutex<BrowserRuntime>>)>;

    /// The live runtimes a chat's shared-default browser requests may drive, for observers
    /// (feeds): its project's runtime first, then a runtime attached to the chat itself. Nothing
    /// is launched, adopted or leased. Runtimes without this support have none.
    async fn chat_browser_runtimes(
        &self,
        _app: AppState,
        _chat_id: &str,
    ) -> Vec<(String, Arc<AMutex<BrowserRuntime>>)> {
        Vec::new()
    }

    /// The live runtime of a chat's named browser session, bound to its exact session UUID, for
    /// observers (feeds); no request lease is taken, so observing never keeps a session alive.
    async fn named_browser_runtime(
        &self,
        _app: AppState,
        _chat_id: &str,
        _name: &str,
        _expected_session_id: &str,
    ) -> Result<(String, Arc<AMutex<BrowserRuntime>>), String> {
        Err("This integrations runtime cannot observe named browser sessions".to_string())
    }

    /// A PNG screenshot of the tab's viewport, base64-encoded, with its MIME type.
    fn capture_viewport_screenshot_png(&self, tab: &Tab) -> Result<(String, String), String>;

    /// Expands the integration placeholders of the setup mode's system prompt.
    async fn expand_setup_prompt(&self, gcx: Arc<GlobalContext>, template: String) -> String;

    /// Adds the configurator mode's system prompt and integration config context to `messages`.
    async fn mix_config_messages(
        &self,
        gcx: Arc<GlobalContext>,
        chat_meta: &ChatMeta,
        sp_text: String,
        scope: &ModeScope,
        messages: &mut Vec<ChatMessage>,
        stream_back_to_user: &mut HasRagResults,
    );

    // Integration configs.

    /// Every integration config, and with `include_non_existent_records` the templates too.
    async fn integrations_all(
        &self,
        gcx: Arc<GlobalContext>,
        include_non_existent_records: bool,
    ) -> IntegrationResult;

    /// Turns the browser shell's history recording on or off.
    fn set_browser_history_enabled(&self, enabled: bool);

    // MCP prompts, skills and servers.

    async fn mcp_prompts_as_slash_commands(&self, gcx: Arc<GlobalContext>) -> Vec<SlashCommand>;

    async fn execute_mcp_prompt(
        &self,
        gcx: Arc<GlobalContext>,
        cmd_name: &str,
        args_str: &str,
        request_timeout: u64,
    ) -> Result<String, String>;

    async fn list_mcp_skills(
        &self,
        app: &AppState,
        model: &str,
        projects: &[PathBuf],
    ) -> Vec<ListedSkill>;

    async fn load_mcp_skill(
        &self,
        app: &AppState,
        model: &str,
        scope: Option<&ExecutionScope>,
        id: &str,
    ) -> Result<(RemoteSkill, String), String>;

    async fn verify_mcp_skill(
        &self,
        app: &AppState,
        model: &str,
        scope: Option<&ExecutionScope>,
        projects: &[PathBuf],
        id: &str,
        remote: &RemoteSkill,
    ) -> Result<(), String>;

    async fn mcp_skill_supporting_text(
        &self,
        app: &AppState,
        model: &str,
        scope: Option<&ExecutionScope>,
        id: &str,
        remote: &RemoteSkill,
        uri: &str,
    ) -> Result<String, String>;

    /// Installs a server from the MCP marketplace; `body` is the install request.
    async fn install_mcp_marketplace_server(
        &self,
        gcx: Arc<GlobalContext>,
        body: hyper::body::Bytes,
    ) -> Result<Value, String>;

    /// The live MCP sessions with their auth state, call failures and stored OAuth tokens.
    async fn mcp_session_snapshots(&self, app: &AppState) -> Vec<McpSessionSnapshot>;

    /// How many live integration sessions are MCP sessions.
    async fn count_mcp_sessions(&self, app: &AppState) -> u32;

    /// The tool-name prefixes of every live MCP session, and the state of each one (operator
    /// sessions excluded) that has no usable connection or catalog, by config path.
    async fn unavailable_mcp_sessions(
        &self,
        gcx: &GlobalContext,
    ) -> (HashSet<String>, Vec<(String, String)>);

    // MCP servers an editor lends to one chat. Runtimes without this support lend none.

    /// What is lent to the chat now, if anything.
    fn chat_mcp_ref(&self, _gcx: &GlobalContext, _chat_id: &str) -> Option<ChatMcpRef> {
        None
    }

    /// The tools lent to the chat. Their names avoid `taken`, with and without the `mcp_` prefix.
    fn chat_mcp_tools(
        &self,
        _gcx: &GlobalContext,
        _chat: &ChatMcpRef,
        _taken: &HashSet<String>,
    ) -> Vec<Box<dyn Tool + Send>> {
        Vec::new()
    }

    /// The directories whose skills the editors serving the chat offer to it. Some may not exist.
    fn chat_skill_roots(&self, _gcx: &GlobalContext, _chat_id: &str) -> Vec<PathBuf> {
        Vec::new()
    }

    /// What the editors serving the chat give to its commands.
    fn chat_command_env(&self, _gcx: &GlobalContext, _chat_id: &str) -> ExecLentEnv {
        ExecLentEnv::default()
    }

    /// Ends every lease of a deleted chat. The servers stop in the background.
    fn revoke_chat_mcp(&self, _gcx: &GlobalContext, _chat_id: &str) {}

    // The buddy operator's MCP resources.

    /// The probed config version and the exact rights requirement of an MCP probe or reload.
    fn prepare_mcp_probe(
        &self,
        spec: &ActionSpec,
        draft: &McpDraft,
    ) -> Result<(String, Value), ResourceError>;

    /// Connects to a drafted MCP server with exactly the authorized scope and lists its tools.
    async fn probe_mcp(
        &self,
        gcx: Arc<GlobalContext>,
        rights: &dyn ResourceRights,
        spec: &ActionSpec,
        draft: &McpDraft,
    ) -> Result<Vec<String>, ResourceError>;

    /// The disabled MCP config a draft produces from the config bytes it replaces.
    fn prepare_mcp_config(
        &self,
        before: Option<&[u8]>,
        draft: &McpDraft,
    ) -> Result<Vec<u8>, ResourceError>;

    fn mcp_session_owner(
        &self,
        gcx: Arc<GlobalContext>,
        materials: Arc<dyn RecoveryMaterialStore>,
    ) -> Box<dyn McpSessionOwner>;

    // Notifiers.

    /// Sends `text` through the configured notifier integration `integration_id`.
    async fn send_notification(
        &self,
        gcx: Arc<GlobalContext>,
        integration_id: &str,
        target: Option<&str>,
        text: &str,
    ) -> Result<(), String>;

    // The LiteLLM MCP gateway.

    async fn litellm_provider_saved(&self, gcx: Arc<GlobalContext>, instance: &str);

    async fn litellm_provider_deleted(&self, gcx: Arc<GlobalContext>, instance: &str);

    async fn litellm_reconcile_all(&self, gcx: Arc<GlobalContext>);
}

/// The installed runtime and the type that implements it.
static RUNTIME: OnceLock<(TypeId, &'static dyn IntegrationsRuntime)> = OnceLock::new();

/// Installs the integrations runtime. Installing a runtime of the same type again does nothing; a
/// runtime of a different type is a wiring bug and panics.
pub fn install<R: IntegrationsRuntime>(runtime: &'static R) {
    let runtime: &'static dyn IntegrationsRuntime = runtime;
    let (installed, _) = *RUNTIME.get_or_init(|| (TypeId::of::<R>(), runtime));
    assert!(
        installed == TypeId::of::<R>(),
        "a different integrations runtime is already installed; refusing {}",
        std::any::type_name::<R>()
    );
}

/// The installed integrations runtime, if any.
pub fn runtime() -> Option<&'static dyn IntegrationsRuntime> {
    RUNTIME.get().map(|(_, runtime)| *runtime)
}

/// Fails unless the integrations runtime is installed.
pub fn require_installed() -> Result<(), String> {
    match runtime() {
        Some(_) => Ok(()),
        None => Err(
            "refusing to start: the integrations runtime is not installed; call \
            refact_integrations_rt::install() before starting the engine"
                .into(),
        ),
    }
}

/// Per-engine state of the integrations runtime, created on first use and dropped with the
/// engine's global context. Only the installed runtime type reads it.
#[derive(Default)]
pub struct RuntimeState(OnceLock<Box<dyn Any + Send + Sync>>);

impl RuntimeState {
    /// The runtime's state of type `T`; panics if another type created it, which only a second
    /// runtime type could do (and [`install`] refuses one).
    pub fn get_or_init<T: Any + Send + Sync + Default>(&self) -> &T {
        self.0
            .get_or_init(|| Box::new(T::default()))
            .downcast_ref::<T>()
            .expect("the integrations runtime state belongs to another runtime type")
    }
}

/// The integrations seam's guard for answering without the runtime: only a test context may.
#[track_caller]
fn uninstalled_fallback() {
    super::uninstalled_fallback("integrations", INTEGRATIONS_NOT_INSTALLED);
}

// Engine lifecycle.

pub async fn load_integrations(
    gcx: Arc<GlobalContext>,
    include_paths: &[String],
) -> (LoadedIntegrations, Vec<YamlError>) {
    match runtime() {
        Some(runtime) => runtime.load_integrations(gcx, include_paths).await,
        None => {
            uninstalled_fallback();
            (LoadedIntegrations::new(), Vec::new())
        }
    }
}

pub async fn shutdown_browsers(app: &AppState) -> Result<(), String> {
    match runtime() {
        Some(runtime) => runtime.shutdown_browsers(app).await,
        None => {
            uninstalled_fallback();
            Ok(())
        }
    }
}

pub async fn stop_sessions(gcx: Arc<GlobalContext>) {
    match runtime() {
        Some(runtime) => runtime.stop_sessions(gcx).await,
        None => uninstalled_fallback(),
    }
}

pub fn spawn_session_reaper(gcx: Arc<GlobalContext>) -> Option<JoinHandle<()>> {
    match runtime() {
        Some(runtime) => Some(runtime.spawn_session_reaper(gcx)),
        None => {
            uninstalled_fallback();
            None
        }
    }
}

pub async fn spawn_browser_monitors(gcx: Arc<GlobalContext>) -> Vec<JoinHandle<()>> {
    match runtime() {
        Some(runtime) => runtime.spawn_browser_monitors(gcx).await,
        None => {
            uninstalled_fallback();
            Vec::new()
        }
    }
}

pub async fn sweep_registered_browser_profiles(app: &AppState) -> usize {
    match runtime() {
        Some(runtime) => runtime.sweep_registered_browser_profiles(app).await,
        None => {
            uninstalled_fallback();
            0
        }
    }
}

pub async fn drain_operator_cleanup(gcx: &Arc<GlobalContext>) {
    match runtime() {
        Some(runtime) => runtime.drain_operator_cleanup(gcx).await,
        None => uninstalled_fallback(),
    }
}

// Event bus.

pub fn start_mcp_events(gcx: &Arc<GlobalContext>) {
    match runtime() {
        Some(runtime) => runtime.start_mcp_events(gcx),
        None => uninstalled_fallback(),
    }
}

pub async fn refresh_integrations_catalog(gcx: &Arc<GlobalContext>) -> (IntegrationResult, bool) {
    match runtime() {
        Some(runtime) => runtime.refresh_integrations_catalog(gcx).await,
        None => {
            uninstalled_fallback();
            (IntegrationResult::default(), true)
        }
    }
}

pub async fn project_mcp_configs(gcx: &GlobalContext) -> Value {
    match runtime() {
        Some(runtime) => runtime.project_mcp_configs(gcx).await,
        None => {
            uninstalled_fallback();
            Value::Array(Vec::new())
        }
    }
}

pub async fn admit_browser_topic(app: &AppState, key: &TopicKey) -> Result<(), ErrorCode> {
    match runtime() {
        Some(runtime) => runtime.admit_browser_topic(app, key).await,
        None => {
            uninstalled_fallback();
            Err(ErrorCode::UnsupportedTopic)
        }
    }
}

pub fn start_browser_topics(app: &AppState) {
    match runtime() {
        Some(runtime) => runtime.start_browser_topics(app),
        None => uninstalled_fallback(),
    }
}

pub fn browser_caller_trusted(app: &AppState, parts: &Parts) -> bool {
    match runtime() {
        Some(runtime) => runtime.browser_caller_trusted(app, parts),
        None => {
            uninstalled_fallback();
            false
        }
    }
}

// Chat.

pub async fn browser_snapshot_for_chat(app: AppState, chat_id: &str) -> Option<BrowserSnapshot> {
    match runtime() {
        Some(runtime) => runtime.browser_snapshot_for_chat(app, chat_id).await,
        None => {
            uninstalled_fallback();
            None
        }
    }
}

pub async fn find_browser_runtime(
    app: AppState,
    chat_id: &str,
) -> Option<(String, Arc<AMutex<BrowserRuntime>>)> {
    match runtime() {
        Some(runtime) => runtime.find_browser_runtime(app, chat_id).await,
        None => {
            uninstalled_fallback();
            None
        }
    }
}

pub async fn chat_browser_runtimes(
    app: AppState,
    chat_id: &str,
) -> Vec<(String, Arc<AMutex<BrowserRuntime>>)> {
    match runtime() {
        Some(runtime) => runtime.chat_browser_runtimes(app, chat_id).await,
        None => {
            uninstalled_fallback();
            Vec::new()
        }
    }
}

pub async fn named_browser_runtime(
    app: AppState,
    chat_id: &str,
    name: &str,
    expected_session_id: &str,
) -> Result<(String, Arc<AMutex<BrowserRuntime>>), String> {
    match runtime() {
        Some(runtime) => {
            runtime
                .named_browser_runtime(app, chat_id, name, expected_session_id)
                .await
        }
        None => Err(INTEGRATIONS_NOT_INSTALLED.into()),
    }
}

pub fn capture_viewport_screenshot_png(tab: &Tab) -> Result<(String, String), String> {
    match runtime() {
        Some(runtime) => runtime.capture_viewport_screenshot_png(tab),
        None => Err(INTEGRATIONS_NOT_INSTALLED.into()),
    }
}

pub async fn expand_setup_prompt(gcx: Arc<GlobalContext>, template: String) -> String {
    match runtime() {
        Some(runtime) => runtime.expand_setup_prompt(gcx, template).await,
        None => {
            uninstalled_fallback();
            template
        }
    }
}

pub async fn mix_config_messages(
    gcx: Arc<GlobalContext>,
    chat_meta: &ChatMeta,
    sp_text: String,
    scope: &ModeScope,
    messages: &mut Vec<ChatMessage>,
    stream_back_to_user: &mut HasRagResults,
) {
    match runtime() {
        Some(runtime) => {
            runtime
                .mix_config_messages(
                    gcx,
                    chat_meta,
                    sp_text,
                    scope,
                    messages,
                    stream_back_to_user,
                )
                .await
        }
        None => {
            uninstalled_fallback();
            messages.insert(
                0,
                ChatMessage {
                    role: "system".to_string(),
                    content: crate::call_validation::ChatContent::SimpleText(sp_text),
                    ..Default::default()
                },
            );
        }
    }
}

// Integration configs.

pub async fn integrations_all(
    gcx: Arc<GlobalContext>,
    include_non_existent_records: bool,
) -> IntegrationResult {
    match runtime() {
        Some(runtime) => {
            runtime
                .integrations_all(gcx, include_non_existent_records)
                .await
        }
        None => {
            uninstalled_fallback();
            IntegrationResult::default()
        }
    }
}

pub fn set_browser_history_enabled(enabled: bool) {
    match runtime() {
        Some(runtime) => runtime.set_browser_history_enabled(enabled),
        None => uninstalled_fallback(),
    }
}

// MCP prompts and servers.

pub async fn mcp_prompts_as_slash_commands(gcx: Arc<GlobalContext>) -> Vec<SlashCommand> {
    match runtime() {
        Some(runtime) => runtime.mcp_prompts_as_slash_commands(gcx).await,
        None => {
            uninstalled_fallback();
            Vec::new()
        }
    }
}

pub async fn execute_mcp_prompt(
    gcx: Arc<GlobalContext>,
    cmd_name: &str,
    args_str: &str,
    request_timeout: u64,
) -> Result<String, String> {
    match runtime() {
        Some(runtime) => {
            runtime
                .execute_mcp_prompt(gcx, cmd_name, args_str, request_timeout)
                .await
        }
        None => Err(INTEGRATIONS_NOT_INSTALLED.into()),
    }
}

pub async fn install_mcp_marketplace_server(
    gcx: Arc<GlobalContext>,
    body: hyper::body::Bytes,
) -> Result<Value, String> {
    match runtime() {
        Some(runtime) => runtime.install_mcp_marketplace_server(gcx, body).await,
        None => Err(INTEGRATIONS_NOT_INSTALLED.into()),
    }
}

pub async fn mcp_session_snapshots(app: &AppState) -> Vec<McpSessionSnapshot> {
    match runtime() {
        Some(runtime) => runtime.mcp_session_snapshots(app).await,
        None => {
            uninstalled_fallback();
            Vec::new()
        }
    }
}

pub async fn count_mcp_sessions(app: &AppState) -> u32 {
    match runtime() {
        Some(runtime) => runtime.count_mcp_sessions(app).await,
        None => {
            uninstalled_fallback();
            0
        }
    }
}

pub async fn unavailable_mcp_sessions(
    gcx: &GlobalContext,
) -> (HashSet<String>, Vec<(String, String)>) {
    match runtime() {
        Some(runtime) => runtime.unavailable_mcp_sessions(gcx).await,
        None => {
            uninstalled_fallback();
            (HashSet::new(), Vec::new())
        }
    }
}

// MCP servers an editor lends to one chat.

pub fn chat_mcp_ref(gcx: &GlobalContext, chat_id: &str) -> Option<ChatMcpRef> {
    match runtime() {
        Some(runtime) => runtime.chat_mcp_ref(gcx, chat_id),
        None => {
            uninstalled_fallback();
            None
        }
    }
}

pub fn chat_mcp_tools(
    gcx: &GlobalContext,
    chat: &ChatMcpRef,
    taken: &HashSet<String>,
) -> Vec<Box<dyn Tool + Send>> {
    match runtime() {
        Some(runtime) => runtime.chat_mcp_tools(gcx, chat, taken),
        None => {
            uninstalled_fallback();
            Vec::new()
        }
    }
}

pub fn chat_skill_roots(gcx: &GlobalContext, chat_id: &str) -> Vec<PathBuf> {
    match runtime() {
        Some(runtime) => runtime.chat_skill_roots(gcx, chat_id),
        None => {
            uninstalled_fallback();
            Vec::new()
        }
    }
}

/// What the editors serving the chat give to a command that this call runs. Child agents get nothing.
pub async fn chat_command_env(ccx: &AMutex<AtCommandsContext>) -> ExecLentEnv {
    let ccx = ccx.lock().await;
    if !is_own_chat_turn(&ccx, &ccx.chat_id) {
        return ExecLentEnv::default();
    }
    match runtime() {
        Some(runtime) => runtime.chat_command_env(&ccx.app.gcx, &ccx.chat_id),
        None => {
            uninstalled_fallback();
            ExecLentEnv::default()
        }
    }
}

pub fn revoke_chat_mcp(gcx: &GlobalContext, chat_id: &str) {
    match runtime() {
        Some(runtime) => runtime.revoke_chat_mcp(gcx, chat_id),
        None => uninstalled_fallback(),
    }
}

// The buddy operator's MCP resources.

pub fn prepare_mcp_probe(
    spec: &ActionSpec,
    draft: &McpDraft,
) -> Result<(String, Value), ResourceError> {
    match runtime() {
        Some(runtime) => runtime.prepare_mcp_probe(spec, draft),
        None => Err(ResourceError::UnsupportedResource),
    }
}

pub async fn probe_mcp(
    gcx: Arc<GlobalContext>,
    rights: &dyn ResourceRights,
    spec: &ActionSpec,
    draft: &McpDraft,
) -> Result<Vec<String>, ResourceError> {
    match runtime() {
        Some(runtime) => runtime.probe_mcp(gcx, rights, spec, draft).await,
        None => Err(ResourceError::UnsupportedResource),
    }
}

pub fn prepare_mcp_config(
    before: Option<&[u8]>,
    draft: &McpDraft,
) -> Result<Vec<u8>, ResourceError> {
    match runtime() {
        Some(runtime) => runtime.prepare_mcp_config(before, draft),
        None => Err(ResourceError::UnsupportedResource),
    }
}

/// Without an installed runtime the owner refuses every operation.
struct MissingSessionOwner;

#[async_trait]
impl McpSessionOwner for MissingSessionOwner {
    async fn reload(
        &self,
        _rights: &dyn ResourceRights,
        _spec: &ActionSpec,
        _draft: &McpDraft,
    ) -> Result<ResourceApplyReceipt, ResourceError> {
        Err(ResourceError::UnsupportedResource)
    }

    async fn verify(&self, _spec: &ActionSpec, _post: &str) -> Result<bool, ResourceError> {
        Err(ResourceError::UnsupportedResource)
    }

    async fn recover(
        &self,
        _spec: &ActionSpec,
        _descriptor: &RecoveryDescriptor,
    ) -> Result<ResourceApplyState, ResourceError> {
        Err(ResourceError::UnsupportedResource)
    }
}

pub fn mcp_session_owner(
    gcx: Arc<GlobalContext>,
    materials: Arc<dyn RecoveryMaterialStore>,
) -> Box<dyn McpSessionOwner> {
    match runtime() {
        Some(runtime) => runtime.mcp_session_owner(gcx, materials),
        None => Box::new(MissingSessionOwner),
    }
}

// Notifiers.

pub async fn send_notification(
    gcx: Arc<GlobalContext>,
    integration_id: &str,
    target: Option<&str>,
    text: &str,
) -> Result<(), String> {
    match runtime() {
        Some(runtime) => {
            runtime
                .send_notification(gcx, integration_id, target, text)
                .await
        }
        None => Err(INTEGRATIONS_NOT_INSTALLED.into()),
    }
}

// The LiteLLM MCP gateway.

pub async fn litellm_provider_saved(gcx: Arc<GlobalContext>, instance: &str) {
    match runtime() {
        Some(runtime) => runtime.litellm_provider_saved(gcx, instance).await,
        None => uninstalled_fallback(),
    }
}

pub async fn litellm_provider_deleted(gcx: Arc<GlobalContext>, instance: &str) {
    match runtime() {
        Some(runtime) => runtime.litellm_provider_deleted(gcx, instance).await,
        None => uninstalled_fallback(),
    }
}

pub async fn litellm_reconcile_all(gcx: Arc<GlobalContext>) {
    match runtime() {
        Some(runtime) => runtime.litellm_reconcile_all(gcx).await,
        None => uninstalled_fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Core's tests never install the runtime: it lives in a crate above this one.

    #[test]
    fn startup_check_names_the_missing_install() {
        let error = require_installed().unwrap_err();
        assert!(
            error.contains("refact_integrations_rt::install()"),
            "{error}"
        );
        assert!(crate::wiring::require_installed()
            .unwrap_err()
            .contains("refact_integrations_rt::install()"));
    }

    #[test]
    fn runtime_state_keeps_the_first_value() {
        #[derive(Default)]
        struct Counter(std::sync::atomic::AtomicU32);
        let state = RuntimeState::default();
        state
            .get_or_init::<Counter>()
            .0
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            state
                .get_or_init::<Counter>()
                .0
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn without_the_runtime_no_integration_is_configured() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let (loaded, errors) = load_integrations(gcx.clone(), &["**/*".to_string()]).await;
        assert!(loaded.is_empty() && errors.is_empty());
        assert!(integrations_all(gcx.clone(), true)
            .await
            .integrations
            .is_empty());
        assert!(mcp_prompts_as_slash_commands(gcx.clone()).await.is_empty());
        assert!(mcp_skills::list(&app, "model", &[]).await.is_empty());
        assert!(browser_snapshot_for_chat(app.clone(), "chat")
            .await
            .is_none());
        assert_eq!(count_mcp_sessions(&app).await, 0);
        assert_eq!(
            send_notification(gcx.clone(), "notifier_telegram", None, "text").await,
            Err(INTEGRATIONS_NOT_INSTALLED.to_string())
        );
        assert_eq!(
            execute_mcp_prompt(gcx, "mcp_server_prompt", "", 1).await,
            Err(INTEGRATIONS_NOT_INSTALLED.to_string())
        );
    }
}
