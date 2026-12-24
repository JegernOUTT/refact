use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use async_trait::async_trait;
use axum::extract::FromRef;
use refact_buddy_core::operator_events::OperatorSignalProjection;
use refact_buddy_core::user_action::UserAction;
#[cfg(test)]
use refact_chat_api::ChatMessage;
use refact_runtime_api::{
    ActivitySink, BuddyEventSink, ToolConfirmationCheck, ToolExecutionResult, ToolPolicyInfo,
    ToolCatalogSnapshot, ToolRegistry, ToolRegistryIndex, TurnToolPool,
};

pub const TOOL_CATALOG_SNAPSHOTS_ENV: &str = "REFACT_TOOL_CATALOG_SNAPSHOTS";
use tokio::sync::{Mutex as AMutex, Notify, RwLock as ARwLock};

use crate::agents::registry::BackgroundAgentRegistry;
use refact_buddy_core::user_activity::UserActivityRing;
use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome};
use crate::chat::trajectory_index::TrajectoryIndexCoordinator;
use crate::chat::types::EnqueueCommandOutcome;
use crate::chat::trajectories::{self, TrajectoryEvent};
use crate::chat::{self, process_command_queue, SessionsMap};
use crate::exec::ExecRegistry;
use crate::files_blocklist::IndexingEverywhere;
use crate::files_in_workspace::DocumentsState;
use crate::global_context::{AtCommandsPreviewCache, CommandLine, SharedGlobalContext};
use refact_chat_api::NotificationEvent;
use refact_browser::BrowserRuntime;
use refact_integrations::sessions::IntegrationSession;
use crate::knowledge_index::KnowledgeIndex;
use crate::providers::ProviderRegistry;
use crate::stats::event::LlmCallEvent;
use crate::tasks::events::TaskEventEnvelope;
use crate::yaml_configs::customization_registry::RegistryCacheManager;
pub use refact_caps_core::caps_state::CapsState;
pub use refact_core::tokenizer_state::TokenizerState;
use refact_runtime_api::{
    ChatSessionFacade, ChatSessionSnapshot, ChatSessionUpdate, CreateSessionRequest,
};

// retargeted from crate::buddy::events::BuddyEvent (the same alias over refact_buddy_core types)
type BuddyEvent =
    refact_buddy_core::events::BuddyEvent<refact_buddy_core::diagnostics::DiagnosticContext>;

#[derive(Clone)]
pub struct RuntimeServices {
    pub shutdown_flag: Arc<AtomicBool>,
    pub cmdline: Arc<CommandLine>,
    pub http_client: reqwest::Client,
    pub client_state: Arc<crate::client_state::ClientStateHub>,
    pub ask_shutdown_sender: Arc<StdMutex<std::sync::mpsc::Sender<String>>>,
    pub exec_registry: Arc<ExecRegistry>,
    pub tool_jobs: Arc<crate::tool_jobs::JobRuntime>,
    pub desktop: Arc<crate::desktop::Desktop>,
    pub feeds: Arc<crate::feeds::registry::Registry>,
    pub feed_archive: Arc<crate::feeds::archive::Archive>,
    pub automation: Arc<crate::automation::Workflows>,
}

#[derive(Clone)]
pub struct PathServices {
    pub cache_dir: PathBuf,
    pub config_dir: PathBuf,
    pub app_searchable_id: String,
    #[cfg(feature = "test-support")]
    pub use_config_dir_for_test_accounts: bool,
}

#[derive(Clone)]
pub struct ModelServices {
    pub caps: Arc<ARwLock<CapsState>>,
    pub tokenizers: Arc<StdRwLock<TokenizerState>>,
    pub providers: Arc<ARwLock<ProviderRegistry>>,
    pub llm_stats_sender: Option<tokio::sync::mpsc::Sender<LlmCallEvent>>,
}

#[derive(Clone)]
pub struct WorkspaceServices {
    pub documents_state: DocumentsState,
    pub indexing_everywhere: Arc<StdRwLock<Arc<IndexingEverywhere>>>,
    pub knowledge_index: Arc<AMutex<KnowledgeIndex>>,
    pub at_commands_preview_cache: Arc<AMutex<AtCommandsPreviewCache>>,
}

#[derive(Clone)]
pub struct ChatServices {
    pub sessions: SessionsMap,
    pub facade: Arc<dyn ChatSessionFacade>,
    pub trajectory_index_coordinator: Arc<TrajectoryIndexCoordinator>,
    pub trajectory_events_tx: tokio::sync::broadcast::Sender<TrajectoryEvent>,
    pub workspace_changed_tx: tokio::sync::broadcast::Sender<()>,
    pub task_events_tx: tokio::sync::broadcast::Sender<TaskEventEnvelope>,
    pub task_events_seq: Arc<AtomicU64>,
    pub notification_events_tx: tokio::sync::broadcast::Sender<NotificationEvent>,
}

#[derive(Clone)]
pub struct BuddyServices {
    /// Buddy's state, owned by `refact-buddy` (see `crate::wiring::buddy`).
    pub buddy: Arc<crate::wiring::buddy::BuddySlot>,
    pub buddy_events_tx: tokio::sync::broadcast::Sender<BuddyEvent>,
    pub user_activity: Arc<AMutex<UserActivityRing>>,
    pub operator_signal_projection: Arc<AMutex<OperatorSignalProjection>>,
}

#[derive(Clone)]
pub struct IntegrationServices {
    pub integration_sessions:
        Arc<AMutex<HashMap<String, Arc<AMutex<Box<dyn IntegrationSession>>>>>>,
    pub browser_runtimes: Arc<AMutex<HashMap<String, Arc<AMutex<BrowserRuntime>>>>>,
    pub ext_cache_generation: Arc<AtomicU64>,
    pub(crate) skill_review_stages: Arc<crate::ext::skill_review::InstallStages>,
    pub project_registry_cache: Arc<StdRwLock<RegistryCacheManager>>,
    pub git_operations_abort_flag: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct EngineChatSessionFacade {
    gcx: SharedGlobalContext,
}

impl EngineChatSessionFacade {
    pub fn new(gcx: SharedGlobalContext) -> Self {
        Self {
            gcx,
        }
    }

    async fn enqueue_command(
        &self,
        chat_id: &str,
        command: refact_chat_api::ChatCommand,
        priority: bool,
    ) -> Result<(), String> {
        self.enqueue_guarded_command(chat_id, command, priority, None, None)
            .await
    }

    pub(crate) async fn push_command_with_request_id(
        &self,
        chat_id: &str,
        command: refact_chat_api::ChatCommand,
        client_request_id: String,
    ) -> Result<(), String> {
        self.enqueue_guarded_command(chat_id, command, false, None, Some(client_request_id))
            .await
    }

    async fn enqueue_guarded_command(
        &self,
        chat_id: &str,
        command: refact_chat_api::ChatCommand,
        priority: bool,
        supervision_guard: Option<refact_chat_api::SupervisionCommandGuard>,
        client_request_id: Option<String>,
    ) -> Result<(), String> {
        let app = AppState::from_gcx(self.gcx.clone()).await;
        match command {
            refact_chat_api::ChatCommand::DeliverMessages {
                delivery,
            } => {
                return chat::deliver_to_chat(app, chat_id, delivery)
                    .await
                    .map(|_| ());
            }
            refact_chat_api::ChatCommand::UpdatePendingDelivery {
                delivery_id,
                push,
                cancel,
            } => {
                return chat::update_pending_delivery_in_chat(
                    app,
                    chat_id,
                    &delivery_id,
                    push,
                    cancel,
                )
                .await;
            }
            _ => {}
        }
        let session_arc = chat::get_or_create_session_with_trajectory(
            app.clone(),
            &self.gcx.chat_sessions,
            chat_id,
        )
        .await?;
        let mut session = session_arc.lock().await;
        if session.closed {
            return Err("chat session is closed".into());
        }
        if let Some(guard) = &supervision_guard {
            crate::supervision::authority::validate_chat_command(guard, chat_id, &command)?;
        }
        if priority && matches!(command, refact_chat_api::ChatCommand::Abort {}) {
            session.apply_priority_abort();
            // The registry stops under the chat's lock: a feed wake waiting on it is refused.
            let stopped = crate::feeds::delivery::stop_task(&app, &mut session);
            let should_save = session.trajectory_dirty;
            drop(session);
            crate::feeds::delivery::finish_stop_task(&app, stopped).await;
            if should_save {
                chat::trajectories::maybe_save_trajectory_background(app, session_arc);
            }
            return Ok(());
        }
        let custom_request_id = client_request_id.is_some();
        let request = refact_chat_api::CommandRequest {
            author: None,
            native_approval_guard: None,
            supervision_guard,
            client_request_id: client_request_id
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            priority,
            command,
        };
        let enqueue_outcome = session.enqueue_command(request);
        if enqueue_outcome == EnqueueCommandOutcome::Rejected {
            return Err("chat command authority changed; refresh native state".into());
        }
        if enqueue_outcome == EnqueueCommandOutcome::Full {
            return Err("chat command queue is full".to_string());
        }
        if custom_request_id && enqueue_outcome == EnqueueCommandOutcome::Duplicate {
            return Ok(());
        }
        let processor_running = session.queue_processor_running.clone();
        let queue_notify = session.queue_notify.clone();
        drop(session);
        if !processor_running.swap(true, Ordering::SeqCst) {
            tokio::spawn(process_command_queue(app, session_arc, processor_running));
        } else {
            queue_notify.notify_one();
        }
        Ok(())
    }
}

pub(crate) async fn push_chat_command_with_request_id(
    gcx: SharedGlobalContext,
    chat_id: &str,
    command: refact_chat_api::ChatCommand,
    client_request_id: String,
) -> Result<(), String> {
    EngineChatSessionFacade::new(gcx)
        .push_command_with_request_id(chat_id, command, client_request_id)
        .await
}

#[async_trait]
impl ChatSessionFacade for EngineChatSessionFacade {
    async fn deliver_messages(
        &self,
        chat_id: &str,
        delivery: refact_core::chat_types::PendingDelivery,
    ) -> Result<refact_core::chat_types::DeliveryOutcome, String> {
        chat::deliver_to_chat(
            AppState::from_gcx(self.gcx.clone()).await,
            chat_id,
            delivery,
        )
        .await
    }

    async fn deliver_messages_with_receipt(
        &self,
        chat_id: &str,
        delivery: refact_core::chat_types::PendingDelivery,
    ) -> Result<refact_runtime_api::DeliveryReceipt, String> {
        let receipt = chat::delivery::deliver_to_chat_with_receipt(
            AppState::from_gcx(self.gcx.clone()).await,
            chat_id,
            delivery,
        )
        .await?;
        let trajectory_persistence = match receipt.trajectory_persistence {
            chat::delivery::TrajectoryPersistence::Committed => {
                refact_runtime_api::TrajectoryPersistence::Committed
            }
            chat::delivery::TrajectoryPersistence::Pending => {
                refact_runtime_api::TrajectoryPersistence::Pending
            }
            chat::delivery::TrajectoryPersistence::Unknown => {
                refact_runtime_api::TrajectoryPersistence::Unknown
            }
        };
        Ok(refact_runtime_api::DeliveryReceipt {
            outcome: receipt.outcome,
            delivery_id: receipt.delivery_id,
            trajectory_persistence,
            outbox_durable: receipt.outbox_durable,
            note: receipt.note,
        })
    }

    async fn update_pending_delivery(
        &self,
        chat_id: &str,
        delivery_id: &str,
        push: Option<refact_core::chat_types::PushMode>,
        cancel: bool,
    ) -> Result<(), String> {
        chat::update_pending_delivery_in_chat(
            AppState::from_gcx(self.gcx.clone()).await,
            chat_id,
            delivery_id,
            push,
            cancel,
        )
        .await
    }

    async fn session_snapshot(&self, chat_id: &str) -> Result<ChatSessionSnapshot, String> {
        let app = AppState::from_gcx(self.gcx.clone()).await;
        let session_arc =
            chat::get_or_create_session_with_trajectory(app, &self.gcx.chat_sessions, chat_id)
                .await?;
        let session = session_arc.lock().await;
        Ok(ChatSessionSnapshot {
            messages: session.messages.clone(),
            thread: session.thread.clone(),
            session_state: session.runtime.state,
            pause_reasons: session.runtime.pause_reasons.clone(),
            goal: session.goal.clone(),
        })
    }

    async fn existing_session_snapshot(
        &self,
        chat_id: &str,
    ) -> Result<
        Option<(
            ChatSessionSnapshot,
            Option<refact_chat_api::BoardInterruption>,
        )>,
        String,
    > {
        let Some(existing) = self.gcx.chat_sessions.read().await.get(chat_id).cloned() else {
            return Ok(None);
        };
        let session = existing.lock().await;
        let registry = self
            .gcx
            .chat_sessions
            .try_read()
            .map_err(|_| "Session registry busy; retry observation")?;
        if session.closed
            || session.chat_id != chat_id
            || !registry
                .get(chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, &existing))
        {
            return Ok(None);
        }
        Ok(Some((
            ChatSessionSnapshot {
                messages: session.messages.clone(),
                thread: session.thread.clone(),
                session_state: session.runtime.state,
                pause_reasons: session.runtime.pause_reasons.clone(),
                goal: session.goal.clone(),
            },
            session.runtime.interruption.clone(),
        )))
    }

    async fn update_session(&self, chat_id: &str, update: ChatSessionUpdate) -> Result<(), String> {
        let app = AppState::from_gcx(self.gcx.clone()).await;
        let session_arc =
            chat::get_or_create_session_with_trajectory(app, &self.gcx.chat_sessions, chat_id)
                .await?;
        let background_agents: Vec<_> = self
            .gcx
            .agents
            .list_for_parent(chat_id, crate::agents::types::AgentListFilter::default())
            .await
            .iter()
            .map(crate::agents::types::BackgroundAgentSummary::from)
            .collect();
        let mut session = session_arc.lock().await;
        session.replace_messages(update.messages);
        session.thread.previous_response_id = update.previous_response_id;
        session.upsert_background_agents(background_agents);
        let snapshot = session.snapshot();
        session.emit(snapshot);
        Ok(())
    }

    async fn create_session(&self, request: CreateSessionRequest) -> Result<(), String> {
        let app = AppState::from_gcx(self.gcx.clone()).await;
        chat::session_runtime::create_fresh_worker_session(app, request)
            .await
            .map_err(|error| error.to_string())
    }

    async fn push_command(
        &self,
        chat_id: &str,
        command: refact_chat_api::ChatCommand,
    ) -> Result<(), String> {
        self.enqueue_command(chat_id, command, false).await
    }

    async fn push_priority_command(
        &self,
        chat_id: &str,
        command: refact_chat_api::ChatCommand,
    ) -> Result<(), String> {
        self.enqueue_command(chat_id, command, true).await
    }

    async fn push_supervised_command(
        &self,
        chat_id: &str,
        command: refact_chat_api::ChatCommand,
        guard: refact_chat_api::SupervisionCommandGuard,
    ) -> Result<(), String> {
        crate::supervision::authority::validate_chat_command(&guard, chat_id, &command)?;
        self.enqueue_guarded_command(chat_id, command, false, Some(guard), None)
            .await
    }

    async fn session_interruption(
        &self,
        chat_id: &str,
    ) -> Result<Option<refact_chat_api::BoardInterruption>, String> {
        let session_arc = {
            let sessions = self.gcx.chat_sessions.read().await;
            sessions.get(chat_id).cloned()
        };
        match session_arc {
            Some(session_arc) => Ok(session_arc.lock().await.runtime.interruption.clone()),
            None => Ok(None),
        }
    }

    async fn session_state(
        &self,
        chat_id: &str,
    ) -> Result<Option<refact_runtime_api::SessionState>, String> {
        let session_arc = {
            let sessions = self.gcx.chat_sessions.read().await;
            sessions.get(chat_id).cloned()
        };
        match session_arc {
            Some(session_arc) => Ok(Some(session_arc.lock().await.runtime.state)),
            None => Ok(None),
        }
    }

    async fn wait_for_session_not_running(&self, chat_id: &str) -> Result<(), String> {
        let session = self.gcx.chat_sessions.read().await.get(chat_id).cloned();
        let Some(session) = session else {
            return Ok(());
        };
        let state_changed = session.lock().await.state_changed.clone();
        loop {
            let changed = state_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = session.lock().await;
                if state.closed
                    || !matches!(
                        state.runtime.state,
                        refact_runtime_api::SessionState::Generating
                            | refact_runtime_api::SessionState::ExecutingTools
                    )
                {
                    return Ok(());
                }
            }
            tokio::select! {
                _ = self.gcx.shutdown.cancelled() => return Err("Engine shutdown interrupted agent stop wait".into()),
                _ = changed => {},
            }
        }
    }

    async fn maybe_save_session(&self, chat_id: &str) -> Result<(), String> {
        let session_arc = {
            let sessions = self.gcx.chat_sessions.read().await;
            sessions.get(chat_id).cloned()
        };
        if crate::tasks::storage::bound_task_active() {
            let session_arc = session_arc.ok_or("Accepted task session unavailable before save")?;
            let task_id = session_arc
                .lock()
                .await
                .thread
                .task_meta
                .as_ref()
                .map(|meta| meta.task_id.clone());
            if !crate::tasks::storage::bound_task_matches(task_id.as_deref())? {
                return Err("Accepted task session lost its task binding".into());
            }
            trajectories::maybe_save_trajectory_background(
                AppState::from_gcx(self.gcx.clone()).await,
                session_arc,
            );
            return Ok(());
        }
        if let Some(session_arc) = session_arc {
            trajectories::maybe_save_trajectory_background(
                AppState::from_gcx(self.gcx.clone()).await,
                session_arc,
            );
        }
        Ok(())
    }

    async fn save_trajectory_snapshot(
        &self,
        snapshot: refact_runtime_api::RuntimeTrajectorySnapshot,
    ) -> Result<(), String> {
        trajectories::save_trajectory_snapshot(self.gcx.clone(), snapshot).await
    }
}

#[derive(Clone)]
pub struct AppState {
    pub python_tool: Arc<crate::python_tool::PythonToolRuntime>,
    pub gcx: SharedGlobalContext,
    pub runtime: RuntimeServices,
    pub paths: PathServices,
    pub model: ModelServices,
    pub workspace: WorkspaceServices,
    pub chat: ChatServices,
    pub buddy: BuddyServices,
    pub integrations: IntegrationServices,
    pub activity_sink: Arc<dyn ActivitySink>,
    pub buddy_event_sink: Arc<dyn BuddyEventSink>,
    pub tool_registry: Arc<dyn ToolRegistry>,
    pub agents: Arc<BackgroundAgentRegistry>,
    pub attention: Arc<crate::attention::AttentionBudget>,
    pub work_scheduler: Arc<refact_work_core::AdmissionScheduler>,
    pub work_views: Arc<crate::coordination::paging::WorkViews>,
    pub work_boards: Arc<crate::coordination::board_index::WorkBoardIndex>,
    pub agent_executions: Arc<crate::agents::execution::ExecutionRegistry>,
    pub agent_approvals: refact_work_core::ApprovalRegistry,
    pub peer_grants: crate::coordination::peer_authority::PeerGrantRegistry,
    pub teams: crate::coordination::teams::TeamRegistry,
    pub broadcast_limits: crate::coordination::broadcast::BroadcastLimiter,
    /// Live waits declared by whatever is actually blocked, read by the
    /// wait-for graph.
    pub wait_graph: refact_work_core::WaitRegistry,
}

pub struct AppActivitySink {
    user_activity: Arc<AMutex<UserActivityRing>>,
}

impl AppActivitySink {
    pub fn new(user_activity: Arc<AMutex<UserActivityRing>>) -> Self {
        Self {
            user_activity,
        }
    }
}

#[async_trait]
impl ActivitySink for AppActivitySink {
    async fn record_user_action(&self, action: UserAction) {
        if let Ok(mut ring) = self.user_activity.try_lock() {
            ring.push(action);
        }
    }
}

pub struct AppToolRegistry {
    gcx: SharedGlobalContext,
    // Per-action authority; never installed in GlobalContext or the shared snapshot cache.
    stateless_recovery: Option<StatelessRecoveryCatalog>,
    #[cfg(any(test, feature = "bench", feature = "test-support"))]
    fixture_tool_factory: Option<FixtureToolFactory>,
}

struct StatelessRecoveryCatalog {
    chat_id: String,
    owner: Option<std::sync::Weak<AMutex<crate::chat::types::ChatSession>>>,
    tools: crate::tools::tools_list::StatelessRecoveryTools,
    python: crate::python_tool::catalog_binding::BindOptions,
}

type MutableTool = Box<dyn crate::tools::tools_description::Tool + Send>;

#[cfg(test)]
tokio::task_local! {
    static BEFORE_NATIVE_TOOL: (Arc<Notify>, Arc<Notify>);
    /// Pauses an expansion of a turn pool right after it published its fallback vector.
    static AFTER_POOL_EXPANSION: (Arc<Notify>, Arc<Notify>);
}

const GOAL_TOOL_DISPATCH_REFUSED: &str = "Goal attempt no longer has authority to execute tools";

pub(crate) async fn with_goal_tool_session<T>(
    context: &Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
    apply: impl FnOnce(&mut crate::chat::types::ChatSession) -> T,
) -> Result<Option<T>, String> {
    let (pin, app, chat_id) = {
        let context = context.lock().await;
        let Some(pin) = context.goal_execution.clone() else {
            return Ok(None);
        };
        (pin, context.app.clone(), context.chat_id.clone())
    };
    pin.with_live(&app, |live| (live.chat_id == chat_id).then(|| apply(live)))
        .await
        .flatten()
        .map(Some)
        .ok_or_else(|| GOAL_TOOL_DISPATCH_REFUSED.into())
}

async fn check_goal_tool_admission(
    context: &Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
) -> Result<(), String> {
    with_goal_tool_session(context, |_| ()).await.map(|_| ())
}

struct AppTurnToolPool {
    tools: AMutex<HashMap<String, VecDeque<MutableTool>>>,
    expansion_in_progress: AtomicBool,
    expansion_finished: Notify,
    /// The catalog's execution scope: a fallback build materializes the same scope's tools.
    execution_scope: Option<String>,
}

struct ToolPoolExpansionGuard<'a> {
    pool: &'a AppTurnToolPool,
}

impl Drop for ToolPoolExpansionGuard<'_> {
    fn drop(&mut self) {
        self.pool
            .expansion_in_progress
            .store(false, Ordering::Release);
        self.pool.expansion_finished.notify_waiters();
    }
}

impl AppTurnToolPool {
    fn tool_key(desc: &refact_tool_api::ToolDesc) -> String {
        format!(
            "{}\u{1f}{:?}\u{1f}{}",
            crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(&desc.name),
            desc.source.source_type,
            desc.source.config_path
        )
    }

    fn from_tools(tools: Vec<MutableTool>, execution_scope: Option<String>) -> Self {
        let mut grouped: HashMap<String, VecDeque<MutableTool>> = HashMap::new();
        for tool in tools {
            grouped
                .entry(Self::tool_key(&tool.tool_description()))
                .or_default()
                .push_back(tool);
        }
        Self {
            tools: AMutex::new(grouped),
            expansion_in_progress: AtomicBool::new(false),
            expansion_finished: Notify::new(),
            execution_scope,
        }
    }

    async fn take(&self, desc: &refact_tool_api::ToolDesc) -> Option<MutableTool> {
        self.tools
            .lock()
            .await
            .get_mut(&Self::tool_key(desc))
            .and_then(VecDeque::pop_front)
    }

    async fn return_tool(&self, tool: MutableTool) {
        let name = Self::tool_key(&tool.tool_description());
        self.tools
            .lock()
            .await
            .entry(name)
            .or_default()
            .push_back(tool);
    }

    async fn add_missing_tools(&self, tools: Vec<MutableTool>) {
        let mut grouped = self.tools.lock().await;
        for tool in tools {
            let name = Self::tool_key(&tool.tool_description());
            grouped.entry(name).or_default().push_back(tool);
        }
    }

    /// Publishes a fallback vector built for a call of `desc`, keeping one instance of `desc` out
    /// of it for that call: the instance never enters the pool, so a concurrent call cannot take
    /// it first. `None` when the vector has no instance of `desc`.
    async fn add_missing_tools_reserving(
        &self,
        tools: Vec<MutableTool>,
        desc: &refact_tool_api::ToolDesc,
    ) -> Option<MutableTool> {
        let wanted = Self::tool_key(desc);
        let mut reserved = None;
        let mut grouped = self.tools.lock().await;
        for tool in tools {
            let name = Self::tool_key(&tool.tool_description());
            if reserved.is_none() && name == wanted {
                reserved = Some(tool);
            } else {
                grouped.entry(name).or_default().push_back(tool);
            }
        }
        reserved
    }
}

/// A call of a tool the catalog lists but no fresh tool vector has an instance of. Its checks and
/// executions fail closed with this error; it is never treated as an unknown tool.
fn missing_tool_instance(name: &str) -> String {
    format!("tool `{name}` is in this chat's tool catalog, but no instance of it could be built")
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ToolCatalogKey {
    intent: refact_runtime_api::ToolCatalogIntent,
    workspace_scope: String,
    execution_scope: Option<String>,
    /// The scope the mode's tools resolve in: a chat's verified scope, else the execution scope's.
    mode_scope: crate::yaml_configs::mode_scope::ModeScope,
    mode: String,
    model: Option<String>,
    committed_mode_policy: Option<u64>,
    customization_generation: u64,
    registry_publication: u64,
    integration_generation: u64,
    mcp_generation: u64,
    privacy_generation: u64,
    privacy_catalog_revision: u64,
    capability_generation: u64,
    extension_generation: u64,
    /// Set only for a chat an editor lent MCP servers to; every other chat shares its catalog.
    chat_mcp: Option<refact_runtime_api::ChatMcpRef>,
}

const TOOL_CATALOG_SNAPSHOT_CACHE_LIMIT: usize = 128;

#[derive(Default)]
pub struct ToolCatalogCache {
    snapshots: ARwLock<HashMap<ToolCatalogKey, Arc<ToolCatalogSnapshot>>>,
    build_locks: AMutex<HashMap<ToolCatalogKey, Arc<AMutex<()>>>>,
}

impl ToolCatalogCache {
    async fn acquire_build_lock(&self, key: &ToolCatalogKey) -> Arc<AMutex<()>> {
        let mut locks = self.build_locks.lock().await;
        locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(AMutex::new(())))
            .clone()
    }

    async fn get(&self, key: &ToolCatalogKey) -> Option<Arc<ToolCatalogSnapshot>> {
        self.snapshots.read().await.get(key).cloned()
    }

    async fn insert(&self, key: ToolCatalogKey, snapshot: Arc<ToolCatalogSnapshot>) {
        let mut snapshots = self.snapshots.write().await;
        if snapshots.len() >= TOOL_CATALOG_SNAPSHOT_CACHE_LIMIT && !snapshots.contains_key(&key) {
            if let Some(evicted) = snapshots.keys().next().cloned() {
                snapshots.remove(&evicted);
            }
        }
        snapshots.insert(key, snapshot);
    }

    async fn release_build_lock(&self, key: &ToolCatalogKey) {
        self.build_locks.lock().await.remove(key);
    }

    /// The newest catalog cached for everything `key` names except its registry publication, from
    /// an earlier publication.
    async fn previous_publication(&self, key: &ToolCatalogKey) -> Option<Arc<ToolCatalogSnapshot>> {
        self.snapshots
            .read()
            .await
            .iter()
            .filter(|(cached, _)| {
                cached.registry_publication < key.registry_publication
                    && ToolCatalogKey {
                        registry_publication: key.registry_publication,
                        ..(*cached).clone()
                    } == *key
            })
            .max_by_key(|(cached, _)| cached.registry_publication)
            .map(|(_, snapshot)| snapshot.clone())
    }

    #[cfg(test)]
    async fn snapshot_count(&self) -> usize {
        self.snapshots.read().await.len()
    }

    #[cfg(test)]
    async fn build_lock_count(&self) -> usize {
        self.build_locks.lock().await.len()
    }
}

#[cfg(any(test, feature = "bench", feature = "test-support"))]
pub type FixtureToolFactory =
    Arc<dyn Fn() -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> + Send + Sync>;

impl AppToolRegistry {
    pub fn new(gcx: SharedGlobalContext) -> Self {
        Self {
            gcx,
            stateless_recovery: None,
            #[cfg(any(test, feature = "bench", feature = "test-support"))]
            fixture_tool_factory: None,
        }
    }

    #[cfg(any(test, feature = "bench", feature = "test-support"))]
    pub fn with_fixture_tool_factory(
        gcx: SharedGlobalContext,
        fixture_tool_factory: FixtureToolFactory,
    ) -> Self {
        Self {
            gcx,
            fixture_tool_factory: Some(fixture_tool_factory),
            stateless_recovery: None,
        }
    }

    async fn for_stateless_recovery(
        gcx: SharedGlobalContext,
        chat_id: &str,
        scope: &crate::yaml_configs::mode_scope::ModeScope,
        owner: Option<&Arc<AMutex<crate::chat::types::ChatSession>>>,
        shipped_mode: Option<&str>,
    ) -> Self {
        let root = scope.root();
        let python =
            crate::python_tool::catalog_binding::BindOptions::for_bound_project(root).await;
        let tools = crate::tools::tools_list::StatelessRecoveryTools::capture(&gcx, shipped_mode);
        Self {
            stateless_recovery: Some(StatelessRecoveryCatalog {
                chat_id: chat_id.to_owned(),
                owner: owner.map(Arc::downgrade),
                tools,
                python,
            }),
            ..Self::new(gcx)
        }
    }

    fn check_stateless_recovery_owner(&self) -> Result<(), String> {
        let Some(recovery) = &self.stateless_recovery else {
            return Ok(());
        };
        let owner = self.gcx.chat_sessions.owner_guard(&recovery.chat_id);
        match (owner, &recovery.owner) {
            (None, None) => Ok(()),
            (Some(owner), Some(expected)) if owner.is_weak_owner(expected) => Ok(()),
            _ => Err("Chat ownership changed; use its normal tool execution path".into()),
        }
    }

    async fn catalog_bind_options(
        &self,
        scope: &crate::yaml_configs::mode_scope::ModeScope,
    ) -> crate::python_tool::catalog_binding::BindOptions {
        match &self.stateless_recovery {
            Some(recovery) => recovery.python,
            None => {
                crate::python_tool::catalog_binding::BindOptions::for_bound_project(scope.root())
                    .await
            }
        }
    }

    /// The mode's tools in `scope`, the catalog key's mode scope.
    async fn tools_for_mode(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
        scope: &crate::yaml_configs::mode_scope::ModeScope,
        chat_mcp: Option<&refact_runtime_api::ChatMcpRef>,
    ) -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> {
        if let Some(recovery) = &self.stateless_recovery {
            return recovery.tools.instantiate(&gcx);
        }
        #[cfg(any(test, feature = "bench", feature = "test-support"))]
        if let Some(fixture_tool_factory) = &self.fixture_tool_factory {
            // Exercise races around async production in pool tests; production construction has
            // many real await points before returning the vector.
            tokio::task::yield_now().await;
            return fixture_tool_factory();
        }
        crate::tools::tools_list::get_chat_tools_for_mode_in_scope(
            gcx,
            scope,
            mode,
            model_id,
            match intent {
                refact_runtime_api::ToolCatalogIntent::Policy => {
                    crate::tools::tools_list::ToolCatalogIntent::Policy
                }
                refact_runtime_api::ToolCatalogIntent::UserFacing => {
                    crate::tools::tools_list::ToolCatalogIntent::UserFacing
                }
                refact_runtime_api::ToolCatalogIntent::OrdinarySubagent => {
                    crate::tools::tools_list::ToolCatalogIntent::OrdinarySubagent
                }
            },
            chat_mcp,
        )
        .await
    }

    fn snapshot_cache_enabled() -> bool {
        tool_catalog_snapshot_rollout_enabled()
    }

    /// The MCP servers lent to the chat; a child agent never gets any.
    fn lent_mcp(
        &self,
        chat_id: &str,
        intent: refact_runtime_api::ToolCatalogIntent,
    ) -> Option<refact_runtime_api::ChatMcpRef> {
        (intent != refact_runtime_api::ToolCatalogIntent::OrdinarySubagent
            && self.stateless_recovery.is_none())
        .then(|| crate::wiring::integrations::chat_mcp_ref(&self.gcx, chat_id))
        .flatten()
    }

    async fn catalog_key_with_scope(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<String>,
        intent: refact_runtime_api::ToolCatalogIntent,
        mode_scope: &crate::yaml_configs::mode_scope::ModeScope,
        chat_mcp: Option<refact_runtime_api::ChatMcpRef>,
    ) -> ToolCatalogKey {
        let committed = crate::yaml_configs::mode_scope::captured_fresh_modes(&gcx, mode_scope);
        let workspace_scope = mode_scope
            .root()
            .unwrap_or(&gcx.config_dir)
            .to_string_lossy()
            .into_owned();
        let generations = &gcx.tool_catalog_generations;
        ToolCatalogKey {
            intent,
            workspace_scope,
            execution_scope,
            mode_scope: mode_scope.clone(),
            mode: mode.to_string(),
            model: model_id.map(str::to_string),
            committed_mode_policy: committed.as_ref().map(|modes| modes.policy_id),
            customization_generation: generations.customization.load(Ordering::Acquire),
            registry_publication: generations.registry_publication.load(Ordering::Acquire),
            integration_generation: generations.integrations.load(Ordering::Acquire),
            mcp_generation: generations.mcp.load(Ordering::Acquire),
            privacy_generation: generations.privacy.load(Ordering::Acquire),
            privacy_catalog_revision: crate::privacy::filename_filter::catalog_revision(&gcx),
            capability_generation: generations.capabilities.load(Ordering::Acquire),
            extension_generation: gcx.ext_cache_generation.load(Ordering::Acquire),
            chat_mcp,
        }
    }

    async fn build_snapshot(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
        scope: &crate::yaml_configs::mode_scope::ModeScope,
        chat_mcp: Option<refact_runtime_api::ChatMcpRef>,
    ) -> ToolCatalogSnapshot {
        #[cfg(test)]
        catalog_build_gate::pass(&gcx).await;
        let mut tools = crate::tools::tools_list::apply_mcp_lazy_filter(
            self.tools_for_mode(
                gcx.clone(),
                mode,
                model_id,
                intent,
                scope,
                chat_mcp.as_ref(),
            )
            .await,
            chat_mcp.as_ref(),
        );
        let options = self.catalog_bind_options(scope).await;
        crate::python_tool::catalog_binding::bind(&mut tools.tools, tools.mcp_lazy_mode, options);
        let policy = crate::tools::tools_list::catalog_policy_for_tools(&tools.tools);
        let descriptions = tools
            .tools
            .iter()
            .map(|tool| tool.tool_description())
            .collect::<Vec<_>>();
        let names = descriptions
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>();
        ToolCatalogSnapshot {
            intent,
            index: ToolRegistryIndex {
                tools: descriptions,
                mcp_lazy_mode: tools.mcp_lazy_mode,
                mcp_total_count: tools.mcp_total_count,
                mcp_tool_index: tools.mcp_tool_index,
            },
            policy,
            aliases: refact_tool_api::build_registry_from_names(&names),
            mode_scope: Some(scope.to_catalog()),
            chat_mcp,
        }
    }

    async fn snapshot_for_mode(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
    ) -> Arc<ToolCatalogSnapshot> {
        self.snapshot_for_mode_with_scope(
            gcx,
            mode,
            model_id,
            None,
            refact_runtime_api::ToolCatalogIntent::Policy,
            None,
            None,
        )
        .await
    }

    /// The scope a catalog's tools resolve in: the one it was built in, else its execution
    /// scope's.
    fn catalog_mode_scope(
        gcx: &crate::global_context::GlobalContext,
        catalog: &ToolCatalogSnapshot,
        execution_scope: Option<&str>,
    ) -> crate::yaml_configs::mode_scope::ModeScope {
        use crate::yaml_configs::mode_scope::ModeScope;
        catalog
            .mode_scope
            .as_ref()
            .map(ModeScope::from_catalog)
            .unwrap_or_else(|| ModeScope::for_catalog(gcx, execution_scope))
    }

    /// The catalog scope of a tool context's chat: its verified mode scope when its chat is known
    /// without waiting; else the execution scope decides.
    async fn catalog_scope_from_ccx(
        ccx: &Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
    ) -> (Option<String>, Option<refact_runtime_api::CatalogModeScope>) {
        let (gcx, mut thread, pinned_scope) = {
            let ccx = ccx.lock().await;
            let thread = refact_chat_api::ThreadParams {
                id: ccx.chat_id.clone(),
                root_chat_id: (!ccx.root_chat_id.is_empty()).then(|| ccx.root_chat_id.clone()),
                ..Default::default()
            };
            (ccx.app.gcx.clone(), thread, ccx.subchat_scope.clone())
        };
        let execution_scope = Self::execution_scope_from_ccx(ccx).await;
        if let Some(scope) = pinned_scope {
            thread.admission_scope = Some(scope.to_admission());
        }
        let scope = (execution_scope.is_none() && !thread.id.is_empty())
            .then(|| crate::yaml_configs::mode_scope::chat_mode_scope(&gcx, &thread))
            .flatten()
            .map(|scope| scope.to_catalog());
        (execution_scope, scope)
    }

    async fn execution_scope_from_ccx(
        ccx: &Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
    ) -> Option<String> {
        ccx.lock()
            .await
            .execution_scope
            .as_ref()
            .map(|scope| scope.effective_root().to_string_lossy().to_string())
    }

    async fn fresh_mutable_tools(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        catalog: &ToolCatalogSnapshot,
        component: PerfComponent,
        execution_scope: Option<&str>,
    ) -> Vec<Box<dyn crate::tools::tools_description::Tool + Send>> {
        let span = perf_diagnostics::span(component, None, None);
        let scope = Self::catalog_mode_scope(&gcx, catalog, execution_scope);
        let options = self.catalog_bind_options(&scope).await;
        let mut filtered = crate::tools::tools_list::apply_mcp_lazy_filter(
            self.tools_for_mode(
                gcx,
                mode,
                model_id,
                catalog.intent,
                &scope,
                catalog.chat_mcp.as_ref(),
            )
            .await,
            catalog.chat_mcp.as_ref(),
        );
        crate::python_tool::catalog_binding::bind(
            &mut filtered.tools,
            filtered.mcp_lazy_mode,
            options,
        );
        let tools = filtered.tools;
        span.finish_tool(
            PerfOutcome::Success,
            1,
            catalog.index.tools.len() as u64,
            None,
        );
        tools
    }

    async fn build_turn_tool_pool(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        catalog: &ToolCatalogSnapshot,
        execution_scope: Option<&str>,
    ) -> TurnToolPool {
        let tools = self
            .fresh_mutable_tools(
                gcx,
                mode,
                model_id,
                catalog,
                PerfComponent::ToolMutableVectorBuild,
                execution_scope,
            )
            .await;
        let pool = TurnToolPool::new(AppTurnToolPool::from_tools(
            tools,
            execution_scope.map(str::to_owned),
        ));
        pool.record_initial_vector_build();
        pool
    }

    fn app_turn_tool_pool<'a>(pool: &'a TurnToolPool) -> Result<&'a AppTurnToolPool, String> {
        pool.downcast_ref::<AppTurnToolPool>()
            .ok_or_else(|| "invalid TurnToolPool passed to AppToolRegistry".to_string())
    }

    /// `pool`, if it was built for this catalog snapshot, mode and model and for the execution
    /// scope of `ccx` (its worktree), so that its instances may serve a call made with them.
    async fn pool_serving<'a>(
        pool: &'a TurnToolPool,
        catalog: &ToolCatalogSnapshot,
        mode: &str,
        model_id: Option<&str>,
        ccx: &Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
    ) -> Option<&'a TurnToolPool> {
        let execution_scope = ccx
            .lock()
            .await
            .execution_scope
            .as_ref()
            .map(|scope| scope.worktree().root.to_string_lossy().into_owned());
        pool.serves(catalog, mode, model_id, execution_scope.as_deref())
            .then_some(pool)
    }

    async fn add_turn_tool_pool_fallback(
        &self,
        pool: &TurnToolPool,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        catalog: &ToolCatalogSnapshot,
    ) -> Result<(), String> {
        let pool_impl = Self::app_turn_tool_pool(pool)?;
        let tools = self
            .fresh_mutable_tools(
                gcx,
                mode,
                model_id,
                catalog,
                PerfComponent::ToolPoolParallelExpansion,
                pool_impl.execution_scope.as_deref(),
            )
            .await;
        pool_impl.add_missing_tools(tools).await;
        pool.record_fallback_vector_build();
        Ok(())
    }

    /// Takes an instance of `catalog_desc` from the pool, or expands the pool with a fallback
    /// vector whose instance of it goes to this caller.
    async fn take_or_expand_turn_tool_pool(
        &self,
        pool: &TurnToolPool,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        catalog: &ToolCatalogSnapshot,
        catalog_desc: &refact_tool_api::ToolDesc,
    ) -> Result<MutableTool, String> {
        let pool_impl = Self::app_turn_tool_pool(pool)?;
        if let Some(tool) = pool_impl.take(catalog_desc).await {
            return Ok(tool);
        }
        let tools = self
            .fresh_mutable_tools(
                gcx,
                mode,
                model_id,
                catalog,
                PerfComponent::ToolPoolParallelExpansion,
                pool_impl.execution_scope.as_deref(),
            )
            .await;
        let reserved = pool_impl
            .add_missing_tools_reserving(tools, catalog_desc)
            .await;
        pool.record_fallback_vector_build();
        #[cfg(test)]
        if let Ok((published, release)) = AFTER_POOL_EXPANSION.try_with(Clone::clone) {
            published.notify_one();
            release.notified().await;
        }
        reserved.ok_or_else(|| missing_tool_instance(&catalog_desc.name))
    }

    /// An instance of `tool_name` from the pool, expanding the pool when every instance is
    /// leased. `Ok(None)` only for a name the catalog does not list: a listed tool gets an
    /// instance or an error.
    async fn take_turn_tool(
        &self,
        pool: &TurnToolPool,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        catalog: &ToolCatalogSnapshot,
        tool_name: &str,
    ) -> Result<Option<MutableTool>, String> {
        let catalog_desc = match Self::find_catalog_descriptor(catalog, tool_name) {
            Some(desc) => desc,
            None => return Ok(None),
        };
        let pool_impl = Self::app_turn_tool_pool(pool)?;
        if let Some(tool) = pool_impl.take(catalog_desc).await {
            return Ok(Some(tool));
        }
        loop {
            // A fallback vector contains one fresh instance of every tool. Single-flight its
            // construction so concurrent misses for different tools share that vector. No lock is
            // held across construction, and each caller still removes an owned instance.
            if pool_impl
                .expansion_in_progress
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let expansion_guard = ToolPoolExpansionGuard {
                    pool: pool_impl,
                };
                let result = self
                    .take_or_expand_turn_tool_pool(
                        pool,
                        gcx.clone(),
                        mode,
                        model_id,
                        catalog,
                        catalog_desc,
                    )
                    .await;
                drop(expansion_guard);
                return result.map(Some);
            }
            let finished = pool_impl.expansion_finished.notified();
            if pool_impl.expansion_in_progress.load(Ordering::Acquire) {
                finished.await;
            }
            if let Some(tool) = pool_impl.take(catalog_desc).await {
                return Ok(Some(tool));
            }
        }
    }

    fn find_catalog_descriptor<'a>(
        catalog: &'a ToolCatalogSnapshot,
        tool_name: &str,
    ) -> Option<&'a refact_tool_api::ToolDesc> {
        let resolved = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(tool_name);
        if [tool_name, resolved.as_str()]
            .into_iter()
            .any(crate::python_tool::skill_tools::is_skill_only_name)
        {
            return None;
        }
        catalog
            .index
            .tools
            .iter()
            .find(|desc| desc.name == tool_name || desc.name == resolved.as_str())
    }

    /// `mode_scope` is a chat's verified scope; without one the catalog's execution scope decides.
    async fn snapshot_for_mode_with_scope(
        &self,
        gcx: SharedGlobalContext,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<String>,
        intent: refact_runtime_api::ToolCatalogIntent,
        mode_scope: Option<crate::yaml_configs::mode_scope::ModeScope>,
        chat_mcp: Option<refact_runtime_api::ChatMcpRef>,
    ) -> Arc<ToolCatalogSnapshot> {
        let scope = mode_scope.unwrap_or_else(|| {
            crate::yaml_configs::mode_scope::ModeScope::for_catalog(
                &gcx,
                execution_scope.as_deref(),
            )
        });
        if self.stateless_recovery.is_some() || !Self::snapshot_cache_enabled() {
            let span = perf_diagnostics::span(PerfComponent::ToolCatalogBuild, None, None);
            let snapshot = Arc::new(
                self.build_snapshot(gcx, mode, model_id, intent, &scope, chat_mcp)
                    .await,
            );
            span.finish_tool(
                PerfOutcome::Success,
                1,
                snapshot.index.tools.len() as u64,
                None,
            );
            return snapshot;
        }
        let key = self
            .catalog_key_with_scope(
                gcx.clone(),
                mode,
                model_id,
                execution_scope.clone(),
                intent,
                &scope,
                chat_mcp.clone(),
            )
            .await;
        if let Some(snapshot) = gcx.tool_catalog_cache.get(&key).await {
            return snapshot;
        }
        // A registry publication advanced the key: the catalog of the previous publication serves
        // while one background build replaces it. Only a catalog never built waits for its build.
        if let Some(previous) = gcx.tool_catalog_cache.previous_publication(&key).await {
            self.rebuild_in_background(gcx, key, mode, model_id, intent, scope);
            return previous;
        }
        let build_lock = gcx.tool_catalog_cache.acquire_build_lock(&key).await;
        let _build_guard = build_lock.lock().await;
        if let Some(snapshot) = gcx.tool_catalog_cache.get(&key).await {
            return snapshot;
        }
        let span = perf_diagnostics::span(PerfComponent::ToolCatalogBuild, None, None);
        let snapshot = Arc::new(
            self.build_snapshot(gcx.clone(), mode, model_id, intent, &scope, chat_mcp)
                .await,
        );
        span.finish_tool(
            PerfOutcome::Success,
            1,
            snapshot.index.tools.len() as u64,
            None,
        );
        gcx.tool_catalog_cache
            .insert(key.clone(), snapshot.clone())
            .await;
        gcx.tool_catalog_cache.release_build_lock(&key).await;
        snapshot
    }

    /// Builds the catalog for `key` unless a build for it is running; stops at shutdown.
    fn rebuild_in_background(
        &self,
        gcx: SharedGlobalContext,
        key: ToolCatalogKey,
        mode: &str,
        model_id: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
        scope: crate::yaml_configs::mode_scope::ModeScope,
    ) {
        let registry = Self {
            gcx: self.gcx.clone(),
            stateless_recovery: None,
            #[cfg(any(test, feature = "bench", feature = "test-support"))]
            fixture_tool_factory: self.fixture_tool_factory.clone(),
        };
        let (mode, model_id) = (mode.to_owned(), model_id.map(str::to_owned));
        let modes = crate::yaml_configs::mode_scope::captured_fresh_modes(&gcx, &scope);
        tokio::spawn(async move {
            let cache = &gcx.tool_catalog_cache;
            let build_lock = cache.acquire_build_lock(&key).await;
            let Ok(_build_guard) = build_lock.try_lock() else {
                return;
            };
            if cache.get(&key).await.is_none() {
                let build = registry.build_snapshot(
                    gcx.clone(),
                    &mode,
                    model_id.as_deref(),
                    intent,
                    &scope,
                    key.chat_mcp.clone(),
                );
                tokio::select! {
                    _ = gcx.shutdown.cancelled() => {}
                    snapshot = crate::yaml_configs::customization_registry::with_committed_modes(&gcx, modes, build) => cache.insert(key.clone(), Arc::new(snapshot)).await,
                }
            }
            cache.release_build_lock(&key).await;
        });
    }

    #[cfg(test)]
    async fn snapshot_for_mode_for_test(
        &self,
        mode: &str,
        model_id: Option<&str>,
    ) -> Arc<ToolCatalogSnapshot> {
        self.snapshot_for_mode(self.gcx.clone(), mode, model_id)
            .await
    }

    #[cfg(test)]
    async fn snapshot_for_mode_with_scope_for_test(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<String>,
    ) -> Arc<ToolCatalogSnapshot> {
        self.snapshot_for_mode_with_scope(
            self.gcx.clone(),
            mode,
            model_id,
            execution_scope,
            refact_runtime_api::ToolCatalogIntent::Policy,
            None,
            None,
        )
        .await
    }
}

/// Test-only: holds catalog construction so tests can prove a Send never waits for it.
#[cfg(test)]
pub(crate) mod catalog_build_gate {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    type Gates = std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Semaphore>>>;
    static GATES: std::sync::OnceLock<Gates> = std::sync::OnceLock::new();

    /// Holds every later catalog construction in this context until the gate closes.
    pub(crate) fn hold(gcx: &crate::global_context::GlobalContext) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        GATES
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(gcx.config_dir.clone(), gate.clone());
        gate
    }

    pub(crate) async fn pass(gcx: &crate::global_context::GlobalContext) {
        let gate = GATES
            .get()
            .and_then(|gates| gates.lock().unwrap().get(&gcx.config_dir).cloned());
        if let Some(gate) = gate {
            let _ = gate.acquire().await;
        }
    }
}

pub fn tool_catalog_snapshot_rollout_enabled() -> bool {
    std::env::var(TOOL_CATALOG_SNAPSHOTS_ENV)
        .ok()
        .as_deref()
        .or_else(|| {
            crate::runtime_settings::current()
                .tool_catalog_snapshots_enabled
                .then_some("1")
        })
        .is_some_and(|value| tool_catalog_snapshot_rollout_enabled_for(Some(value)))
}

pub(crate) fn tool_catalog_snapshot_rollout_enabled_for(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim();
        value == "1"
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes")
            || value.eq_ignore_ascii_case("on")
    })
}

#[async_trait]
impl ToolRegistry for AppToolRegistry {
    async fn mode_has_python(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        _intent: refact_runtime_api::ToolCatalogIntent,
    ) -> bool {
        #[cfg(any(test, feature = "bench", feature = "test-support"))]
        if let Some(factory) = &self.fixture_tool_factory {
            return factory()
                .iter()
                .any(|tool| tool.tool_description().name == "python");
        }
        // On the turn path: the committed definition, never a wait for a registry rebuild.
        let scope =
            crate::yaml_configs::mode_scope::ModeScope::for_catalog(&self.gcx, execution_scope);
        crate::yaml_configs::mode_scope::committed_mode_config(&self.gcx, &scope, mode, model_id)
            .await
            .is_some()
    }

    async fn get_tools_for_mode(
        &self,
        mode: &str,
        model_id: Option<&str>,
    ) -> Vec<refact_tool_api::ToolDesc> {
        let tools = self
            .snapshot_for_mode(self.gcx.clone(), mode, model_id)
            .await
            .index
            .tools
            .clone();
        tools
    }

    async fn get_tools_index_for_mode(
        &self,
        mode: &str,
        model_id: Option<&str>,
    ) -> ToolRegistryIndex {
        let index = self
            .snapshot_for_mode(self.gcx.clone(), mode, model_id)
            .await
            .index
            .clone();
        index
    }

    async fn get_tools_index_for_mode_and_scope(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
    ) -> ToolRegistryIndex {
        self.snapshot_for_mode_with_scope(
            self.gcx.clone(),
            mode,
            model_id,
            execution_scope.map(str::to_string),
            refact_runtime_api::ToolCatalogIntent::Policy,
            None,
            None,
        )
        .await
        .index
        .clone()
    }

    async fn acquire_tool_catalog(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
    ) -> Arc<ToolCatalogSnapshot> {
        self.snapshot_for_mode_with_scope(
            self.gcx.clone(),
            mode,
            model_id,
            execution_scope.map(str::to_string),
            refact_runtime_api::ToolCatalogIntent::Policy,
            None,
            None,
        )
        .await
    }

    async fn acquire_tool_catalog_with_intent(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
    ) -> Arc<ToolCatalogSnapshot> {
        self.snapshot_for_mode_with_scope(
            self.gcx.clone(),
            mode,
            model_id,
            execution_scope.map(str::to_string),
            intent,
            None,
            None,
        )
        .await
    }

    async fn acquire_tool_catalog_in_scope(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
        mode_scope: Option<&refact_runtime_api::CatalogModeScope>,
    ) -> Arc<ToolCatalogSnapshot> {
        self.snapshot_for_mode_with_scope(
            self.gcx.clone(),
            mode,
            model_id,
            execution_scope.map(str::to_string),
            intent,
            mode_scope.map(crate::yaml_configs::mode_scope::ModeScope::from_catalog),
            None,
        )
        .await
    }

    async fn acquire_chat_tool_catalog(
        &self,
        chat_id: &str,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
        mode_scope: Option<&refact_runtime_api::CatalogModeScope>,
    ) -> Arc<ToolCatalogSnapshot> {
        self.snapshot_for_mode_with_scope(
            self.gcx.clone(),
            mode,
            model_id,
            execution_scope.map(str::to_string),
            intent,
            mode_scope.map(crate::yaml_configs::mode_scope::ModeScope::from_catalog),
            self.lent_mcp(chat_id, intent),
        )
        .await
    }

    async fn current_tool_descriptor_in_scope(
        &self,
        chat_id: &str,
        mode: &str,
        model_id: Option<&str>,
        intent: refact_runtime_api::ToolCatalogIntent,
        scope: &refact_runtime_api::CatalogModeScope,
        publication: u64,
        name: &str,
    ) -> Option<refact_tool_api::ToolDesc> {
        let scope = crate::yaml_configs::mode_scope::ModeScope::from_catalog(scope);
        let gcx = &self.gcx;
        if gcx.committed_registries.publication(&scope) != Some(publication) {
            return None;
        }
        let snapshot = self
            .build_snapshot(
                gcx.clone(),
                mode,
                model_id,
                intent,
                &scope,
                self.lent_mcp(chat_id, intent),
            )
            .await;
        if gcx.committed_registries.publication(&scope) != Some(publication) {
            return None;
        }
        snapshot
            .index
            .tools
            .into_iter()
            .find(|tool| tool.name == name)
    }

    async fn acquire_turn_tool_pool(
        &self,
        mode: &str,
        model_id: Option<&str>,
        execution_scope: Option<&str>,
        catalog: &ToolCatalogSnapshot,
    ) -> Option<TurnToolPool> {
        if !Self::snapshot_cache_enabled() {
            return None;
        }
        Some(
            self.build_turn_tool_pool(self.gcx.clone(), mode, model_id, catalog, execution_scope)
                .await,
        )
    }

    async fn prepare_turn_tool_pool(
        &self,
        pool: &TurnToolPool,
        catalog: &ToolCatalogSnapshot,
        mode: &str,
        model_id: Option<&str>,
        tool_slots: &[(refact_tool_api::ToolDesc, usize)],
    ) -> Result<(), String> {
        let gcx = self.gcx.clone();
        let pool_impl = Self::app_turn_tool_pool(pool)?;
        // Instances for another catalog snapshot, mode or model never enter the pool: calls made
        // with them run without it.
        if !pool.serves(
            catalog,
            mode,
            model_id,
            pool_impl.execution_scope.as_deref(),
        ) {
            return Ok(());
        }
        let mut vector_builds_needed = 0;
        for (tool_desc, required_slots) in tool_slots {
            let existing = {
                let tools = pool_impl.tools.lock().await;
                tools
                    .get(&AppTurnToolPool::tool_key(tool_desc))
                    .map_or(0, VecDeque::len)
            };
            vector_builds_needed =
                vector_builds_needed.max(required_slots.saturating_sub(existing));
        }
        // Every full vector contributes one instance of every available tool, so the largest
        // per-tool deficit satisfies all requested slots. Summing deficits rebuilt the same vector
        // once for every missing slot and left large quantities of unused instances in the pool.
        for _ in 0..vector_builds_needed {
            self.add_turn_tool_pool_fallback(pool, gcx.clone(), mode, model_id, catalog)
                .await?;
        }
        Ok(())
    }

    async fn check_tool_confirmation(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        mode: &str,
        model_id: Option<&str>,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Option<Result<ToolConfirmationCheck, String>> {
        let (execution_scope, mode_scope) = match ccx
            .downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>()
        {
            Some(ccx) => Self::catalog_scope_from_ccx(ccx).await,
            None => (None, None),
        };
        let catalog = self
            .acquire_tool_catalog_in_scope(
                mode,
                model_id,
                execution_scope.as_deref(),
                refact_runtime_api::ToolCatalogIntent::Policy,
                mode_scope.as_ref(),
            )
            .await;
        self.check_tool_confirmation_with_catalog(ccx, &catalog, mode, model_id, tool_name, args)
            .await
    }

    async fn check_tool_confirmation_with_catalog(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        catalog: &ToolCatalogSnapshot,
        mode: &str,
        model_id: Option<&str>,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Option<Result<ToolConfirmationCheck, String>> {
        let ccx = match ccx
            .downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>()
        {
            Some(ccx) => ccx.clone(),
            None => {
                return Some(Err(
                    "invalid AtCommandsContext passed to ToolRegistry".to_string()
                ))
            }
        };
        let catalog_desc = Self::find_catalog_descriptor(catalog, tool_name)?;
        let execution_scope = Self::execution_scope_from_ccx(&ccx).await;
        let tools = self
            .fresh_mutable_tools(
                self.gcx.clone(),
                mode,
                model_id,
                catalog,
                PerfComponent::ToolMutableVectorBuild,
                execution_scope.as_deref(),
            )
            .await;
        let resolved = crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(tool_name);
        for tool in tools {
            let desc = tool.tool_description();
            if desc.name == tool_name || desc.name == resolved.as_str() {
                let mut coerced_args: HashMap<String, serde_json::Value> =
                    args.into_iter().collect();
                refact_tool_api::coerce_hashmap_to_schema(
                    &mut coerced_args,
                    &catalog_desc.input_schema,
                );
                let integr_config_path = (!catalog_desc.source.config_path.is_empty())
                    .then(|| catalog_desc.source.config_path.clone());
                return Some(
                    tool.match_against_confirm_deny(ccx, &coerced_args)
                        .await
                        .map(|result| ToolConfirmationCheck {
                            tool_name: catalog_desc.name.clone(),
                            result,
                            integr_config_path,
                        }),
                );
            }
        }
        Some(Err(missing_tool_instance(&catalog_desc.name)))
    }

    async fn check_tool_confirmation_with_catalog_and_pool(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        catalog: &ToolCatalogSnapshot,
        pool: Option<&TurnToolPool>,
        mode: &str,
        model_id: Option<&str>,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Option<Result<ToolConfirmationCheck, String>> {
        // Only a pool built for this check's catalog snapshot, mode, model and execution scope
        // answers it. A check for another binding (an engine("tools.check") preview with the
        // chat's model) never leases, expands or returns instances of the pool: it runs without.
        let context =
            ccx.downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>();
        let serving = match (pool, context) {
            (Some(pool), Some(context)) => {
                Self::pool_serving(pool, catalog, mode, model_id, context)
                    .await
                    .map(|pool| (pool, context.clone()))
            }
            _ => None,
        };
        let Some((pool, ccx)) = serving else {
            return self
                .check_tool_confirmation_with_catalog(ccx, catalog, mode, model_id, tool_name, args)
                .await;
        };
        let catalog_desc = Self::find_catalog_descriptor(catalog, tool_name)?;
        let gcx = {
            let cgcx = ccx.lock().await;
            cgcx.app.gcx.clone()
        };
        let Some(tool) = (match self
            .take_turn_tool(pool, gcx, mode, model_id, catalog, tool_name)
            .await
        {
            Ok(tool) => tool,
            Err(error) => return Some(Err(error)),
        }) else {
            return Some(Err(missing_tool_instance(&catalog_desc.name)));
        };
        let mut coerced_args: HashMap<String, serde_json::Value> = args.into_iter().collect();
        refact_tool_api::coerce_hashmap_to_schema(&mut coerced_args, &catalog_desc.input_schema);
        let integr_config_path = (!catalog_desc.source.config_path.is_empty())
            .then(|| catalog_desc.source.config_path.clone());
        let result = tool
            .match_against_confirm_deny(ccx, &coerced_args)
            .await
            .map(|result| ToolConfirmationCheck {
                tool_name: catalog_desc.name.clone(),
                result,
                integr_config_path,
            });
        Self::app_turn_tool_pool(pool)
            .expect("pool was validated before tool lease")
            .return_tool(tool)
            .await;
        Some(result)
    }

    async fn get_tool_policy_info(
        &self,
        mode: &str,
        model_id: Option<&str>,
    ) -> Vec<ToolPolicyInfo> {
        let policy = self
            .snapshot_for_mode(self.gcx.clone(), mode, model_id)
            .await
            .policy
            .clone();
        policy
    }

    async fn execute_tool(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        mode: &str,
        model_id: Option<&str>,
        tool_call_id: &str,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<ToolExecutionResult>, String> {
        let (execution_scope, mode_scope) = match ccx
            .downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>()
        {
            Some(ccx) => Self::catalog_scope_from_ccx(ccx).await,
            None => (None, None),
        };
        let catalog = self
            .acquire_tool_catalog_in_scope(
                mode,
                model_id,
                execution_scope.as_deref(),
                refact_runtime_api::ToolCatalogIntent::Policy,
                mode_scope.as_ref(),
            )
            .await;
        self.execute_tool_with_catalog(ccx, &catalog, mode, model_id, tool_call_id, tool_name, args)
            .await
    }

    async fn execute_tool_with_catalog(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        catalog: &ToolCatalogSnapshot,
        mode: &str,
        model_id: Option<&str>,
        tool_call_id: &str,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<ToolExecutionResult>, String> {
        self.check_stateless_recovery_owner()?;
        let ccx = ccx
            .downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>()
            .ok_or_else(|| "invalid AtCommandsContext passed to ToolRegistry".to_string())?
            .clone();
        let lookup_span = perf_diagnostics::span(PerfComponent::ToolExecutionLookup, None, None);
        let catalog_desc = match Self::find_catalog_descriptor(catalog, tool_name) {
            Some(desc) => desc,
            None => {
                lookup_span.finish_tool(PerfOutcome::Failure, 1, 1, None);
                return Ok(None);
            }
        };
        let gcx = {
            let cgcx = ccx.lock().await;
            cgcx.app.gcx.clone()
        };
        let execution_scope = Self::execution_scope_from_ccx(&ccx).await;
        let pool = self
            .acquire_turn_tool_pool(mode, model_id, execution_scope.as_deref(), catalog)
            .await;
        let leased = match pool.as_ref() {
            Some(pool) => {
                self.take_turn_tool(pool, gcx.clone(), mode, model_id, catalog, tool_name)
                    .await?
            }
            None => {
                let tools = self
                    .fresh_mutable_tools(
                        gcx.clone(),
                        mode,
                        model_id,
                        catalog,
                        PerfComponent::ToolMutableVectorBuild,
                        execution_scope.as_deref(),
                    )
                    .await;
                let resolved =
                    crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(tool_name);
                let mut found = None;
                for candidate in tools {
                    let name = candidate.tool_description().name;
                    if name == tool_name || name == resolved.as_str() {
                        found = Some(candidate);
                        break;
                    }
                }
                found
            }
        };
        let Some(mut tool) = leased else {
            lookup_span.finish_tool(PerfOutcome::Failure, 1, 1, None);
            return Err(missing_tool_instance(&catalog_desc.name));
        };
        if let Err(error) =
            crate::agents::tool_authority::ensure_context_tool(&ccx, &tool.tool_description().name)
                .await
        {
            if let Some(pool) = pool.as_ref() {
                Self::app_turn_tool_pool(pool)?.return_tool(tool).await;
            }
            return Err(error);
        }
        let mut coerced_args: HashMap<String, serde_json::Value> = args.into_iter().collect();
        let coercion_notes = refact_tool_api::coerce_hashmap_to_schema(
            &mut coerced_args,
            &catalog_desc.input_schema,
        );
        if !coercion_notes.is_empty() {
            tracing::info!(
                "Coerced arguments for tool {}: {:?}",
                tool.tool_description().name,
                coercion_notes
            );
        }
        {
            let mut cgcx = ccx.lock().await;
            cgcx.app = AppState::from_gcx(gcx.clone()).await;
        }
        let tool_call_id = tool_call_id.to_string();
        lookup_span.finish_tool(PerfOutcome::Success, 1, 1, None);
        let runtime_span = perf_diagnostics::span(PerfComponent::ToolRuntime, None, None);
        #[cfg(test)]
        if let Ok((entered, release)) = BEFORE_NATIVE_TOOL.try_with(Clone::clone) {
            entered.notify_one();
            release.notified().await;
        }
        if let Err(error) = check_goal_tool_admission(&ccx).await {
            runtime_span.finish_tool(PerfOutcome::Failure, 1, 1, None);
            if let Some(pool) = pool.as_ref() {
                Self::app_turn_tool_pool(pool)?.return_tool(tool).await;
            }
            return Err(error);
        }
        let result = tool.tool_execute(ccx, &tool_call_id, &coerced_args).await;
        let result = match result {
            Ok(result) => {
                runtime_span.finish_tool(PerfOutcome::Success, 1, 1, None);
                result
            }
            Err(error) => {
                runtime_span.finish_tool(PerfOutcome::Failure, 1, 1, None);
                if let Some(pool) = pool.as_ref() {
                    Self::app_turn_tool_pool(pool)?.return_tool(tool).await;
                }
                return Err(refact_core::string_utils::redact_url_credentials(&error));
            }
        };
        if let Some(pool) = pool.as_ref() {
            Self::app_turn_tool_pool(pool)?.return_tool(tool).await;
        }
        let mut messages = Vec::new();
        let mut context_files = Vec::new();
        for item in result.1 {
            match item {
                crate::call_validation::ContextEnum::ChatMessage(mut message) => {
                    crate::chat::tools::redact_tool_message_urls(&mut message);
                    messages.push(message);
                }
                crate::call_validation::ContextEnum::ContextFile(file) => context_files.push(file),
            }
        }
        Ok(Some(ToolExecutionResult {
            had_corrections: result.0,
            messages,
            context_files,
        }))
    }

    async fn execute_tool_with_catalog_and_pool(
        &self,
        ccx: &(dyn std::any::Any + Send + Sync),
        catalog: &ToolCatalogSnapshot,
        pool: Option<&TurnToolPool>,
        mode: &str,
        model_id: Option<&str>,
        tool_call_id: &str,
        tool_name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<ToolExecutionResult>, String> {
        self.check_stateless_recovery_owner()?;
        let context =
            ccx.downcast_ref::<Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>>();
        if let (Some(_), Some(context)) = (pool, context) {
            if let Some(scope) = context.lock().await.execution_scope.clone() {
                scope.ensure_active_root()?;
            }
        }
        // As for a check: only a pool built for this call's binding runs it, else none does.
        let serving = match (pool, context) {
            (Some(pool), Some(context)) => {
                Self::pool_serving(pool, catalog, mode, model_id, context)
                    .await
                    .map(|pool| (pool, context.clone()))
            }
            _ => None,
        };
        let Some((pool, ccx)) = serving else {
            return self
                .execute_tool_with_catalog(
                    ccx,
                    catalog,
                    mode,
                    model_id,
                    tool_call_id,
                    tool_name,
                    args,
                )
                .await;
        };
        let lookup_span = perf_diagnostics::span(PerfComponent::ToolExecutionLookup, None, None);
        let catalog_desc = match Self::find_catalog_descriptor(catalog, tool_name) {
            Some(desc) => desc,
            None => return Ok(None),
        };
        let gcx = {
            let cgcx = ccx.lock().await;
            cgcx.app.gcx.clone()
        };
        let Some(mut tool) = self
            .take_turn_tool(pool, gcx.clone(), mode, model_id, catalog, tool_name)
            .await?
        else {
            return Err(missing_tool_instance(&catalog_desc.name));
        };
        if let Err(error) =
            crate::agents::tool_authority::ensure_context_tool(&ccx, &tool.tool_description().name)
                .await
        {
            Self::app_turn_tool_pool(pool)?.return_tool(tool).await;
            return Err(error);
        }
        let mut coerced_args: HashMap<String, serde_json::Value> = args.into_iter().collect();
        let coercion_notes = refact_tool_api::coerce_hashmap_to_schema(
            &mut coerced_args,
            &catalog_desc.input_schema,
        );
        if !coercion_notes.is_empty() {
            tracing::info!(
                "Coerced arguments for tool {}: {:?}",
                tool.tool_description().name,
                coercion_notes
            );
        }
        {
            let mut cgcx = ccx.lock().await;
            cgcx.app = AppState::from_gcx(gcx).await;
        }
        lookup_span.finish_tool(PerfOutcome::Success, 1, 1, None);
        let runtime_span = perf_diagnostics::span(PerfComponent::ToolRuntime, None, None);
        #[cfg(test)]
        if let Ok((entered, release)) = BEFORE_NATIVE_TOOL.try_with(Clone::clone) {
            entered.notify_one();
            release.notified().await;
        }
        if let Err(error) = check_goal_tool_admission(&ccx).await {
            runtime_span.finish_tool(PerfOutcome::Failure, 1, 1, None);
            Self::app_turn_tool_pool(pool)?.return_tool(tool).await;
            return Err(error);
        }
        let result = tool
            .tool_execute(ccx, &tool_call_id.to_string(), &coerced_args)
            .await;
        let result = match result {
            Ok(result) => {
                runtime_span.finish_tool(PerfOutcome::Success, 1, 1, None);
                result
            }
            Err(error) => {
                runtime_span.finish_tool(PerfOutcome::Failure, 1, 1, None);
                Self::app_turn_tool_pool(pool)?.return_tool(tool).await;
                return Err(refact_core::string_utils::redact_url_credentials(&error));
            }
        };
        Self::app_turn_tool_pool(pool)?.return_tool(tool).await;
        let mut messages = Vec::new();
        let mut context_files = Vec::new();
        for item in result.1 {
            match item {
                crate::call_validation::ContextEnum::ChatMessage(mut message) => {
                    crate::chat::tools::redact_tool_message_urls(&mut message);
                    messages.push(message);
                }
                crate::call_validation::ContextEnum::ContextFile(file) => context_files.push(file),
            }
        }
        Ok(Some(ToolExecutionResult {
            had_corrections: result.0,
            messages,
            context_files,
        }))
    }
}

impl AppState {
    pub async fn from_gcx(gcx: SharedGlobalContext) -> Self {
        gcx.app_state(gcx.clone())
    }

    /// A warm action uses the regular registry as usual. A cold action captures a private
    /// snapshot and a factory for the same builtin set, including for deferred tool jobs.
    pub async fn stateless_recovery_catalog(
        &mut self,
        thread: &refact_chat_api::ThreadParams,
        scope: &crate::yaml_configs::mode_scope::ModeScope,
        owner: Option<&Arc<AMutex<crate::chat::types::ChatSession>>>,
        allow_shipped: bool,
    ) -> Option<Arc<ToolCatalogSnapshot>> {
        use crate::yaml_configs::mode_scope::{committed_registry, governing_fresh_modes};
        if committed_registry(&self.gcx, scope).await.is_some()
            || governing_fresh_modes(&self.gcx, scope).is_some()
        {
            return None;
        }
        let mode = crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&thread.mode);
        let shipped_mode =
            (allow_shipped && !thread.mode.eq_ignore_ascii_case("NO_TOOLS")).then_some(mode);
        let registry = Arc::new(
            AppToolRegistry::for_stateless_recovery(
                self.gcx.clone(),
                &thread.id,
                scope,
                owner,
                shipped_mode,
            )
            .await,
        );
        let intent = crate::chat::tool_catalog_intent_for_thread(self, thread).await;
        let snapshot = registry
            .build_snapshot(
                self.gcx.clone(),
                &thread.mode,
                Some(&thread.model),
                intent,
                scope,
                None,
            )
            .await;
        self.tool_registry = registry;
        Some(Arc::new(snapshot))
    }

    /// The one tracked question service behind every question family.
    pub fn questions(&self) -> &refact_chat_api::QuestionRegistry {
        self.agents.questions()
    }

    /// The governor in front of the human: dedupe, batching, ranking and
    /// backpressure for everything that would interrupt them.
    pub fn attention(&self) -> &crate::attention::AttentionBudget {
        &self.attention
    }
}

impl FromRef<AppState> for SharedGlobalContext {
    fn from_ref(app: &AppState) -> Self {
        app.gcx.clone()
    }
}

impl From<AppState> for SharedGlobalContext {
    fn from(app: AppState) -> Self {
        app.gcx.clone()
    }
}

impl From<&AppState> for SharedGlobalContext {
    fn from(app: &AppState) -> Self {
        app.gcx.clone()
    }
}

impl FromRef<AppState> for RuntimeServices {
    fn from_ref(app: &AppState) -> Self {
        app.runtime.clone()
    }
}

impl FromRef<AppState> for PathServices {
    fn from_ref(app: &AppState) -> Self {
        app.paths.clone()
    }
}

impl FromRef<AppState> for ModelServices {
    fn from_ref(app: &AppState) -> Self {
        app.model.clone()
    }
}

impl FromRef<AppState> for WorkspaceServices {
    fn from_ref(app: &AppState) -> Self {
        app.workspace.clone()
    }
}

impl FromRef<AppState> for ChatServices {
    fn from_ref(app: &AppState) -> Self {
        app.chat.clone()
    }
}

impl FromRef<AppState> for BuddyServices {
    fn from_ref(app: &AppState) -> Self {
        app.buddy.clone()
    }
}

impl FromRef<AppState> for IntegrationServices {
    fn from_ref(app: &AppState) -> Self {
        app.integrations.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
    use serial_test::serial;

    #[tokio::test]
    async fn fresh_worker_session_binds_task_storage_and_rejects_id_reuse() {
        let temp = crate::test_paths::tempdir();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().into()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let task = crate::tasks::storage::create_task(gcx.clone(), "Worker admission")
            .await
            .unwrap();
        let facade = EngineChatSessionFacade::new(gcx.clone());
        let id = "worker-session-admission".to_string();
        let request = CreateSessionRequest {
            chat_id: id.clone(),
            thread: crate::chat::types::ThreadParams {
                id: id.clone(),
                mode: "task_agent".into(),
                task_meta: Some(crate::chat::types::TaskMeta {
                    task_id: task.id.clone(),
                    role: "agents".into(),
                    agent_id: Some("assignment-1".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            messages: vec![ChatMessage::new("user".into(), "Worker assignment".into())],
        };
        let binding = crate::tasks::storage::TaskDirectoryBinding::capture(
            gcx.clone(),
            temp.path(),
            &task.id,
        )
        .await
        .unwrap();
        let first = temp.path().join("other-workspace");
        let other_task = first.join(".refact/tasks").join(&task.id);
        tokio::fs::create_dir_all(&other_task).await.unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![first, temp.path().into()];
        binding
            .scope(facade.create_session(request.clone()))
            .await
            .unwrap();
        let owner = gcx.chat_sessions.committed_session(&id).unwrap();
        let version = owner.lock().await.trajectory_version;
        trajectories::publish_transition_source(&app, &owner, version)
            .await
            .unwrap();
        let saved = trajectories::load_trajectory_for_chat(gcx.clone(), &id)
            .await
            .unwrap();
        assert!(saved
            .source_path
            .starts_with(temp.path().join(".refact/tasks").join(&task.id)));
        assert!(!other_task.join("trajectories").exists());
        assert_eq!(saved.thread.task_meta, request.thread.task_meta);
        assert_eq!(saved.messages.len(), 1);
        assert!(facade.create_session(request).await.is_err());
        assert!(Arc::ptr_eq(
            &owner,
            &gcx.chat_sessions.committed_session(&id).unwrap()
        ));
        assert_eq!(owner.lock().await.trajectory_version, version);
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn user_facing_catalog_intent_isolates_cache_and_materialization() {
        use refact_runtime_api::ToolCatalogIntent;
        use crate::yaml_configs::customization_registry::RegistryCache;
        use crate::yaml_configs::customization_types::ProjectRegistry;
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut modes = ProjectRegistry::default();
        for (id, tools) in [("agent", "[cat]"), ("empty_custom", "[]")] {
            modes.modes.insert(
                id.into(),
                serde_yaml::from_str(&format!("schema_version: 1\nid: {id}\ntools: {tools}\n"))
                    .unwrap(),
            );
        }
        gcx.project_registry_cache.write().unwrap().cache.insert(
            gcx.config_dir.clone(),
            RegistryCache {
                project_root: gcx.config_dir.clone(),
                registry: modes,
                last_scan: std::time::SystemTime::now(),
            },
        );
        let app = AppState::from_gcx(gcx.clone()).await;
        let registry = AppToolRegistry::new(gcx.clone());
        // Availability can bootstrap capabilities and advance the catalog generation.
        // Complete that initialization before testing reuse of a stable snapshot.
        let _ = crate::tools::tools_list::get_available_tool_groups(gcx.clone()).await;
        for mode in ["agent", "empty_custom"] {
            let mut session = crate::chat::types::ChatSession::new(format!("intent-{mode}"));
            session.thread.mode = mode.into();
            let intent = crate::chat::tool_catalog_intent_for_thread(&app, &session.thread).await;
            assert_eq!(intent, ToolCatalogIntent::UserFacing);
            let user = registry
                .acquire_tool_catalog_with_intent(mode, None, None, intent)
                .await;
            let policy = registry.acquire_tool_catalog(mode, None, None).await;
            assert!(!Arc::ptr_eq(&user, &policy));
            assert_eq!(
                user.index
                    .tools
                    .iter()
                    .filter(|t| t.name == "app" || t.name.starts_with("app_"))
                    .count(),
                10
            );
            assert!(!policy
                .index
                .tools
                .iter()
                .any(|t| t.name == "app" || t.name.starts_with("app_")));
            let mutable = registry
                .fresh_mutable_tools(
                    gcx.clone(),
                    mode,
                    None,
                    &user,
                    PerfComponent::ToolMutableVectorBuild,
                    None,
                )
                .await;
            assert_eq!(
                mutable
                    .iter()
                    .filter(|t| {
                        let name = t.tool_description().name;
                        name == "app" || name.starts_with("app_")
                    })
                    .count(),
                10
            );
            let cached = registry
                .acquire_tool_catalog_with_intent(mode, None, None, intent)
                .await;
            assert!(Arc::ptr_eq(&cached, &user));
            for link in ["internal:fixture", "subagent", "fork"] {
                session.thread.link_type = Some(link.into());
                assert_eq!(
                    crate::chat::tool_catalog_intent_for_thread(&app, &session.thread).await,
                    ToolCatalogIntent::Policy
                );
            }
            session.thread.parent_id = Some("parent".into());
            session.thread.link_type = Some("mode_transition".into());
            assert_eq!(
                crate::chat::tool_catalog_intent_for_thread(&app, &session.thread).await,
                ToolCatalogIntent::UserFacing
            );
        }
    }

    struct ToolCatalogSnapshotsEnvGuard(Option<std::ffi::OsString>);

    impl ToolCatalogSnapshotsEnvGuard {
        fn enable() -> Self {
            let previous = std::env::var_os(TOOL_CATALOG_SNAPSHOTS_ENV);
            std::env::set_var(TOOL_CATALOG_SNAPSHOTS_ENV, "1");
            Self(previous)
        }
    }

    impl Drop for ToolCatalogSnapshotsEnvGuard {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                std::env::set_var(TOOL_CATALOG_SNAPSHOTS_ENV, previous);
            } else {
                std::env::remove_var(TOOL_CATALOG_SNAPSHOTS_ENV);
            }
        }
    }

    struct FixtureTool {
        _build_number: usize,
        name: String,
        invocations: Option<Arc<AtomicUsize>>,
    }

    #[async_trait]
    impl Tool for FixtureTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
            _tool_call_id: &String,
            _args: &HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            if let Some(invocations) = &self.invocations {
                invocations.fetch_add(1, Ordering::Relaxed);
            }
            Ok((false, Vec::new()))
        }

        fn tool_description(&self) -> ToolDesc {
            ToolDesc {
                name: self.name.clone(),
                experimental: false,
                allow_parallel: true,
                description: format!("fixture {}", self._build_number),
                input_schema: serde_json::json!({"type":"object"}),
                output_schema: None,
                annotations: None,
                display_name: self.name.clone(),
                source: ToolSource {
                    source_type: ToolSourceType::Builtin,
                    config_path: String::new(),
                },
            }
        }
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn durable_goal_stop_refuses_native_dispatch_after_lookup() {
        use crate::at_commands::at_commands::AtCommandsContext;
        use crate::chat::goal_execution::GoalExecution;
        use crate::chat::types::ChatSession;
        use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
        use refact_work_core::{CoordinationSettings, ProjectKey, WorkKey};
        use refact_work_core::store::{CoordinationStore, records::now_ms};
        use serde_json::json;

        for explicit_pool in [false, true] {
            let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("work.sqlite");
            let settings = CoordinationSettings::default();
            let store = Arc::new(CoordinationStore::open(&path, &settings).await.unwrap());
            let peer = CoordinationStore::open(&path, &settings).await.unwrap();
            let project = ProjectKey::new("native-tool-fixture");
            let access = store.authorize(project.clone());
            let peer_access = peer.authorize(project);
            let chat_id = "native-tool-controller";
            let key = WorkKey::goal("native-tool-goal");
            let goal = store
                .import_goal_work(&access, &key, chat_id, json!({"status":"active"}))
                .await
                .unwrap();
            let leases =
                Arc::new(LeaseManager::new(store, access, "fixture-engine", &settings).unwrap());
            let (mut intent, authority) =
                LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, chat_id)
                    .await
                    .unwrap();
            intent.dispatched(now_ms()).await.unwrap();
            intent.acknowledged(now_ms()).await.unwrap();

            let owner = Arc::new(AMutex::new(ChatSession::new(chat_id.into())));
            app.chat
                .sessions
                .write()
                .await
                .insert(chat_id.into(), owner.clone());
            let pin = {
                let live = owner.lock().await;
                Arc::new(GoalExecution::capture(authority, &owner, &live).unwrap())
            };
            let invocations = Arc::new(AtomicUsize::new(0));
            let counter = invocations.clone();
            let registry = AppToolRegistry::with_fixture_tool_factory(
                app.gcx.clone(),
                Arc::new(move || {
                    vec![Box::new(FixtureTool {
                        _build_number: 0,
                        name: "fixture".into(),
                        invocations: Some(counter.clone()),
                    })]
                }),
            );
            let model = "provider/model";
            let catalog = registry
                .snapshot_for_mode_for_test("agent", Some(model))
                .await;
            let pool = if explicit_pool {
                Some(
                    registry
                        .build_turn_tool_pool(app.gcx.clone(), "agent", Some(model), &catalog, None)
                        .await
                        .built_for(&catalog, "agent", Some(model), None),
                )
            } else {
                None
            };

            for (tagged, stop, expected_calls) in
                [(true, false, 1), (true, true, 1), (false, false, 2)]
            {
                let mut context = AtCommandsContext::new_from_app(
                    app.clone(),
                    8192,
                    1,
                    false,
                    vec![],
                    chat_id.into(),
                    None,
                    model.into(),
                    None,
                    None,
                )
                .await;
                context.goal_execution = tagged.then(|| pin.clone());
                let context = Arc::new(AMutex::new(context));
                let entered = Arc::new(Notify::new());
                let release = Arc::new(Notify::new());
                let invoke = BEFORE_NATIVE_TOOL.scope((entered.clone(), release.clone()), async {
                    registry
                        .execute_tool_with_catalog_and_pool(
                            &context,
                            &catalog,
                            pool.as_ref(),
                            "agent",
                            Some(model),
                            "call",
                            "fixture",
                            Default::default(),
                        )
                        .await
                });
                tokio::pin!(invoke);
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    tokio::select! {
                        result = &mut invoke => panic!("tool finished before admission gate: {:?}", result.err()),
                        _ = entered.notified() => {}
                    }
                    if stop {
                        peer.stop_goal_work_guarded(
                            &peer_access, &key, goal.revision, chat_id, json!({"status":"stopped"}), (),
                        ).await.unwrap();
                    }
                    release.notify_one();
                    let result = invoke.await;
                    if stop {
                        assert_eq!(result.err().as_deref(), Some("Goal attempt no longer has authority to execute tools"));
                    } else {
                        assert!(result.unwrap().is_some());
                    }
                    assert_eq!(invocations.load(Ordering::Relaxed), expected_calls);
                }).await.unwrap();
            }
            intent.terminal(now_ms()).await.unwrap();
        }
    }

    fn fixture_registry(gcx: SharedGlobalContext, builds: Arc<AtomicUsize>) -> AppToolRegistry {
        fixture_registry_with_names(gcx, builds, vec!["fixture".to_string()])
    }

    fn fixture_registry_with_names(
        gcx: SharedGlobalContext,
        builds: Arc<AtomicUsize>,
        names: Vec<String>,
    ) -> AppToolRegistry {
        AppToolRegistry::with_fixture_tool_factory(
            gcx,
            Arc::new(move || {
                let build_number = builds.fetch_add(1, Ordering::SeqCst);
                names
                    .iter()
                    .map(|name| {
                        Box::new(FixtureTool {
                            _build_number: build_number,
                            invocations: None,
                            name: name.clone(),
                        })
                            as Box<dyn crate::tools::tools_description::Tool + Send>
                    })
                    .collect()
            }),
        )
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn g_catalog_does_not_reuse_another_committed_policy_in_the_same_scope() {
        use crate::client_state::refresh;
        use crate::yaml_configs::customization_registry::with_committed_modes;
        use refact_runtime_api::ToolCatalogIntent;

        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let modes = root.join(".refact/modes");
        std::fs::create_dir_all(&modes).unwrap();
        let path = modes.join("g-policy.yaml");
        let registry = AppToolRegistry::new(gcx.clone());
        let mut snapshots = Vec::new();
        for tool in ["set_trajectory_label", "get_goal"] {
            std::fs::write(
                &path,
                format!("schema_version: 1\nid: g-policy\ntools: [{tool}]\n"),
            )
            .unwrap();
            gcx.client_state_refresh.modes_changed();
            refresh::publish_current_modes_for_test(&gcx).await;
            let policy = gcx
                .client_state_refresh
                .committed_chat_modes(Some(&root))
                .unwrap();
            let snapshot = with_committed_modes(
                &gcx,
                Some(policy),
                registry.snapshot_for_mode_with_scope(
                    gcx.clone(),
                    "g-policy",
                    Some("provider/model"),
                    None,
                    ToolCatalogIntent::Policy,
                    Some(crate::yaml_configs::mode_scope::ModeScope::Project(
                        root.clone(),
                    )),
                    None,
                ),
            )
            .await;
            assert_eq!(
                snapshot
                    .index
                    .tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>(),
                [tool, "python"]
            );
            snapshots.push(snapshot);
        }
        assert!(!Arc::ptr_eq(&snapshots[0], &snapshots[1]));
        assert_eq!(gcx.tool_catalog_cache.snapshot_count().await, 2);
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn tool_catalog_snapshot_single_flights_and_reuses_descriptors() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(fixture_registry(gcx.clone(), builds.clone()));
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let registry = registry.clone();
            tasks.push(tokio::spawn(async move {
                registry
                    .snapshot_for_mode_for_test("agent", Some("provider/model"))
                    .await
            }));
        }
        let snapshots = futures::future::join_all(tasks)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>();

        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert!(snapshots
            .iter()
            .all(|snapshot| Arc::ptr_eq(snapshot, &snapshots[0])));
        assert_eq!(gcx.tool_catalog_cache.snapshot_count().await, 1);
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn tool_catalog_generations_create_next_turn_snapshot_without_mutating_old_one() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = fixture_registry(gcx.clone(), builds.clone());
        let first = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model"))
            .await;
        gcx.tool_catalog_generations.advance_privacy();
        let second = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model"))
            .await;
        gcx.ext_cache_generation.fetch_add(1, Ordering::SeqCst);
        let third = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model"))
            .await;

        assert_eq!(builds.load(Ordering::SeqCst), 3);
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&second, &third));
        assert_eq!(first.index.tools[0].name, "fixture");
        assert_eq!(second.index.tools[0].name, "fixture");
        assert_eq!(third.index.tools[0].name, "fixture");
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn tool_catalog_snapshot_cache_is_bounded_across_generations() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = fixture_registry(gcx.clone(), builds);

        for _ in 0..=TOOL_CATALOG_SNAPSHOT_CACHE_LIMIT {
            registry
                .snapshot_for_mode_for_test("agent", Some("provider/model"))
                .await;
            gcx.tool_catalog_generations.advance_integrations();
        }

        assert_eq!(
            gcx.tool_catalog_cache.snapshot_count().await,
            TOOL_CATALOG_SNAPSHOT_CACHE_LIMIT
        );
        assert_eq!(gcx.tool_catalog_cache.build_lock_count().await, 0);
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn tool_catalog_key_isolates_mode_and_model_and_keeps_mutable_instances_fresh() {
        use refact_runtime_api::ToolCatalogIntent;
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = fixture_registry(gcx.clone(), builds.clone());
        let first = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model-a"))
            .await;
        let second = registry
            .snapshot_for_mode_for_test("task_agent", Some("provider/model-a"))
            .await;
        let third = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model-b"))
            .await;
        let mutable_a = registry
            .tools_for_mode(
                gcx.clone(),
                "agent",
                Some("provider/model-a"),
                ToolCatalogIntent::Policy,
                &crate::yaml_configs::mode_scope::ModeScope::Global,
                None,
            )
            .await;
        let mutable_b = registry
            .tools_for_mode(
                gcx.clone(),
                "agent",
                Some("provider/model-a"),
                ToolCatalogIntent::Policy,
                &crate::yaml_configs::mode_scope::ModeScope::Global,
                None,
            )
            .await;

        assert!(!Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(builds.load(Ordering::SeqCst), 5);
        assert_eq!(gcx.tool_catalog_cache.snapshot_count().await, 3);
        assert_ne!(
            mutable_a[0].tool_description().description,
            mutable_b[0].tool_description().description
        );
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn tool_catalog_key_isolates_execution_scopes() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = fixture_registry(gcx, builds.clone());
        let first = registry
            .snapshot_for_mode_with_scope_for_test(
                "agent",
                Some("provider/model"),
                Some("/workspace/one".to_string()),
            )
            .await;
        let second = registry
            .snapshot_for_mode_with_scope_for_test(
                "agent",
                Some("provider/model"),
                Some("/workspace/two".to_string()),
            )
            .await;

        assert_eq!(builds.load(Ordering::SeqCst), 2);
        assert!(!Arc::ptr_eq(&first, &second));
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn a_lease_of_mcp_servers_leaves_the_shared_catalog_alone() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let registry = fixture_registry(gcx.clone(), Default::default());
        let catalog = |chat_mcp: Option<(&str, u64, bool)>| {
            registry.snapshot_for_mode_with_scope(
                gcx.clone(),
                "agent",
                Some("provider/model"),
                None,
                refact_runtime_api::ToolCatalogIntent::Policy,
                None,
                chat_mcp.map(
                    |(chat_id, revision, has_skills)| refact_runtime_api::ChatMcpRef {
                        chat_id: chat_id.into(),
                        revision,
                        has_skills,
                    },
                ),
            )
        };
        let shared = catalog(None).await;
        let lent = catalog(Some(("chat", 1, false))).await;
        assert!(!Arc::ptr_eq(&shared, &lent));
        assert!(Arc::ptr_eq(&shared, &catalog(None).await));
        assert!(Arc::ptr_eq(&lent, &catalog(Some(("chat", 1, false))).await));
        for changed in [("chat", 2, false), ("other", 1, false), ("chat", 1, true)] {
            assert!(!Arc::ptr_eq(&lent, &catalog(Some(changed)).await));
        }
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn turn_tool_pool_returns_the_confirmation_instance_to_execution() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = fixture_registry(gcx.clone(), builds);
        let catalog = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model"))
            .await;
        let pool = registry
            .build_turn_tool_pool(gcx, "agent", Some("provider/model"), &catalog, None)
            .await;

        let confirmation_tool = registry
            .take_turn_tool(
                &pool,
                registry.gcx.clone(),
                "agent",
                Some("provider/model"),
                &catalog,
                "fixture",
            )
            .await
            .unwrap()
            .unwrap();
        let confirmation_instance = confirmation_tool.tool_description().description;
        AppToolRegistry::app_turn_tool_pool(&pool)
            .unwrap()
            .return_tool(confirmation_tool)
            .await;
        let execution_tool = registry
            .take_turn_tool(
                &pool,
                registry.gcx.clone(),
                "agent",
                Some("provider/model"),
                &catalog,
                "fixture",
            )
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            confirmation_instance,
            execution_tool.tool_description().description
        );
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn concurrent_same_tool_calls_receive_distinct_mutable_instances() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = fixture_registry(gcx.clone(), builds);
        let catalog = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model"))
            .await;
        let pool = registry
            .build_turn_tool_pool(gcx, "agent", Some("provider/model"), &catalog, None)
            .await;
        let first = registry
            .take_turn_tool(
                &pool,
                registry.gcx.clone(),
                "agent",
                Some("provider/model"),
                &catalog,
                "fixture",
            )
            .await
            .unwrap()
            .unwrap();
        let (second, third) = tokio::join!(
            registry.take_turn_tool(
                &pool,
                registry.gcx.clone(),
                "agent",
                Some("provider/model"),
                &catalog,
                "fixture",
            ),
            registry.take_turn_tool(
                &pool,
                registry.gcx.clone(),
                "agent",
                Some("provider/model"),
                &catalog,
                "fixture",
            )
        );
        let second = second.unwrap().unwrap();
        let third = third.unwrap().unwrap();

        assert_ne!(
            second.tool_description().description,
            third.tool_description().description
        );
        assert_ne!(
            first.tool_description().description,
            second.tool_description().description
        );
    }

    #[serial(runtime_settings)]
    #[tokio::test]
    async fn expansion_claim_rechecks_instance_returned_after_initial_miss() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let builds = Arc::new(AtomicUsize::new(0));
        let registry = fixture_registry(gcx.clone(), builds.clone());
        let catalog = registry
            .snapshot_for_mode_for_test("agent", Some("provider/model"))
            .await;
        let pool = registry
            .build_turn_tool_pool(gcx.clone(), "agent", Some("provider/model"), &catalog, None)
            .await;
        let desc = AppToolRegistry::find_catalog_descriptor(&catalog, "fixture").unwrap();
        let pool_impl = AppToolRegistry::app_turn_tool_pool(&pool).unwrap();
        let held = pool_impl.take(desc).await.unwrap();
        let identity = held.tool_description().description;
        assert!(pool_impl.take(desc).await.is_none());
        pool_impl.return_tool(held).await;
        assert!(pool_impl
            .expansion_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire,)
            .is_ok());
        let guard = ToolPoolExpansionGuard {
            pool: pool_impl,
        };
        let before = builds.load(Ordering::SeqCst);
        let leased = registry
            .take_or_expand_turn_tool_pool(
                &pool,
                gcx,
                "agent",
                Some("provider/model"),
                &catalog,
                desc,
            )
            .await
            .unwrap();
        drop(guard);
        assert_eq!(leased.tool_description().description, identity);
        assert_eq!(builds.load(Ordering::SeqCst), before);
        assert!(pool_impl.take(desc).await.is_none());
    }

    const GUARDED: &str = "guarded_fixture";

    /// A tool whose every call needs approval; `runs` counts the calls it ran.
    struct GuardedTool {
        runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for GuardedTool {
        async fn tool_execute(
            &mut self,
            _ccx: Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
            tool_call_id: &String,
            _args: &HashMap<String, serde_json::Value>,
        ) -> Result<(bool, Vec<crate::call_validation::ContextEnum>), String> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let mut message = ChatMessage::new("tool".into(), "guarded fixture ran".into());
            message.tool_call_id = tool_call_id.clone();
            Ok((
                false,
                vec![crate::call_validation::ContextEnum::ChatMessage(message)],
            ))
        }

        fn tool_description(&self) -> ToolDesc {
            ToolDesc {
                name: GUARDED.into(),
                experimental: false,
                allow_parallel: true,
                description: "guarded fixture".into(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: None,
                annotations: None,
                display_name: GUARDED.into(),
                source: ToolSource {
                    source_type: ToolSourceType::Builtin,
                    config_path: String::new(),
                },
            }
        }

        async fn match_against_confirm_deny(
            &self,
            _ccx: Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>>,
            _args: &HashMap<String, serde_json::Value>,
        ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
            Ok(refact_tool_api::MatchConfirmDeny {
                result: refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
                command: GUARDED.into(),
                rule: "guarded fixture needs approval".into(),
            })
        }
    }

    /// An app with committed mode policy whose registry builds the guarded tool while
    /// `available`, and a fixture tool always.
    async fn guarded_app(
        runs: Arc<AtomicUsize>,
        available: Arc<AtomicBool>,
    ) -> (AppState, Arc<AppToolRegistry>) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
            .await
            .expect("fixture mode policy");
        crate::client_state::refresh::publish_current_modes_for_test(&gcx).await;
        let registry = Arc::new(AppToolRegistry::with_fixture_tool_factory(
            gcx.clone(),
            Arc::new(move || {
                let mut tools: Vec<Box<dyn Tool + Send>> = vec![Box::new(FixtureTool {
                    _build_number: 0,
                    name: "fixture".into(),
                    invocations: None,
                })];
                if available.load(Ordering::SeqCst) {
                    tools.push(Box::new(GuardedTool {
                        runs: runs.clone(),
                    }));
                }
                tools
            }),
        ));
        let app = AppState {
            tool_registry: registry.clone(),
            ..AppState::from_gcx(gcx).await
        };
        (app, registry)
    }

    fn guarded_call() -> crate::call_validation::ChatToolCall {
        serde_json::from_value(serde_json::json!({
            "id": "guarded", "type": "function",
            "function": {"name": GUARDED, "arguments": "{}"},
        }))
        .unwrap()
    }

    async fn guarded_context(
        app: &AppState,
    ) -> Arc<AMutex<crate::at_commands::at_commands::AtCommandsContext>> {
        Arc::new(AMutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                8192,
                1,
                false,
                vec![],
                "guarded-pool".into(),
                None,
                "provider/model".into(),
                None,
                None,
            )
            .await,
        ))
    }

    /// Runs `work` until a turn-pool expansion inside it has published its fallback vector, lets
    /// a concurrent call of the same tool take whatever the pool has free, then lets `work` go on.
    async fn race_after_expansion<T>(
        pool: &TurnToolPool,
        desc: &ToolDesc,
        work: impl std::future::Future<Output = T>,
    ) -> T {
        let published = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let work = AFTER_POOL_EXPANSION.scope((published.clone(), release.clone()), work);
        tokio::pin!(work);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut work => panic!("the work finished before its expansion published"),
                _ = published.notified() => {}
            }
            let _raced = AppToolRegistry::app_turn_tool_pool(pool)
                .unwrap()
                .take(desc)
                .await;
            release.notify_one();
            work.await
        })
        .await
        .expect("the raced work finished")
    }

    // A same-name call can start while another call's expansion of the turn pool is publishing.
    // The expanding call still gets an instance and its confirmation check runs: a call that
    // needs approval is asked about, never passed through unchecked.
    #[serial(runtime_settings)]
    #[tokio::test]
    async fn pooled_confirmation_checks_a_call_whose_expansion_a_concurrent_call_raced() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let runs = Arc::new(AtomicUsize::new(0));
        let (app, registry) = guarded_app(runs.clone(), Arc::new(AtomicBool::new(true))).await;
        let model = "provider/model";
        let catalog = registry
            .snapshot_for_mode_for_test("agent", Some(model))
            .await;
        let pool = registry
            .build_turn_tool_pool(app.gcx.clone(), "agent", Some(model), &catalog, None)
            .await
            .built_for(&catalog, "agent", Some(model), None);
        let desc = AppToolRegistry::find_catalog_descriptor(&catalog, GUARDED)
            .unwrap()
            .clone();
        // A concurrent same-name call holds the turn's only instance.
        let _held = AppToolRegistry::app_turn_tool_pool(&pool)
            .unwrap()
            .take(&desc)
            .await
            .unwrap();
        let thread = refact_chat_api::ThreadParams {
            id: "guarded-pool".into(),
            ..Default::default()
        };
        let call = guarded_call();
        let (asks, denials) = race_after_expansion(
            &pool,
            &desc,
            crate::chat::tools::check_tools_confirmation_with_pool(
                app.clone(),
                std::slice::from_ref(&call),
                &[],
                &thread,
                Some(&*catalog),
                "agent",
                Some(model),
                &[],
                "",
                Some(&pool),
                None,
            ),
        )
        .await;
        assert!(denials.is_empty(), "{denials:?}");
        assert_eq!(
            asks.iter()
                .map(|ask| ask.tool_call_id.as_str())
                .collect::<Vec<_>>(),
            ["guarded"],
            "the call needs approval and is never passed through unchecked"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    // The same race on execution: the expanding call runs with its instance, and a tool of the
    // catalog is never reported missing.
    #[serial(runtime_settings)]
    #[tokio::test]
    async fn pooled_execution_runs_a_call_whose_expansion_a_concurrent_call_raced() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let runs = Arc::new(AtomicUsize::new(0));
        let (app, registry) = guarded_app(runs.clone(), Arc::new(AtomicBool::new(true))).await;
        let model = "provider/model";
        let catalog = registry
            .snapshot_for_mode_for_test("agent", Some(model))
            .await;
        let pool = registry
            .build_turn_tool_pool(app.gcx.clone(), "agent", Some(model), &catalog, None)
            .await
            .built_for(&catalog, "agent", Some(model), None);
        let desc = AppToolRegistry::find_catalog_descriptor(&catalog, GUARDED)
            .unwrap()
            .clone();
        let _held = AppToolRegistry::app_turn_tool_pool(&pool)
            .unwrap()
            .take(&desc)
            .await
            .unwrap();
        let context = guarded_context(&app).await;
        let result = race_after_expansion(
            &pool,
            &desc,
            registry.execute_tool_with_catalog_and_pool(
                &context,
                &catalog,
                Some(&pool),
                "agent",
                Some(model),
                "guarded",
                GUARDED,
                Default::default(),
            ),
        )
        .await;
        assert!(
            matches!(result, Ok(Some(_))),
            "the call ran instead of being reported missing: {:?}",
            result.as_ref().map(Option::is_some)
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    // A confirmation for another model than the turn pool was built for (an engine("tools.check")
    // preview runs with the chat's model) never leases from, expands or returns instances into that
    // pool, even when every instance of the tool is leased: it is checked without the pool.
    #[serial(runtime_settings)]
    #[tokio::test]
    async fn a_confirmation_for_another_model_leaves_the_turn_pool_untouched() {
        let _env = ToolCatalogSnapshotsEnvGuard::enable();
        let runs = Arc::new(AtomicUsize::new(0));
        let (app, registry) = guarded_app(runs.clone(), Arc::new(AtomicBool::new(true))).await;
        let catalog = registry
            .snapshot_for_mode_for_test("agent", Some("turn-model"))
            .await;
        let pool = registry
            .build_turn_tool_pool(app.gcx.clone(), "agent", Some("turn-model"), &catalog, None)
            .await
            .built_for(&catalog, "agent", Some("turn-model"), None);
        let desc = AppToolRegistry::find_catalog_descriptor(&catalog, GUARDED)
            .unwrap()
            .clone();
        let pool_impl = AppToolRegistry::app_turn_tool_pool(&pool).unwrap();
        // Every instance of the tool is leased.
        let held = pool_impl.take(&desc).await.unwrap();
        let thread = refact_chat_api::ThreadParams {
            id: "guarded-pool".into(),
            ..Default::default()
        };
        let (asks, denials) = crate::chat::tools::check_tools_confirmation_with_pool(
            app.clone(),
            std::slice::from_ref(&guarded_call()),
            &[],
            &thread,
            Some(&*catalog),
            "agent",
            Some("chat-model"),
            &[],
            "",
            Some(&pool),
            None,
        )
        .await;
        assert!(denials.is_empty(), "{denials:?}");
        assert_eq!(
            asks.iter()
                .map(|ask| ask.tool_call_id.as_str())
                .collect::<Vec<_>>(),
            ["guarded"],
            "the call is still checked"
        );
        assert_eq!(
            pool.fallback_vector_builds(),
            0,
            "the turn pool was expanded"
        );
        assert!(
            pool_impl.take(&desc).await.is_none(),
            "an instance was returned into the turn pool"
        );
        assert!(pool.serves(&catalog, "agent", Some("turn-model"), None));
        pool_impl.return_tool(held).await;
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    struct SnapshotsSetting(Option<std::ffi::OsString>);

    impl SnapshotsSetting {
        fn set(value: &str) -> Self {
            let previous = std::env::var_os(TOOL_CATALOG_SNAPSHOTS_ENV);
            std::env::set_var(TOOL_CATALOG_SNAPSHOTS_ENV, value);
            Self(previous)
        }
    }

    impl Drop for SnapshotsSetting {
        fn drop(&mut self) {
            match self.0.take() {
                Some(previous) => std::env::set_var(TOOL_CATALOG_SNAPSHOTS_ENV, previous),
                None => std::env::remove_var(TOOL_CATALOG_SNAPSHOTS_ENV),
            }
        }
    }

    // A tool the catalog lists but that no fresh tool vector has an instance of fails closed: its
    // confirmation check is unavailable (never skipped as an unknown tool), and its execution is
    // an error (never a "not found"), with and without a turn pool and catalog snapshots.
    #[serial(runtime_settings)]
    #[tokio::test]
    async fn a_listed_tool_without_an_instance_fails_its_check_and_its_execution() {
        let runs = Arc::new(AtomicUsize::new(0));
        let available = Arc::new(AtomicBool::new(true));
        let (app, registry) = guarded_app(runs.clone(), available.clone()).await;
        let model = "provider/model";
        let thread = refact_chat_api::ThreadParams {
            id: "guarded-pool".into(),
            ..Default::default()
        };
        let call = guarded_call();
        let context = guarded_context(&app).await;
        for snapshots in ["1", "0"] {
            let _setting = SnapshotsSetting::set(snapshots);
            available.store(true, Ordering::SeqCst);
            let catalog = registry
                .snapshot_for_mode_for_test("agent", Some(model))
                .await;
            assert!(AppToolRegistry::find_catalog_descriptor(&catalog, GUARDED).is_some());
            // From now on no vector has an instance of it.
            available.store(false, Ordering::SeqCst);
            let pool = registry
                .build_turn_tool_pool(app.gcx.clone(), "agent", Some(model), &catalog, None)
                .await
                .built_for(&catalog, "agent", Some(model), None);
            for pool in [Some(&pool), None] {
                let (asks, denials) = crate::chat::tools::check_tools_confirmation_with_pool(
                    app.clone(),
                    std::slice::from_ref(&call),
                    &[],
                    &thread,
                    Some(&*catalog),
                    "agent",
                    Some(model),
                    &[],
                    "",
                    pool,
                    None,
                )
                .await;
                assert!(asks.is_empty(), "snapshots={snapshots}: {asks:?}");
                assert_eq!(
                    denials
                        .iter()
                        .map(|denial| denial.reason_type.as_str())
                        .collect::<Vec<_>>(),
                    ["preflight_unavailable"],
                    "snapshots={snapshots}, pool={}: the check is never skipped",
                    pool.is_some()
                );
                let result = registry
                    .execute_tool_with_catalog_and_pool(
                        &context,
                        &catalog,
                        pool,
                        "agent",
                        Some(model),
                        "guarded",
                        GUARDED,
                        Default::default(),
                    )
                    .await;
                assert!(
                    result.is_err(),
                    "snapshots={snapshots}, pool={}: an error, never a \"not found\": {:?}",
                    pool.is_some(),
                    result.as_ref().map(Option::is_some)
                );
            }
        }
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }
}
