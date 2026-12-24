use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::time::Duration;
use clap::builder::{OsStringValueParser, TypedValueParser};
use clap::Parser;
use hyper::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::signal;
use tokio_util::sync::CancellationToken;
use tokio::sync::{Mutex as AMutex, RwLock as ARwLock};
use tracing::{error, info};

use crate::agents::registry::BackgroundAgentRegistry;
use crate::app_state::{
    AppActivitySink, AppState, AppToolRegistry, BuddyServices, CapsState, ChatServices,
    EngineChatSessionFacade, IntegrationServices, ModelServices, PathServices, RuntimeServices,
    TokenizerState, ToolCatalogCache, WorkspaceServices,
};
use crate::caps::CodeAssistantCaps;
use crate::providers::{ProviderRegistry, load_providers_from_config};
use crate::providers::quota::ProviderQuotaCache;
use crate::custom_error::ScratchError;
use crate::exec::ExecRegistry;
use crate::files_in_workspace::DocumentsState;
use refact_browser::BrowserRuntime;
use refact_integrations::sessions::IntegrationSession;
use crate::privacy::PrivacySettings;
use crate::ext::hooks_runner::HooksConfig;
use refact_core::scheduler_config::SchedulerConfig;
use crate::yaml_configs::customization_registry::RegistryCacheManager;
use crate::knowledge_index::KnowledgeIndex;
use refact_context_api::{HttpClientAccess, PathsAccess, ShutdownAccess};
pub use refact_core::at_commands_preview_cache::AtCommandsPreviewCache;

fn daemon_auth_token_from_env() -> Option<String> {
    std::env::var("REFACT_DAEMON_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
}

#[derive(Debug, Parser, Clone)]
#[command(name = "refact-lsp", version = crate::version::VERSION)]
pub struct CommandLine {
    #[arg(
        long,
        default_value = "pong",
        help = "Opaque launch nonce used to derive a supervised worker instance identity."
    )]
    pub ping_message: String,
    #[arg(
        long,
        help = "Send logs to stderr, as opposed to ~/.cache/refact/logs, so it's easier to debug."
    )]
    pub logs_stderr: bool,
    #[arg(
        long,
        default_value = "",
        value_parser = OsStringValueParser::new().map(PathBuf::from),
        help = "Send logs to a file."
    )]
    pub logs_to_file: PathBuf,
    #[arg(
        long,
        help = "Trust self-signed SSL certificates, when connecting to an inference server."
    )]
    pub insecure: bool,

    #[arg(
        long,
        short = 'p',
        default_value = "0",
        help = "Main engine port. Standalone HTTPS and loopback HTTP share this port by default."
    )]
    pub http_port: u16,
    #[arg(
        long,
        value_parser = clap::value_parser!(u16).range(1..),
        conflicts_with_all = ["daemon_endpoint", "project_id"],
        help = "Use a separate 127.0.0.1 HTTP port for standalone IDE clients and local controls."
    )]
    pub local_http_port: Option<u16>,
    #[arg(
        long,
        help = "Standalone HTTPS address. Defaults to loopback; 0.0.0.0 opts into LAN access. HTTP stays on 127.0.0.1."
    )]
    pub http_host: Option<String>,
    #[arg(
        long,
        default_value = "0",
        help = "Bind 127.0.0.1:<port> and act as an LSP server. This is compatible with having an HTTP server at the same time."
    )]
    pub lsp_port: u16,
    #[arg(
        long,
        default_value = "0",
        help = "Act as an LSP server, use stdin stdout for communication. This is compatible with having an HTTP server at the same time. But it's not compatible with LSP port."
    )]
    pub lsp_stdin_stdout: u16,

    #[arg(
        long,
        short = 'v',
        help = "Makes DEBUG log level visible, instead of the default INFO."
    )]
    pub verbose: bool,

    #[arg(
        long,
        help = "Use AST, for it to start working, give it a jsonl files list or LSP workspace folders."
    )]
    pub ast: bool,
    #[arg(
        long,
        default_value = "50000",
        help = "Maximum files for AST index, to avoid OOM on large projects."
    )]
    pub ast_max_files: usize,
    #[arg(
        long,
        default_value = "",
        help = "Give it a path for AST database to make it permanent, if there is the database already, process starts without parsing all the files (careful). This quick start is helpful for automated solution search."
    )]
    pub ast_permanent: String,
    #[arg(long, help = "Wait until AST is ready before responding requests.")]
    pub wait_ast: bool,

    #[arg(long = "vecdb", hide = true)]
    pub legacy_vecdb: bool,
    #[arg(long = "vecdb-max-files", default_value = "15000", hide = true)]
    pub legacy_vecdb_max_files: usize,
    #[arg(long = "vecdb-force-path", default_value = "", hide = true)]
    pub legacy_vecdb_force_path: String,
    #[arg(long = "wait-vecdb", hide = true)]
    pub legacy_wait_vecdb: bool,

    #[arg(
        long,
        short = 'f',
        default_value = "",
        help = "A path to jsonl file with {\"path\": ...} on each line for workspace indexing."
    )]
    pub files_jsonl_path: String,
    #[arg(
        long,
        short = 'w',
        default_value = "",
        help = "Workspace folder to find all the files. An LSP or HTTP request can override this later."
    )]
    pub workspace_folder: String,
    #[arg(
        long,
        help = "Start even when another Refact engine already holds the lease for a workspace folder. Both processes will then index and write the same workspace state, which is normally a bug."
    )]
    pub allow_shared_workspace: bool,

    #[arg(
        long,
        help = "create yaml configs, like customization.yaml, privacy.yaml and exit."
    )]
    pub only_create_yaml_configs: bool,
    #[arg(
        long,
        help = "Print combined project registry (modes, subagents, toolbox commands, code lens)."
    )]
    pub print_customization: bool,

    #[arg(long, help = "Enable experimental features, such as new integrations.")]
    pub experimental: bool,

    #[arg(
        long,
        help = "A way to tell this binary it can run more tools without confirmation."
    )]
    pub inside_container: bool,

    #[arg(
        long,
        default_value = "",
        help = "Specify the integrations.yaml, this also disables the global integrations.d"
    )]
    pub integrations_yaml: String,

    #[arg(
        long,
        default_value = "",
        help = "Specify the variables.yaml, disabling the global one"
    )]
    pub variables_yaml: String,
    #[arg(
        long,
        default_value = "",
        help = "Specify the secrets.yaml, disabling the global one"
    )]
    pub secrets_yaml: String,
    #[arg(
        long,
        default_value = "",
        help = "Specify the indexing.yaml, replacing the global one"
    )]
    pub indexing_yaml: String,
    #[arg(
        long,
        default_value = "",
        help = "Specify the privacy.yaml, replacing the global one"
    )]
    pub privacy_yaml: String,
    #[arg(long, help = "Disable the scheduler runner and cron scheduling tools.")]
    pub no_scheduler: bool,
    #[arg(
        long,
        default_value = "",
        help = "Daemon endpoint for managed workers (protocol: refact-worker-https-v1)."
    )]
    pub daemon_endpoint: String,
    #[arg(skip = daemon_auth_token_from_env())]
    pub daemon_auth_token: Option<String>,
    #[arg(skip = std::env::var_os("REFACT_MCP_OAUTH_CALLBACK_URL"))]
    pub mcp_oauth_callback_url: Option<std::ffi::OsString>,
    #[arg(
        long,
        default_value = "",
        help = "Daemon project id for managed workers."
    )]
    pub project_id: String,
}

impl CommandLine {
    pub fn local_http_port(&self) -> u16 {
        self.local_http_port.unwrap_or(self.http_port)
    }

    pub fn from_args() -> Self {
        if std::env::args_os()
            .skip(1)
            .eq([std::ffi::OsString::from("--build-info")])
        {
            println!("{}", crate::version::build_info_json());
            std::process::exit(0);
        }
        match Self::try_parse() {
            Ok(cmdline) => cmdline,
            Err(error) => {
                let exit_code = command_line_exit_code(&error);
                let _ = error.print();
                std::process::exit(exit_code);
            }
        }
    }

    pub fn from_iter_safe<I, T>(iter: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        Self::try_parse_from(iter)
    }

    fn with_daemon_auth_token_from_env(mut self) -> Self {
        self.daemon_auth_token = self.daemon_auth_token.or_else(daemon_auth_token_from_env);
        self
    }
}

fn command_line_exit_code(error: &clap::Error) -> i32 {
    match error.kind() {
        clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => 0,
        _ => 1,
    }
}

#[derive(Debug, Deserialize)]
struct EngineGlobalConfig {
    #[serde(default)]
    scheduler: SchedulerConfig,
    #[serde(default)]
    hooks: HooksConfig,
    #[serde(default)]
    terminal_security: TerminalSecurityConfig,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TerminalSecurityConfig {
    #[serde(default)]
    pub env_passthrough: Vec<String>,
}

#[derive(Default)]
pub struct ToolCatalogGenerations {
    pub customization: AtomicU64,
    pub integrations: AtomicU64,
    pub mcp: AtomicU64,
    pub privacy: AtomicU64,
    pub capabilities: AtomicU64,
    result_authority_changes: tokio::sync::watch::Sender<()>,
    /// Advances whenever a customization registry or fresh-chat modes are committed, after they
    /// are readable: a catalog built from an older registry is never served under a later key.
    pub registry_publication: AtomicU64,
}

impl ToolCatalogGenerations {
    pub(crate) fn notify_result_authority_changed(&self) {
        self.result_authority_changes.send_replace(());
    }

    pub(crate) fn subscribe_result_authority(&self) -> tokio::sync::watch::Receiver<()> {
        self.result_authority_changes.subscribe()
    }

    pub fn advance_customization(&self) {
        self.customization.fetch_add(1, Ordering::SeqCst);
        self.notify_result_authority_changed();
    }

    pub fn advance_integrations(&self) {
        self.integrations.fetch_add(1, Ordering::SeqCst);
        self.notify_result_authority_changed();
    }

    pub fn advance_mcp(&self) {
        self.mcp.fetch_add(1, Ordering::SeqCst);
        self.notify_result_authority_changed();
    }

    pub fn advance_privacy(&self) {
        self.privacy.fetch_add(1, Ordering::SeqCst);
        self.notify_result_authority_changed();
        crate::event_bus_core::signals::state::privacy_changed();
    }

    pub fn advance_capabilities(&self) {
        self.capabilities.fetch_add(1, Ordering::SeqCst);
        self.notify_result_authority_changed();
    }

    pub fn advance_registry_publication(&self) {
        self.registry_publication.fetch_add(1, Ordering::SeqCst);
    }
}

impl Default for EngineGlobalConfig {
    fn default() -> Self {
        Self {
            scheduler: SchedulerConfig::default(),
            hooks: HooksConfig::default(),
            terminal_security: TerminalSecurityConfig::default(),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
static TEST_TEMP_DIRS: std::sync::OnceLock<std::sync::Mutex<Vec<PathBuf>>> =
    std::sync::OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
fn test_temp_dir_is_safe(path: &std::path::Path) -> bool {
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    let Ok(process_root) = crate::test_tmp::process_root().canonicalize() else {
        return false;
    };
    path != process_root && path.starts_with(process_root)
}

#[cfg(any(test, feature = "test-support"))]
extern "C" fn remove_test_temp_dirs_at_exit() {
    let Some(dirs) = TEST_TEMP_DIRS.get() else {
        return;
    };
    let dirs = dirs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for dir in dirs.iter() {
        if test_temp_dir_is_safe(dir) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
fn register_test_temp_dir(path: &std::path::Path) -> bool {
    if !test_temp_dir_is_safe(path) {
        return false;
    }
    let dirs = TEST_TEMP_DIRS.get_or_init(|| {
        unsafe {
            libc::atexit(remove_test_temp_dirs_at_exit);
        }
        std::sync::Mutex::new(Vec::new())
    });
    dirs.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(path.to_path_buf());
    true
}

pub struct PublishedChatCaps {
    pub caps: Arc<CodeAssistantCaps>,
    pub(crate) raw_project_root: Option<PathBuf>,
    global_defaults: crate::caps::RootNeutralDefaults,
    project_defaults: Arc<crate::caps::ProjectDefaults>,
    other_project_defaults: parking_lot::Mutex<
        HashMap<Option<PathBuf>, Arc<tokio::sync::OnceCell<Arc<crate::caps::ProjectDefaults>>>>,
    >,
    project_caps: parking_lot::Mutex<HashMap<Option<PathBuf>, Arc<CodeAssistantCaps>>>,
    pub provider_revisions: Arc<HashMap<String, u64>>,
    /// Each published chat model's dispatch authority, digested at publication.
    pub(crate) model_authorities: Arc<HashMap<String, refact_providers::ModelAuthority>>,
    /// Per instance, the whole provider settings the caps were projected from.
    pub(crate) provider_settings: Arc<HashMap<String, [u8; 32]>>,
    /// The discovery the caps reuse. A publication never replaces one built from newer
    /// discovery.
    pub(crate) discovery_sequence: u64,
    pub(crate) custom_pricing: HashMap<String, refact_core::provider_types::ModelPricing>,
}

impl PublishedChatCaps {
    /// The dispatch authority `model_id` was published with; `None` when the publication
    /// does not provide the model.
    pub(crate) fn model_authority(
        &self,
        model_id: &str,
    ) -> Option<refact_providers::ModelAuthority> {
        self.model_authorities.get(model_id).copied()
    }
}

fn provider_settings(providers: &ProviderRegistry) -> Arc<HashMap<String, [u8; 32]>> {
    Arc::new(
        providers
            .iter()
            .filter_map(|(id, _)| Some((id.to_owned(), providers.settings_authority(id)?.whole())))
            .collect(),
    )
}

/// The dispatch authority of each public chat model, keyed on its public chat id.
/// The private discovery inventory carries a separate authority for each exact listed id.
fn model_authorities(
    caps: &CodeAssistantCaps,
    providers: &ProviderRegistry,
) -> Arc<HashMap<String, refact_providers::ModelAuthority>> {
    Arc::new(
        caps.chat_models
            .iter()
            .filter_map(|(id, record)| {
                let (instance, _) = id.split_once('/')?;
                let model = crate::caps::provider_model_id(&record.base);
                Some((id.clone(), providers.model_authority(instance, model)?))
            })
            .collect(),
    )
}

/// Stamps every chat model with the caps revision of its provider and its own dispatch
/// authority, both under the provider state the caps are published from.
fn stamp_chat_models(
    caps: &mut CodeAssistantCaps,
    revisions: &HashMap<String, u64>,
    authorities: &HashMap<String, refact_providers::ModelAuthority>,
) {
    for (id, record) in caps.chat_models.iter_mut() {
        let provider_id = id.split('/').next().unwrap_or_default();
        let record = Arc::make_mut(record);
        record.base.provider_caps_revision = revisions.get(provider_id).copied();
        record.base.provider_model_authority = authorities
            .get(id)
            .map(refact_providers::ModelAuthority::digest);
    }
}

/// Providers whose models are pinned to an OAuth auth epoch.
pub(crate) fn is_oauth_base(base: &str) -> bool {
    matches!(
        base,
        "openai_codex" | "claude_code" | "xai_oauth" | "google_antigravity"
    )
}

/// The OAuth auth epoch a provider's models are pinned to; `None` without OAuth.
pub(crate) fn dispatch_auth_epoch(providers: &ProviderRegistry, id: &str) -> Option<u64> {
    let oauth = is_oauth_base(providers.get(id)?.base_provider_name());
    oauth.then(|| providers.auth_epoch(id)).flatten()
}

/// Copies of the committed providers with the auth epoch each one's models are pinned to.
pub(crate) fn provider_copies(
    providers: &ProviderRegistry,
) -> Vec<(
    Box<dyn crate::providers::traits::ProviderTrait>,
    Option<u64>,
)> {
    providers
        .iter()
        .map(|(id, provider)| (provider.clone_box(), dispatch_auth_epoch(providers, id)))
        .collect()
}

/// What a full rebuild discovered, for local projections to reuse.
pub(crate) struct Discovery {
    pub(crate) caps: Arc<CodeAssistantCaps>,
    /// Per instance: the discovery identity and OAuth auth epoch discovery ran under.
    pub(crate) providers: HashMap<String, ([u8; 32], Option<u64>)>,
    pub(crate) sequence: u64,
}

impl Discovery {
    /// The discovered models whose provider identity, account and own authority are
    /// unchanged. Only metadata is returned.
    pub(crate) fn reusable_models(
        &self,
        provider: &dyn crate::providers::traits::ProviderTrait,
        auth_epoch: Option<u64>,
    ) -> Option<Vec<refact_core::provider_types::AvailableModel>> {
        let (identity, discovered_epoch) = self.providers.get(provider.name())?;
        let discovered = self.caps.discovered_models.get(provider.name())?;
        let settings = refact_providers::SettingsAuthority::new(provider)?;
        if *identity != settings.discovery()
            || *discovered_epoch != auth_epoch
            || discovered.auth_epoch != auth_epoch
        {
            return None;
        }
        Some(
            discovered
                .models
                .iter()
                .filter(|model| {
                    model.enabled
                        && discovered.model_authorities.get(&model.id)
                            == Some(&settings.model(provider, &model.id).digest())
                })
                .cloned()
                .collect(),
        )
    }
}

pub struct GlobalContext {
    pub shutdown_flag: Arc<AtomicBool>,
    pub shutdown: CancellationToken,
    pub goal_report_archives: crate::chat::goal_completion::ReportArchives,
    pub lsp_tcp_client_count: Arc<AtomicUsize>,
    pub exec_registry: Arc<ExecRegistry>,
    pub tool_jobs: Arc<crate::tool_jobs::JobRuntime>,
    pub desktop: Arc<crate::desktop::Desktop>,
    pub editor_links: Arc<crate::editor_link::EditorLinks>,
    pub feeds: Arc<crate::feeds::registry::Registry>,
    pub feed_archive: Arc<crate::feeds::archive::Archive>,
    pub automation: Arc<crate::automation::Workflows>,
    pub python_tool: Arc<crate::python_tool::PythonToolRuntime>,
    /// State of the subsystems in crates above this one (see `crate::wiring::slots`).
    pub slots: crate::wiring::slots::Slots,
    pub card_verifier_tasks: Arc<AMutex<tokio::task::JoinSet<()>>>,
    pub card_verifiers_shutting_down: AtomicBool,
    pub(crate) card_verifier_shutdown: CancellationToken,
    pub card_verifier_requests: StdMutex<HashMap<u64, crate::chat::verifier::VerifyCardRequest>>,
    pub cmdline: CommandLine,
    pub http_client: reqwest::Client,
    goal_http_client: std::sync::OnceLock<Result<reqwest::Client, reqwest::Error>>,
    pub event_bus: Arc<crate::event_bus_core::hub::Hub>,
    /// State of the integrations runtime (`wiring::integrations`), owned by this engine.
    pub integrations_state: crate::wiring::integrations::RuntimeState,
    pub(crate) hook_catalog: crate::ext::hooks_catalog::HookCatalog,
    pub provider_oauth_attempts: crate::event_bus_core::oauth_attempts::OAuthAttempts,
    pub event_bus_instance_id: String,
    pub(crate) draft_settings: crate::chat::draft_settings::DraftReceipts,
    pub(crate) event_bus_started: AtomicBool,
    pub http_listening: tokio::sync::watch::Sender<bool>,
    bound_local_http_port: std::sync::OnceLock<u16>,
    pub event_bus_notifications:
        parking_lot::Mutex<crate::event_bus_core::notifications::Notifications>,
    pub client_state: Arc<crate::client_state::ClientStateHub>,
    pub client_state_refresh: Arc<crate::client_state::MetadataRefresh>,
    pub cache_dir: PathBuf,
    pub config_dir: PathBuf,
    pub caps_state: Arc<ARwLock<CapsState>>,
    pub published_chat_caps: arc_swap::ArcSwapOption<PublishedChatCaps>,
    chat_caps_publication: parking_lot::RwLock<()>,
    startup_chat_caps: AMutex<()>,
    pub caps_config_probe: Arc<StdMutex<Option<CapsConfigProbe>>>,
    pub tokenizer_state: Arc<StdRwLock<TokenizerState>>,
    pub(crate) tokenizer_prewarm: crate::tokens::TokenizerPrewarm,
    pub codegraph: Arc<AMutex<Option<Arc<crate::codegraph::CodeGraphService>>>>,
    pub codegraph_error: Arc<StdMutex<String>>,
    pub ask_shutdown_sender: Arc<StdMutex<std::sync::mpsc::Sender<String>>>,
    pub documents_state: DocumentsState,
    pub at_commands_preview_cache: Arc<AMutex<AtCommandsPreviewCache>>,
    pub privacy_settings: Arc<StdRwLock<Arc<PrivacySettings>>>,
    pub privacy_policy_load: Arc<StdRwLock<refact_privacy::PolicyLoad>>,
    pub privacy_policy_io: AMutex<u64>,
    pub privacy_commit: crate::privacy::PrivacyCommit,
    pub privacy_classification: crate::privacy::classification_cache::ClassificationCache,
    pub(crate) filename_privacy: crate::privacy::filename_filter::FilenameCache,
    pub file_index: Arc<crate::file_index::FileIndex>,
    pub privacy_match_counts: Arc<StdRwLock<crate::privacy::PrivacyMatchCounts>>,
    pub indexing_everywhere: Arc<StdRwLock<Arc<crate::files_blocklist::IndexingEverywhere>>>,
    pub integration_sessions:
        Arc<AMutex<HashMap<String, Arc<AMutex<Box<dyn IntegrationSession>>>>>>,
    pub browser_runtimes: Arc<AMutex<HashMap<String, Arc<AMutex<BrowserRuntime>>>>>,
    pub git_operations_abort_flag: Arc<AtomicBool>,
    pub app_searchable_id: Arc<StdMutex<String>>,
    pub trajectory_events_tx: Option<tokio::sync::broadcast::Sender<crate::chat::TrajectoryEvent>>,
    pub workspace_changed_tx: Option<tokio::sync::broadcast::Sender<()>>,
    pub task_events_tx:
        Option<tokio::sync::broadcast::Sender<crate::tasks::events::TaskEventEnvelope>>,
    pub task_events_seq: Option<Arc<std::sync::atomic::AtomicU64>>,
    pub(crate) task_monitor_changed: Arc<tokio::sync::Notify>,
    pub notification_events_tx:
        Option<tokio::sync::broadcast::Sender<refact_chat_api::NotificationEvent>>,
    pub chat_sessions: crate::chat::SessionsMap,
    pub trajectory_index_coordinator:
        Arc<crate::chat::trajectory_index::TrajectoryIndexCoordinator>,
    pub performance_telemetry: Arc<crate::chat::perf_telemetry::PerformanceTelemetry>,
    pub project_registry_cache: Arc<StdRwLock<RegistryCacheManager>>,
    pub providers: Arc<ARwLock<ProviderRegistry>>,
    pub(crate) provider_dispatch_authority: refact_providers::ProviderDispatchAuthority,
    pub quota_cache: Arc<AMutex<ProviderQuotaCache>>,
    pub knowledge_index: Arc<AMutex<KnowledgeIndex>>,
    pub enrichment_cache: Arc<crate::knowledge::enrichment::EnrichmentCache>,
    pub enrichment_generation: Arc<AtomicU64>,
    pub knowledge_generation: Arc<AtomicU64>,
    pub llm_stats_sender:
        Arc<StdMutex<Option<tokio::sync::mpsc::Sender<crate::stats::event::LlmCallEvent>>>>,
    pub ext_cache_generation: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) skill_review_stages: Arc<crate::ext::skill_review::InstallStages>,
    pub tool_catalog_generations: Arc<ToolCatalogGenerations>,
    pub tool_catalog_cache: Arc<ToolCatalogCache>,
    /// Buddy's state, owned by `refact-buddy` (see `crate::wiring::buddy`).
    pub buddy: Arc<crate::wiring::buddy::BuddySlot>,
    pub operator_signal_projection:
        Arc<AMutex<refact_buddy_core::operator_events::OperatorSignalProjection>>,
    pub buddy_events_tx: Option<
        tokio::sync::broadcast::Sender<
            refact_buddy_core::events::BuddyEvent<
                refact_buddy_core::diagnostics::DiagnosticContext,
            >,
        >,
    >,
    pub user_activity: Arc<AMutex<refact_buddy_core::user_activity::UserActivityRing>>,
    pub agents: Arc<BackgroundAgentRegistry>,
    pub attention: Arc<crate::attention::AttentionBudget>,
    pub work_scheduler: Arc<refact_work_core::AdmissionScheduler>,
    pub work_views: Arc<crate::coordination::paging::WorkViews>,
    pub work_boards: Arc<crate::coordination::board_index::WorkBoardIndex>,
    pub task_card_states: Arc<crate::tasks::storage::CardStateCache>,
    pub agent_executions: Arc<crate::agents::execution::ExecutionRegistry>,
    pub agent_approvals: refact_work_core::ApprovalRegistry,
    pub peer_grants: crate::coordination::peer_authority::PeerGrantRegistry,
    pub teams: crate::coordination::teams::TeamRegistry,
    pub broadcast_limits: crate::coordination::broadcast::BroadcastLimiter,
    pub wait_graph: refact_work_core::WaitRegistry,
    pub scheduler_config: SchedulerConfig,
    pub hooks_config: HooksConfig,
    pub preamble_cache: crate::chat::preamble_cache::PreambleCache,
    pub committed_registries: crate::yaml_configs::mode_scope::CommittedRegistries,
    pub prompt_hook_metadata: Arc<crate::ext::hooks_runner::PromptHookMetadataCache>,
    pub terminal_security_config: TerminalSecurityConfig,
    /// Exclusive per-workspace leases held for the whole engine lifetime; dropping the context
    /// closes the lock descriptors and lets another engine take over the workspace.
    pub workspace_leases: Arc<StdMutex<crate::host::lock::WorkspaceLeaseSet>>,
    pub lsp_workspace_lease_changes: AMutex<()>,
}

pub type SharedGlobalContext = Arc<GlobalContext>; // TODO: remove this type alias, confusing

impl GlobalContext {
    pub fn local_http_port(&self) -> u16 {
        self.bound_local_http_port
            .get()
            .copied()
            .unwrap_or_else(|| self.cmdline.local_http_port())
    }

    pub fn publish_local_http_port(&self, port: u16) -> io::Result<()> {
        let leases = self.workspace_leases.lock().unwrap();
        leases.publish_http_port(port)?;
        self.bound_local_http_port
            .set(port)
            .map_err(|_| io::Error::other("Local HTTP port already published"))
    }

    pub(crate) fn goal_http_client(&self) -> Result<reqwest::Client, &reqwest::Error> {
        self.goal_http_client
            .get_or_init(|| {
                build_shared_http_client_builder(self.cmdline.insecure)
                    .retry(reqwest::retry::never())
                    .build()
            })
            .as_ref()
            .cloned()
    }

    pub fn request_shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.shutdown.cancel();
    }

    pub fn app_state(&self, gcx: SharedGlobalContext) -> AppState {
        let activity_sink = Arc::new(AppActivitySink::new(self.user_activity.clone()));
        let buddy_event_sink = crate::wiring::buddy::event_sink(gcx.clone());
        let tool_registry = Arc::new(AppToolRegistry::new(gcx.clone()));
        AppState {
            python_tool: self.python_tool.clone(),
            gcx: gcx.clone(),
            runtime: RuntimeServices {
                shutdown_flag: self.shutdown_flag.clone(),
                cmdline: Arc::new(self.cmdline.clone()),
                http_client: self.http_client.clone(),
                client_state: self.client_state.clone(),
                ask_shutdown_sender: self.ask_shutdown_sender.clone(),
                exec_registry: self.exec_registry.clone(),
                tool_jobs: self.tool_jobs.clone(),
                desktop: self.desktop.clone(),
                feeds: self.feeds.clone(),
                feed_archive: self.feed_archive.clone(),
                automation: self.automation.clone(),
            },
            paths: PathServices {
                cache_dir: self.cache_dir.clone(),
                config_dir: self.config_dir.clone(),
                app_searchable_id: self.app_searchable_id.lock().unwrap().clone(),
                #[cfg(feature = "test-support")]
                use_config_dir_for_test_accounts: false,
            },
            model: ModelServices {
                caps: self.caps_state.clone(),
                tokenizers: self.tokenizer_state.clone(),
                providers: self.providers.clone(),
                llm_stats_sender: self.llm_stats_sender.lock().unwrap().clone(),
            },
            workspace: WorkspaceServices {
                documents_state: self.documents_state.clone(),
                indexing_everywhere: self.indexing_everywhere.clone(),
                knowledge_index: self.knowledge_index.clone(),
                at_commands_preview_cache: self.at_commands_preview_cache.clone(),
            },
            chat: ChatServices {
                sessions: self.chat_sessions.clone(),
                facade: Arc::new(EngineChatSessionFacade::new(gcx.clone())),
                trajectory_index_coordinator: self.trajectory_index_coordinator.clone(),
                trajectory_events_tx: self
                    .trajectory_events_tx
                    .clone()
                    .expect("trajectory event sender is not initialized"),
                workspace_changed_tx: self
                    .workspace_changed_tx
                    .clone()
                    .expect("workspace changed sender is not initialized"),
                task_events_tx: self
                    .task_events_tx
                    .clone()
                    .expect("task event sender is not initialized"),
                task_events_seq: self
                    .task_events_seq
                    .clone()
                    .expect("task event sequence is not initialized"),
                notification_events_tx: self
                    .notification_events_tx
                    .clone()
                    .expect("notification event sender is not initialized"),
            },
            buddy: BuddyServices {
                buddy: self.buddy.clone(),
                operator_signal_projection: self.operator_signal_projection.clone(),
                buddy_events_tx: self
                    .buddy_events_tx
                    .clone()
                    .expect("buddy event sender is not initialized"),
                user_activity: self.user_activity.clone(),
            },
            integrations: IntegrationServices {
                integration_sessions: self.integration_sessions.clone(),
                browser_runtimes: self.browser_runtimes.clone(),
                ext_cache_generation: self.ext_cache_generation.clone(),
                skill_review_stages: self.skill_review_stages.clone(),
                project_registry_cache: self.project_registry_cache.clone(),
                git_operations_abort_flag: self.git_operations_abort_flag.clone(),
            },
            activity_sink,
            buddy_event_sink,
            tool_registry,
            agents: self.agents.clone(),
            attention: self.attention.clone(),
            work_scheduler: self.work_scheduler.clone(),
            agent_executions: self.agent_executions.clone(),
            work_views: self.work_views.clone(),
            work_boards: self.work_boards.clone(),
            agent_approvals: self.agent_approvals.clone(),
            peer_grants: self.peer_grants.clone(),
            teams: self.teams.clone(),
            broadcast_limits: self.broadcast_limits.clone(),
            wait_graph: self.wait_graph.clone(),
        }
    }
}

async fn load_engine_global_config(
    config_dir: &PathBuf,
    cmdline: &CommandLine,
) -> (SchedulerConfig, HooksConfig, TerminalSecurityConfig) {
    let path = if cmdline.privacy_yaml.is_empty() {
        config_dir.join("privacy.yaml")
    } else {
        crate::files_correction::canonical_path(cmdline.privacy_yaml.clone())
    };
    let config = match tokio::fs::read_to_string(&path).await {
        Ok(content) => {
            serde_yaml::from_str::<EngineGlobalConfig>(&content).unwrap_or_else(|error| {
                tracing::warn!(
                    "failed to parse engine global config from {}: {error}",
                    path.display()
                );
                EngineGlobalConfig::default()
            })
        }
        Err(error) => {
            tracing::warn!(
                "failed to read engine global config from {}: {error}",
                path.display()
            );
            EngineGlobalConfig::default()
        }
    };
    let scheduler = config
        .scheduler
        .with_startup_overrides(cmdline.no_scheduler);
    (scheduler, config.hooks, config.terminal_security)
}

impl ShutdownAccess for GlobalContext {
    fn shutdown_flag(&self) -> Arc<AtomicBool> {
        self.shutdown_flag.clone()
    }
}

impl PathsAccess for GlobalContext {
    fn cache_dir(&self) -> PathBuf {
        self.cache_dir.clone()
    }

    fn config_dir(&self) -> PathBuf {
        self.config_dir.clone()
    }

    fn workspace_folders(&self) -> Vec<PathBuf> {
        self.documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone()
    }
}

impl HttpClientAccess for GlobalContext {
    fn http_client(&self) -> reqwest::Client {
        self.http_client.clone()
    }
}

pub(crate) const CAPS_RELOAD_BACKOFF: u64 = 60; // seconds
pub(crate) const CAPS_BACKGROUND_RELOAD: u64 = 3600; // seconds

fn provider_caps_revisions(
    providers: &crate::providers::ProviderRegistry,
) -> Arc<HashMap<String, u64>> {
    Arc::new(
        providers
            .iter()
            .filter_map(|(id, _)| {
                providers
                    .instance_caps_revision(id)
                    .map(|revision| (id.to_owned(), revision))
            })
            .collect(),
    )
}

fn published_custom_pricing(
    caps: &CodeAssistantCaps,
    providers: &ProviderRegistry,
) -> HashMap<String, refact_core::provider_types::ModelPricing> {
    caps.chat_models
        .values()
        .filter_map(|record| {
            let id = &record.base.id;
            let (provider, model) = id.split_once('/')?;
            let price = providers.get(provider)?.custom_model_pricing(model)?;
            Some((id.clone(), price))
        })
        .collect()
}

impl PublishedChatCaps {
    pub(crate) fn effective_project_root(&self) -> Option<&Path> {
        self.project_defaults.root.as_deref()
    }

    pub(crate) async fn project_defaults_for(
        &self,
        root: Option<&Path>,
    ) -> Arc<crate::caps::ProjectDefaults> {
        if self.project_defaults.root.as_deref() == root {
            return self.project_defaults.clone();
        }
        let root = root.map(Path::to_path_buf);
        let cell = self
            .other_project_defaults
            .lock()
            .entry(root.clone())
            .or_default()
            .clone();
        cell.get_or_init(|| async { Arc::new(crate::caps::ProjectDefaults::load(root).await) })
            .await
            .clone()
    }

    pub(crate) fn for_project(
        &self,
        project: &crate::caps::ProjectDefaults,
    ) -> Arc<CodeAssistantCaps> {
        if self.project_defaults.root == project.root {
            return self.caps.clone();
        }
        // A commit may re-read a newer publication after staging project defaults off-lock.
        // Do not cache those older overrides on the newer publication.
        let cacheable = self
            .other_project_defaults
            .lock()
            .get(&project.root)
            .and_then(|cell| cell.get())
            .is_some_and(|owned| std::ptr::eq(&**owned, project));
        let project_caps = || {
            let mut caps = (*self.caps).clone();
            self.global_defaults.apply(&mut caps, &project.overrides);
            Arc::new(caps)
        };
        if cacheable {
            self.project_caps
                .lock()
                .entry(project.root.clone())
                .or_insert_with(project_caps)
                .clone()
        } else {
            project_caps()
        }
    }
}

impl GlobalContext {
    /// Publishes `caps` unless the current publication was built from newer discovery.
    fn publish_chat_caps(&self, caps: PublishedChatCaps) -> bool {
        let _publication = self.chat_caps_publication.write();
        if self
            .published_chat_caps
            .load()
            .as_ref()
            .is_some_and(|current| current.discovery_sequence > caps.discovery_sequence)
        {
            return false;
        }
        self.published_chat_caps.store(Some(Arc::new(caps)));
        self.tool_catalog_generations.advance_capabilities();
        true
    }

    #[cfg(test)]
    pub(crate) fn hold_chat_caps_publication(&self) -> parking_lot::RwLockWriteGuard<'_, ()> {
        self.chat_caps_publication.write()
    }

    pub(crate) fn chat_caps_publication_busy(&self) -> bool {
        self.chat_caps_publication.try_read().is_none()
    }

    pub(crate) fn try_pin_chat_caps(
        &self,
        matches: impl FnOnce(&PublishedChatCaps) -> bool,
    ) -> Option<parking_lot::RwLockReadGuard<'_, ()>> {
        self.try_pin_chat_caps_distinguishing_busy(matches)
            .ok()
            .flatten()
    }

    pub(crate) fn try_pin_chat_caps_distinguishing_busy(
        &self,
        matches: impl FnOnce(&PublishedChatCaps) -> bool,
    ) -> Result<Option<parking_lot::RwLockReadGuard<'_, ()>>, ()> {
        let publication = self.chat_caps_publication.try_read().ok_or(())?;
        Ok(self
            .published_chat_caps
            .load()
            .as_deref()
            .is_some_and(matches)
            .then_some(publication))
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static AFTER_STARTUP_CAPS_PROBE: fn(&GlobalContext);
}

/// Publish configured models from local state before chat traffic can arrive.
/// Do not populate CapsState: its first full rebuild must still run discovery.
pub(crate) async fn publish_startup_local_chat_caps(gcx: &Arc<GlobalContext>) {
    if gcx.published_chat_caps.load().is_some() || gcx.shutdown.is_cancelled() {
        return;
    }
    let _startup = gcx.startup_chat_caps.lock().await;
    if gcx.published_chat_caps.load().is_some() || gcx.shutdown.is_cancelled() {
        return;
    }
    let probe = caps_config_probe(gcx).await;
    #[cfg(test)]
    let _ = AFTER_STARTUP_CAPS_PROBE.try_with(|hook| hook(gcx));
    // Provider copies, revisions, auth epochs and settings digests from one registry read.
    let (local_providers, authorities, provider_snapshot, settings) = {
        let providers = gcx.providers.read().await;
        let provider_snapshot = providers
            .iter()
            .map(|(id, provider)| (id.to_owned(), provider.clone_box()))
            .collect::<HashMap<_, _>>();
        let settings = providers
            .iter()
            .filter_map(|(id, _)| Some((id.to_owned(), providers.settings_authority(id)?)))
            .collect::<HashMap<_, _>>();
        (
            provider_copies(&providers),
            provider_caps_revisions(&providers),
            provider_snapshot,
            settings,
        )
    };
    let defaults = refact_core::provider_types::ProviderDefaults::load(&gcx.config_dir)
        .await
        .unwrap_or_default();
    let (mut caps, _, global_defaults, project_defaults) =
        match crate::caps::project_local_caps(gcx.clone(), local_providers, None, defaults).await {
            Ok(caps) => caps,
            Err(error) => {
                tracing::warn!("Failed to publish startup local model capabilities: {error}");
                return;
            }
        };
    // Each model's authority under the provider state the caps were projected from, keyed
    // on the id its provider lists and selects it by.
    let model_authorities: HashMap<_, _> = caps
        .chat_models
        .iter()
        .filter_map(|(id, record)| {
            let (instance, _) = id.split_once('/')?;
            let provider = provider_snapshot.get(instance)?;
            let model = crate::caps::provider_model_id(&record.base);
            Some((
                id.clone(),
                settings.get(instance)?.model(provider.as_ref(), model),
            ))
        })
        .collect();
    stamp_chat_models(&mut caps, &authorities, &model_authorities);
    let provider_settings = settings
        .iter()
        .map(|(id, settings)| (id.clone(), settings.whole()))
        .collect();
    let _publication = gcx.chat_caps_publication.write();
    if gcx.published_chat_caps.load().is_some() || gcx.shutdown.is_cancelled() {
        return;
    }
    gcx.published_chat_caps
        .store(Some(Arc::new(PublishedChatCaps {
            custom_pricing: caps
                .chat_models
                .keys()
                .filter_map(|id| {
                    let (provider, model) = id.split_once('/')?;
                    Some((
                        id.clone(),
                        provider_snapshot
                            .get(provider)?
                            .custom_model_pricing(model)?,
                    ))
                })
                .collect(),
            caps: Arc::new(caps),
            raw_project_root: probe.project_root,
            global_defaults,
            project_defaults: Arc::new(project_defaults),
            other_project_defaults: Default::default(),
            project_caps: Default::default(),
            provider_revisions: authorities,
            model_authorities: Arc::new(model_authorities),
            provider_settings: Arc::new(provider_settings),
            discovery_sequence: 0,
        })));
    gcx.tool_catalog_generations.advance_capabilities();
}

/// A local projection to publish as dispatchable chat caps.
pub(crate) struct LocalPublication {
    pub(crate) caps: CodeAssistantCaps,
    pub(crate) global_defaults: crate::caps::RootNeutralDefaults,
    pub(crate) project_defaults: crate::caps::ProjectDefaults,
    pub(crate) raw_project_root: Option<PathBuf>,
    /// The discovery the projection reused.
    pub(crate) discovery_sequence: u64,
}

impl GlobalContext {
    /// Whether published chat caps were stamped from another provider state.
    pub(crate) fn published_chat_caps_stale(&self, providers: &ProviderRegistry) -> bool {
        self.published_chat_caps
            .load()
            .as_ref()
            .is_some_and(|published| {
                *published.provider_revisions != *provider_caps_revisions(providers)
                    || *published.provider_settings != *provider_settings(providers)
            })
    }

    /// Publishes a local projection as dispatchable chat caps, stamped with the provider
    /// revisions of the registry state it was projected from. Its records were built and
    /// stamped under that state, so nothing is restamped here. Refused when the current
    /// publication was built from newer discovery.
    pub(crate) fn publish_local_chat_caps(
        &self,
        publication: LocalPublication,
        providers: &ProviderRegistry,
    ) -> bool {
        let LocalPublication {
            mut caps,
            global_defaults,
            project_defaults,
            raw_project_root,
            discovery_sequence,
        } = publication;
        let authorities = provider_caps_revisions(providers);
        let model_authorities = model_authorities(&caps, providers);
        stamp_chat_models(&mut caps, &authorities, &model_authorities);
        self.publish_chat_caps(PublishedChatCaps {
            custom_pricing: published_custom_pricing(&caps, providers),
            model_authorities,
            caps: Arc::new(caps),
            raw_project_root,
            global_defaults,
            project_defaults: Arc::new(project_defaults),
            other_project_defaults: Default::default(),
            project_caps: Default::default(),
            provider_revisions: authorities,
            provider_settings: provider_settings(providers),
            discovery_sequence,
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CapsConfigProbe {
    pub generation: u64,
    full_discovery_generation: u64,
    provider_revision: u64,
    project_root: Option<PathBuf>,
}

async fn caps_config_probe(gcx: &Arc<GlobalContext>) -> CapsConfigProbe {
    let project_root = crate::files_correction::get_raw_project_dirs(gcx.clone())
        .await
        .into_iter()
        .next();
    let providers = gcx.providers.read().await;
    let (generation, full_discovery_generation) = gcx.client_state_refresh.caps_generations();
    CapsConfigProbe {
        generation,
        full_discovery_generation,
        provider_revision: providers.caps_revision(),
        project_root,
    }
}

pub async fn migrate_to_config_folder(config_dir: &PathBuf, cache_dir: &PathBuf) -> io::Result<()> {
    let mut entries = tokio::fs::read_dir(cache_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
        let file_type = entry.file_type().await?;
        if file_type.is_file() && file_name.eq_ignore_ascii_case("privacy.yaml") {
            let source = cache_dir.join("privacy.yaml");
            let destination = config_dir.join("privacy.yaml");
            if migrate_legacy_privacy(&source, &destination).await? {
                tracing::info!(
                    "migrated privacy policy to {:?}, retaining {:?}",
                    destination,
                    source
                );
            }
            continue;
        }
        let is_yaml_cfg =
            file_type.is_file() && path.extension().and_then(|e| e.to_str()) == Some("yaml");
        if is_yaml_cfg {
            let new_path = config_dir.join(&file_name);
            if new_path.exists() {
                tracing::info!(
                    "cannot migrate {:?} to {:?}: destination exists",
                    path,
                    new_path
                );
                continue;
            }
            tokio::fs::rename(&path, &new_path).await?;
            tracing::info!("migrated {:?} to {:?}", path, new_path);
        }
    }

    Ok(())
}

async fn migrate_legacy_privacy(source: &Path, destination: &Path) -> io::Result<bool> {
    match tokio::fs::symlink_metadata(destination).await {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;

            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
        }
        let mut file = match options.open(&source) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            file => file?,
        };
        let before = file.metadata()?;
        if !is_regular_privacy_source(&before) {
            return Err(io::Error::other(
                "legacy privacy policy is not a regular file",
            ));
        }
        crate::yaml_configs::create_configs::publish_private_privacy(&destination, |staged| {
            let copied = io::copy(&mut file, staged)?;
            let current = std::fs::symlink_metadata(&source)?;
            if copied != before.len() || !same_privacy_source(&before, &current)? {
                return Err(io::Error::other(
                    "legacy privacy policy changed during migration",
                ));
            }
            Ok(())
        })
    })
    .await
    .map_err(io::Error::other)?
}

fn is_regular_privacy_source(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        if meta.file_attributes() & 0x0400 != 0 {
            // FILE_ATTRIBUTE_REPARSE_POINT
            return false;
        }
    }
    meta.is_file()
}

fn same_privacy_source(
    before: &std::fs::Metadata,
    current: &std::fs::Metadata,
) -> io::Result<bool> {
    if !is_regular_privacy_source(current) {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (
            current.dev(),
            current.ino(),
            current.ctime(),
            current.ctime_nsec(),
        ) {
            return Ok(false);
        }
    }
    Ok(before.len() == current.len() && before.modified()? == current.modified()?)
}

#[cfg(not(target_os = "windows"))]
pub fn get_app_searchable_id(workspace_folders: &[PathBuf]) -> String {
    let mac = pnet_datalink::interfaces()
        .into_iter()
        .find(|iface: &pnet_datalink::NetworkInterface| !iface.is_loopback() && iface.mac.is_some())
        .and_then(|iface| iface.mac)
        .map(|mac| mac.to_string().replace(":", ""))
        .unwrap_or_else(|| "no-mac".to_string());

    let folders = workspace_folders
        .iter()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join(";");

    format!("{}-{}", mac, folders)
}

#[cfg(target_os = "windows")]
pub fn get_app_searchable_id(workspace_folders: &[PathBuf]) -> String {
    use winreg::enums::*;
    use winreg::RegKey;
    let machine_guid = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey("SOFTWARE\\Microsoft\\Cryptography")
        .and_then(|key| key.get_value::<String, _>("MachineGuid"))
        .unwrap_or_else(|_| "no-machine-guid".to_string());
    let folders = workspace_folders
        .iter()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join(";");
    format!("{}-{}", machine_guid, folders)
}

pub async fn try_load_caps_quickly_if_not_present(
    gcx: Arc<GlobalContext>,
    max_age_seconds: u64,
) -> Result<Arc<CodeAssistantCaps>, ScratchError> {
    if let Some(scoped) = Box::pin(crate::chat::scoped_cached_caps(&gcx)).await {
        return scoped;
    }
    let probe = gcx.providers.try_read().ok().and_then(|providers| {
        let roots = gcx.documents_state.workspace_folders.try_lock().ok()?;
        let (generation, full_discovery_generation) = gcx.client_state_refresh.caps_generations();
        Some(CapsConfigProbe {
            generation,
            full_discovery_generation,
            provider_revision: providers.caps_revision(),
            project_root: roots.first().cloned(),
        })
    });
    let state = gcx.caps_state.try_read().ok();
    if !matches!((&probe, &state), (Some(probe), Some(state)) if state.caps.is_some()
        && !caps_refresh_due(&gcx, state, probe, caps_clock(), max_age_seconds))
    {
        gcx.client_state_refresh
            .request_caps_refresh(max_age_seconds);
    }
    state
        .as_ref()
        .and_then(|state| state.caps.clone())
        .or_else(|| {
            gcx.published_chat_caps
                .load_full()
                .map(|published| published.caps.clone())
        })
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Model capabilities are not available yet".into(),
            )
        })
}

fn caps_refresh_due(
    gcx: &GlobalContext,
    state: &CapsState,
    probe: &CapsConfigProbe,
    now: u64,
    max_age_seconds: u64,
) -> bool {
    let max_age = if max_age_seconds > 0 {
        max_age_seconds
    } else {
        CAPS_BACKGROUND_RELOAD
    };
    gcx.caps_config_probe.lock().unwrap().as_ref() != Some(probe)
        || if state.last_error.is_empty() {
            state.last_attempted_ts.saturating_add(max_age) < now
        } else {
            state.last_attempted_ts.saturating_add(CAPS_RELOAD_BACKOFF) <= now
        }
}

pub async fn refresh_caps_if_needed(
    gcx: &Arc<GlobalContext>,
    max_age_seconds: u64,
) -> Result<Arc<CodeAssistantCaps>, ScratchError> {
    let reader = gcx.caps_state.read().await.reading_lock.clone();
    let _reader = reader.lock().await;
    let now = caps_clock();
    let probe = caps_config_probe(gcx).await;
    let (previous, reuse_revisions) = {
        let state = gcx.caps_state.read().await;
        if gcx.client_state_refresh.caps_generation() != probe.generation {
            return Err(stale_caps_load());
        }
        if gcx.caps_config_probe.lock().unwrap().as_ref() == Some(&probe)
            && !state.last_error.is_empty()
            && state.last_attempted_ts.saturating_add(CAPS_RELOAD_BACKOFF) > now
        {
            return Err(ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                state.last_error.clone(),
            ));
        }
        if state.last_error.is_empty()
            && !caps_refresh_due(gcx, &state, &probe, now, max_age_seconds)
        {
            if let Some(caps) = &state.caps {
                return Ok(caps.clone());
            }
        }
        let reuse_revisions = (state.last_error.is_empty()
            && gcx
                .caps_config_probe
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|previous| {
                    previous != &probe
                        && previous.full_discovery_generation == probe.full_discovery_generation
                        && previous.project_root == probe.project_root
                }))
        .then(|| state.provider_revisions.clone());
        (state.caps.clone(), reuse_revisions)
    };
    rebuild_caps(gcx, probe, now, previous, reuse_revisions.as_deref()).await
}

fn caps_clock() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn stale_caps_load() -> ScratchError {
    ScratchError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "Model configuration changed while resolving capabilities; retry shortly".into(),
    )
}

fn stable_cached_caps(
    gcx: &GlobalContext,
    state: &CapsState,
    probe: &CapsConfigProbe,
) -> Option<Arc<CodeAssistantCaps>> {
    if gcx.caps_config_probe.lock().unwrap().as_ref() != Some(probe) {
        return None;
    }
    state.caps.clone()
}

pub(crate) fn caps_snapshot_is_current(
    gcx: &GlobalContext,
    generation: u64,
    expected: &Arc<CodeAssistantCaps>,
) -> bool {
    let Ok(workspace) = gcx.documents_state.workspace_folders.try_lock() else {
        return false;
    };
    let Ok(providers) = gcx.providers.try_read() else {
        return false;
    };
    let Ok(state) = gcx.caps_state.try_read() else {
        return false;
    };
    let (_, full_discovery_generation) = gcx.client_state_refresh.caps_generations();
    let probe = CapsConfigProbe {
        generation,
        full_discovery_generation,
        provider_revision: providers.caps_revision(),
        project_root: workspace.first().cloned(),
    };
    state.last_error.is_empty()
        && state
            .caps
            .as_ref()
            .is_some_and(|caps| Arc::ptr_eq(caps, expected))
        && gcx
            .caps_config_probe
            .try_lock()
            .is_ok_and(|current| current.as_ref() == Some(&probe))
        && gcx.client_state_refresh.caps_generation() == generation
}

pub(crate) fn refresh_restored_oauth_caps(gcx: Arc<GlobalContext>, provider_id: String) {
    tokio::spawn(async move {
        let generation = gcx.client_state_refresh.caps_generation();
        let reader = gcx.caps_state.read().await.reading_lock.clone();
        let _reading = reader.lock().await;
        if gcx.client_state_refresh.caps_generation() != generation {
            return;
        }
        let now = caps_clock();
        let probe = caps_config_probe(&gcx).await;
        let previous = {
            let state = gcx.caps_state.read().await;
            let Some(caps) = stable_cached_caps(&gcx, &state, &probe) else {
                return;
            };
            if caps.chat_models.keys().any(|id| {
                id.split_once('/')
                    .is_some_and(|(provider, _)| provider == provider_id)
            }) {
                return;
            }
            caps
        };
        let _ = rebuild_caps(&gcx, probe, now, Some(previous), None).await;
    });
}

async fn rebuild_caps(
    gcx: &Arc<GlobalContext>,
    probe: CapsConfigProbe,
    now: u64,
    previous: Option<Arc<CodeAssistantCaps>>,
    reuse_revisions: Option<&HashMap<String, u64>>,
) -> Result<Arc<CodeAssistantCaps>, ScratchError> {
    if probe.generation != gcx.client_state_refresh.caps_generation() {
        return Err(stale_caps_load());
    }
    let discovered = discovery_stamps(&*gcx.providers.read().await);
    let reuse = previous.as_deref().zip(reuse_revisions);
    let result = crate::caps::load_caps(gcx.clone(), reuse).await;
    publish_caps_rebuild(gcx, probe, now, previous, discovered, result).await
}

pub(crate) type DiscoveryStamps = HashMap<String, ([u8; 32], Option<u64>)>;

/// Per instance: the discovery identity and OAuth auth epoch of the committed providers.
pub(crate) fn discovery_stamps(providers: &ProviderRegistry) -> DiscoveryStamps {
    providers
        .iter()
        .filter_map(|(id, _)| {
            let identity = providers.settings_authority(id)?.discovery();
            Some((
                id.to_owned(),
                (identity, dispatch_auth_epoch(providers, id)),
            ))
        })
        .collect()
}

async fn publish_caps_rebuild(
    gcx: &Arc<GlobalContext>,
    probe: CapsConfigProbe,
    now: u64,
    previous: Option<Arc<CodeAssistantCaps>>,
    discovered: DiscoveryStamps,
    result: Result<
        (
            Arc<CodeAssistantCaps>,
            crate::caps::RootNeutralDefaults,
            crate::caps::ProjectDefaults,
        ),
        String,
    >,
) -> Result<Arc<CodeAssistantCaps>, ScratchError> {
    if caps_config_probe(gcx).await != probe {
        return Err(stale_caps_load());
    }
    let metadata = result
        .as_ref()
        .ok()
        .map(|(caps, _, _)| crate::client_state::CapsMetadata::from_caps(caps));
    let providers = gcx.providers.read().await;
    if providers.caps_revision() != probe.provider_revision {
        return Err(stale_caps_load());
    }
    let mut state = gcx.caps_state.write().await;
    let mut outcome = Err(stale_caps_load());
    let mut published = false;
    let generation = probe.generation;
    gcx.client_state_refresh
        .with_current_caps(probe.generation, || {
            if let Some(previous) = &previous {
                if state
                    .caps
                    .as_ref()
                    .is_none_or(|current| !Arc::ptr_eq(current, previous))
                {
                    return;
                }
            }
            state.last_attempted_ts = now;
            *gcx.caps_config_probe.lock().unwrap() = Some(probe.clone());
            outcome = match result {
                Ok((mut caps, global_defaults, project_defaults)) => {
                    let authorities = provider_caps_revisions(&providers);
                    let model_authorities = model_authorities(&caps, &providers);
                    stamp_chat_models(Arc::make_mut(&mut caps), &authorities, &model_authorities);
                    // Discovery stays reusable only for providers it ran against unchanged.
                    let current = discovery_stamps(&providers);
                    let discovered = discovered
                        .into_iter()
                        .filter(|(id, stamp)| current.get(id) == Some(stamp))
                        .collect();
                    let discovery_sequence = gcx
                        .client_state_refresh
                        .remember_discovery(caps.clone(), discovered);
                    state.caps = Some(caps.clone());
                    // Inventory reuse must notice selection edits; published send pins intentionally need not.
                    state.provider_revisions = Arc::new(providers.instance_revisions().clone());
                    state.loaded_project_root = Some(probe.project_root.clone());
                    state.last_error.clear();
                    gcx.publish_chat_caps(PublishedChatCaps {
                        caps: caps.clone(),
                        raw_project_root: probe.project_root,
                        global_defaults,
                        project_defaults: Arc::new(project_defaults),
                        other_project_defaults: Default::default(),
                        project_caps: Default::default(),
                        provider_revisions: authorities,
                        model_authorities,
                        provider_settings: provider_settings(&providers),
                        discovery_sequence,
                        custom_pricing: published_custom_pricing(&caps, &providers),
                    });
                    if let Some(metadata) = metadata {
                        gcx.client_state
                            .publish(crate::client_state::SectionUpdate::Caps(metadata));
                    }
                    published = true;
                    Ok(caps)
                }
                Err(e) => {
                    error!("caps fetch failed: {:?}", e);
                    state.last_error = format!("caps fetch failed: {}", e);
                    if state.caps.is_none() {
                        gcx.client_state.publish_caps_unavailable_if_absent();
                    }
                    Err(ScratchError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        state.last_error.clone(),
                    ))
                }
            };
        });
    drop(state);
    drop(providers);
    if let Ok(caps) = &outcome {
        if published {
            crate::tokens::prewarm_tokenizers(gcx.clone(), caps.clone(), generation);
        }
    }
    outcome
}

pub async fn block_until_signal(
    ask_shutdown_receiver: std::sync::mpsc::Receiver<String>,
    gcx: &GlobalContext,
) {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let sigterm = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let sigterm = std::future::pending::<()>();

    #[cfg(unix)]
    let sigusr1 = async {
        signal::unix::signal(signal::unix::SignalKind::user_defined1())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let sigusr1 = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("SIGINT signal received");
        },
        _ = sigterm => {
            info!("SIGTERM signal received");
        },
        _ = sigusr1 => {
            info!("SIGUSR1 signal received");
        },
        _ = tokio::task::spawn_blocking(move || {
            let _ = ask_shutdown_receiver.recv();
        }) => {
            info!("graceful shutdown requested");
        }
    }
    gcx.request_shutdown();
}

pub(crate) fn build_shared_http_client_builder(insecure: bool) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(insecure)
        .connect_timeout(Duration::from_secs(15))
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .pool_idle_timeout(Some(Duration::from_secs(300)))
        .http2_keep_alive_interval(Some(Duration::from_secs(20)))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
}

pub async fn create_global_context(
    cache_dir: PathBuf,
    config_dir: PathBuf,
    cmdline: CommandLine,
) -> Result<(Arc<GlobalContext>, std::sync::mpsc::Receiver<String>), String> {
    let workspace_dirs = if cmdline.workspace_folder.is_empty() {
        Vec::new()
    } else {
        vec![crate::privacy::resolve_submitted_workspace_root(
            &cache_dir,
            std::path::Path::new(&cmdline.workspace_folder),
        )?]
    };
    let (ask_shutdown_sender, ask_shutdown_receiver) = std::sync::mpsc::channel::<String>();
    let cmdline = cmdline.with_daemon_auth_token_from_env();
    let http_client = build_shared_http_client_builder(cmdline.insecure)
        .build()
        .unwrap();
    let (scheduler_config, hooks_config, terminal_security_config) =
        load_engine_global_config(&config_dir, &cmdline).await;
    // Request paths only read customization; shipped defaults are installed here.
    if let Err(error) =
        crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all(&config_dir)
            .await
    {
        tracing::warn!("{error}");
    }
    let trajectory_settings_path = crate::runtime_settings::settings_path(&config_dir);
    let trajectory_settings = crate::runtime_settings::load_from_path(&trajectory_settings_path)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!("{error}");
            crate::runtime_settings::TrajectoryRuntimeSettings::default()
        });
    crate::runtime_settings::install_startup(trajectory_settings);

    let user_activity_project_root = workspace_dirs
        .first()
        .cloned()
        .unwrap_or_else(|| cache_dir.clone());
    let user_activity = refact_buddy_core::user_activity::UserActivityRing::load(
        user_activity_project_root.as_path(),
    )
    .await;
    let agents_root = user_activity_project_root
        .join(".refact")
        .join("background_agents");
    let agents = BackgroundAgentRegistry::with_question_limits(
        agents_root,
        crate::questions::limits_from_settings(),
    )
    .await
    .unwrap_or_else(|error| panic!("failed to initialize background agent registry: {error}"));
    let attention = Arc::new(
        crate::attention::AttentionBudget::from_settings(agents.questions().clone())
            .unwrap_or_else(|error| panic!("failed to initialize attention budget: {error}")),
    );
    let providers = load_providers_from_config(&config_dir, &http_client)
        .await
        .unwrap_or_default();
    let cx = GlobalContext {
        shutdown_flag: Arc::new(AtomicBool::new(false)),
        shutdown: CancellationToken::new(),
        goal_report_archives: Default::default(),
        lsp_tcp_client_count: Arc::new(AtomicUsize::new(0)),
        exec_registry: Arc::new(ExecRegistry::new()),
        desktop: Default::default(),
        editor_links: Default::default(),
        feeds: Default::default(),
        feed_archive: Default::default(),
        automation: Default::default(),
        tool_jobs: crate::tool_jobs::JobRuntime::with_namespace(
            cache_dir.clone(),
            256,
            crate::tool_jobs::RESULT_RETENTION_BYTES,
        ),
        python_tool: Arc::new(Default::default()),
        slots: Default::default(),
        card_verifier_tasks: Arc::new(AMutex::new(tokio::task::JoinSet::new())),
        card_verifiers_shutting_down: AtomicBool::new(false),
        card_verifier_shutdown: CancellationToken::new(),
        card_verifier_requests: StdMutex::new(HashMap::new()),
        cmdline: cmdline.clone(),
        http_client: http_client.clone(),
        goal_http_client: Default::default(),
        event_bus: Arc::new(crate::event_bus_core::hub::Hub::new()),
        integrations_state: Default::default(),
        hook_catalog: Default::default(),
        provider_oauth_attempts: Default::default(),
        event_bus_instance_id: crate::event_bus_core::instance_id(&cmdline),
        draft_settings: Default::default(),
        event_bus_started: AtomicBool::new(false),
        http_listening: tokio::sync::watch::channel(false).0,
        bound_local_http_port: Default::default(),
        event_bus_notifications: parking_lot::Mutex::default(),
        client_state: Arc::new(crate::client_state::ClientStateHub::new()),
        client_state_refresh: Arc::default(),
        cache_dir,
        config_dir: config_dir.clone(),
        caps_state: Arc::new(ARwLock::new(CapsState {
            caps: None,
            provider_revisions: Default::default(),
            reading_lock: Arc::new(AMutex::<bool>::new(false)),
            last_error: String::new(),
            last_attempted_ts: 0,
            models_dev_startup_refresh_attempted: false,
            loaded_project_root: None,
        })),
        published_chat_caps: Default::default(),
        chat_caps_publication: Default::default(),
        startup_chat_caps: Default::default(),
        caps_config_probe: Arc::new(StdMutex::new(None)),
        tokenizer_prewarm: Default::default(),
        tokenizer_state: Arc::new(StdRwLock::new(TokenizerState {
            map: HashMap::new(),
            download_locks: Arc::new(StdMutex::new(HashMap::new())),
        })),
        codegraph: Arc::new(AMutex::new(None)),
        codegraph_error: Arc::new(StdMutex::new(String::new())),
        ask_shutdown_sender: Arc::new(StdMutex::new(ask_shutdown_sender)),
        documents_state: DocumentsState::new(Vec::new()).await,
        at_commands_preview_cache: Arc::new(AMutex::new(AtCommandsPreviewCache::new())),
        privacy_settings: Arc::new(StdRwLock::new(Arc::new(PrivacySettings::default()))),
        privacy_policy_load: Arc::new(StdRwLock::new(refact_privacy::PolicyLoad {
            error: Some("privacy policy has not been loaded".into()),
            ..Default::default()
        })),
        privacy_policy_io: AMutex::new(0),
        privacy_commit: Default::default(),
        privacy_classification: Default::default(),
        filename_privacy: Default::default(),
        file_index: Arc::new(crate::file_index::FileIndex::default()),
        privacy_match_counts: Arc::new(StdRwLock::new(Default::default())),
        indexing_everywhere: Arc::new(StdRwLock::new(Arc::new(
            crate::files_blocklist::IndexingEverywhere::default(),
        ))),
        integration_sessions: Arc::new(AMutex::new(HashMap::new())),
        browser_runtimes: Arc::new(AMutex::new(HashMap::new())),
        git_operations_abort_flag: Arc::new(AtomicBool::new(false)),
        app_searchable_id: Arc::new(StdMutex::new(get_app_searchable_id(&workspace_dirs))),
        trajectory_events_tx: Some(tokio::sync::broadcast::channel(1024).0),
        workspace_changed_tx: Some(tokio::sync::broadcast::channel(16).0),
        task_events_tx: Some(tokio::sync::broadcast::channel(1024).0),
        task_events_seq: Some(Arc::new(std::sync::atomic::AtomicU64::new(0))),
        task_monitor_changed: Default::default(),
        notification_events_tx: Some(tokio::sync::broadcast::channel(256).0),
        chat_sessions: crate::chat::create_sessions_map(),
        trajectory_index_coordinator: Arc::new(
            crate::chat::trajectory_index::TrajectoryIndexCoordinator::new(),
        ),
        performance_telemetry: crate::chat::perf_diagnostics::process_telemetry(),
        project_registry_cache: Arc::new(StdRwLock::new(RegistryCacheManager::new())),
        provider_dispatch_authority: providers.dispatch_authority(),
        providers: Arc::new(ARwLock::new(providers)),
        quota_cache: Arc::new(AMutex::new(ProviderQuotaCache::default())),
        knowledge_index: Arc::new(AMutex::new(KnowledgeIndex::empty())),
        enrichment_cache: Arc::new(crate::knowledge::enrichment::EnrichmentCache::default()),
        enrichment_generation: Arc::new(AtomicU64::new(0)),
        knowledge_generation: Arc::new(AtomicU64::new(0)),
        llm_stats_sender: Arc::new(StdMutex::new(None)),
        ext_cache_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        skill_review_stages: Default::default(),
        tool_catalog_generations: Arc::new(ToolCatalogGenerations::default()),
        tool_catalog_cache: Arc::new(ToolCatalogCache::default()),
        buddy: Default::default(),
        operator_signal_projection: Arc::new(AMutex::new(Default::default())),
        buddy_events_tx: Some(tokio::sync::broadcast::channel(256).0),
        user_activity: Arc::new(AMutex::new(user_activity)),
        agents,
        attention,
        work_scheduler: Arc::new(refact_work_core::AdmissionScheduler::new(
            refact_work_core::coordination_settings(),
        )),
        agent_executions: Arc::new(Default::default()),
        work_views: Arc::new(Default::default()),
        work_boards: Arc::new(Default::default()),
        task_card_states: Arc::new(Default::default()),
        agent_approvals: refact_work_core::ApprovalRegistry::from_settings(),
        peer_grants: Default::default(),
        teams: Default::default(),
        broadcast_limits: Default::default(),
        wait_graph: Default::default(),
        scheduler_config,
        hooks_config,
        preamble_cache: Default::default(),
        committed_registries: Default::default(),
        prompt_hook_metadata: Default::default(),
        terminal_security_config,
        workspace_leases: Arc::new(StdMutex::new(Default::default())),
        lsp_workspace_lease_changes: AMutex::new(()),
    };
    let gcx = Arc::new(cx);
    if !workspace_dirs.is_empty() {
        crate::privacy::change_workspace_roots(&gcx, |roots| {
            *roots = workspace_dirs.clone();
            true
        })
        .await
        .map_err(|error| format!("CLI workspace roots remain unavailable: {error}"))?;
    }
    publish_startup_local_chat_caps(&gcx).await;
    crate::files_in_workspace::watcher_init(gcx.clone()).await;
    crate::client_state::refresh::publish_startup_modes(&gcx).await;
    crate::ext::hooks_runner::start_prompt_hook_warming(&gcx);
    crate::tokens::start_selection_warming(&gcx);
    let app_state = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    crate::chat::start_session_cleanup_task(app_state);
    crate::chat::start_trajectory_watcher(gcx.clone());
    Ok((gcx, ask_shutdown_receiver))
}

#[cfg(any(test, feature = "bench", feature = "test-support"))]
pub mod tests {
    use super::*;
    #[cfg(test)]
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub async fn install_stamped_caps(
        gcx: &Arc<GlobalContext>,
        caps: Arc<CodeAssistantCaps>,
        loaded_at: u64,
    ) {
        let probe = caps_config_probe(gcx).await;
        let root = crate::files_correction::get_project_dirs(gcx.clone())
            .await
            .into_iter()
            .next();
        let providers = gcx.providers.read().await;
        let mut state = gcx.caps_state.write().await;
        state.caps = Some(caps.clone());
        state.provider_revisions = Arc::new(providers.instance_revisions().clone());
        state.loaded_project_root = Some(probe.project_root.clone());
        state.last_attempted_ts = loaded_at;
        *gcx.caps_config_probe.lock().unwrap() = Some(probe.clone());
        gcx.publish_chat_caps(PublishedChatCaps {
            custom_pricing: published_custom_pricing(&caps, &providers),
            global_defaults: crate::caps::RootNeutralDefaults::new(
                &caps,
                caps.user_defaults.clone(),
                false,
            ),
            project_defaults: Arc::new(crate::caps::ProjectDefaults {
                root,
                ..Default::default()
            }),
            other_project_defaults: Default::default(),
            project_caps: Default::default(),
            model_authorities: model_authorities(&caps, &providers),
            caps,
            raw_project_root: probe.project_root,
            provider_revisions: provider_caps_revisions(&providers),
            provider_settings: provider_settings(&providers),
            discovery_sequence: gcx.client_state_refresh.discovery_sequence(),
        });
    }

    #[cfg(test)]
    pub(crate) fn republish_test_default_on_create(gcx: &GlobalContext) {
        let current = gcx.published_chat_caps.load_full().unwrap();
        if current.caps.defaults.chat_default_model == "test/second" {
            return;
        }
        let mut caps = (*current.caps).clone();
        caps.defaults.chat_default_model = "test/second".into();
        gcx.publish_chat_caps(PublishedChatCaps {
            caps: Arc::new(caps),
            raw_project_root: current.raw_project_root.clone(),
            global_defaults: current.global_defaults.clone(),
            project_defaults: current.project_defaults.clone(),
            other_project_defaults: Default::default(),
            project_caps: Default::default(),
            provider_revisions: current.provider_revisions.clone(),
            model_authorities: current.model_authorities.clone(),
            provider_settings: current.provider_settings.clone(),
            discovery_sequence: current.discovery_sequence,
            custom_pricing: current.custom_pricing.clone(),
        });
    }

    /// Republishes current caps with defaults that belong to no project root.
    #[cfg(test)]
    pub(crate) fn republish_without_project_defaults(gcx: &GlobalContext) {
        let current = gcx.published_chat_caps.load_full().unwrap();
        gcx.publish_chat_caps(PublishedChatCaps {
            caps: current.caps.clone(),
            raw_project_root: current.raw_project_root.clone(),
            global_defaults: current.global_defaults.clone(),
            project_defaults: Arc::new(crate::caps::ProjectDefaults::default()),
            other_project_defaults: Default::default(),
            project_caps: Default::default(),
            provider_revisions: current.provider_revisions.clone(),
            model_authorities: current.model_authorities.clone(),
            provider_settings: current.provider_settings.clone(),
            discovery_sequence: current.discovery_sequence,
            custom_pricing: current.custom_pricing.clone(),
        });
    }

    #[cfg(test)]
    pub(crate) fn republish_test_caps(gcx: &GlobalContext, change_selected: bool) {
        let current = gcx.published_chat_caps.load_full().unwrap();
        let mut caps = (*current.caps).clone();
        if change_selected {
            let record = Arc::make_mut(caps.chat_models.get_mut("test/second").unwrap());
            record.max_output_tokens = Some(record.max_output_tokens.unwrap_or(8192) - 1);
        }
        gcx.publish_chat_caps(PublishedChatCaps {
            caps: Arc::new(caps),
            raw_project_root: current.raw_project_root.clone(),
            global_defaults: current.global_defaults.clone(),
            project_defaults: current.project_defaults.clone(),
            other_project_defaults: Default::default(),
            project_caps: Default::default(),
            provider_revisions: current.provider_revisions.clone(),
            model_authorities: current.model_authorities.clone(),
            provider_settings: current.provider_settings.clone(),
            discovery_sequence: current.discovery_sequence,
            custom_pricing: current.custom_pricing.clone(),
        });
    }

    #[cfg(test)]
    pub(crate) async fn configure_local_test_models(gcx: &Arc<GlobalContext>, endpoint: String) {
        use crate::providers::{custom::CustomProvider, instance::ProviderInstance};
        use refact_core::provider_types::{CustomModelConfig, ProviderDefaults};

        let config = CustomModelConfig {
            n_ctx: Some(32_768),
            tokenizer: Some("fake".into()),
            ..Default::default()
        };
        gcx.providers
            .write()
            .await
            .add(Box::new(ProviderInstance::from_inner(
                "test",
                Box::new(CustomProvider {
                    chat_endpoint: endpoint,
                    enabled: true,
                    enabled_models: vec!["first".into(), "second".into()],
                    custom_models: [("first".into(), config.clone()), ("second".into(), config)]
                        .into(),
                    ..Default::default()
                }),
            )));
        let mut defaults = ProviderDefaults::default();
        defaults.chat.model = Some("test/first".into());
        defaults.save(&gcx.config_dir).await.unwrap();
    }

    #[tokio::test]
    async fn x1_legacy_agent_model_read_uses_committed_caps_while_discovery_is_held() {
        let gcx = make_test_gcx().await;
        configure_local_test_models(&gcx, "http://127.0.0.1:1/v1/chat/completions".into()).await;
        publish_startup_local_chat_caps(&gcx).await;
        assert!(gcx.published_chat_caps.load().is_some());
        assert!(gcx.caps_state.read().await.caps.is_none());
        let discovery = gcx.caps_state.read().await.reading_lock.clone();
        let _held = discovery.lock().await;
        let _provider_writer = gcx.providers.clone().write_owned().await;
        let _legacy_writer = gcx.caps_state.clone().write_owned().await;
        let mut reader = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            use crate::tools::task_tool_helpers::preflight_agent_model;
            use crate::tools::task_tool_helpers::resolve_agent_model;

            let model = resolve_agent_model(gcx.clone(), "test/first")
                .await
                .unwrap();
            preflight_agent_model(gcx.clone(), &model).await.unwrap();
            assert!(preflight_agent_model(gcx, "test/missing").await.is_err());
            model
        }));
        let model = tokio::time::timeout(Duration::from_secs(2), &mut reader)
            .await
            .expect("unscoped agent model checks must not wait for discovery")
            .unwrap();
        assert_eq!(model, "test/first");
    }

    /// Runs a full caps rebuild, discovery included, as the background refresh does.
    #[cfg(test)]
    pub(crate) async fn rebuild_for_test(
        gcx: &Arc<GlobalContext>,
    ) -> Result<Arc<CodeAssistantCaps>, ScratchError> {
        let probe = caps_config_probe(gcx).await;
        let previous = gcx.caps_state.read().await.caps.clone();
        rebuild_caps(gcx, probe, caps_clock(), previous, None).await
    }

    /// Publishes `caps` as a completed full rebuild, through the rebuild's publication path,
    /// as if discovery had run against the committed providers.
    #[cfg(test)]
    pub(crate) async fn publish_test_rebuild(
        gcx: &Arc<GlobalContext>,
        caps: CodeAssistantCaps,
    ) -> Result<Arc<CodeAssistantCaps>, ScratchError> {
        let probe = caps_config_probe(gcx).await;
        let root = crate::files_correction::get_project_dirs(gcx.clone())
            .await
            .into_iter()
            .next();
        let previous = gcx.caps_state.read().await.caps.clone();
        let discovered = discovery_stamps(&*gcx.providers.read().await);
        let global_defaults =
            crate::caps::RootNeutralDefaults::new(&caps, caps.user_defaults.clone(), false);
        let project_defaults = crate::caps::ProjectDefaults {
            root,
            ..Default::default()
        };
        let rebuilt = Ok((Arc::new(caps), global_defaults, project_defaults));
        publish_caps_rebuild(gcx, probe, caps_clock(), previous, discovered, rebuilt).await
    }

    #[tokio::test]
    async fn x1b_empty_uncontended_legacy_caps_skip_discovery() {
        let gcx = make_test_gcx().await;
        configure_local_test_models(&gcx, "http://127.0.0.1:1/v1/chat/completions".into()).await;
        publish_startup_local_chat_caps(&gcx).await;
        let expected = gcx.published_chat_caps.load_full().unwrap();
        assert!(gcx.caps_state.try_read().unwrap().caps.is_none());
        let discovery = gcx.caps_state.read().await.reading_lock.clone();
        let _discovery = discovery.lock().await;
        let actual = tokio::time::timeout(
            Duration::from_secs(2),
            try_load_caps_quickly_if_not_present(gcx, 0),
        )
        .await
        .expect("cold legacy read must not wait for discovery")
        .unwrap();
        assert!(Arc::ptr_eq(&expected.caps, &actual));
    }

    #[tokio::test]
    async fn current_caps_skip_discovery_lock_even_when_age_refresh_is_due() {
        let gcx = make_test_gcx().await;
        let caps = Arc::new(CodeAssistantCaps::default());
        install_stamped_caps(&gcx, caps.clone(), caps_clock() - 10).await;
        let reader = gcx.caps_state.read().await.reading_lock.clone();
        let _busy = reader.lock().await;
        let cached = tokio::time::timeout(
            Duration::from_secs(1),
            try_load_caps_quickly_if_not_present(gcx.clone(), 1),
        )
        .await
        .expect("a cached caps read must not wait for discovery")
        .unwrap();
        assert!(Arc::ptr_eq(&cached, &caps));
        assert!(Arc::ptr_eq(
            gcx.caps_state.read().await.caps.as_ref().unwrap(),
            &caps
        ));
    }

    #[tokio::test]
    async fn failed_caps_rebuild_leaves_the_published_snapshot_in_place() {
        let gcx = make_test_gcx().await;
        let caps = Arc::new(CodeAssistantCaps::default());
        install_stamped_caps(&gcx, caps.clone(), caps_clock()).await;
        crate::providers::http::invalidate_caps(gcx.clone()).await;
        let probe = caps_config_probe(&gcx).await;
        let result = publish_caps_rebuild(
            &gcx,
            probe,
            caps_clock(),
            Some(caps.clone()),
            Default::default(),
            Err("offline fixture".to_owned()),
        )
        .await;
        assert!(result.unwrap_err().message.contains("offline fixture"));
        assert!(Arc::ptr_eq(
            &crate::chat::test_published_caps(&gcx).await.unwrap(),
            &caps,
        ));
        let latest = try_load_caps_quickly_if_not_present(gcx, 0).await.unwrap();
        assert!(Arc::ptr_eq(&latest, &caps));
    }

    #[tokio::test]
    async fn privacy_migration_retains_legacy_and_preserves_existing_config() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let config = root.path().join("config");
        std::fs::create_dir(&cache).unwrap();
        std::fs::create_dir(&config).unwrap();
        let legacy = cache.join("privacy.yaml");
        let canonical = config.join("privacy.yaml");
        let original = b"privacy_rules:\n  blocked: ['*.private']\n";
        std::fs::write(&legacy, original).unwrap();

        migrate_to_config_folder(&config, &cache).await.unwrap();
        assert_eq!(std::fs::read(&legacy).unwrap(), original);
        assert_eq!(std::fs::read(&canonical).unwrap(), original);

        let updated_legacy = b"privacy_rules:\n  blocked: ['different.txt']\n";
        std::fs::write(&legacy, updated_legacy).unwrap();
        migrate_to_config_folder(&config, &cache).await.unwrap();
        assert_eq!(std::fs::read(&legacy).unwrap(), updated_legacy);
        assert_eq!(std::fs::read(&canonical).unwrap(), original);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn privacy_case_variants_use_only_the_protected_migration() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let config = root.path().join("config");
        std::fs::create_dir(&cache).unwrap();
        std::fs::create_dir(&config).unwrap();
        let variant = cache.join("Privacy.yaml");
        let canonical = config.join("privacy.yaml");
        let original = b"privacy_rules:\n  blocked: ['*.private']\n";
        std::fs::write(&variant, original).unwrap();
        std::fs::write(cache.join("indexing.yaml"), b"blocklist: []\n").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;

        if std::fs::symlink_metadata(cache.join("privacy.yaml")).is_ok() {
            let missing = root.path().join("missing.yaml");
            std::os::unix::fs::symlink(&missing, &canonical).unwrap();
            migrate_to_config_folder(&config, &cache).await.unwrap();
            assert_eq!(std::fs::read_link(&canonical).unwrap(), missing);
            assert!(std::fs::symlink_metadata(&missing).is_err());
            assert_eq!(std::fs::read(&variant).unwrap(), original);

            std::fs::remove_file(&canonical).unwrap();
            migrate_to_config_folder(&config, &cache).await.unwrap();
            assert_eq!(std::fs::read(&variant).unwrap(), original);
            assert_eq!(std::fs::read(&canonical).unwrap(), original);
            assert_eq!(mode(&canonical), 0o600);
        } else {
            migrate_to_config_folder(&config, &cache).await.unwrap();
            assert_eq!(std::fs::read(&variant).unwrap(), original);
            assert!(std::fs::symlink_metadata(config.join("Privacy.yaml")).is_err());
            assert!(std::fs::symlink_metadata(&canonical).is_err());

            let legacy = cache.join("privacy.yaml");
            let lowercase = b"privacy_rules:\n  blocked: ['*.lowercase']\n";
            std::fs::write(&legacy, lowercase).unwrap();
            migrate_to_config_folder(&config, &cache).await.unwrap();
            assert_eq!(std::fs::read(&legacy).unwrap(), lowercase);
            assert_eq!(std::fs::read(&canonical).unwrap(), lowercase);
            assert_eq!(mode(&canonical), 0o600);
            assert_eq!(std::fs::read(&variant).unwrap(), original);
            assert!(std::fs::symlink_metadata(config.join("Privacy.yaml")).is_err());
        }
        assert!(std::fs::symlink_metadata(cache.join("indexing.yaml")).is_err());
        assert_eq!(
            std::fs::read(config.join("indexing.yaml")).unwrap(),
            b"blocklist: []\n"
        );
    }

    #[test]
    fn test_engine_global_config_hooks_default_empty() {
        let cfg: EngineGlobalConfig =
            serde_yaml::from_str("scheduler:\n  enabled: true\n").unwrap();
        assert!(cfg.hooks.trusted_projects.is_empty());
    }

    #[cfg(test)]
    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn cli_workspace_returns_with_its_privacy_already_published() {
        // --workspace-folder is stored canonical.
        let temp = crate::test_paths::tempdir();
        let cache = temp.path().join("cache");
        let config = temp.path().join("config");
        let root = temp.path().join("workspace");
        tokio::fs::create_dir_all(&cache).await.unwrap();
        tokio::fs::create_dir_all(&config).await.unwrap();
        tokio::fs::create_dir_all(root.join(".refact"))
            .await
            .unwrap();
        tokio::fs::write(config.join("privacy.yaml"), "{}\n")
            .await
            .unwrap();
        tokio::fs::write(root.join(".refact/privacy.yaml"), "blocked: [secret.txt]\n")
            .await
            .unwrap();
        let cmdline = CommandLine::from_iter_safe([
            "cli-privacy-test",
            "--no-scheduler",
            "--workspace-folder",
            root.to_str().unwrap(),
        ])
        .unwrap();
        let (gcx, _) = create_global_context(cache, config, cmdline).await.unwrap();
        assert_eq!(
            *gcx.documents_state.workspace_folders.lock().unwrap(),
            vec![root.clone()]
        );
        let result = crate::privacy::filename_filter::check_paths(
            &gcx,
            &crate::privacy::records::provider_destination("test/model"),
            [root.join("secret.txt").as_path()],
        );
        assert!(
            matches!(
                result,
                Err(crate::privacy::filename_filter::PathCheckError::Denied(_))
            ),
            "CLI root was visible without its privacy policy: {result:?}"
        );
    }

    #[cfg(test)]
    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn two_engines_share_one_cache_dir() {
        let cache = tempfile::tempdir().unwrap();
        let mut contexts = Vec::new();
        for _ in 0..2 {
            let config = tempfile::tempdir().unwrap();
            let cmdline = CommandLine::from_iter_safe([
                "two-engines-test",
                "--http-port",
                "0",
                "--lsp-port",
                "0",
                "--no-scheduler",
            ])
            .unwrap();
            let (gcx, _) = create_global_context(
                cache.path().to_path_buf(),
                config.path().to_path_buf(),
                cmdline,
            )
            .await
            .unwrap();
            contexts.push((gcx, config));
        }
        for (gcx, _) in &contexts {
            let jobs = gcx.tool_jobs.clone();
            let receipt = jobs
                .submit_background(
                    crate::tool_jobs::JobBinding {
                        scoped_authorization: None,
                        scope_keys: vec![],
                        chat_id: "shared-chat".into(),
                        tool_call_id: "same-call".into(),
                        tool_name: "cat".into(),
                        model: "model".into(),
                        turn_id: "turn".into(),
                    },
                    |_| async {
                        (
                            crate::tool_jobs::JobStatus::Succeeded,
                            crate::tool_jobs::JobResult {
                                had_corrections: false,
                                messages: vec![],
                                context_files: vec![],
                            },
                        )
                    },
                )
                .await
                .unwrap();
            assert!(jobs
                .wait_terminal("shared-chat", &receipt.job_id)
                .await
                .is_some());
        }
        assert!(!Arc::ptr_eq(
            &contexts[0].0.tool_jobs,
            &contexts[1].0.tool_jobs
        ));
        for (gcx, _) in &contexts {
            gcx.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test]
    async fn shared_http_client_rejects_redirect_without_contacting_target() {
        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let source_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_addr = source_listener.local_addr().unwrap();
        let source = tokio::spawn(async move {
            let (mut socket, _) = source_listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target_addr}/collect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let client = build_shared_http_client_builder(false).build().unwrap();
        let response = client
            .post(format!("http://{source_addr}/provider"))
            .bearer_auth("provider-secret")
            .body("private prompt")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        source.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), target_listener.accept())
                .await
                .is_err()
        );
    }

    #[test]
    fn logs_to_file_accepts_unset_empty_and_stderr_flags() {
        for args in [&[][..], &["--logs-to-file", ""], &["--logs-to-file="]] {
            let cmd =
                CommandLine::from_iter_safe(["refact-lsp"].into_iter().chain(args.iter().copied()))
                    .unwrap();
            assert!(cmd.logs_to_file.as_os_str().is_empty());
            assert!(!cmd.logs_stderr);
        }

        let cmd = CommandLine::from_iter_safe([
            "refact-lsp",
            "--logs-to-file",
            "engine.log",
            "--logs-stderr",
        ])
        .unwrap();
        assert_eq!(cmd.logs_to_file, PathBuf::from("engine.log"));
        assert!(cmd.logs_stderr);
    }

    #[test]
    fn legacy_vecdb_flags_are_accepted_and_hidden() {
        use clap::{CommandFactory, Parser};

        let cmd = CommandLine::try_parse_from([
            "refact-lsp",
            "--vecdb",
            "--vecdb-max-files",
            "17",
            "--vecdb-force-path",
            "/old/cache",
            "--wait-vecdb",
        ])
        .unwrap();
        assert!(cmd.legacy_vecdb);
        assert_eq!(cmd.legacy_vecdb_max_files, 17);
        assert_eq!(cmd.legacy_vecdb_force_path, "/old/cache");
        assert!(cmd.legacy_wait_vecdb);
        assert!(!CommandLine::command()
            .render_long_help()
            .to_string()
            .contains("vecdb"));
        assert!(
            CommandLine::try_parse_from(["refact-lsp", "--vecdb-max-files", "invalid"]).is_err()
        );
    }

    #[test]
    fn test_temp_dir_registration_rejects_unsafe_paths() {
        let unprefixed = std::env::temp_dir().join(format!("other-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&unprefixed).unwrap();
        assert!(!register_test_temp_dir(&unprefixed));
        std::fs::remove_dir_all(&unprefixed).unwrap();

        let outside = std::env::current_dir()
            .unwrap()
            .join(format!("refact-outside-{}", uuid::Uuid::new_v4()));
        if !outside.starts_with(std::env::temp_dir()) {
            std::fs::create_dir_all(&outside).unwrap();
            assert!(!register_test_temp_dir(&outside));
            std::fs::remove_dir_all(outside).unwrap();
        }
    }

    pub async fn make_test_gcx() -> Arc<GlobalContext> {
        let cache_dir = crate::test_tmp::scratch_dir("cache");
        let config_dir = crate::test_tmp::scratch_dir("cfg");
        make_test_gcx_with_dirs(cache_dir, config_dir).await
    }

    async fn create_test_privacy_policy(path: &std::path::Path) -> std::io::Result<bool> {
        use tokio::io::AsyncWriteExt;

        let content = serde_yaml::to_string(&std::collections::BTreeMap::from([(
            "privacy_rules",
            refact_privacy::PrivacyPolicy::default(),
        )]))
        .map_err(std::io::Error::other)?;
        let mut file = match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .await
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(_) if tokio::fs::symlink_metadata(path).await.is_ok() => return Ok(false),
            Err(error) => return Err(error),
        };
        file.write_all(content.as_bytes()).await?;
        file.flush().await?;
        Ok(true)
    }

    #[tokio::test]
    async fn test_policy_creation_preserves_a_path_created_after_the_absence_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("privacy.yaml");
        assert_eq!(
            tokio::fs::symlink_metadata(&path).await.unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        let invalid = b"zones: [invalid: yaml";
        tokio::fs::write(&path, invalid).await.unwrap();
        assert!(!create_test_privacy_policy(&path).await.unwrap());
        assert_eq!(tokio::fs::read(&path).await.unwrap(), invalid);
        tokio::fs::remove_file(&path).await.unwrap();
        tokio::fs::create_dir(&path).await.unwrap();
        assert!(!create_test_privacy_policy(&path).await.unwrap());
        assert!(path.is_dir());
        #[cfg(unix)]
        {
            tokio::fs::remove_dir(&path).await.unwrap();
            let target = dir.path().join("absent-target");
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(!create_test_privacy_policy(&path).await.unwrap());
            assert_eq!(tokio::fs::read_link(&path).await.unwrap(), target);
            assert!(!target.exists());
        }
    }

    #[tokio::test]
    async fn test_context_bootstraps_missing_policy_without_repairing_existing_invalid_policy() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let config = dir.path().join("config");
        let gcx = make_test_gcx_with_dirs(cache.clone(), config.clone()).await;
        assert!(config.join("privacy.yaml").is_file());
        let initial = tokio::fs::read_to_string(config.join("privacy.yaml"))
            .await
            .unwrap();
        refact_privacy::parse_policy_yaml(&initial)
            .unwrap()
            .compile()
            .unwrap();
        assert!(gcx.privacy_policy_load.read().unwrap().error.is_none());
        let invalid = b"zones: [invalid: yaml";
        tokio::fs::write(config.join("privacy.yaml"), invalid)
            .await
            .unwrap();
        let gcx = make_test_gcx_with_dirs(cache, config.clone()).await;
        assert_eq!(
            tokio::fs::read(config.join("privacy.yaml")).await.unwrap(),
            invalid
        );
        crate::privacy::reload_privacy(gcx.clone()).await.unwrap();
        assert!(gcx.privacy_policy_load.read().unwrap().error.is_some());
    }

    pub async fn make_test_gcx_with_dirs(
        cache_dir: PathBuf,
        config_dir: PathBuf,
    ) -> Arc<GlobalContext> {
        // Before anything below reads it: a test context runs production code in test mode.
        #[cfg(any(test, feature = "test-support"))]
        crate::test_mode::activate();
        let (ask_shutdown_sender, _) = std::sync::mpsc::channel::<String>();

        let _ = std::fs::create_dir_all(&cache_dir);
        let _ = std::fs::create_dir_all(&config_dir);
        register_test_temp_dir(&cache_dir);
        register_test_temp_dir(&config_dir);
        let user_activity =
            refact_buddy_core::user_activity::UserActivityRing::load(&cache_dir).await;
        let agents =
            BackgroundAgentRegistry::new(cache_dir.join(".refact").join("background_agents"))
                .await
                .unwrap_or_else(|error| {
                    panic!("failed to initialize test background agent registry: {error}")
                });
        let attention = Arc::new(
            crate::attention::AttentionBudget::from_settings(agents.questions().clone())
                .unwrap_or_else(|error| panic!("failed to initialize attention budget: {error}")),
        );

        let cmdline = CommandLine {
            ping_message: "pong".to_string(),
            logs_stderr: true,
            logs_to_file: PathBuf::new(),
            insecure: true,
            http_port: 0,
            local_http_port: None,
            http_host: None,
            lsp_port: 0,
            lsp_stdin_stdout: 0,
            verbose: false,
            ast: false,
            ast_max_files: 0,
            ast_permanent: String::new(),
            wait_ast: false,
            legacy_vecdb: false,
            legacy_vecdb_max_files: 0,
            legacy_vecdb_force_path: String::new(),
            legacy_wait_vecdb: false,
            files_jsonl_path: String::new(),
            workspace_folder: String::new(),
            allow_shared_workspace: true,
            only_create_yaml_configs: false,
            print_customization: false,
            experimental: false,
            inside_container: true,
            integrations_yaml: String::new(),
            variables_yaml: String::new(),
            secrets_yaml: String::new(),
            indexing_yaml: String::new(),
            privacy_yaml: String::new(),
            no_scheduler: false,
            daemon_endpoint: String::new(),
            daemon_auth_token: None,
            mcp_oauth_callback_url: None,
            project_id: String::new(),
        };

        let http_client = build_shared_http_client_builder(true).build().unwrap();
        let providers = ProviderRegistry::default();

        let cx = GlobalContext {
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            shutdown: CancellationToken::new(),
            goal_report_archives: Default::default(),
            lsp_tcp_client_count: Arc::new(AtomicUsize::new(0)),
            // Output logs spill into this context's cache directory, never the user's.
            exec_registry: Arc::new(ExecRegistry::with_spill_root(cache_dir.join("exec"))),
            desktop: Default::default(),
            editor_links: Default::default(),
            feeds: Default::default(),
            feed_archive: Default::default(),
            automation: Default::default(),
        tool_jobs: crate::tool_jobs::JobRuntime::with_namespace(cache_dir.clone(), 256, crate::tool_jobs::RESULT_RETENTION_BYTES),
        python_tool: Arc::new(crate::python_tool::PythonToolRuntime {
            registry: crate::python_tool::registry::KernelRegistry::new(
                crate::python_tool::registry::WorkerBackend::InThread,
            ),
            ..Default::default()
        }),
        slots: Default::default(),
            card_verifier_tasks: Arc::new(AMutex::new(tokio::task::JoinSet::new())),
            card_verifiers_shutting_down: AtomicBool::new(false),
            card_verifier_shutdown: CancellationToken::new(),
            card_verifier_requests: StdMutex::new(HashMap::new()),
            event_bus_instance_id: crate::event_bus_core::instance_id(&cmdline),
            draft_settings: Default::default(),
            cmdline,
            http_client,
            goal_http_client: Default::default(),
            event_bus: Arc::new(crate::event_bus_core::hub::Hub::new()),
            integrations_state: Default::default(),
            hook_catalog: Default::default(),
            provider_oauth_attempts: Default::default(),
            event_bus_started: AtomicBool::new(false),
            http_listening: tokio::sync::watch::channel(false).0,
            bound_local_http_port: Default::default(),
            event_bus_notifications: parking_lot::Mutex::default(),
            client_state: Arc::new(crate::client_state::ClientStateHub::new()),
            client_state_refresh: Arc::default(),
            cache_dir,
            config_dir,
            caps_state: Arc::new(ARwLock::new(CapsState {
                caps: None,
                provider_revisions: Default::default(),
                reading_lock: Arc::new(AMutex::<bool>::new(false)),
                last_error: String::new(),
                last_attempted_ts: 0,
                models_dev_startup_refresh_attempted: true,
                loaded_project_root: None,
            })),
            published_chat_caps: Default::default(),
            chat_caps_publication: Default::default(),
            startup_chat_caps: Default::default(),
            caps_config_probe: Arc::new(StdMutex::new(None)),
            tokenizer_prewarm: Default::default(),
            tokenizer_state: Arc::new(StdRwLock::new(TokenizerState {
                map: HashMap::new(),
                download_locks: Arc::new(StdMutex::new(HashMap::new())),
            })),
            codegraph: Arc::new(AMutex::new(None)),
            codegraph_error: Arc::new(StdMutex::new(String::new())),
            ask_shutdown_sender: Arc::new(StdMutex::new(ask_shutdown_sender)),
            documents_state: DocumentsState::new(vec![]).await,
            at_commands_preview_cache: Arc::new(AMutex::new(AtCommandsPreviewCache::new())),
            privacy_settings: Arc::new(StdRwLock::new(Arc::new(PrivacySettings::default()))),
            privacy_policy_load: Arc::new(StdRwLock::new(refact_privacy::PolicyLoad::default())),
            privacy_policy_io: AMutex::new(0),
            privacy_commit: Default::default(),
            privacy_classification: Default::default(),
            filename_privacy: Default::default(),
            file_index: Arc::new(crate::file_index::FileIndex::default()),
            privacy_match_counts: Arc::new(StdRwLock::new(Default::default())),
            indexing_everywhere: Arc::new(StdRwLock::new(Arc::new(
                crate::files_blocklist::IndexingEverywhere::default(),
            ))),
            integration_sessions: Arc::new(AMutex::new(HashMap::new())),
            browser_runtimes: Arc::new(AMutex::new(HashMap::new())),
            git_operations_abort_flag: Arc::new(AtomicBool::new(false)),
            app_searchable_id: Arc::new(StdMutex::new("test".to_string())),
            trajectory_events_tx: Some(tokio::sync::broadcast::channel(1024).0),
            workspace_changed_tx: Some(tokio::sync::broadcast::channel(16).0),
            task_events_tx: Some(tokio::sync::broadcast::channel(1024).0),
            task_events_seq: Some(Arc::new(std::sync::atomic::AtomicU64::new(0))),
            task_monitor_changed: Default::default(),
            notification_events_tx: Some(tokio::sync::broadcast::channel(256).0),
            chat_sessions: crate::chat::create_sessions_map(),
            #[cfg(test)]
            trajectory_index_coordinator: Arc::new(
                crate::chat::trajectory_index::TrajectoryIndexCoordinator::new_with_local_listing_counters(),
            ),
            #[cfg(not(test))]
            trajectory_index_coordinator: Arc::new(
                crate::chat::trajectory_index::TrajectoryIndexCoordinator::new(),
            ),
            // A context of its own: spans of concurrently running tests go to the process
            // telemetry, so a test that turns telemetry on counts only what it records.
            performance_telemetry: Arc::new(crate::chat::perf_telemetry::PerformanceTelemetry::new(
                false,
            )),
            project_registry_cache: Arc::new(StdRwLock::new(RegistryCacheManager::new())),
            provider_dispatch_authority: providers.dispatch_authority(),
            providers: Arc::new(ARwLock::new(providers)),
            quota_cache: Arc::new(AMutex::new(ProviderQuotaCache::default())),
            knowledge_index: Arc::new(AMutex::new(KnowledgeIndex::empty())),
            enrichment_cache: Arc::new(crate::knowledge::enrichment::EnrichmentCache::default()),
            enrichment_generation: Arc::new(AtomicU64::new(0)),
            knowledge_generation: Arc::new(AtomicU64::new(0)),
            llm_stats_sender: Arc::new(StdMutex::new(None)),
            ext_cache_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            skill_review_stages: Default::default(),
            tool_catalog_generations: Arc::new(ToolCatalogGenerations::default()),
            tool_catalog_cache: Arc::new(ToolCatalogCache::default()),
            buddy: Default::default(),
            operator_signal_projection: Arc::new(AMutex::new(Default::default())),
            buddy_events_tx: Some(tokio::sync::broadcast::channel(256).0),
            user_activity: Arc::new(AMutex::new(user_activity)),
            agents,
            attention,
            work_scheduler: Arc::new(refact_work_core::AdmissionScheduler::default()),
            agent_executions: Arc::new(Default::default()),
            work_views: Arc::new(Default::default()),
            work_boards: Arc::new(Default::default()),
            task_card_states: Arc::new(Default::default()),
            agent_approvals: refact_work_core::ApprovalRegistry::from_settings(),
            peer_grants: Default::default(),
            teams: Default::default(),
            broadcast_limits: Default::default(),
            wait_graph: Default::default(),
            scheduler_config: SchedulerConfig::default(),
            hooks_config: HooksConfig::default(),
            preamble_cache: Default::default(),
            committed_registries: Default::default(),
            prompt_hook_metadata: Default::default(),
            terminal_security_config: TerminalSecurityConfig::default(),
            workspace_leases: Arc::new(StdMutex::new(Default::default())),
            lsp_workspace_lease_changes: AMutex::new(()),
        };
        let gcx = Arc::new(cx);
        let policy_path = gcx.config_dir.join("privacy.yaml");
        if tokio::fs::symlink_metadata(&policy_path)
            .await
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            create_test_privacy_policy(&policy_path)
                .await
                .expect("initialize isolated test privacy policy");
        }
        crate::privacy::publish_test_filename_inputs(&gcx);
        gcx
    }
}
